//! owly's [Air] over UDP: the relay process (usbfwd) passes on the AWDL frames the USB adapter
//! hears, and sends ours.
//!
//! Datagrams start with a 4-byte header, both ways.
//! - Radio → host: 1, RSSI (i8, -128 if unknown), frame length (u16 LE), then the 802.11 frame from
//!   its MAC header on (without the FCS).
//! - Host → radio: 1, rate (in 500 kbit/s, or 0x80 | HT MCS), no-ACK flag, 0, then the frame.
//!
//! A datagram of four zero bytes tells the relay where the host listens.
//!
//! A radio → host datagram holds all the frames the relay took from one USB transfer, one after the
//! other. Host → radio, 2, rate, no-ACK flag, 0, frame length (u16 LE) and the frame repeat, one
//! after the other: each wake-up sends all that has gathered in one datagram (receiving 1.26 GB had
//! taken hundreds of thousands of system calls and thread wake-ups on each side, one per frame).
//!
//! Host → radio 3, channel, 0, 0 moves the radio to that primary channel within the same 80 MHz,
//! after the frames sent before it.
//!
//! Radio → host 4, 0, 0, 0, then a u64 LE: how many of our frames usbfwd has handed to the radio so
//! far ([TAKEN_REPORT]). With it the host keeps at most [UdpAir::open]'s `in_flight` frames on
//! their way: what it sent faster than the air carries waited in usbfwd's socket buffer (megabytes,
//! about a second on the phone), where nothing could go ahead of it, a TCP resend included.
use std::collections::VecDeque;
use std::io;
use std::net::{SocketAddr, UdpSocket};
use std::os::fd::AsRawFd;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Acquire, Ordering::Relaxed, Ordering::Release};
use std::time::{Duration, Instant};

use owly_awdl::driver::{Air, Received};
use owly_awdl::{Channel, Frame, TxRate};
use tokio::sync::mpsc;

/// Receive and send buffers of the loopback socket, the same size as usbfwd's. A small one (64 KB)
/// holds only about ten of the A-MSDUs an iPhone sends (about 5.5 KB each), so whenever the
/// receiving thread fell 1 ms behind, frames were dropped without a trace, and the iPhone resent
/// them over TCP and slowed down.
const SOCK_BUF: i32 = 8 << 20;
/// Bytes put into one host → radio datagram (under UDP's limit of 65507).
const OUT_MAX: usize = 60_000;
/// The first byte of usbfwd's count of the frames it took (see the module's notes).
const TAKEN_REPORT: u8 = 4;
/// usbfwd says its count at least every 50 ms while its loop runs; quiet this long, it is stuck
/// handing frames to the adapter (the adapter isn't taking them), and we say so. Frames go on
/// waiting: when they went without waiting then, a stall of under a second piled 14,000
/// frames into usbfwd's socket buffer, which then went out whenever they reached the air, mostly
/// while the peer was on another channel, at 32 tries each (70 frames a second for 50 s), and its
/// Block Ack answers waited 25 s behind them.
const SILENT: Duration = Duration::from_millis(500);
/// usbfwd counted on this long after our last datagram reached it and took nothing more, with
/// frames still on their way by our count: those were lost (its socket buffer overflowed, say).
/// We count again from what it took, so that they don't hold the rest forever.
const LOST: Duration = Duration::from_millis(200);

/// What usbfwd last said it took ([TAKEN_REPORT]).
#[derive(Default)]
struct Taken {
    frames: AtomicU64,
    /// Reports heard. None (an older usbfwd) sends every frame at once, as before.
    reports: AtomicU64,
    /// Times its count went back (a new usbfwd): our count starts again.
    restarts: AtomicU64,
    /// When the last report came, in µs since [UdpAir::born].
    heard_us: AtomicU64,
    /// When the count last changed, in µs since [UdpAir::born].
    changed_us: AtomicU64,
}

impl Taken {
    fn heard(&self, frames: u64, at_us: u64) {
        let before = self.frames.load(Relaxed);
        if frames < before {
            self.restarts.fetch_add(1, Relaxed);
        }
        if frames != before {
            self.changed_us.store(at_us, Relaxed);
        }
        self.frames.store(frames, Relaxed);
        self.heard_us.store(at_us, Relaxed);
        self.reports.fetch_add(1, Release);
    }
}

pub struct UdpAir {
    rx: mpsc::Receiver<Vec<Received>>,
    /// What is left of the frames the receiving thread handed over at once.
    queue: VecDeque<Received>,
    /// Host → radio frames gathered until the next flush.
    out: Vec<u8>,
    sock: UdpSocket,
    peer: SocketAddr,
    stop: Arc<AtomicBool>,
    got: Arc<AtomicU64>,
    dropped: Arc<AtomicU64>,
    /// Unicast data waits while this many frames are on their way to the radio (0: never).
    in_flight: u64,
    taken: Arc<Taken>,
    /// Frames handed to usbfwd (each counts as one of its records), the ones still in [UdpAir::out]
    /// included.
    sent: u64,
    /// Frames in [UdpAir::out], not yet sent to usbfwd.
    unflushed: u64,
    /// When we last sent usbfwd a datagram, in µs since [UdpAir::born].
    flushed_us: u64,
    /// [Taken::restarts] as last seen.
    restarts: u64,
    born: Instant,
    /// Frames given back to wait for room.
    refused: u64,
    /// Whether usbfwd is quiet while frames wait (said once each time), and how often it was.
    unheard: bool,
    quiet_spells: u64,
    /// Times frames on their way were found lost and we counted again (LOST).
    recounts: u64,
}

impl UdpAir {
    /// Waits on `local` for the relay at `peer`. Unicast data waits (in the node, which keeps it
    /// for its peer's next slot) while `in_flight` frames are on their way to the radio, once
    /// usbfwd says how many it took; 0 sends every frame at once.
    pub fn open(local: SocketAddr, peer: SocketAddr, in_flight: u64) -> io::Result<UdpAir> {
        let sock = UdpSocket::bind(local)?;
        let (before, after) = tune(&sock);
        tracing::info!("UDP radio: socket buffer {} KB -> {} KB", before / 1024, after / 1024);
        sock.send_to(&[0, 0, 0, 0], peer)?;
        let (rx_in, rx) = mpsc::channel::<Vec<Received>>(1024);
        let stop = Arc::new(AtomicBool::new(false));
        let got = Arc::new(AtomicU64::new(0));
        let dropped = Arc::new(AtomicU64::new(0));
        let taken = Arc::new(Taken::default());
        let born = Instant::now();
        let (reader, stopped, n_got, n_dropped) = (sock.try_clone()?, stop.clone(), got.clone(), dropped.clone());
        let told = taken.clone();
        let mut strangers = 0u64;
        std::thread::Builder::new().name("udp-air-rx".into()).spawn(move || {
            let mut buf = vec![0u8; 65536];
            while !stopped.load(Relaxed) {
                // Wakes up every 200 ms to look for the stop flag.
                if !readable(&reader, 200) {
                    continue;
                }
                // All the datagrams waiting, as one batch: the node wakes up once.
                let mut batch = Vec::new();
                while let Ok((n, from)) = reader.recv_from(&mut buf) {
                    // Any program on the machine can send here: only usbfwd's frames came by air.
                    if from != peer {
                        strangers += 1;
                        if strangers.is_power_of_two() {
                            tracing::warn!("UDP radio: ignored {strangers} datagram(s) from others, last {from}");
                        }
                        if !pending(&reader) {
                            break;
                        }
                        continue;
                    }
                    let at = Instant::now();
                    if n == 12 && buf[0] == TAKEN_REPORT {
                        let frames = u64::from_le_bytes(buf[4..12].try_into().unwrap());
                        told.heard(frames, at.duration_since(born).as_micros() as u64);
                    }
                    let mut off = 0;
                    while off + 4 <= n && buf[off] == 1 {
                        let len = u16::from_le_bytes([buf[off + 2], buf[off + 3]]) as usize;
                        if off + 4 + len > n {
                            break;
                        }
                        let rssi = buf[off + 1] as i8;
                        batch.push(Received {
                            bytes: buf[off + 4..off + 4 + len].to_vec(),
                            rssi: (rssi != -128).then_some(rssi),
                            received_at: Some(at),
                        });
                        off += 4 + len;
                    }
                    if batch.len() >= 256 || !pending(&reader) {
                        break;
                    }
                }
                if batch.is_empty() {
                    continue;
                }
                let n = batch.len() as u64;
                n_got.fetch_add(n, Relaxed);
                // Dropped if the receiving side is behind: better than the AWDL node getting them
                // late.
                if rx_in.try_send(batch).is_err() {
                    n_dropped.fetch_add(n, Relaxed);
                }
            }
        })?;
        // The socket stays blocking: a try_clone is the same socket, so making it non-blocking
        // would do the same to the thread above, whose recv_from would then spin instead of waiting
        // and use up a CPU core. Sending over loopback UDP doesn't block (if the receiver is full,
        // it drops there).
        Ok(UdpAir {
            rx,
            queue: VecDeque::new(),
            out: Vec::with_capacity(OUT_MAX + 4096),
            sock,
            peer,
            stop,
            got,
            dropped,
            in_flight,
            taken,
            sent: 0,
            unflushed: 0,
            flushed_us: 0,
            restarts: 0,
            born,
            refused: 0,
            unheard: false,
            quiet_spells: 0,
            recounts: 0,
        })
    }

    /// Whether `frame` waits for room: unicast data while [UdpAir::in_flight] frames are on their
    /// way. Action frames (built for the moment they go) and multicast never do: the node drops
    /// those the radio gives back.
    fn radio_full(&mut self, frame: &Frame) -> bool {
        if self.in_flight == 0 || frame.is_action() || frame.to.is_multicast() {
            return false;
        }
        let t = &self.taken;
        if t.reports.load(Acquire) == 0 {
            return false;
        }
        let taken = t.frames.load(Relaxed);
        let restarts = t.restarts.load(Relaxed);
        if restarts != self.restarts {
            self.restarts = restarts;
            self.sent = taken + self.unflushed;
        }
        let now = self.born.elapsed().as_micros() as u64;
        let heard = t.heard_us.load(Relaxed);
        let quiet = now.saturating_sub(heard) > SILENT.as_micros() as u64;
        if !quiet && self.unheard {
            self.unheard = false;
            tracing::info!("usbfwd counts again: {} of our frames on their way", self.sent.saturating_sub(taken));
        }
        if self.sent.saturating_sub(taken) < self.in_flight {
            return false;
        }
        // Sent, but by usbfwd's count never taken, though it went on counting after they reached it.
        let missing = self.sent.saturating_sub(self.unflushed).saturating_sub(taken);
        if missing > 0 && heard >= t.changed_us.load(Relaxed).max(self.flushed_us) + LOST.as_micros() as u64 {
            self.recounts += 1;
            if self.recounts <= 5 || self.recounts.is_multiple_of(100) {
                tracing::warn!("usbfwd never took {missing} of our frames: lost on the way; counting again from what it took");
            }
            self.sent = taken + self.unflushed;
            return self.sent - taken >= self.in_flight;
        }
        if quiet && !self.unheard {
            self.unheard = true;
            self.quiet_spells += 1;
            tracing::warn!(
                "usbfwd said nothing for {} ms with {} of our frames on their way (the adapter isn't taking them?): the rest wait",
                now.saturating_sub(heard) / 1000,
                self.sent.saturating_sub(taken)
            );
        }
        true
    }
}

/// SOCK_BUF socket buffers (the kernel may cap them at net.core.rmem_max); returns the receive
/// buffer's size (before, after).
fn tune(sock: &UdpSocket) -> (i32, i32) {
    let fd = sock.as_raw_fd();
    let rcvbuf = || {
        let mut v: libc::c_int = 0;
        let mut n = size_of::<libc::c_int>() as libc::socklen_t;
        // SAFETY: reads one int option of our own socket into v.
        unsafe { libc::getsockopt(fd, libc::SOL_SOCKET, libc::SO_RCVBUF, (&mut v as *mut libc::c_int).cast(), &mut n) };
        v
    };
    let before = rcvbuf();
    for opt in [libc::SO_RCVBUF, libc::SO_SNDBUF] {
        // SAFETY: a plain int option on our own socket.
        unsafe {
            libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                opt,
                (&SOCK_BUF as *const i32).cast(),
                size_of::<i32>() as libc::socklen_t,
            )
        };
    }
    (before, rcvbuf())
}

/// Waits up to `ms` milliseconds for a datagram.
fn readable(sock: &UdpSocket, ms: i32) -> bool {
    let mut fd = libc::pollfd {
        fd: sock.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one pollfd of our own.
    match unsafe { libc::poll(&mut fd, 1, ms) } {
        0 => false,
        n if n > 0 => true,
        _ => {
            std::thread::sleep(Duration::from_millis(ms.max(1) as u64));
            false
        }
    }
}

/// Whether a datagram is waiting.
fn pending(sock: &UdpSocket) -> bool {
    let mut n: libc::c_int = 0;
    // SAFETY: FIONREAD on our own socket into a local int.
    unsafe { libc::ioctl(sock.as_raw_fd(), libc::FIONREAD, &mut n) == 0 && n > 0 }
}

impl Air for UdpAir {
    async fn recv(&mut self) -> io::Result<Received> {
        if let Some(f) = self.queue.pop_front() {
            return Ok(f);
        }
        // No other await between this wait and the return, so a select! that drops this future
        // loses no frames.
        let batch = self.rx.recv().await.ok_or_else(|| io::Error::other("the UDP radio stopped"))?;
        self.queue.extend(batch);
        self.queue.pop_front().ok_or_else(|| io::Error::other("an empty batch"))
    }

    fn try_recv(&mut self) -> Option<Received> {
        if self.queue.is_empty() {
            self.queue.extend(self.rx.try_recv().ok()?);
        }
        self.queue.pop_front()
    }

    fn send(&mut self, frame: Frame) -> Result<(), Frame> {
        if self.radio_full(&frame) {
            self.refused += 1;
            return Err(frame);
        }
        let rate = match frame.rate {
            TxRate::Legacy(r) => r,
            TxRate::Ht { mcs, .. } => 0x80 | (mcs & 0x7f),
        };
        if self.out.len() + 6 + frame.bytes.len() > OUT_MAX {
            self.flush();
        }
        self.sent += 1;
        self.unflushed += 1;
        let len = (frame.bytes.len() as u16).to_le_bytes();
        self.out.extend_from_slice(&[2, rate, frame.no_ack as u8, 0, len[0], len[1]]);
        self.out.extend_from_slice(&frame.bytes);
        // Action frames carry the sync TLVs and timestamps, so they go out at once.
        if frame.is_action() {
            self.flush();
        }
        Ok(())
    }

    fn flush(&mut self) {
        if self.out.is_empty() {
            return;
        }
        match self.sock.send_to(&self.out, self.peer) {
            Ok(_) => self.flushed_us = self.born.elapsed().as_micros() as u64,
            Err(e) => {
                tracing::warn!("UDP radio send failed: {e}");
                // Not on their way: usbfwd won't count them.
                self.sent -= self.unflushed;
            }
        }
        self.unflushed = 0;
        self.out.clear();
    }

    fn tune(&mut self, channel: Channel) {
        self.flush();
        if let Err(e) = self.sock.send_to(&[3, channel.0, 0, 0], self.peer) {
            tracing::warn!("UDP radio channel change failed: {e}");
        }
    }
}

impl Drop for UdpAir {
    fn drop(&mut self) {
        self.stop.store(true, Relaxed);
        tracing::info!(
            "UDP radio closed ({} frames in, {} dropped with the queue full; {} out, given back {} times to wait for room, usbfwd quiet {} times, lost frames recounted {} times, {})",
            self.got.load(Relaxed),
            self.dropped.load(Relaxed),
            self.sent,
            self.refused,
            self.quiet_spells,
            self.recounts,
            match (self.in_flight, self.taken.reports.load(Relaxed)) {
                (0, _) => "no limit".to_string(),
                (n, 0) => format!("up to {n} on their way, but usbfwd said nothing of what it took"),
                (n, r) => format!("up to {n} on their way, {r} reports from usbfwd"),
            }
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use owly_awdl::MacAddr;

    fn frame(to: [u8; 6], fc: u8) -> Frame {
        let mut bytes = vec![0u8; 100];
        bytes[0] = fc;
        bytes[4..10].copy_from_slice(&to);
        Frame {
            bytes,
            to: MacAddr(to),
            rate: TxRate::Legacy(12),
            no_ack: false,
        }
    }

    const PEER: [u8; 6] = [0x02, 0, 0, 0, 0, 1];
    const ALL: [u8; 6] = [0xff; 6];
    const DATA: u8 = 0x88;
    const ACTION: u8 = 0xd0;

    /// usbfwd's side: says it took `frames`, and waits until the radio heard it.
    fn report(usbfwd: &UdpSocket, host: SocketAddr, air: &UdpAir, frames: u64) {
        let before = air.taken.reports.load(Relaxed);
        let mut m = [0u8; 12];
        m[0] = TAKEN_REPORT;
        m[4..].copy_from_slice(&frames.to_le_bytes());
        usbfwd.send_to(&m, host).unwrap();
        let start = Instant::now();
        while air.taken.reports.load(Relaxed) == before {
            assert!(start.elapsed() < Duration::from_secs(2), "the report never arrived");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn unicast_data_waits_while_frames_are_on_their_way() {
        let usbfwd = UdpSocket::bind("127.0.0.1:0").unwrap();
        let mut air = UdpAir::open("127.0.0.1:0".parse().unwrap(), usbfwd.local_addr().unwrap(), 4).unwrap();
        let mut hello = [0u8; 16];
        let (_, host) = usbfwd.recv_from(&mut hello).unwrap();

        // Until usbfwd says what it took (an older one never does), nothing waits.
        for _ in 0..6 {
            assert!(air.send(frame(PEER, DATA)).is_ok());
        }
        report(&usbfwd, host, &air, 1);
        assert!(air.send(frame(PEER, DATA)).is_err(), "5 on their way");
        assert!(air.send(frame(ALL, DATA)).is_ok(), "multicast never waits");
        assert!(air.send(frame(PEER, ACTION)).is_ok(), "nor do action frames");
        assert_eq!(air.sent, 8);

        report(&usbfwd, host, &air, 8);
        for _ in 0..4 {
            assert!(air.send(frame(PEER, DATA)).is_ok());
        }
        assert!(air.send(frame(PEER, DATA)).is_err());

        // A new usbfwd counts from 0: we count again from what it says (and what we hold yet).
        air.flush();
        report(&usbfwd, host, &air, 2);
        assert!(air.send(frame(PEER, DATA)).is_ok());
        assert_eq!(air.refused, 2);

        // One that goes quiet (stuck handing frames to the adapter) is still waited for.
        for _ in 0..3 {
            assert!(air.send(frame(PEER, DATA)).is_ok());
        }
        assert!(air.send(frame(PEER, DATA)).is_err());
        std::thread::sleep(SILENT + Duration::from_millis(100));
        assert!(air.send(frame(PEER, DATA)).is_err());
        assert!(air.unheard);
        assert_eq!(air.recounts, 0, "nothing reached it yet: nothing is lost");
        report(&usbfwd, host, &air, 6);
        assert!(air.send(frame(PEER, DATA)).is_ok());
        assert!(!air.unheard);
    }

    #[test]
    fn frames_lost_on_the_way_are_counted_again() {
        let usbfwd = UdpSocket::bind("127.0.0.1:0").unwrap();
        let mut air = UdpAir::open("127.0.0.1:0".parse().unwrap(), usbfwd.local_addr().unwrap(), 4).unwrap();
        let mut hello = [0u8; 16];
        let (_, host) = usbfwd.recv_from(&mut hello).unwrap();
        report(&usbfwd, host, &air, 0);
        for _ in 0..4 {
            assert!(air.send(frame(PEER, DATA)).is_ok());
        }
        air.flush();
        assert!(air.send(frame(PEER, DATA)).is_err());
        // usbfwd goes on counting, but none of the 4 ever reached it.
        report(&usbfwd, host, &air, 0);
        assert!(air.send(frame(PEER, DATA)).is_err(), "it may not have read them yet");
        std::thread::sleep(LOST + Duration::from_millis(50));
        report(&usbfwd, host, &air, 0);
        assert!(air.send(frame(PEER, DATA)).is_ok());
        assert_eq!(air.recounts, 1);
        assert_eq!(air.sent, 1);
    }

    #[test]
    fn frames_not_yet_flushed_are_not_lost() {
        let usbfwd = UdpSocket::bind("127.0.0.1:0").unwrap();
        let mut air = UdpAir::open("127.0.0.1:0".parse().unwrap(), usbfwd.local_addr().unwrap(), 4).unwrap();
        let mut hello = [0u8; 16];
        let (_, host) = usbfwd.recv_from(&mut hello).unwrap();
        report(&usbfwd, host, &air, 0);
        for _ in 0..4 {
            assert!(air.send(frame(PEER, DATA)).is_ok());
        }
        std::thread::sleep(LOST + Duration::from_millis(50));
        report(&usbfwd, host, &air, 0);
        assert!(air.send(frame(PEER, DATA)).is_err(), "still ours to send");
        assert_eq!(air.recounts, 0);
    }

    /// Any program on the machine can send to our port.
    #[tokio::test]
    async fn only_usbfwds_frames_came_by_air() {
        let usbfwd = UdpSocket::bind("127.0.0.1:0").unwrap();
        let mut air = UdpAir::open("127.0.0.1:0".parse().unwrap(), usbfwd.local_addr().unwrap(), 4).unwrap();
        let mut hello = [0u8; 16];
        let (_, host) = usbfwd.recv_from(&mut hello).unwrap();
        let stranger = UdpSocket::bind("127.0.0.1:0").unwrap();
        for _ in 0..3 {
            stranger.send_to(&[1, 200, 3, 0, b'b', b'a', b'd'], host).unwrap();
            let mut report = [0u8; 12];
            report[0] = TAKEN_REPORT;
            report[4] = 99;
            stranger.send_to(&report, host).unwrap();
        }
        usbfwd.send_to(&[1, 200, 4, 0, b'g', b'o', b'o', b'd'], host).unwrap();
        assert_eq!(air.recv().await.unwrap().bytes, b"good");
        assert_eq!(air.taken.reports.load(Relaxed), 0);
        assert!(tokio::time::timeout(Duration::from_millis(300), air.recv()).await.is_err());
    }

    #[test]
    fn no_limit_never_waits() {
        let usbfwd = UdpSocket::bind("127.0.0.1:0").unwrap();
        let mut air = UdpAir::open("127.0.0.1:0".parse().unwrap(), usbfwd.local_addr().unwrap(), 0).unwrap();
        let mut hello = [0u8; 16];
        let (_, host) = usbfwd.recv_from(&mut hello).unwrap();
        report(&usbfwd, host, &air, 0);
        for _ in 0..1000 {
            assert!(air.send(frame(PEER, DATA)).is_ok());
        }
    }
}
