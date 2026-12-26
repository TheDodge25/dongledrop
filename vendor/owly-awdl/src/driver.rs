//! The driver (the `driver` feature): a [`Node`] run on any radio that can
//! inject and capture 802.11 frames, on std and tokio.
//!
//! A backend brings such a radio up, then hands the driver its two ends:
//! the [`Air`], where the node's frames go out and the peers' come in, and
//! the [`Netif`], the host's network interface for the link (a TAP device
//! on Linux), where IPv6 packets come and go. A monitor interface on the
//! computer and a radio elsewhere, an ESP32 over USB say, differ only in
//! their `Air`.
//!
//! [`spawn`] runs the node on a thread of its own with a single-threaded
//! tokio runtime, so nothing else in the process delays its timers. It logs
//! how late they fire.

use std::collections::VecDeque;
use std::future::Future;
use std::io;
use std::string::{String, ToString};
use std::time::{Duration, Instant};
use std::vec::Vec;

use tokio::sync::watch;

use crate::frame::Frame;
use crate::{Action, Config, Input, Ipv6Packet, MacAddr, Node, PeerInfo, Time, UNICAST_QUEUE};

/// Unicast the radio couldn't take is kept for its peer's next slot, as
/// legacy kept it (patch `owl-07`: dropped, 8383 frames in one 34 MB receive
/// on an Intel card, among them the TCP ACKs the phone was waiting for, so
/// uploads died just short of the end), for at most this long: the node's
/// own expiry for packets waiting on a slot.
const UNICAST_HOLD_US: u64 = 2_000_000;
/// Multicast the radio couldn't take is tried again while its slot lasts,
/// for at most this long.
const RETRY_US: u64 = 100_000;
/// How soon to try again once the radio's queue was full.
const RETRY_PAUSE: Duration = Duration::from_micros(500);
const STATS_EVERY: Duration = Duration::from_secs(10);
/// At most this many frames, or host packets, already waiting are taken
/// after the one that woke the node, before it looks at its timers again.
const DRAIN: usize = 32;

/// A frame heard on the air.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Received {
    /// From the 802.11 MAC header on, without FCS.
    pub bytes: Vec<u8>,
    /// dBm, when the radio reports it.
    pub rssi: Option<i8>,
    /// Reception time mapped to the host monotonic clock, before USB queuing.
    pub received_at: Option<Instant>,
}

/// Where the node's frames go out and the peers' come in: a radio that
/// injects and captures 802.11 frames, wrapped however it needs them
/// (radiotap, on a Linux monitor interface).
pub trait Air {
    /// The next frame heard. Dropping the future before it's done loses no
    /// frame, since the driver races it against its timers.
    fn recv(&mut self) -> impl Future<Output = io::Result<Received>>;

    /// A frame heard already, without waiting, if one is: the driver takes
    /// those queued behind the one [Air::recv] gave before it sleeps again.
    fn try_recv(&mut self) -> Option<Received> {
        None
    }

    /// Hands a frame to the radio without waiting, at its rate and with or
    /// without an ACK as it says. Gives it back when the radio's queue is
    /// full, to be tried again; a frame the radio refuses for any other
    /// reason is the radio's to log, and dropped.
    fn send(&mut self, frame: Frame) -> Result<(), Frame>;

    /// Sends what [Air::send] held back to go out together. The driver
    /// calls it each time before it sleeps.
    fn flush(&mut self) {}

    /// Moves the radio to `channel` ([crate::Action::Tune]), after the frames handed to it so
    /// far. A radio that can't ignores it; the node only asks for [crate::Config::follow].
    fn tune(&mut self, _channel: crate::Channel) {}
}

/// The host's end of the link: the network interface its IPv6 sockets use
/// (a TAP device on Linux, or a TCP/IP stack in the process).
pub trait Netif {
    /// The next IPv6 packet the host sends on the link. Dropping the future
    /// loses no packet, as with [`Air::recv`].
    fn recv(&mut self) -> impl Future<Output = io::Result<Ipv6Packet>>;

    /// A packet from the host already waiting, if one is, as [Air::try_recv].
    fn try_recv(&mut self) -> Option<Ipv6Packet> {
        None
    }

    /// Hands the host a packet from a peer. One it can't take now is
    /// dropped, as a full queue would drop it.
    fn deliver(&mut self, packet: Ipv6Packet);

    /// A peer turned valid, and may be reached from now on: an interface
    /// that keeps neighbour entries gets one for its link-local address
    /// (NET-2).
    fn peer_up(&mut self, _mac: MacAddr) {}

    /// A peer went away.
    fn peer_down(&mut self, _mac: MacAddr) {}
}

/// A node running on its own thread.
pub struct Running {
    stop: watch::Sender<bool>,
    failed: watch::Receiver<Option<String>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

/// Starts a node with `cfg` on a thread of its own, between the [`Air`] and
/// [`Netif`] that `open` makes, publishing its valid peers on `peers`.
/// `open` runs on that thread, inside its runtime, so it can register
/// descriptors with it; when it fails, so does this.
pub fn spawn<A, N, F>(
    cfg: Config,
    open: F,
    peers: watch::Sender<Vec<PeerInfo>>,
) -> io::Result<Running>
where
    A: Air + 'static,
    N: Netif + 'static,
    F: FnOnce() -> io::Result<(A, N)> + Send + 'static,
{
    let (stop, stopped) = watch::channel(false);
    let (failed_tx, failed) = watch::channel(None);
    let (opened_tx, opened) = std::sync::mpsc::sync_channel(1);
    let thread = std::thread::Builder::new()
        .name("owly-awdl".into())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    let _ = opened_tx.send(Err(e));
                    return;
                }
            };
            let _entered = rt.enter();
            let (air, netif) = match open() {
                Ok(ends) => {
                    let _ = opened_tx.send(Ok(()));
                    ends
                }
                Err(e) => {
                    let _ = opened_tx.send(Err(e));
                    return;
                }
            };
            let result = rt.block_on(run(Driver {
                home: cfg.radio.channel.0,
                node: Node::new(cfg, Time(1)),
                epoch: Instant::now(),
                air,
                netif,
                peers,
                stopped,
                unicast: VecDeque::new(),
                multicast: VecDeque::new(),
                full: false,
                overlap: None,
                following: None,
                slots: Vec::new(),
                slots_checked: Time(1),
                tx: TxStats::default(),
                timer: Time(1),
                lateness: Lateness::default(),
            }));
            if let Err(why) = result {
                tracing::warn!("AWDL stopped: {why}");
                failed_tx.send_replace(Some(why));
            }
        })?;
    let running = Running {
        stop,
        failed,
        thread: Some(thread),
    };
    match opened.recv() {
        Ok(Ok(())) => Ok(running),
        Ok(Err(e)) => Err(e),
        Err(_) => Err(io::Error::other("the AWDL thread ended before it started")),
    }
}

impl Running {
    /// Why the node stopped by itself, once it has: the radio or the host's
    /// interface failed.
    pub fn failed(&self) -> watch::Receiver<Option<String>> {
        self.failed.clone()
    }

    /// Stops the node, and waits for its thread, which drops the [`Air`]
    /// and [`Netif`].
    pub fn stop(mut self) {
        let _ = self.stop.send(true);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.stop.send(true);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// How late the node's timers fire, in µs.
#[derive(Default)]
struct Lateness {
    count: u64,
    total: u64,
    max: u64,
}

/// What the radio refused.
#[derive(Default)]
struct TxStats {
    /// Frames it had no room for, each time.
    again: u64,
    /// Frames given up on: action frames at once, others when their peer
    /// went or their time ran out.
    dropped: u64,
}

struct Driver<A, N> {
    node: Node,
    epoch: Instant,
    air: A,
    netif: N,
    peers: watch::Sender<Vec<PeerInfo>>,
    stopped: watch::Receiver<bool>,
    /// Data frames the radio had no room for, with when the node sent them.
    unicast: VecDeque<(Time, Frame)>,
    multicast: VecDeque<(Time, Frame)>,
    /// The radio's queue was full at the last try.
    full: bool,
    /// The no-overlap last logged.
    overlap: Option<(MacAddr, u8)>,
    /// The peer followed and our sequence meanwhile, as last logged ([Node::following]).
    following: Option<(MacAddr, [u8; 16])>,
    /// Our own channel, as last logged ([crate::Config::roam]).
    home: u8,
    /// Each peer's slots on our channel, as last logged, and when they were last looked at.
    slots: Vec<(MacAddr, usize)>,
    slots_checked: Time,
    tx: TxStats,
    timer: Time,
    lateness: Lateness,
}

impl<A: Air, N: Netif> Driver<A, N> {
    fn now(&self) -> Time {
        Time(self.epoch.elapsed().as_micros() as u64 + 1)
    }

    fn receive(&mut self, rx: Received) {
        let now = self.now();
        let rx_time = rx.received_at.map_or(now, |at| {
            Time(at.saturating_duration_since(self.epoch).as_micros() as u64 + 1)
        });
        self.handle(Input::FrameAt {
            now,
            rx_time,
            rssi: rx.rssi,
            bytes: &rx.bytes,
        });
    }

    fn outbound(&mut self, packet: Ipv6Packet) {
        let now = self.now();
        self.handle(Input::Outbound { now, packet });
    }

    fn service_due_timer(&mut self) {
        let now = self.now();
        if now >= self.timer {
            let late = now.since(self.timer);
            let l = &mut self.lateness;
            l.count += 1;
            l.total += late;
            l.max = l.max.max(late);
            self.handle(Input::Timer(now));
        }
    }

    fn instant(&self, t: Time) -> tokio::time::Instant {
        tokio::time::Instant::from_std(self.epoch + Duration::from_micros(t.0.saturating_sub(1)))
    }

    fn handle(&mut self, input: Input) {
        let actions: Vec<Action> = self.node.handle(input).collect();
        for a in actions {
            match a {
                Action::Transmit { at, frame } => self.transmit(at, frame),
                Action::ArmTimer(t) => self.timer = t,
                Action::PeerUp(p) => {
                    let ht = p.ht.map(|h| alloc::format!(", HT capabilities {:#06x}, MCS {:#x}", h.capabilities, h.rx_mcs));
                    tracing::info!("add peer {} ({}){}", p.mac, p.name, ht.unwrap_or_default());
                    self.netif.peer_up(p.mac);
                    self.publish_peers();
                }
                Action::PeerDown(m) => {
                    tracing::info!("remove peer {m}");
                    self.netif.peer_down(m);
                    self.publish_peers();
                }
                Action::Deliver(p) => self.netif.deliver(p),
                Action::Tune(c) => self.air.tune(c),
            }
        }
        self.log_overlap();
        self.log_home();
        self.log_following();
        self.log_slots();
    }

    /// Says when our own channel moves to another 80 MHz ([crate::Config::roam]).
    fn log_home(&mut self) {
        let now = self.node.channel().0;
        if now == self.home {
            return;
        }
        // The peer that sent to us last, whose slots it went after (or, back home, used to).
        let last = self
            .node
            .peers()
            .filter(|p| p.valid && p.last_to_us.is_some())
            .max_by_key(|p| p.last_to_us)
            .and_then(|p| Some((p.mac, p.sequence?.channels())));
        match last {
            Some((m, seq)) => tracing::info!("our channel {} -> {now} ({} moves); {m}, last to send to us, has slots {seq:?}", self.home, self.node.stats().roams),
            None => tracing::info!("our channel {} -> {now} ({} moves)", self.home, self.node.stats().roams),
        }
        self.home = now;
    }

    /// Says when the node starts or stops following a peer's slots on another channel, or
    /// follows them to other slots.
    fn log_following(&mut self) {
        let now = self.node.following().map(|(m, s)| (m, s.channels()));
        if now == self.following {
            return;
        }
        match now {
            Some((m, seq)) => tracing::info!("following {m} to its other channel: our sequence {seq:?}"),
            None => tracing::info!("back on our own channel in every slot ({} radio moves so far)", self.node.stats().tunes),
        }
        self.following = now;
    }

    /// Says when a peer changes how many slots it spends on our channel: an iPhone raises it
    /// when a transfer starts and lowers it after, and until then data only moves in its slots.
    fn log_slots(&mut self) {
        let now = self.now();
        if now.since(self.slots_checked) < 5_000 {
            return;
        }
        self.slots_checked = now;
        let ours = self.node.config().radio.channel.0;
        for p in self.node.peers().filter(|p| p.valid) {
            let Some(seq) = &p.sequence else { continue };
            let n = seq.count(ours);
            match self.slots.iter_mut().find(|(m, _)| *m == p.mac) {
                Some((_, was)) if *was == n => {}
                Some((_, was)) => {
                    tracing::info!("peer {} now {n}/16 slots on {ours} (was {was}): {:?}", p.mac, seq.channels());
                    *was = n;
                }
                None => self.slots.push((p.mac, n)),
            }
        }
    }

    /// Says when a shared radio's channel stops or starts overlapping the
    /// master's sequence, as legacy's `NO OVERLAP` line did: the phone then
    /// never addresses us, and nothing else explains the silence.
    fn log_overlap(&mut self) {
        let now = self.node.no_overlap();
        if now == self.overlap {
            return;
        }
        match now {
            Some((master, wants)) => tracing::info!(
                "NO OVERLAP with {master} on ch {} - peer wants ch {wants}",
                self.node.config().radio.channel.0
            ),
            None => tracing::info!("overlap with the master's sequence again"),
        }
        self.overlap = now;
    }

    fn transmit(&mut self, at: Time, frame: Frame) {
        if frame.is_action() {
            // Built for this moment, its sync TLVs and timestamp with it: by
            // the next try it would be stale, and the next PSF or MIF is
            // never far off. Legacy dropped them too.
            if self.air.send(frame).is_err() {
                self.full = true;
                self.tx.again += 1;
                self.tx.dropped += 1;
            }
            return;
        }
        let queue = if frame.to.is_multicast() {
            &mut self.multicast
        } else {
            &mut self.unicast
        };
        let limit = if frame.to.is_multicast() {
            16
        } else {
            UNICAST_QUEUE
        };
        if queue.len() >= limit {
            self.tx.dropped += 1;
            return;
        }
        if !queue.is_empty() {
            // In order behind those already waiting.
            queue.push_back((at, frame));
            return;
        }
        if let Err(frame) = self.air.send(frame) {
            self.full = true;
            self.tx.again += 1;
            queue.push_back((at, frame));
        }
    }

    /// Tries again what the radio had no room for, while it may still go,
    /// until the radio refuses one again.
    fn flush_retries(&mut self) {
        let now = self.now();
        self.full = false;
        while let Some((at, frame)) = self.multicast.pop_front() {
            // Only while its slot lasts.
            if now.since(at) > RETRY_US || !self.node.may_send(frame.to, now) {
                self.tx.dropped += 1;
                continue;
            }
            if let Err(frame) = self.air.send(frame) {
                self.multicast.push_front((at, frame));
                self.full = true;
                self.tx.again += 1;
                break;
            }
        }
        // Unicast waits for its peer's next slot, in order for each peer.
        let mut kept = VecDeque::new();
        while let Some((at, frame)) = self.unicast.pop_front() {
            match self.node.send_wait(frame.to, now) {
                None => self.tx.dropped += 1,
                Some(_) if now.since(at) > UNICAST_HOLD_US => self.tx.dropped += 1,
                Some(0) if !self.full => {
                    if let Err(frame) = self.air.send(frame) {
                        self.full = true;
                        self.tx.again += 1;
                        kept.push_back((at, frame));
                    }
                }
                Some(_) => kept.push_back((at, frame)),
            }
        }
        self.unicast = kept;
    }

    /// When to try the frames waiting again, if any are.
    fn retry_at(&self) -> Option<tokio::time::Instant> {
        if self.full || !self.multicast.is_empty() {
            return Some(tokio::time::Instant::now() + RETRY_PAUSE);
        }
        let now = self.now();
        // A peer that's gone (no wait) has its frames dropped at once.
        let wait = self
            .unicast
            .iter()
            .map(|(_, f)| self.node.send_wait(f.to, now).unwrap_or(0))
            .min()?;
        Some(self.instant(now.plus(wait.max(1))))
    }

    /// Whether to read the host's next packet. Not while as many as the
    /// node queues wait already, as legacy stopped reading `awdl0` while it
    /// held a frame: the host's queue holds them meanwhile, and drops the newest
    /// when full rather than the node dropping its oldest.
    fn takes_outbound(&self) -> bool {
        self.node.backlog() + self.unicast.len() < UNICAST_QUEUE && self.multicast.len() < 16
    }

    fn publish_peers(&self) {
        let peers: Vec<PeerInfo> = self
            .node
            .peers()
            .filter(|p| p.valid)
            .map(|p| p.info())
            .collect();
        self.peers.send_if_modified(|p| {
            let changed = *p != peers;
            if changed {
                p.clone_from(&peers);
            }
            changed
        });
    }

    fn log_stats(&mut self) {
        let s = self.node.stats();
        let l = &self.lateness;
        tracing::info!(
            "STATS tx_action {} tx_unicast {} tx_multicast {} tx_amsdu {} | radio full {} gave up {} | rx_action {} rx_data {} rx_malformed {} delivered {} | dropped no_peer {} queue {} expired {} | syn held {} released {} | no_overlap {} | addba asked {} up {} refused {} | timer late avg {} µs max {} µs",
            s.tx_action,
            s.tx_unicast,
            s.tx_multicast,
            s.tx_amsdu,
            self.tx.again,
            self.tx.dropped,
            s.rx_action,
            s.rx_data,
            s.rx_malformed,
            s.delivered,
            s.dropped_no_peer,
            s.dropped_queue_full,
            s.dropped_expired,
            s.syn_held,
            s.syn_released,
            s.no_overlap,
            s.addba_requests,
            s.addba_up,
            s.addba_refused,
            l.total.checked_div(l.count).unwrap_or(0),
            l.max,
        );
        self.lateness = Lateness::default();
        if s.rx_too_weak > 0 {
            match s.last_too_weak {
                Some((m, r)) => tracing::info!("action frames too weak to take on: {}, last from {m} at {r} dBm", s.rx_too_weak),
                None => tracing::info!("action frames too weak to take on: {}", s.rx_too_weak),
            }
        }
        // Each peer's channel sequence: the slots it spends away from ours are time no data
        // moves (an iPhone also serves its Wi-Fi network's channel).
        let ours = self.node.config().radio.channel.0;
        for p in self.node.peers().filter(|p| p.valid) {
            if let Some(seq) = &p.sequence {
                let chans = seq.channels();
                tracing::info!(
                    "peer {} ({}): channel sequence {:?}, {}/{} slots on {ours}, RSSI {:?} dBm, heard {} unicast {} multicast",
                    p.mac,
                    p.name,
                    chans,
                    seq.count(ours),
                    chans.len(),
                    p.rssi,
                    p.rx_unicast,
                    p.rx_multicast
                );
            }
        }
    }
}

async fn run<A: Air, N: Netif>(mut d: Driver<A, N>) -> Result<(), String> {
    let mut stats = tokio::time::interval(STATS_EVERY);
    let mut peers = tokio::time::interval(Duration::from_secs(1));
    let now = d.now();
    d.handle(Input::Timer(now));
    loop {
        if *d.stopped.borrow() {
            return Ok(());
        }
        // Prioritize expired timers explicitly, then select fairly between the
        // two directions: continuous radio RX must not starve TCP ACKs from IP.
        d.service_due_timer();
        let wake = match d.retry_at() {
            Some(retry) => d.instant(d.timer).min(retry),
            None => d.instant(d.timer),
        };
        tokio::select! {
            _ = d.stopped.changed() => return Ok(()),
            _ = tokio::time::sleep_until(wake) => d.service_due_timer(),
            r = d.air.recv() => match r {
                Ok(rx) => {
                    d.receive(rx);
                    // Those that came with it, one wakeup for them all.
                    for _ in 0..DRAIN {
                        let Some(rx) = d.air.try_recv() else { break };
                        d.receive(rx);
                    }
                }
                Err(e) => return Err(e.to_string()),
            },
            r = d.netif.recv(), if d.takes_outbound() => match r {
                Ok(packet) => {
                    d.outbound(packet);
                    for _ in 0..DRAIN {
                        if !d.takes_outbound() {
                            break;
                        }
                        let Some(packet) = d.netif.try_recv() else { break };
                        d.outbound(packet);
                    }
                }
                Err(e) => return Err(e.to_string()),
            },
            _ = stats.tick() => d.log_stats(),
            _ = peers.tick() => d.publish_peers(),
        }
        d.flush_retries();
        d.air.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_map_onto_instants() {
        let t = Time(1_000_001);
        let epoch = Instant::now();
        let at = epoch + Duration::from_micros(t.0 - 1);
        assert_eq!(at.duration_since(epoch), Duration::from_secs(1));
    }
}
