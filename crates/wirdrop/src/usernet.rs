//! The link's host end where no network interface can be made (an Android app without a VPN):
//! a TCP/IP stack inside this process (vendor/tokio-smoltcp), fed IPv6 packets by the AWDL node.
//! AirDrop's sockets are made on it through owly-airdrop's `Net::User`.
//!
//! The node runs on its own thread and the stack on the app's tokio runtime; packets cross
//! between them on two channels. A full channel drops, as a full queue on an interface would,
//! and the drops are counted and logged.
//!
//! smoltcp answers no Neighbor Solicitation on an IP (not Ethernet) interface, so this end does:
//! an Apple peer that probes our address (RFC 4861 NUD) and hears nothing drops its neighbour
//! entry for us. With `wirdrop::usernet=debug` it also logs the packets of each connection's
//! start and end, and every TCP resend we make.
use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, Ipv6Addr};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};
use std::{fmt, io};

use futures::{Sink, Stream};
use owly_airdrop::driver::net::Net;
use owly_awdl::driver::Netif;
use owly_awdl::{Ipv6Packet, MacAddr};
use tokio::sync::mpsc;
use tokio_smoltcp::device::AsyncDevice;
use tokio_smoltcp::smoltcp::iface::Config as IfaceConfig;
use tokio_smoltcp::smoltcp::phy::{DeviceCapabilities, Medium};
use tokio_smoltcp::smoltcp::wire::{HardwareAddress, IpCidr};
use tokio_smoltcp::{BufferSize, NetConfig};

/// Packets queued from the node to the stack.
const QUEUE: usize = 4096;

/// Packets queued from the stack to the node, which holds up to owly's UNICAST_QUEUE (128) more
/// until the peer is on our channel. We tried 64 with the stack waiting for room (so a resend
/// wouldn't queue behind megabytes): a simulated link liked it (tests/usernet_link.rs), but on
/// the phone sending took 1.7 times as long (a 20 MB video 6.1 s against 3.0-3.8 s), so the deep,
/// never-waiting queue is back, with its drops counted.
const TO_AIR: usize = 4096;

/// Packets that go to the node ahead of all others: TCP resets (and [Resetter::probe]s), so a
/// stop reaches the peer at once.
const URGENT: usize = 1024;

/// With [start]'s `resends_first`, TCP resends (and a SYN or FIN sent again) go to the node ahead
/// of [TO_AIR]'s packets, and loss recovery trusts them to overtake what was queued
/// ([NetConfig::tcp_resends_overtake]). A simulated link liked it (5.2 MB/s against 4.2).
///
/// We first did it with the node handing usbfwd everything at once: on the phone a 2.3 GB upload
/// went at about 5 MB/s against 6.9, because the queue that mattered there was the 16 MB socket
/// buffer from the node to usbfwd, so a resend still waited about a second behind megabytes and
/// the stack waited for the timeout instead of resending; and a timeout that resent the whole
/// window overflowed this lane (1024 then), dropping 16,384 of our own packets. So it is for a
/// radio that keeps only a few frames on their way ([crate::air::UdpAir::open]), and a resend
/// that finds this lane full queues with the rest.
const RESENDS: usize = 4096;

/// Room [Resetter::reset] waits for in the queue to the node that resets take ([URGENT]) before it
/// resets the connections: a reset that finds the queue full is dropped like any packet.
const RESET_ROOM: usize = 64;
/// How long it waits for that room at most (the node takes nothing while the peer is away).
const ROOM_WAIT: Duration = Duration::from_secs(1);

/// Starts a stack with our link-local address (the AWDL MAC's modified EUI-64) and returns it as
/// owly-airdrop's Net, that address, and the node's end. Call it within a tokio runtime, which
/// runs the stack. `resends_first`: see [RESENDS].
pub fn start(mac: [u8; 6], mtu: u32, resends_first: bool) -> (Net, Ipv6Addr, UserNetif) {
    let addr = MacAddr(mac).link_local();
    let (to_stack, stack_rx) = mpsc::channel(QUEUE);
    let (stack_tx, from_stack) = mpsc::channel(TO_AIR);
    let (urgent_tx, urgent) = mpsc::channel(URGENT);
    let (resends_tx, resends) = mpsc::channel(RESENDS);
    let mut caps = DeviceCapabilities::default();
    caps.medium = Medium::Ip;
    caps.max_transmission_unit = mtu as usize;
    let resetter = Resetter {
        flush: Arc::default(),
        to_air: urgent_tx.downgrade(),
    };
    let device = StackEnd {
        rx: stack_rx,
        tx: stack_tx,
        urgent: urgent_tx,
        resends: resends_first.then_some(resends_tx),
        sent: HashMap::new(),
        dropped: 0,
        caps,
    };
    // A random seed: smoltcp draws each connection's initial sequence number from it, and
    // tokio-smoltcp our first local port. With its default (0) every run used the same port and
    // sequence numbers, so after a stopped upload the iPad took our next connection for the old one.
    let mut iface = IfaceConfig::new(HardwareAddress::Ip);
    iface.random_seed = random_seed();
    let mut cfg = NetConfig::new(iface, IpCidr::new(addr.into(), 64), vec![]);
    cfg.tcp_resends_overtake = resends_first;
    // TCP windows big enough for tens of MB/s over a few ms of AWDL: smoltcp scales its window to
    // the receive buffer. Each socket, listening ones too, has its own. What we send stays in the
    // send buffer until the peer acknowledges it, so 4 MB lets new data go on while loss recovery
    // fills a hole (with 1 MB the whole buffer waited on one lost segment).
    cfg.buffer_size = BufferSize {
        tcp_rx_size: 2 << 20,
        tcp_tx_size: 4 << 20,
        udp_rx_size: 64 << 10,
        udp_tx_size: 64 << 10,
        udp_rx_meta_size: 64,
        udp_tx_meta_size: 64,
        ..BufferSize::default()
    };
    let net = tokio_smoltcp::Net::new(device, cfg);
    tracing::info!(
        "in-app IPv6 stack up: {addr}{}",
        if resends_first { ", TCP resends ahead of the queue" } else { "" }
    );
    (
        Net::User(Arc::new(net)),
        addr,
        UserNetif {
            from_stack,
            urgent,
            resends,
            to_stack,
            dropped: 0,
            addr,
            mac,
            pending: VecDeque::new(),
            trace: Trace::default(),
            resetter,
        },
    )
}

/// 64 random bits from the system, or the time if it has none to give.
fn random_seed() -> u64 {
    getrandom::u64().unwrap_or_else(|_| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(1, |d| d.as_nanos() as u64)
    })
}

/// The node's end: what the stack sends goes to the air, what peers send goes to the stack.
pub struct UserNetif {
    from_stack: mpsc::Receiver<Vec<u8>>,
    /// Resets, taken before all others ([URGENT]).
    urgent: mpsc::Receiver<Vec<u8>>,
    /// Resends, taken before [UserNetif::from_stack]'s packets ([RESENDS]).
    resends: mpsc::Receiver<Vec<u8>>,
    to_stack: mpsc::Sender<Vec<u8>>,
    dropped: u64,
    addr: Ipv6Addr,
    mac: [u8; 6],
    /// Our own answers (Neighbor Advertisements), sent before the stack's next packet.
    pending: VecDeque<Vec<u8>>,
    trace: Trace,
    resetter: Resetter,
}

impl UserNetif {
    /// Ends this link's TCP: see [Resetter]. Take it before the node takes this end.
    pub fn resetter(&self) -> Resetter {
        self.resetter.clone()
    }

    fn outgoing(&mut self, data: Vec<u8>) -> Option<Ipv6Packet> {
        if self.resetter.flush.on.load(Ordering::Acquire) && tcp_flags(&data).is_some_and(|f| f & RST == 0) {
            self.resetter.flush.dropped.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        self.trace.packet(Dir::Out, &data);
        Ipv6Packet::from_ip(data)
    }
}

/// Resets every TCP connection on the in-app stack and drops the TCP segments still queued for
/// the air, so the resets don't wait behind them: on a stopped upload that was megabytes, which
/// the peer would only have thrown away, and a reset the peer never got left it holding the
/// upload (an iPad then ignored our next requests). For the end of a link only: no TCP but
/// resets goes out after it.
#[derive(Clone)]
pub struct Resetter {
    flush: Arc<Flush>,
    to_air: mpsc::WeakSender<Vec<u8>>,
}

#[derive(Default)]
struct Flush {
    on: AtomicBool,
    /// TCP segments dropped from the queue to the air.
    dropped: AtomicU64,
}

impl Resetter {
    /// Starts dropping queued TCP, waits (up to [ROOM_WAIT]) for room in the queue to the node,
    /// and resets every connection on `net`. Returns how many were open.
    pub async fn reset(&self, net: &tokio_smoltcp::Net) -> usize {
        self.flush.on.store(true, Ordering::Release);
        let deadline = Instant::now() + ROOM_WAIT;
        while let Some(tx) = self.to_air.upgrade() {
            if tx.capacity() >= RESET_ROOM || Instant::now() >= deadline {
                break;
            }
            drop(tx);
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        net.abort_tcp()
    }

    /// TCP segments dropped from the queue to the air since [Resetter::reset].
    pub fn dropped(&self) -> u64 {
        self.flush.dropped.load(Ordering::Relaxed)
    }

    /// Sends the peer of each of `conns` two [probe]s from `addr`, ahead of the queued data.
    /// Returns how many went into the queue.
    pub fn probe(&self, addr: Ipv6Addr, conns: &[Conn]) -> usize {
        let Some(tx) = self.to_air.upgrade() else {
            return 0;
        };
        let mut sent = 0;
        for &conn in conns {
            let r = random_seed();
            let (seq, ack) = (r as u32, (r >> 32) as u32);
            // Numbers half the space apart: a peer's window can hold one sequence number at
            // most, and one acknowledgment number is ahead of all it has sent. A peer that checks
            // the sequence number first (BSD, so an iPad) answers either; one that checks the
            // acknowledgment first (smoltcp) ignores one behind what it has sent as a duplicate.
            const HALF: u32 = 0x8000_0000;
            for (seq, ack) in [(seq, ack), (seq ^ HALF, ack ^ HALF)] {
                sent += usize::from(tx.try_send(probe(addr, conn, seq, ack)).is_ok());
            }
        }
        sent
    }

    /// Closes the connections that a run before this one left open: it crashed or was killed,
    /// so it sent no resets, and a peer it was sending to waits on (an iPad then ignored our
    /// next requests). [probe]s each at [PROBE_AT] after the start, since the peer has to find
    /// us on the air again first, unless the stack has that connection open again. A peer that
    /// closed it long ago answers with a reset, which the stack ignores.
    pub async fn close_leftovers(self, net: Weak<tokio_smoltcp::Net>, addr: Ipv6Addr, conns: Vec<Conn>) {
        let start = tokio::time::Instant::now();
        for at in PROBE_AT {
            tokio::time::sleep_until(start + at).await;
            let Some(net) = net.upgrade() else { return };
            let open = connections(&net, addr);
            let stale: Vec<Conn> = conns.iter().copied().filter(|c| !open.contains(c)).collect();
            self.probe(addr, &stale);
        }
    }
}

/// When [Resetter::close_leftovers] probes, from the start of the link: the first after the
/// node is up, the rest while an iPad finds us again (seconds; longer if it was busy).
const PROBE_AT: [Duration; 6] = [
    Duration::from_secs(2),
    Duration::from_secs(4),
    Duration::from_secs(8),
    Duration::from_secs(15),
    Duration::from_secs(30),
    Duration::from_secs(60),
];

/// A TCP connection of the in-app stack: our port, and the peer's address and port. Written
/// one to a line as `ours [peer]:theirs`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Conn {
    pub ours: u16,
    pub peer: Ipv6Addr,
    pub theirs: u16,
}

impl fmt::Display for Conn {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} [{}]:{}", self.ours, self.peer, self.theirs)
    }
}

impl FromStr for Conn {
    type Err = ();
    fn from_str(s: &str) -> Result<Conn, ()> {
        let (ours, peer) = s.trim().split_once(' ').ok_or(())?;
        let (addr, theirs) = peer.strip_prefix('[').and_then(|p| p.split_once("]:")).ok_or(())?;
        Ok(Conn {
            ours: ours.parse().map_err(|_| ())?,
            peer: addr.parse().map_err(|_| ())?,
            theirs: theirs.parse().map_err(|_| ())?,
        })
    }
}

/// The open TCP connections on `net` from `addr`, sorted.
pub fn connections(net: &tokio_smoltcp::Net, addr: Ipv6Addr) -> Vec<Conn> {
    let mut conns: Vec<Conn> = net
        .tcp_connections()
        .into_iter()
        .filter_map(|(ours, theirs)| match (IpAddr::from(ours.addr), IpAddr::from(theirs.addr)) {
            (IpAddr::V6(a), IpAddr::V6(peer)) if a == addr => Some(Conn {
                ours: ours.port,
                peer,
                theirs: theirs.port,
            }),
            _ => None,
        })
        .collect();
    conns.sort();
    conns.dedup();
    conns
}

/// The connections listed in `path`, as [keep_connections] keeps it; none if there's no file.
pub fn read_connections(path: &Path) -> Vec<Conn> {
    std::fs::read_to_string(path)
        .map(|text| text.lines().filter_map(|l| l.parse().ok()).collect())
        .unwrap_or_default()
}

/// How often [keep_connections] looks at the stack's connections.
const KEEP_EVERY: Duration = Duration::from_secs(1);

/// Keeps `path` listing the open TCP connections on `net` from `addr` until `net` is gone or the
/// task is aborted, so that if this run crashes or is killed, the next can close those a peer
/// still holds ([Resetter::close_leftovers]). `leftovers`, the last run's, stay on the list while
/// they are probed. Abort it before resetting the connections on a stop: the list then keeps
/// them, and the next run probes them in case a reset was lost.
pub fn keep_connections(net: Weak<tokio_smoltcp::Net>, addr: Ipv6Addr, path: PathBuf, leftovers: Vec<Conn>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let probed_until = tokio::time::Instant::now() + PROBE_AT[PROBE_AT.len() - 1];
        let tmp = path.with_extension("tmp");
        let (mut written, mut warned) = (None, false);
        let mut tick = tokio::time::interval(KEEP_EVERY);
        loop {
            tick.tick().await;
            let Some(stack) = net.upgrade() else { return };
            let mut conns = connections(&stack, addr);
            drop(stack);
            if tokio::time::Instant::now() < probed_until {
                conns.extend(&leftovers);
                conns.sort();
                conns.dedup();
            }
            if written.as_ref() == Some(&conns) {
                continue;
            }
            let text: String = conns.iter().map(|c| format!("{c}\n")).collect();
            let wrote = async {
                tokio::fs::write(&tmp, text).await?;
                tokio::fs::rename(&tmp, &path).await
            };
            match wrote.await {
                Ok(()) => written = Some(conns),
                Err(e) if !warned => {
                    tracing::warn!("can't keep the open connections in {}: {e}", path.display());
                    warned = true;
                }
                Err(_) => {}
            }
        }
    })
}

/// A bare ACK from `addr` on `conn` with sequence and acknowledgment numbers that the peer,
/// if it still holds the connection, won't accept. It answers with an ACK that carries the
/// sequence number it expects next (RFC 9293 3.10.7.4; a challenge ACK in RFC 5961), and the
/// stack, which no longer has the connection, answers that with a reset at exactly that number,
/// which the peer takes. Unlike a reset of ours, it needs no sequence number from the old run.
fn probe(addr: Ipv6Addr, conn: Conn, seq: u32, ack: u32) -> Vec<u8> {
    let mut p = vec![0u8; 40 + 20];
    p[0] = 0x60;
    p[4..6].copy_from_slice(&20u16.to_be_bytes());
    p[6] = TCP;
    p[7] = 64;
    p[8..24].copy_from_slice(&addr.octets());
    p[24..40].copy_from_slice(&conn.peer.octets());
    let tcp = &mut p[40..];
    tcp[0..2].copy_from_slice(&conn.ours.to_be_bytes());
    tcp[2..4].copy_from_slice(&conn.theirs.to_be_bytes());
    tcp[4..8].copy_from_slice(&seq.to_be_bytes());
    tcp[8..12].copy_from_slice(&ack.to_be_bytes());
    tcp[12] = 5 << 4;
    tcp[13] = ACK;
    tcp[14..16].copy_from_slice(&1024u16.to_be_bytes());
    let sum = checksum(&addr, &conn.peer, TCP, &p[40..]);
    p[56..58].copy_from_slice(&sum.to_be_bytes());
    p
}

impl Netif for UserNetif {
    async fn recv(&mut self) -> io::Result<Ipv6Packet> {
        loop {
            if let Some(data) = self.pending.pop_front() {
                if let Some(p) = self.outgoing(data) {
                    return Ok(p);
                }
                continue;
            }
            // Nothing awaits after the packet arrives, so dropping this future loses none.
            let data = tokio::select! {
                biased;
                Some(data) = self.urgent.recv() => data,
                Some(data) = self.resends.recv() => data,
                data = self.from_stack.recv() => data.ok_or_else(|| io::Error::other("the in-app stack stopped"))?,
            };
            if let Some(p) = self.outgoing(data) {
                return Ok(p);
            }
        }
    }

    fn try_recv(&mut self) -> Option<Ipv6Packet> {
        loop {
            let data = match self.pending.pop_front() {
                Some(d) => d,
                None => match self.urgent.try_recv().or_else(|_| self.resends.try_recv()) {
                    Ok(d) => d,
                    Err(_) => self.from_stack.try_recv().ok()?,
                },
            };
            if let Some(p) = self.outgoing(data) {
                return Some(p);
            }
        }
    }

    fn deliver(&mut self, packet: Ipv6Packet) {
        self.trace.packet(Dir::In, &packet.data);
        if let Some(na) = neighbor_advert(&packet.data, self.addr, self.mac) {
            self.pending.push_back(na);
            return;
        }
        if self.to_stack.try_send(packet.data).is_err() {
            self.dropped += 1;
            if self.dropped.is_power_of_two() {
                tracing::warn!("in-app stack behind: {} packets dropped", self.dropped);
            }
        }
    }
}

/// The stack's end, as tokio-smoltcp's device.
struct StackEnd {
    rx: mpsc::Receiver<Vec<u8>>,
    tx: mpsc::Sender<Vec<u8>>,
    /// Resets, which go ahead of all others.
    urgent: mpsc::Sender<Vec<u8>>,
    /// Resends, which go ahead of [StackEnd::tx]'s packets, if they do ([RESENDS]).
    resends: Option<mpsc::Sender<Vec<u8>>>,
    /// The end of the furthest data sent on each connection (by our port and theirs), to tell
    /// resends.
    sent: HashMap<(u16, u16), u32>,
    /// Packets the node had no room for ([TO_AIR], [URGENT] or [RESENDS] full).
    dropped: u64,
    caps: DeviceCapabilities,
}

impl Stream for StackEnd {
    type Item = io::Result<Vec<u8>>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.rx.poll_recv(cx).map(|p| p.map(Ok))
    }
}

impl Sink<Vec<u8>> for StackEnd {
    type Error = io::Error;

    fn poll_ready(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn start_send(mut self: Pin<&mut Self>, p: Vec<u8>) -> io::Result<()> {
        let this = &mut *self;
        let reset = tcp_flags(&p).is_some_and(|f| f & RST != 0);
        let sent = if reset {
            this.sent.remove(&tcp_ports(&p));
            this.urgent.try_send(p)
        } else {
            match &this.resends {
                Some(ahead) if resend(&mut this.sent, &p) => match ahead.try_send(p) {
                    // Behind the rest, then.
                    Err(mpsc::error::TrySendError::Full(p)) => this.tx.try_send(p),
                    r => r,
                },
                _ => this.tx.try_send(p),
            }
        };
        // The node behind: drop, as a full interface queue would; TCP resends.
        if let Err(mpsc::error::TrySendError::Full(_)) = sent {
            self.dropped += 1;
            if self.dropped.is_power_of_two() {
                tracing::warn!("AWDL node behind: {} packets from the in-app stack dropped", self.dropped);
            }
        }
        Ok(())
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_close(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

impl AsyncDevice for StackEnd {
    fn capabilities(&self) -> &DeviceCapabilities {
        &self.caps
    }
}

const ICMPV6: u8 = 58;
const TCP: u8 = 6;
/// The bits of a TCP header's flags byte.
const FIN: u8 = 0x01;
const SYN: u8 = 0x02;
const RST: u8 = 0x04;
const ACK: u8 = 0x10;
const UDP: u8 = 17;
const NS: u8 = 135;
const NA: u8 = 136;

/// The flags of `ip`'s TCP header, if it is a TCP segment (smoltcp adds no extension headers).
fn tcp_flags(ip: &[u8]) -> Option<u8> {
    (ip.len() >= 40 + 20 && ip[0] >> 4 == 6 && ip[6] == TCP).then(|| ip[40 + 13])
}

/// A TCP segment's ports, ours then theirs.
fn tcp_ports(ip: &[u8]) -> (u16, u16) {
    let tcp = &ip[40..];
    (u16::from_be_bytes([tcp[0], tcp[1]]), u16::from_be_bytes([tcp[2], tcp[3]]))
}

/// Whether `ip` is a TCP segment that sends data again, or a SYN or FIN already sent, by `sent`
/// (the end of the furthest each connection sent), which it updates.
fn resend(sent: &mut HashMap<(u16, u16), u32>, ip: &[u8]) -> bool {
    let Some(fl) = tcp_flags(ip) else { return false };
    let tcp = &ip[40..];
    let len = tcp.len().saturating_sub(usize::from(tcp[12] >> 4) * 4) as u32;
    let syn_fin = u32::from(fl & (SYN | FIN) != 0);
    if len == 0 && syn_fin == 0 {
        return false;
    }
    let ports = tcp_ports(ip);
    let seq = u32::from_be_bytes([tcp[4], tcp[5], tcp[6], tcp[7]]);
    let end = seq.wrapping_add(len).wrapping_add(syn_fin);
    if fl & SYN != 0 && sent.get(&ports) != Some(&end) {
        // A new connection on these ports (or the first SYN): it starts afresh.
        if sent.len() >= 1024 {
            sent.clear();
        }
        sent.insert(ports, end);
        return false;
    }
    match sent.get_mut(&ports) {
        Some(e) if (end.wrapping_sub(*e) as i32) <= 0 => true,
        Some(e) => {
            *e = end;
            false
        }
        None => {
            sent.insert(ports, end);
            false
        }
    }
}

/// Our answer to a Neighbor Solicitation for `addr` (RFC 4861 7.2.4), if `ip` is one: solicited
/// and override, with our link-layer address. To all nodes if it came from the unspecified
/// address (duplicate address detection), not solicited then.
fn neighbor_advert(ip: &[u8], addr: Ipv6Addr, mac: [u8; 6]) -> Option<Vec<u8>> {
    if ip.len() < 40 + 24 || ip[0] >> 4 != 6 || ip[6] != ICMPV6 || ip[7] != 255 {
        return None;
    }
    let icmp = &ip[40..];
    if icmp[0] != NS || icmp[1] != 0 || icmp[8..24] != addr.octets() {
        return None;
    }
    let from = Ipv6Addr::from(<[u8; 16]>::try_from(&ip[8..24]).ok()?);
    let (dst, flags) = if from.is_unspecified() {
        (Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 1), 0x20)
    } else {
        (from, 0x60)
    };
    let mut na = vec![0u8; 40 + 32];
    na[0] = 0x60;
    na[4..6].copy_from_slice(&32u16.to_be_bytes());
    na[6] = ICMPV6;
    na[7] = 255;
    na[8..24].copy_from_slice(&addr.octets());
    na[24..40].copy_from_slice(&dst.octets());
    let m = &mut na[40..];
    m[0] = NA;
    m[4] = flags;
    m[8..24].copy_from_slice(&addr.octets());
    m[24] = 2; // Target Link-Layer Address
    m[25] = 1;
    m[26..32].copy_from_slice(&mac);
    let sum = checksum(&addr, &dst, ICMPV6, &na[40..]);
    na[42..44].copy_from_slice(&sum.to_be_bytes());
    Some(na)
}

/// The upper-layer checksum over the IPv6 pseudo-header (RFC 8200 8.1).
fn checksum(src: &Ipv6Addr, dst: &Ipv6Addr, next: u8, body: &[u8]) -> u16 {
    let mut sum = 0u32;
    let mut add = |b: &[u8]| {
        for c in b.chunks(2) {
            sum += u32::from(c[0]) << 8 | u32::from(*c.get(1).unwrap_or(&0));
        }
    };
    add(&src.octets());
    add(&dst.octets());
    add(&(body.len() as u32).to_be_bytes());
    add(&[0, 0, 0, next]);
    add(body);
    while sum > 0xffff {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

#[derive(Clone, Copy, PartialEq)]
enum Dir {
    In,
    Out,
}

/// Packets logged for each connection and direction before only SYN, FIN, RST and our resends are.
const TRACE_FIRST: u32 = 40;
/// Incoming ACKs with SACK blocks logged per connection (each shows what the peer still lacks).
const TRACE_SACKS: u32 = 400;
/// Resent segments logged one by one per connection; after that, one line per run of them
/// (a 2.3 GB upload resent 103,900, a 19 MB log).
const TRACE_RESENDS: u32 = 200;
/// A resend that follows the last one within this, at the next sequence number, continues its run.
const RUN_GAP: Duration = Duration::from_millis(50);

/// The packet log: each TCP connection's first packets, its SYN, FIN and RST, every segment we
/// send again, and everything else but TCP.
#[derive(Default)]
struct Trace {
    flows: HashMap<(u16, u16), Flow>,
}

#[derive(Default)]
struct Flow {
    logged: [u32; 2],
    /// The end of the furthest data we sent, and whether there is one yet.
    sent_end: Option<u32>,
    resent: u32,
    /// Incoming ACKs with SACK blocks logged: they show what the peer is missing.
    sacks: u32,
    /// The peer's highest ACK number and when it last moved on.
    acked: Option<(u32, Instant)>,
    /// The SACK blocks of the peer's latest segment that had any, relative to its ACK number.
    last_sack: String,
    /// When the peer's latest segment came.
    heard: Option<Instant>,
    /// The resends going out now, for one line about them all.
    run: Option<Run>,
}

/// Contiguous segments we sent again, one after another, and what the peer had said before.
struct Run {
    start: u32,
    end: u32,
    segments: u32,
    began: Instant,
    last: Instant,
    /// The peer's ACK and SACK state when it began, and how much was unacknowledged.
    before: String,
}

impl Flow {
    /// Logs the run of resends going out, if any, as one line.
    fn end_run(&mut self, peer: Ipv6Addr, theirs: u16, ours: u16) {
        let Some(run) = self.run.take() else { return };
        if self.resent <= TRACE_RESENDS {
            return;
        }
        tracing::debug!(
            "tcp -> [{peer}]:{theirs} :{ours} resent {} segments ({} KB, seq {}..{}) in {} ms; before it: {}",
            run.segments,
            run.end.wrapping_sub(run.start) / 1000,
            run.start,
            run.end,
            run.last.duration_since(run.began).as_millis(),
            run.before
        );
    }

    /// What the peer had said when a resend of `seq` began.
    fn before_resend(&self, seq: u32, now: Instant) -> String {
        let Some((ack, at)) = self.acked else { return "no ACK yet".into() };
        let unacked = self.sent_end.map_or(0, |e| e.wrapping_sub(ack));
        format!(
            "ACK {ack} (seq +{} past it) moved on {} ms ago, last heard {} ms ago, {} KB unacknowledged, last SACK{}",
            seq.wrapping_sub(ack) as i32,
            now.duration_since(at).as_millis(),
            self.heard.map_or(0, |h| now.duration_since(h).as_millis()),
            unacked / 1000,
            if self.last_sack.is_empty() { " none" } else { &self.last_sack }
        )
    }
}

impl Trace {
    fn packet(&mut self, dir: Dir, ip: &[u8]) {
        if !tracing::enabled!(tracing::Level::DEBUG) || ip.len() < 40 || ip[0] >> 4 != 6 {
            return;
        }
        let way = if dir == Dir::In { "<-" } else { "->" };
        let next = ip[6];
        let body = &ip[40..];
        let peer = Ipv6Addr::from(<[u8; 16]>::try_from(&ip[if dir == Dir::In { 8..24 } else { 24..40 }]).unwrap());
        match next {
            TCP if body.len() >= 20 => {
                let (sp, dp) = (u16::from_be_bytes([body[0], body[1]]), u16::from_be_bytes([body[2], body[3]]));
                let seq = u32::from_be_bytes([body[4], body[5], body[6], body[7]]);
                let ack = u32::from_be_bytes([body[8], body[9], body[10], body[11]]);
                let off = usize::from(body[12] >> 4) * 4;
                let fl = body[13];
                let win = u16::from_be_bytes([body[14], body[15]]);
                let len = body.len().saturating_sub(off) as u32;
                let (ours, theirs) = if dir == Dir::In { (dp, sp) } else { (sp, dp) };
                let key = (ours, theirs);
                let flow = self.flows.entry(key).or_default();
                let special = fl & 0x07 != 0; // FIN, SYN, RST
                let now = Instant::now();
                let mut resend = false;
                if dir == Dir::Out && (len > 0 || fl & 0x03 != 0) {
                    let end = seq.wrapping_add(len).wrapping_add(u32::from(fl & 0x03 != 0));
                    match flow.sent_end {
                        Some(e) if (end.wrapping_sub(e) as i32) <= 0 => {
                            resend = true;
                            flow.resent += 1;
                            match &mut flow.run {
                                Some(run) if run.end == seq && now.duration_since(run.last) < RUN_GAP => {
                                    run.end = end;
                                    run.segments += 1;
                                    run.last = now;
                                }
                                _ => {
                                    flow.end_run(peer, theirs, ours);
                                    flow.run = Some(Run {
                                        start: seq,
                                        end,
                                        segments: 1,
                                        began: now,
                                        last: now,
                                        before: flow.before_resend(seq, now),
                                    });
                                }
                            }
                        }
                        _ => {
                            flow.sent_end = Some(end);
                            flow.end_run(peer, theirs, ours);
                        }
                    }
                }
                let sack = if dir == Dir::In { sack_blocks(body, off, ack) } else { String::new() };
                if dir == Dir::In {
                    flow.heard = Some(now);
                    if fl & 0x10 != 0 && flow.acked.is_none_or(|(a, _)| (ack.wrapping_sub(a) as i32) > 0) {
                        flow.acked = Some((ack, now));
                    }
                    if !sack.is_empty() {
                        flow.last_sack.clone_from(&sack);
                    }
                }
                if special {
                    flow.end_run(peer, theirs, ours);
                }
                let resend_logged = resend && flow.resent <= TRACE_RESENDS;
                let sack_logged = !sack.is_empty() && flow.sacks < TRACE_SACKS;
                if sack_logged {
                    flow.sacks += 1;
                }
                let i = dir as usize;
                if !(special || resend_logged || sack_logged || flow.logged[i] < TRACE_FIRST) {
                    return;
                }
                flow.logged[i] += 1;
                let flags: String = [(0x02, 'S'), (0x10, '.'), (0x08, 'P'), (0x01, 'F'), (0x04, 'R')]
                    .iter()
                    .filter(|(b, _)| fl & b != 0)
                    .map(|(_, c)| *c)
                    .collect();
                // The peer's own clock says when it built the segment, so how long it held one back.
                let sent_at = match dir {
                    Dir::In => timestamp(body, off).map(|t| format!(" ts {t}")).unwrap_or_default(),
                    Dir::Out => String::new(),
                };
                tracing::debug!(
                    "tcp {way} [{peer}]:{theirs} :{ours} {flags} seq {seq} ack {ack} len {len} win {win}{sent_at}{sack}{}",
                    if resend {
                        format!(" RESENT (#{} on this connection)", flow.resent)
                    } else {
                        String::new()
                    }
                );
                if fl & 0x04 != 0 {
                    // Reset: a later connection on the same ports starts afresh.
                    self.flows.remove(&key);
                }
            }
            ICMPV6 if body.len() >= 4 => {
                let kind = match body[0] {
                    1 => "destination unreachable",
                    2 => "packet too big",
                    3 => "time exceeded",
                    4 => "parameter problem",
                    128 => "echo request",
                    129 => "echo reply",
                    133 => "router solicitation",
                    134 => "router advertisement",
                    NS => "neighbor solicitation",
                    NA => "neighbor advertisement",
                    143 => "MLDv2 report",
                    _ => "other",
                };
                let target = if matches!(body[0], NS | NA) && body.len() >= 24 {
                    format!(" for {}", Ipv6Addr::from(<[u8; 16]>::try_from(&body[8..24]).unwrap()))
                } else {
                    String::new()
                };
                tracing::debug!(
                    "icmpv6 {way} [{peer}] type {} code {} ({kind}){target}, {} bytes",
                    body[0],
                    body[1],
                    body.len()
                );
            }
            UDP if body.len() >= 8 => {
                let (sp, dp) = (u16::from_be_bytes([body[0], body[1]]), u16::from_be_bytes([body[2], body[3]]));
                tracing::debug!("udp {way} [{peer}] {sp} > {dp}, {} bytes", body.len() - 8);
            }
            _ => tracing::debug!("ipv6 {way} [{peer}] next header {next}, {} bytes", body.len()),
        }
    }
}

/// The sender's timestamp among a TCP segment's options (RFC 7323), if it has one.
fn timestamp(tcp: &[u8], off: usize) -> Option<u32> {
    let mut opts = tcp.get(20..off.min(tcp.len()))?;
    loop {
        match *opts {
            [1, ref rest @ ..] => opts = rest,
            [8, 10, a, b, c, d, ..] => return Some(u32::from_be_bytes([a, b, c, d])),
            [kind, len, ..] if kind != 0 && len >= 2 => opts = opts.get(usize::from(len)..)?,
            _ => return None,
        }
    }
}

/// The SACK blocks of a TCP segment's options, as " SACK +a..+b ..." in octets past its ACK
/// number, or nothing.
fn sack_blocks(tcp: &[u8], off: usize, ack: u32) -> String {
    let opts = tcp.get(20..off.min(tcp.len())).unwrap_or_default();
    let mut i = 0;
    let mut out = String::new();
    while i < opts.len() {
        match opts[i] {
            0 => break,
            1 => i += 1,
            kind => {
                let Some(&len) = opts.get(i + 1) else { break };
                let len = usize::from(len);
                if len < 2 || i + len > opts.len() {
                    break;
                }
                if kind == 5 {
                    out.push_str(" SACK");
                    for b in opts[i + 2..i + len].chunks_exact(8) {
                        let left = u32::from_be_bytes([b[0], b[1], b[2], b[3]]).wrapping_sub(ack) as i32;
                        let right = u32::from_be_bytes([b[4], b[5], b[6], b[7]]).wrapping_sub(ack) as i32;
                        out.push_str(&format!(" +{left}..+{right}"));
                    }
                }
                i += len;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const OURS: [u8; 6] = [0x02, 0x11, 0x22, 0x33, 0x44, 0x55];
    const THEIRS: [u8; 6] = [0x02, 0x66, 0x77, 0x88, 0x99, 0xaa];

    fn ns(from: Ipv6Addr, to: Ipv6Addr, target: Ipv6Addr) -> Vec<u8> {
        let mut p = vec![0u8; 40 + 32];
        p[0] = 0x60;
        p[4..6].copy_from_slice(&32u16.to_be_bytes());
        p[6] = ICMPV6;
        p[7] = 255;
        p[8..24].copy_from_slice(&from.octets());
        p[24..40].copy_from_slice(&to.octets());
        p[40] = NS;
        p[48..64].copy_from_slice(&target.octets());
        p[64] = 1; // Source Link-Layer Address
        p[65] = 1;
        p[66..72].copy_from_slice(&THEIRS);
        let sum = checksum(&from, &to, ICMPV6, &p[40..]);
        p[42..44].copy_from_slice(&sum.to_be_bytes());
        p
    }

    #[test]
    fn answers_a_neighbor_solicitation_for_our_address_only() {
        let ours = MacAddr(OURS).link_local();
        let theirs = MacAddr(THEIRS).link_local();
        let o = ours.octets();
        let solicited_node = Ipv6Addr::from([0xff, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0xff, o[13], o[14], o[15]]);

        let na = neighbor_advert(&ns(theirs, solicited_node, ours), ours, OURS).expect("an answer");
        assert_eq!(na.len(), 72);
        assert_eq!((na[6], na[7]), (ICMPV6, 255));
        assert_eq!(&na[8..24], &ours.octets());
        assert_eq!(&na[24..40], &theirs.octets());
        assert_eq!((na[40], na[41], na[44]), (NA, 0, 0x60));
        assert_eq!(&na[48..64], &ours.octets());
        assert_eq!(&na[64..72], &[2, 1, 0x02, 0x11, 0x22, 0x33, 0x44, 0x55]);
        // A correct checksum sums, with itself, to zero.
        assert_eq!(checksum(&ours, &theirs, ICMPV6, &na[40..]), 0);
        // It goes back to the asker's MAC.
        assert_eq!(Ipv6Packet::from_ip(na).unwrap().dst, MacAddr(THEIRS));

        // A unicast probe (NUD) is answered the same way.
        assert!(neighbor_advert(&ns(theirs, ours, ours), ours, OURS).is_some());
        // Someone else's address, or a hop limit that isn't 255: not ours to answer.
        assert!(neighbor_advert(&ns(theirs, solicited_node, theirs), ours, OURS).is_none());
        let mut routed = ns(theirs, ours, ours);
        routed[7] = 64;
        assert!(neighbor_advert(&routed, ours, OURS).is_none());
        // Duplicate address detection: to all nodes, not marked solicited.
        let dad = neighbor_advert(&ns(Ipv6Addr::UNSPECIFIED, solicited_node, ours), ours, OURS).unwrap();
        assert_eq!(&dad[24..40], &Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 1).octets());
        assert_eq!(dad[44], 0x20);
    }

    fn tcp(from: Ipv6Addr, to: Ipv6Addr, ports: (u16, u16), seq: u32, flags: u8, len: usize) -> Vec<u8> {
        let mut p = vec![0u8; 40 + 20 + len];
        p[0] = 0x60;
        p[6] = TCP;
        p[8..24].copy_from_slice(&from.octets());
        p[24..40].copy_from_slice(&to.octets());
        p[40..42].copy_from_slice(&ports.0.to_be_bytes());
        p[42..44].copy_from_slice(&ports.1.to_be_bytes());
        p[44..48].copy_from_slice(&seq.to_be_bytes());
        p[52] = 5 << 4;
        p[53] = flags;
        p
    }

    #[test]
    fn the_trace_counts_our_resends_and_nothing_else() {
        // The log is only built at debug level.
        let _guard = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_max_level(tracing::Level::DEBUG)
                .with_test_writer()
                .finish(),
        );
        let ours = MacAddr(OURS).link_local();
        let theirs = MacAddr(THEIRS).link_local();
        let mut t = Trace::default();
        let out = |seq, flags, len| tcp(ours, theirs, (8771, 55781), seq, flags, len);
        t.packet(Dir::Out, &out(u32::MAX - 1, 0x12, 0)); // SYN-ACK: its sequence number wraps.
        t.packet(Dir::Out, &out(0, 0x18, 300));
        t.packet(Dir::Out, &out(300, 0x10, 0)); // A bare ACK resends nothing.
        t.packet(Dir::Out, &out(300, 0x18, 100));
        assert_eq!(t.flows[&(8771, 55781)].resent, 0);
        t.packet(Dir::Out, &out(300, 0x18, 100));
        t.packet(Dir::Out, &out(0, 0x18, 400));
        assert_eq!(t.flows[&(8771, 55781)].resent, 2);
        t.packet(Dir::Out, &out(400, 0x18, 10));
        assert_eq!(t.flows[&(8771, 55781)].resent, 2);
        // Their reset forgets the connection.
        t.packet(Dir::In, &tcp(theirs, ours, (55781, 8771), 7, 0x04, 0));
        assert!(t.flows.is_empty());
    }

    #[test]
    fn resends_one_after_another_make_one_run() {
        let _guard = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_max_level(tracing::Level::DEBUG)
                .with_test_writer()
                .finish(),
        );
        let ours = MacAddr(OURS).link_local();
        let theirs = MacAddr(THEIRS).link_local();
        let mut t = Trace::default();
        let out = |seq| tcp(ours, theirs, (55781, 8770), seq, 0x10, 1000);
        let mut ack = tcp(theirs, ours, (8770, 55781), 1, 0x10, 0);
        ack[48..52].copy_from_slice(&2000u32.to_be_bytes());
        for k in 0..10 {
            t.packet(Dir::Out, &out(k * 1000));
        }
        t.packet(Dir::In, &ack);
        let flow = |t: &Trace| -> (u32, Option<(u32, u32, u32)>) {
            let f = &t.flows[&(55781, 8770)];
            (f.resent, f.run.as_ref().map(|r| (r.start, r.end, r.segments)))
        };
        for k in 2..5 {
            t.packet(Dir::Out, &out(k * 1000));
        }
        assert_eq!(flow(&t), (3, Some((2000, 5000, 3))));
        assert!(
            t.flows[&(55781, 8770)]
                .run
                .as_ref()
                .unwrap()
                .before
                .starts_with("ACK 2000 (seq +0 past it)")
        );
        // Not the next segment: a new run.
        t.packet(Dir::Out, &out(7000));
        assert_eq!(flow(&t), (4, Some((7000, 8000, 1))));
        // New data ends it.
        t.packet(Dir::Out, &out(10_000));
        assert_eq!(flow(&t), (4, None));
    }

    #[test]
    fn smoltcp_reads_our_advert_as_one() {
        use tokio_smoltcp::smoltcp::phy::ChecksumCapabilities;
        use tokio_smoltcp::smoltcp::wire::{Icmpv6Packet, Icmpv6Repr, Ipv6Packet as Ip, NdiscRepr, RawHardwareAddress};
        let ours = MacAddr(OURS).link_local();
        let theirs = MacAddr(THEIRS).link_local();
        let na = neighbor_advert(&ns(theirs, ours, ours), ours, OURS).unwrap();
        let ip = Ip::new_checked(&na[..]).unwrap();
        let icmp = Icmpv6Packet::new_checked(ip.payload()).unwrap();
        let repr = Icmpv6Repr::parse(&ip.src_addr(), &ip.dst_addr(), &icmp, &ChecksumCapabilities::default()).unwrap();
        match repr {
            Icmpv6Repr::Ndisc(NdiscRepr::NeighborAdvert { flags, target_addr, lladdr }) => {
                assert_eq!(flags.bits(), 0x60);
                assert_eq!(target_addr, ours);
                assert_eq!(lladdr, Some(RawHardwareAddress::from_bytes(&OURS)));
            }
            other => panic!("not an advert: {other:?}"),
        }
    }

    #[test]
    fn packets_the_node_has_no_room_for_are_counted() {
        use futures::task::noop_waker;
        let (tx, mut from_stack) = mpsc::channel(2);
        let (urgent, _urgent_rx) = mpsc::channel(2);
        let (_to_stack, rx) = mpsc::channel(2);
        let mut end = StackEnd {
            rx,
            tx,
            urgent,
            resends: None,
            sent: HashMap::new(),
            dropped: 0,
            caps: DeviceCapabilities::default(),
        };
        let waker = noop_waker();
        let mut cx = Context::from_waker(&waker);
        let mut end = Pin::new(&mut end);
        for i in 0..3u8 {
            assert!(matches!(end.as_mut().poll_ready(&mut cx), Poll::Ready(Ok(()))));
            end.as_mut().start_send(vec![i]).unwrap();
        }
        assert_eq!(end.dropped, 1);
        assert_eq!(from_stack.try_recv().unwrap(), vec![0]);
        assert_eq!(from_stack.try_recv().unwrap(), vec![1]);
        // The node gone: nothing is counted, and no error stops the stack.
        drop(from_stack);
        end.as_mut().start_send(vec![3]).unwrap();
        assert_eq!(end.dropped, 1);
    }

    /// A stack's end with lanes of `room` packets, resends ahead or not, and their receivers:
    /// the rest, resets, resends.
    #[allow(clippy::type_complexity)]
    fn lanes(room: usize, resends_first: bool) -> (StackEnd, mpsc::Receiver<Vec<u8>>, mpsc::Receiver<Vec<u8>>, mpsc::Receiver<Vec<u8>>) {
        let (tx, normal) = mpsc::channel(room);
        let (urgent, resets) = mpsc::channel(room);
        let (resends, ahead) = mpsc::channel(room);
        let (_to_stack, rx) = mpsc::channel(2);
        let end = StackEnd {
            rx,
            tx,
            urgent,
            resends: resends_first.then_some(resends),
            sent: HashMap::new(),
            dropped: 0,
            caps: DeviceCapabilities::default(),
        };
        (end, normal, resets, ahead)
    }

    #[test]
    fn only_resets_go_first_unless_resends_do() {
        let ours = MacAddr(OURS).link_local();
        let theirs = MacAddr(THEIRS).link_local();
        let seg = |seq, flags, len| tcp(ours, theirs, (50000, 8770), seq, flags, len);
        for resends_first in [false, true] {
            let (mut end, mut normal, mut resets, mut ahead) = lanes(8, resends_first);
            let mut end = Pin::new(&mut end);
            for p in [seg(101, 0x18, 1000), seg(101, 0x10, 1000), seg(1101, RST | 0x10, 0)] {
                end.as_mut().start_send(p).unwrap();
            }
            assert_eq!(resets.try_recv().map(|p| tcp_flags(&p)), Ok(Some(RST | 0x10)));
            assert!(resets.try_recv().is_err());
            assert!(normal.try_recv().is_ok());
            if resends_first {
                assert!(ahead.try_recv().is_ok());
                assert!(normal.try_recv().is_err());
            } else {
                // The resend waits its turn behind the data: see [RESENDS].
                assert!(normal.try_recv().is_ok());
                assert!(ahead.try_recv().is_err());
            }
        }
    }

    #[test]
    fn a_resend_that_finds_its_lane_full_queues_with_the_rest() {
        let ours = MacAddr(OURS).link_local();
        let theirs = MacAddr(THEIRS).link_local();
        let seg = |seq, flags, len| tcp(ours, theirs, (50000, 8770), seq, flags, len);
        let (mut end, mut normal, _resets, mut ahead) = lanes(2, true);
        let mut end = Pin::new(&mut end);
        end.as_mut().start_send(seg(101, 0x18, 3000)).unwrap();
        for seq in [101, 1101, 2101] {
            end.as_mut().start_send(seg(seq, 0x10, 1000)).unwrap();
        }
        assert_eq!(end.dropped, 0);
        assert!(ahead.try_recv().is_ok() && ahead.try_recv().is_ok() && ahead.try_recv().is_err());
        assert!(normal.try_recv().is_ok() && normal.try_recv().is_ok() && normal.try_recv().is_err());
    }

    #[test]
    fn resends_are_told_by_how_far_each_connection_sent() {
        let ours = MacAddr(OURS).link_local();
        let theirs = MacAddr(THEIRS).link_local();
        let seg = |seq, flags, len| tcp(ours, theirs, (50000, 8770), seq, flags, len);
        let mut sent = HashMap::new();
        let mut again = |p: Vec<u8>| resend(&mut sent, &p);
        assert!(!again(seg(100, SYN, 0)));
        assert!(again(seg(100, SYN, 0)), "the SYN again");
        assert!(!again(seg(101, 0x10, 0)), "a bare ACK is never a resend");
        assert!(!again(seg(101, 0x18, 1000)));
        assert!(!again(seg(1101, 0x10, 1000)));
        assert!(again(seg(101, 0x10, 1000)), "the first segment again");
        assert!(again(seg(601, 0x10, 500)), "part of it");
        assert!(!again(seg(2101, 0x11, 0)), "the FIN");
        assert!(again(seg(2101, 0x11, 0)), "the FIN again");
        // A new connection on the same ports starts afresh.
        assert!(!again(seg(7, SYN, 0)));
        assert!(!again(seg(8, 0x10, 100)));
        // Not TCP.
        assert!(!again(vec![0x60; 48]));
    }

    #[test]
    fn random_seeds_differ() {
        assert_ne!(random_seed(), random_seed());
    }

    #[test]
    fn sack_blocks_are_shown_past_the_ack() {
        // A 20-byte header, then NOP, NOP, timestamps (10), NOP, NOP, SACK with two blocks (18).
        let ack = 1_000_000u32;
        let mut tcp = vec![0u8; 20];
        tcp.extend_from_slice(&[1, 1, 8, 10, 0, 0, 0, 1, 0, 0, 0, 2, 1, 1, 5, 18]);
        for (l, r) in [(2780u32, 9730u32), (11120, 12510)] {
            tcp.extend_from_slice(&(ack + l).to_be_bytes());
            tcp.extend_from_slice(&(ack + r).to_be_bytes());
        }
        let off = tcp.len();
        assert_eq!(sack_blocks(&tcp, off, ack), " SACK +2780..+9730 +11120..+12510");
        // Options cut short, or none, show nothing.
        assert_eq!(sack_blocks(&tcp, off - 4, ack), "");
        assert_eq!(sack_blocks(&tcp[..20], 20, ack), "");
    }

    #[test]
    fn a_segments_timestamp_is_found_among_its_options() {
        // A SYN's options as Apple sends them: MSS, NOP, window scale, NOP, NOP, timestamps, SACK
        // permitted, end.
        let mut tcp = vec![0u8; 20];
        tcp.extend_from_slice(&[2, 4, 5, 0xa0, 1, 3, 3, 6, 1, 1, 8, 10, 0, 0, 4, 0, 0, 0, 0, 0, 4, 2, 0, 0]);
        let off = tcp.len();
        assert_eq!(timestamp(&tcp, off), Some(1024));
        // Cut short, no options, and an option of no length.
        assert_eq!(timestamp(&tcp, 34), None);
        assert_eq!(timestamp(&tcp[..20], 20), None);
        tcp[21] = 0;
        assert_eq!(timestamp(&tcp, off), None);
    }

    #[test]
    fn checksum_matches_a_known_packet() {
        // RFC 1071's example words, as a body with zero addresses and no next header, give the
        // complement of their one's complement sum (0xddf2).
        let z = Ipv6Addr::UNSPECIFIED;
        let body = [0x00, 0x01, 0xf2, 0x03, 0xf4, 0xf5, 0xf6, 0xf7];
        // The pseudo-header adds the length (8).
        assert_eq!(checksum(&z, &z, 0, &body), !(0xddf2u16 + 8));
    }

    #[test]
    fn a_connection_reads_back_as_written() {
        let conn = Conn {
            ours: 51234,
            peer: MacAddr(THEIRS).link_local(),
            theirs: 8770,
        };
        assert_eq!(conn.to_string(), format!("51234 [{}]:8770", conn.peer));
        assert_eq!(conn.to_string().parse(), Ok(conn));
        assert_eq!("51234 fe80::1:8770".parse::<Conn>(), Err(()));
    }

    #[test]
    fn a_probe_is_a_bare_ack_on_the_connection() {
        use tokio_smoltcp::smoltcp::phy::ChecksumCapabilities;
        use tokio_smoltcp::smoltcp::wire::{IpAddress, Ipv6Packet as Ip, TcpControl, TcpPacket, TcpRepr, TcpSeqNumber};
        let (ours, peer) = (MacAddr(OURS).link_local(), MacAddr(THEIRS).link_local());
        let conn = Conn {
            ours: 51234,
            peer,
            theirs: 8770,
        };
        let p = probe(ours, conn, 0x1234_5678, 0x9abc_def0);
        let ip = Ip::new_checked(&p[..]).unwrap();
        assert_eq!((ip.src_addr(), ip.dst_addr(), ip.next_header()), (ours, peer, TCP.into()));
        let tcp = TcpPacket::new_checked(ip.payload()).unwrap();
        let (src, dst) = (IpAddress::Ipv6(ours), IpAddress::Ipv6(peer));
        assert!(tcp.verify_checksum(&src, &dst), "bad checksum");
        let repr = TcpRepr::parse(&tcp, &src, &dst, &ChecksumCapabilities::default()).unwrap();
        assert_eq!((repr.src_port, repr.dst_port), (51234, 8770));
        assert_eq!(repr.control, TcpControl::None);
        assert_eq!(repr.seq_number, TcpSeqNumber(0x1234_5678));
        assert_eq!(repr.ack_number, Some(TcpSeqNumber(0x9abc_def0_u32 as i32)));
        assert!(repr.payload.is_empty());
    }
}
