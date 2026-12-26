//! AWDL 링크: 무선, 자기 스레드에서 도는 owly 노드, 그리고 awdl0.
use std::io;
use std::net::{Ipv6Addr, SocketAddr, SocketAddrV6};
use std::path::PathBuf;
use std::sync::Arc;

use owly_awdl::driver::{self, Running};
use owly_awdl::{MacAddr, PeerInfo};
use tokio::sync::watch;

use owly_airdrop::driver::net::Net;

use crate::air::UdpAir;
use crate::config::{DEFAULT_CHANNEL, Tuning, VISIT_SLOTS, awdl_config, roam_blocks, same_80mhz};
use crate::usbfwd::{Usbfwd, UsbfwdOptions};

/// The link's IPv6 MTU.
const MTU: u32 = 1450;

/// The default [LinkConfig::air_in_flight]: four of usbfwd's USB batches (32 frames),
/// about 180 KB, or 25 ms at 7 MB/s, where a TCP resend waited about a second behind 16 MB.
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
    pub mtu: u32,
    /// A file that lists its open TCP connections while the link runs. A link
    /// started after a crash or a kill closes those a peer may still hold (an iPad we were
    /// sending to otherwise ignored our next requests): see
    /// [crate::usernet::Resetter::close_leftovers]. Kept in the state folder.
    pub connections_file: Option<PathBuf>,
    /// Unicast data waits in the node while this many frames are on their way to usbfwd's radio
    /// (0: the node hands usbfwd all it has, and it waits in usbfwd's socket buffer). See
    /// [UdpAir::open]. With a limit the TCP/IP stack also sends TCP resends ahead of the data it
    /// queued, which then waits there instead ([crate::usernet::start]).
    pub air_in_flight: u64,
}

impl LinkConfig {
    /// usbfwd at usbfwd_exe drives the adapter (on Android, with the usbfs fd the app put on this
    /// process's stdin: see [UsbfwdOptions::fd_on_stdin]), and AirDrop runs on a TCP/IP stack in
    /// this process, so nothing needs root or a VPN. Starts on [DEFAULT_CHANNEL], with the settings
    /// that measured best.
    pub fn new(name: impl Into<String>, mac: [u8; 6], usbfwd_exe: impl Into<PathBuf>) -> Self {
        LinkConfig {
            name: name.into(),
            mac,
            channel: DEFAULT_CHANNEL,
            usbfwd: UsbfwdOptions::new(usbfwd_exe),
            tuning: Tuning::usb_adapter(),
            mtu: MTU,
            connections_file: None,
            air_in_flight: AIR_IN_FLIGHT,
        }
    }
}

/// The link as sockets see it: `net` makes them, on the TCP/IP stack in this process. The index is 0.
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
    interface: Interface,
    /// Ends the stack's TCP connections on stop.
    resetter: crate::usernet::Resetter,
    /// Keeps [LinkConfig::connections_file].
    keeper: Option<tokio::task::JoinHandle<()>>,
}

impl Link {
    /// 링크를 올립니다. awdl0을 만들고 USB 어댑터를 올리는 동안(나란히, 몇 초) 막히므로 블로킹
    /// 스레드(tokio::task::spawn_blocking)에서 부르세요. awdl0 때문에 관리자 권한이 필요합니다.
    pub fn start(cfg: LinkConfig) -> io::Result<Link> {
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
        // The TCP/IP stack starts at once (call this within the app's tokio runtime, which runs it:
        // spawn_blocking does); only the adapter takes time.
        let usbfwd = Usbfwd::start(&usb, cfg.mac, cfg.channel)?;
        let (net, addr, netif) = crate::usernet::start(cfg.mac, cfg.mtu, cfg.air_in_flight > 0);
        let resetter = netif.resetter();
        let keeper = match (&net, cfg.connections_file.clone()) {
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
        let interface = Interface { index: 0, addr, net };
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
            "AWDL up: {} on channel {}, address {}, {}",
            cfg.name,
            cfg.channel,
            MacAddr(cfg.mac),
            interface.addr
        );
        Ok(Link {
            node: Some(node),
            usbfwd: Some(usbfwd),
            peers,
            failed,
            interface,
            resetter,
            keeper,
        })
    }

    pub fn interface(&self) -> Interface {
        self.interface.clone()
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

    /// Resets every open TCP connection, ahead of what is still queued for
    /// the air, and gives the resets `grace` to go out before the link is stopped. An OS does
    /// this for its own TCP when a process exits; without it an iPad
    /// kept an upload we had stopped open, and ignored our next requests. For the end of a link:
    /// no TCP but the resets goes out after it. Returns how many connections were open.
    pub async fn reset_connections(&self, grace: std::time::Duration) -> usize {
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
    // nice -10 if allowed; ignored if not.
    // SAFETY: plain calls on the calling thread.
    unsafe {
        let _ = libc::setpriority(libc::PRIO_PROCESS, libc::gettid() as libc::id_t, -10);
    }
}
