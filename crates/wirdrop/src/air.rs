//! owly의 [Air]를 UDP로: 중계 프로세스(usbfwd)가 USB 어댑터에서 AWDL 프레임을 잡아 넘기고, 우리
//! 프레임을 내보냅니다.
//!
//! 데이터그램은 양쪽 모두 4바이트 머리로 시작합니다.
//! - 무선 → 호스트: 1, RSSI (i8, 모르면 -128), 프레임 길이 (u16 LE), 그다음 MAC 헤더부터의 802.11
//!   프레임 (FCS 없이).
//! - 호스트 → 무선: 1, 속도 (500 kbit/s 단위, 또는 0x80 | HT MCS), ACK 없음 표시, 0, 그다음 프레임.
//!
//! 0 네 바이트짜리 데이터그램은 호스트가 어디서 듣는지 중계기에 알립니다.
//!
//! 무선 → 호스트 데이터그램에는 중계기가 USB 전송 하나에서 꺼낸 프레임들이 잇달아 들고, 호스트 → 무선은
//! 2, 속도, ACK 없음 표시, 0, 프레임 길이 (u16 LE), 프레임을 잇달아 담습니다: 깨어날 때마다 쌓인 것을 한
//! 데이터그램으로 (받기 1.26 GB에 프레임마다 시스템 호출과 스레드 깨우기가 양쪽에 수십만 번이었습니다).
//!
//! 호스트 → 무선 3, 채널, 0, 0은 무선을 같은 80 MHz 안의 그 주 채널로 옮깁니다 (그 전에 보낸 프레임 뒤에).
//!
//! Radio → host 4, 0, 0, 0, then a u64 LE: how many of our frames usbfwd has handed to the radio so
//! far ([TAKEN_REPORT]). With it the host keeps at most [UdpAir::open]'s `in_flight` frames on their
//! way: what it sent faster than the air carries waited in usbfwd's socket buffer (megabytes, about
//! a second on the phone), where nothing could go ahead of it, a TCP resend included.
use std::collections::VecDeque;
use std::io;
use std::net::{SocketAddr, UdpSocket};
#[cfg(windows)]
use std::os::windows::io::AsRawSocket;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Acquire, Ordering::Relaxed, Ordering::Release};
use std::time::{Duration, Instant};

use owly_awdl::driver::{Air, Received};
use owly_awdl::{Channel, Frame, TxRate};
use tokio::sync::mpsc;

/// 루프백 소켓의 받기·보내기 버퍼 (usbfwd 쪽과 같은 크기). Windows 기본값(64 KB)에는 iPhone이
/// 묶어 보내는 A-MSDU(약 5.5 KB)가 열 개 남짓만 들어가서, 받는 스레드가 1 ms만 밀려도 넘친
/// 프레임이 아무 기록 없이 버려지고 iPhone은 그 구멍마다 TCP를 다시 보내며 속도를 줄입니다.
const SOCK_BUF: i32 = 8 << 20;
/// 호스트 → 무선 데이터그램 하나에 담는 바이트 (UDP 한도 65507 아래).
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
    /// 받는 스레드가 한꺼번에 넘긴 것 가운데 남은 프레임.
    queue: VecDeque<Received>,
    /// 다음 flush까지 모으는 호스트 → 무선 프레임들.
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
    /// local에서 peer의 중계기를 기다립니다. Unicast data waits (in the node, which keeps it for its
    /// peer's next slot) while `in_flight` frames are on their way to the radio, once usbfwd says how
    /// many it took; 0 sends every frame at once.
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
                // 멈추라는 표시를 보려고 200 ms마다 깨어납니다 (받기 시간 제한은 데이터그램을 삼킵니다: [readable]).
                if !readable(&reader, 200) {
                    continue;
                }
                // 와 있는 데이터그램을 모두 한 묶음으로: 노드를 한 번만 깨웁니다.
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
                // 받는 쪽이 밀리면 버립니다: AWDL 노드가 늦게 받는 것보다 낫습니다.
                if rx_in.try_send(batch).is_err() {
                    n_dropped.fetch_add(n, Relaxed);
                }
            }
        })?;
        // 소켓은 막히는 모드로 둡니다: try_clone은 같은 소켓을 가리켜 non-blocking 설정도 함께
        // 바뀌므로, 켜면 위 스레드의 recv_from이 기다리지 않고 헛돌며 CPU 코어 하나를 다 씁니다.
        // 루프백 UDP 보내기는 막히지 않습니다 (받는 쪽이 가득 차면 거기서 버립니다).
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

/// 소켓 버퍼를 SOCK_BUF로 키우고 (전, 후) 받기 버퍼 크기를 돌려줍니다.
#[cfg(windows)]
fn tune(sock: &UdpSocket) -> (i32, i32) {
    use windows_sys::Win32::Networking::WinSock::{SO_RCVBUF, SO_SNDBUF, SOL_SOCKET, getsockopt, setsockopt};
    let s = sock.as_raw_socket() as usize;
    let rcvbuf = || {
        let mut v = 0i32;
        let mut n = 4i32;
        // SAFETY: 우리 소켓의 int 옵션 하나를 v에 읽습니다.
        unsafe { getsockopt(s, SOL_SOCKET, SO_RCVBUF, &mut v as *mut i32 as *mut u8, &mut n) };
        v
    };
    let before = rcvbuf();
    let size = SOCK_BUF.to_ne_bytes();
    // SAFETY: 우리 소켓에 대한 평범한 int 소켓 옵션.
    unsafe {
        setsockopt(s, SOL_SOCKET, SO_RCVBUF, size.as_ptr(), 4);
        setsockopt(s, SOL_SOCKET, SO_SNDBUF, size.as_ptr(), 4);
    }
    (before, rcvbuf())
}

/// 받을 데이터그램이 생길 때까지 최대 `ms` 밀리초 기다립니다. 소켓에 받기 시간 제한(SO_RCVTIMEO)을 걸고
/// 기다리면 Windows는 시간이 다 되는 바로 그때 도착한 데이터그램을 가끔 삼킵니다 (1 ms 제한으로 20만 개 중
/// 7~159개, usbfwd의 readable과 같은 까닭).
#[cfg(windows)]
fn readable(sock: &UdpSocket, ms: i32) -> bool {
    use windows_sys::Win32::Networking::WinSock::{POLLRDNORM, WSAPOLLFD, WSAPoll};
    let mut fd = WSAPOLLFD {
        fd: sock.as_raw_socket() as usize,
        events: POLLRDNORM,
        revents: 0,
    };
    // SAFETY: 우리 소켓 하나를 기다립니다.
    match unsafe { WSAPoll(&mut fd, 1, ms) } {
        0 => false,
        n if n > 0 => true,
        _ => {
            std::thread::sleep(Duration::from_millis(ms.max(1) as u64));
            false
        }
    }
}

/// 바로 받을 데이터그램이 있는지.
#[cfg(windows)]
fn pending(sock: &UdpSocket) -> bool {
    use windows_sys::Win32::Networking::WinSock::{FIONREAD, ioctlsocket};
    let mut n = 0u32;
    // SAFETY: 우리 소켓에 대한 FIONREAD.
    unsafe { ioctlsocket(sock.as_raw_socket() as usize, FIONREAD, &mut n) == 0 && n > 0 }
}

/// SOCK_BUF socket buffers (the kernel may cap them at net.core.rmem_max); returns the receive
/// buffer's size (before, after).
#[cfg(not(windows))]
fn tune(sock: &UdpSocket) -> (i32, i32) {
    use std::os::fd::AsRawFd;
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

/// Waits up to `ms` milliseconds for a datagram (poll, as on Windows).
#[cfg(not(windows))]
fn readable(sock: &UdpSocket, ms: i32) -> bool {
    use std::os::fd::AsRawFd;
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
#[cfg(not(windows))]
fn pending(sock: &UdpSocket) -> bool {
    use std::os::fd::AsRawFd;
    let mut n: libc::c_int = 0;
    // SAFETY: FIONREAD on our own socket into a local int.
    unsafe { libc::ioctl(sock.as_raw_fd(), libc::FIONREAD, &mut n) == 0 && n > 0 }
}

impl Air for UdpAir {
    async fn recv(&mut self) -> io::Result<Received> {
        if let Some(f) = self.queue.pop_front() {
            return Ok(f);
        }
        // 기다린 뒤 돌려주기까지 다른 await가 없으므로, select!가 이 future를 버려도 프레임을 잃지 않습니다.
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
        // 동기 TLV와 타임스탬프를 담은 액션 프레임은 바로 내보냅니다.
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
