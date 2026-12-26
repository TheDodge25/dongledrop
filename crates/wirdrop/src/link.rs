//! The AWDL link: the radio, owly's node on its own thread, and the TCP/IP stack.
use std::io;
use std::net::{Ipv6Addr, SocketAddr, SocketAddrV6};
use std::path::PathBuf;
use std::sync::Arc;

use owly_awdl::driver::{self, Running};
use owly_awdl::{MacAddr, PeerInfo};
use tokio::sync::watch;

use owly_airdrop::driver::net::Net;

use crate::air::UdpAir;
use crate::config::{DEFAULT_CHANNEL, Tuning, VISIT_SLOT_6, VISIT_SLOTS, awdl_config, roam_blocks, same_80mhz};
use crate::usbfwd::{Usbfwd, UsbfwdOptions};

/// The link's IPv6 MTU.
const MTU: u32 = 1450;

/// The default [LinkConfig::air_in_flight]: four of usbfwd's USB batches (32 frames),
/// about 180 KB, or 25 ms at 7 MB/s, where a TCP resend waited about a second behind 16 MB.
pub const AIR_IN_FLIGHT: u64 = 128;

#[derive(Debug, Clone)]
pub struct LinkConfig {
    /// The AWDL host name peers see.
    pub name: String,
    /// Our AWDL address: unicast, locally administered, and the same from one run to the next (see
    /// [crate::identity::State::awdl_mac]).
    pub mac: [u8; 6],
    /// The AWDL channel to start on ([DEFAULT_CHANNEL]).
    pub channel: u8,
    /// The child process usbfwd, which drives the USB adapter.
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

/// A running link. Dropping it takes the link down and lets go of the adapter.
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
    /// Brings the link up. It blocks while the USB adapter starts (a few seconds), so call it on a
    /// blocking thread (tokio::task::spawn_blocking).
    pub fn start(cfg: LinkConfig) -> io::Result<Link> {
        let mut awdl = awdl_config(cfg.mac, &cfg.name, cfg.channel, &cfg.tuning)?;
        if cfg.tuning.follow_channels && cfg.usbfwd.bandwidth_mhz == 80 {
            awdl.follow = same_80mhz(cfg.channel);
        }
        if cfg.tuning.roam && cfg.usbfwd.bandwidth_mhz == 80 {
            awdl.roam = roam_blocks(cfg.channel, cfg.tuning.visit && cfg.tuning.channel_6);
            if cfg.tuning.follow_channels && cfg.tuning.follow_far {
                awdl.far_hop_us = crate::config::FAR_HOP_US;
            }
            if cfg.tuning.visit {
                awdl.visit = VISIT_SLOTS.to_vec();
                if cfg.tuning.channel_6 {
                    awdl.visit.push(VISIT_SLOT_6);
                }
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

    /// The valid AWDL peers. Changes whenever one comes or goes.
    pub fn peers(&self) -> watch::Receiver<Vec<PeerInfo>> {
        self.peers.clone()
    }

    /// Why the link stopped by itself, if it did: the node failed, or usbfwd ended.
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

    /// Stops the node, takes the link down and lets go of the adapter. Blocks for up to a few
    /// seconds.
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

/// The AWDL node turns every received segment into a packet for the stack, and every TCP ACK into a
/// frame. Puts it ahead of ordinary work, so that the sender's window doesn't wait on a busy
/// device.
fn raise_thread() {
    // nice -10 if allowed; ignored if not.
    // SAFETY: plain calls on the calling thread.
    unsafe {
        let _ = libc::setpriority(libc::PRIO_PROCESS, libc::gettid() as libc::id_t, -10);
    }
}
