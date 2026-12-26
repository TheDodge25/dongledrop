//! AWDL 링크: 무선, 자기 스레드에서 도는 owly 노드, 그리고 awdl0.
use std::io;
use std::net::{Ipv6Addr, SocketAddr, SocketAddrV6};
use std::path::PathBuf;
#[cfg(not(windows))]
use std::sync::Arc;

use owly_awdl::driver::{self, Running};
use owly_awdl::{MacAddr, PeerInfo};
use tokio::sync::watch;

use owly_airdrop::driver::net::Net;

use crate::air::UdpAir;
use crate::config::{DEFAULT_CHANNEL, Tuning, VISIT_SLOTS, awdl_config, roam_blocks, same_80mhz};
#[cfg(windows)]
use crate::netif::{self, WintunNetif};
use crate::usbfwd::{Usbfwd, UsbfwdOptions};

/// The link's IPv6 MTU (as awdl0's on Windows, where every speed was measured).
#[cfg(not(windows))]
const MTU: u32 = 1450;

/// [LinkConfig::air_in_flight] for the in-app stack: four of usbfwd's USB batches (32 frames),
/// about 180 KB, or 25 ms at 7 MB/s, where a TCP resend waited about a second behind 16 MB.
#[cfg(not(windows))]
pub const AIR_IN_FLIGHT: u64 = 128;

#[derive(Debug, Clone)]
pub struct LinkConfig {
    /// 상대에게 보이는 AWDL 호스트 이름.
    pub name: String,
    /// 우리 AWDL 주소: 유니캐스트, 로컬 관리 주소, 실행이 바뀌어도 유지
    /// ([crate::identity::State::awdl_mac] 참고).
    pub mac: [u8; 6],
    /// The AWDL channel to start on ([DEFAULT_CHANNEL]).
    pub channel: u8,
    /// WinUSB에 묶인 Realtek USB 어댑터를 맡는 usbfwd 자식 프로세스.
    pub usbfwd: UsbfwdOptions,
    pub tuning: Tuning,
    /// wintun.dll (wintun.net의 서명된 빌드).
    pub wintun_dll: PathBuf,
    pub interface_name: String,
    pub mtu: u32,
    /// In-app stack only: a file that lists its open TCP connections while the link runs. A link
    /// started after a crash or a kill closes those a peer may still hold (an iPad we were
    /// sending to otherwise ignored our next requests): see
    /// [crate::usernet::Resetter::close_leftovers]. Kept in the state folder.
    pub connections_file: Option<PathBuf>,
    /// Unicast data waits in the node while this many frames are on their way to usbfwd's radio
    /// (0: the node hands usbfwd all it has, and it waits in usbfwd's socket buffer). See
    /// [UdpAir::open]. With a limit the in-app stack also sends TCP resends ahead of the data it
    /// queued, which then waits there instead ([crate::usernet::start]).
    pub air_in_flight: u64,
}

impl LinkConfig {
    /// usbfwd를 거치는 USB 어댑터, [DEFAULT_CHANNEL], 재서 가장 좋았던 설정.
    pub fn usb(name: impl Into<String>, mac: [u8; 6], usbfwd_exe: impl Into<PathBuf>, wintun_dll: impl Into<PathBuf>) -> Self {
        LinkConfig {
            name: name.into(),
            mac,
            channel: DEFAULT_CHANNEL,
            usbfwd: UsbfwdOptions::new(usbfwd_exe),
            tuning: Tuning::usb_adapter(),
            wintun_dll: wintun_dll.into(),
            interface_name: "awdl0".into(),
            #[cfg(windows)]
            mtu: netif::MTU,
            #[cfg(not(windows))]
            mtu: MTU,
            connections_file: None,
            air_in_flight: 0,
        }
    }

    /// Android and Linux: usbfwd at usbfwd_exe drives the adapter (on Android, with the usbfs fd
    /// the app put on this process's stdin: see [UsbfwdOptions::fd_on_stdin]), and AirDrop runs on
    /// a TCP/IP stack in this process, so nothing needs root or a VPN.
    #[cfg(not(windows))]
    pub fn usb_in_app(name: impl Into<String>, mac: [u8; 6], usbfwd_exe: impl Into<PathBuf>) -> Self {
        let mut cfg = LinkConfig {
            air_in_flight: AIR_IN_FLIGHT,
            ..LinkConfig::usb(name, mac, usbfwd_exe, PathBuf::new())
        };
        // Off: the same 270 MB video took 55.6 s with 8 hardware retries and no far follow, and
        // 68.1 and 64.9 s with 32 retries and far follow, with hops of 18.8 and 5.0 ms.
        cfg.tuning.follow_far = false;
        cfg
    }
}

/// 소켓에서 보는 awdl0. On Android and Linux, the in-app stack: `net` makes its sockets, and the
/// index is 0.
#[derive(Debug, Clone)]
pub struct Interface {
    pub index: u32,
    pub addr: Ipv6Addr,
    pub net: Net,
}

impl Interface {
    pub fn socket_addr(&self, port: u16) -> SocketAddrV6 {
        SocketAddrV6::new(self.addr, port, 0, self.index)
    }
}

/// 돌고 있는 링크. 버리면 awdl0을 내리고 어댑터를 놓아 줍니다.
pub struct Link {
    node: Option<Running>,
    usbfwd: Option<Usbfwd>,
    peers: watch::Receiver<Vec<PeerInfo>>,
    failed: watch::Receiver<Option<String>>,
    resets: watch::Receiver<u64>,
    interface: Interface,
    _timer: TimerPeriod,
    /// Where nothing resets the link's IPv6 (the in-app stack), keeps [Link::ipv6_resets] open.
    _resets_tx: Option<watch::Sender<u64>>,
    /// Ends the in-app stack's TCP on stop.
    #[cfg(not(windows))]
    resetter: crate::usernet::Resetter,
    /// Keeps [LinkConfig::connections_file].
    #[cfg(not(windows))]
    keeper: Option<tokio::task::JoinHandle<()>>,
}

impl Link {
    /// 링크를 올립니다. awdl0을 만들고 USB 어댑터를 올리는 동안(나란히, 몇 초) 막히므로 블로킹
    /// 스레드(tokio::task::spawn_blocking)에서 부르세요. awdl0 때문에 관리자 권한이 필요합니다.
    pub fn start(cfg: LinkConfig) -> io::Result<Link> {
        let timer = TimerPeriod::new();
        let mut awdl = awdl_config(cfg.mac, &cfg.name, cfg.channel, &cfg.tuning)?;
        if cfg.tuning.follow_channels && cfg.usbfwd.bandwidth_mhz == 80 {
            awdl.follow = same_80mhz(cfg.channel);
        }
        if cfg.tuning.roam && cfg.usbfwd.bandwidth_mhz == 80 {
            awdl.roam = roam_blocks(cfg.channel);
            if cfg.tuning.follow_channels && cfg.tuning.follow_far {
                awdl.far_hop_us = crate::config::FAR_HOP_US;
            }
            if cfg.tuning.visit {
                awdl.visit = VISIT_SLOTS.to_vec();
            }
        }
        let mut usb = cfg.usbfwd.clone();
        if cfg.tuning.tx_ampdu {
            usb.env.push(("USBFWD_TX_BA".into(), "1".into()));
        }
        if cfg.tuning.beamformee {
            usb.env.push(("USBFWD_BFEE".into(), "1".into()));
        }
        // awdl0(Wintun 어댑터)을 만드는 일과 USB 어댑터를 올리는 일은 각각 몇 초씩 걸리고 서로를 기다리지
        // 않으므로 나란히 합니다. awdl0이 실패하면 띄운 usbfwd를 버리고, 그러면 usbfwd도 멈춥니다.
        #[cfg(windows)]
        let (netif, usbfwd, interface, resets, resets_tx) = {
            let (netif, started) = std::thread::scope(|s| {
                let usbfwd = s.spawn(|| Usbfwd::start(&usb, cfg.mac, cfg.channel));
                let netif = WintunNetif::open(&cfg.wintun_dll, &cfg.interface_name, MacAddr(cfg.mac), cfg.mtu);
                let started = usbfwd.join().unwrap_or_else(|_| Err(io::Error::other("usbfwd's start panicked")));
                (netif, started)
            });
            let netif = netif?;
            let usbfwd = started?;
            let interface = Interface {
                index: netif.index(),
                addr: netif.addr(),
                net: Net::Os,
            };
            let resets = netif.resets();
            (netif, usbfwd, interface, resets, None)
        };
        // The in-app stack starts at once (call this within the app's tokio runtime, which runs
        // it: spawn_blocking does); only the adapter takes time.
        #[cfg(not(windows))]
        let (resetter, keeper);
        #[cfg(not(windows))]
        let (netif, usbfwd, interface, resets, resets_tx) = {
            let usbfwd = Usbfwd::start(&usb, cfg.mac, cfg.channel)?;
            let (net, addr, netif) = crate::usernet::start(cfg.mac, cfg.mtu, cfg.air_in_flight > 0);
            resetter = netif.resetter();
            keeper = match (&net, cfg.connections_file.clone()) {
                (Net::User(user), Some(path)) => {
                    let leftovers = crate::usernet::read_connections(&path);
                    if !leftovers.is_empty() {
                        tracing::info!(
                            "closing {} TCP connection(s) open when the last run ended, if the peer still holds them",
                            leftovers.len()
                        );
                        let close = resetter.clone().close_leftovers(Arc::downgrade(user), addr, leftovers.clone());
                        tokio::spawn(close);
                    }
                    Some(crate::usernet::keep_connections(Arc::downgrade(user), addr, path, leftovers))
                }
                _ => None,
            };
            let (resets_tx, resets) = watch::channel(0);
            (netif, usbfwd, Interface { index: 0, addr, net }, resets, Some(resets_tx))
        };
        let air = UdpAir::open(
            SocketAddr::from(([127, 0, 0, 1], usb.host_port)),
            SocketAddr::from(([127, 0, 0, 1], usb.radio_port)),
            cfg.air_in_flight,
        )?;
        let (peers_tx, peers) = watch::channel(Vec::new());
        let node = driver::spawn(
            awdl,
            move || {
                // AWDL 노드는 받은 세그먼트를 모두 호스트 패킷으로, TCP ACK를 모두 프레임으로
                // 바꿉니다. 평범한 일보다 먼저 하게 해, 바쁜 PC에서도 보내는 쪽 창이 기다리지 않게
                // 합니다.
                raise_thread();
                Ok((air, netif))
            },
            peers_tx,
        )?;
        let failed = node.failed();
        tracing::info!(
            "AWDL up: {} on channel {}, address {}, {}%{}",
            cfg.name,
            cfg.channel,
            MacAddr(cfg.mac),
            interface.addr,
            interface.index
        );
        Ok(Link {
            node: Some(node),
            usbfwd: Some(usbfwd),
            peers,
            failed,
            resets,
            interface,
            _timer: timer,
            _resets_tx: resets_tx,
            #[cfg(not(windows))]
            resetter,
            #[cfg(not(windows))]
            keeper,
        })
    }

    pub fn interface(&self) -> Interface {
        self.interface.clone()
    }

    /// awdl0의 IPv6가 리셋되었다가 돌아올 때마다 바뀝니다 (VPN이 켜졌다 꺼질 때 등). 그때 awdl0에서
    /// 듣던 소켓(mDNS, 받는 쪽)은 열린 채로 듣지 못하게 되므로 새로 열어야 합니다.
    pub fn ipv6_resets(&self) -> watch::Receiver<u64> {
        self.resets.clone()
    }

    /// 유효한 AWDL 상대들. 오고 갈 때마다 바뀝니다.
    pub fn peers(&self) -> watch::Receiver<Vec<PeerInfo>> {
        self.peers.clone()
    }

    /// 링크가 스스로 멈췄다면 그 까닭: 노드가 실패했거나 usbfwd가 끝났습니다.
    pub fn check(&mut self) -> Option<String> {
        if let Some(why) = self.failed.borrow().clone() {
            return Some(why);
        }
        if let Some(u) = &mut self.usbfwd
            && !u.is_running()
        {
            return Some("the USB adapter was unplugged or stopped working".into());
        }
        None
    }

    /// Resets every open TCP connection on the in-app stack, ahead of what is still queued for
    /// the air, and gives the resets `grace` to go out before the link is stopped. An OS does
    /// this for a process that exits (so on Windows there's nothing to do); without it an iPad
    /// kept an upload we had stopped open, and ignored our next requests. For the end of a link:
    /// no TCP but the resets goes out after it. Returns how many connections were open.
    pub async fn reset_connections(&self, grace: std::time::Duration) -> usize {
        #[cfg(not(windows))]
        if let Net::User(net) = &self.interface.net {
            // The list keeps what was open, so the next run probes it in case a reset was lost.
            if let Some(keeper) = &self.keeper {
                keeper.abort();
            }
            let open = self.resetter.reset(net).await;
            if open > 0 {
                tokio::time::sleep(grace).await;
            }
            let dropped = self.resetter.dropped();
            if dropped > 0 {
                tracing::info!("{dropped} queued TCP segments dropped ahead of the resets");
            }
            return open;
        }
        let _ = grace;
        0
    }

    /// 노드를 멈추고 awdl0을 내리고 어댑터를 놓아 줍니다. 몇 초까지 막힙니다.
    pub fn stop(self) {}
}

impl Drop for Link {
    fn drop(&mut self) {
        #[cfg(not(windows))]
        if let Some(keeper) = self.keeper.take() {
            keeper.abort();
        }
        if let Some(node) = self.node.take() {
            node.stop();
        }
        self.usbfwd.take();
        tracing::info!("AWDL down");
    }
}

/// AWDL 노드는 받은 세그먼트를 모두 호스트 패킷으로, TCP ACK를 모두 프레임으로 바꿉니다. 평범한 일보다
/// 먼저 하게 해, 바쁜 기기에서도 보내는 쪽 창이 기다리지 않게 합니다.
fn raise_thread() {
    #[cfg(windows)]
    // SAFETY: 부르는 (드라이버) 스레드 자신의 우선순위.
    unsafe {
        use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST};
        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
    }
    // nice -10 if allowed; ignored if not.
    #[cfg(not(windows))]
    // SAFETY: plain calls on the calling thread.
    unsafe {
        let _ = libc::setpriority(libc::PRIO_PROCESS, libc::gettid() as libc::id_t, -10);
    }
}

/// 링크가 도는 동안 타이머 해상도 1 ms: AWDL 슬롯은 16 ms이고 owly의 타이머가 제때 울려야 합니다.
/// (Linux and Android sleep with µs resolution already.)
#[cfg_attr(not(windows), allow(dead_code))]
struct TimerPeriod(bool);

impl TimerPeriod {
    fn new() -> Self {
        #[cfg(windows)]
        // SAFETY: 짝을 Drop에서 부르는 winmm 호출.
        return TimerPeriod(unsafe { windows_sys::Win32::Media::timeBeginPeriod(1) } == 0);
        #[cfg(not(windows))]
        TimerPeriod(false)
    }
}

impl Drop for TimerPeriod {
    fn drop(&mut self) {
        #[cfg(windows)]
        if self.0 {
            // SAFETY: new의 호출과 짝입니다.
            unsafe { windows_sys::Win32::Media::timeEndPeriod(1) };
        }
    }
}
