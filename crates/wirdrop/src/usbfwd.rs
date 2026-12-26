//! Runs usbfwd, the USB adapter's user-mode driver, as a child process.
//!
//! usbfwd (crates/radio in this repository: wirdrop-radio, a user-mode driver for the
//! RTL8822BU/RTL8812BU and RTL8912AU) brings the adapter up, has the hardware send ACKs and Block
//! Acks for our AWDL address, puts the peer's A-MPDUs back in order, paces our TCP ACKs, and passes
//! frames over loopback UDP (see [crate::air]). Bringing it up (firmware, tables, calibration)
//! takes about a second.
use std::io::{self, BufRead, BufReader, Read};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// usbfwd logs this line once the radio is up and on its channel.
const READY: &str = "usbfwd: ch ";

/// How to run usbfwd. The defaults measured best with a TP-Link Archer T3U Nano. usbfwd uses the
/// same VHT rates with an RTL8912AU (ipTIME BE6500UA), whose transmit power follows its own
/// regulatory limits.
#[derive(Debug, Clone)]
pub struct UsbfwdOptions {
    /// The usbfwd program.
    pub exe: PathBuf,
    /// Channel width in MHz: 20, 40 or 80.
    pub bandwidth_mhz: u16,
    /// Unicast data rate: VHT streams/MCS[/short GI[/LDPC]] ("2/7/1/1"). For a peer heard more
    /// weakly than -50 dBm, usbfwd lowers it to 2/5. None: the rate owly asks for.
    pub data_vht: Option<String>,
    /// "best": measure how well several rates work while a transfer runs, and use the best one.
    /// "survey": go through all of them, to see in the log how each does. (An RTL8822B only.)
    /// None: `data_vht` throughout.
    pub rates: Option<String>,
    /// VHT rate for pure TCP ACKs ("2/5").
    pub ack_vht: Option<String>,
    /// One transmit power index (0-63) for every rate, for a T3U Nano only: 52 worked best, and at 63
    /// the link broke. None: from the adapter's calibration, within the limits Linux keeps
    /// everywhere. By that calibration, 52 is up to 12 dB above them.
    pub tx_power: Option<u8>,
    /// How long receive reordering waits for a hole to fill, in ms (usbfwd's default: 80).
    pub reorder_ms: Option<u32>,
    /// TCP ACK pacing: held ACKs are sent after this much quiet (µs, default 200) ...
    pub ack_quiet_us: Option<u32>,
    /// ... or once they were held this long (µs, default 2000).
    pub ack_hold_us: Option<u32>,
    /// Transmit A-MPDUs: "tid/max[/density]".
    pub ampdu: Option<String>,
    /// USB vendor and product ID (usbfwd's default: 2357:012E).
    pub usb_id: Option<(u16, u16)>,
    /// Loopback UDP ports: usbfwd's and ours.
    pub radio_port: u16,
    pub host_port: u16,
    pub ready_timeout: Duration,
    /// More environment variables for usbfwd.
    pub env: Vec<(String, String)>,
    /// Android: the app put the adapter's usbfs fd on this process's stdin; usbfwd inherits it
    /// as its own stdin and is told to use fd 0.
    pub fd_on_stdin: bool,
}

impl UsbfwdOptions {
    pub fn new(exe: impl Into<PathBuf>) -> Self {
        UsbfwdOptions {
            exe: exe.into(),
            bandwidth_mhz: 80,
            // Measured with an iPhone 1 m away: 79.7 MB in 3.1 to 3.3 s after it accepted.
            data_vht: Some("2/7/1/1".into()),
            rates: None,
            ack_vht: Some("2/5".into()),
            tx_power: None,
            reorder_ms: None,
            ack_quiet_us: None,
            ack_hold_us: None,
            // 32: an iPhone says it takes 64, but with an RTL8912AU, bursts of 64 brought TCP
            // losses back, and 1.26 GB fell from 50.2 to 24.0 MB/s.
            ampdu: Some("0/32/6".into()),
            usb_id: None,
            radio_port: 7770,
            host_port: 7771,
            ready_timeout: Duration::from_secs(30),
            env: Vec::new(),
            fd_on_stdin: false,
        }
    }
}

/// The pid of the usbfwd now running, 0 if none: for [kill_running].
static RUNNING: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// Kills the usbfwd now running, if any, without waiting: for a process about to exit that
/// can't stop it the usual way in time. Left behind, one stuck sending to the adapter outlived us
/// by 9 s, holding the adapter and its port, and the next run failed to start.
pub fn kill_running() {
    let pid = RUNNING.swap(0, std::sync::atomic::Ordering::AcqRel);
    if pid != 0 {
        // SAFETY: a signal to the child we started; at worst, one that has already exited and
        // been reaped (we clear the pid before waiting on it).
        unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
    }
}

/// A running usbfwd. Dropping it stops it.
pub struct Usbfwd {
    child: Child,
    stop_file: PathBuf,
}

impl Usbfwd {
    /// Starts usbfwd and waits until the radio is up on the channel.
    pub fn start(opts: &UsbfwdOptions, mac: [u8; 6], channel: u8) -> io::Result<Usbfwd> {
        if !opts.exe.is_file() {
            return Err(io::Error::new(io::ErrorKind::NotFound, format!("{} not found", opts.exe.display())));
        }
        let stop_file = std::env::temp_dir().join(format!("wirdrop-usbfwd-{}.stop", std::process::id()));
        let _ = std::fs::remove_file(&stop_file);
        let mac_s = mac.iter().map(|b| format!("{b:02x}")).collect::<Vec<_>>().join(":");
        let mut cmd = Command::new(&opts.exe);
        cmd.args(["--mac", &mac_s, "--port", &opts.radio_port.to_string()])
            .args(["--peer", &format!("127.0.0.1:{}", opts.host_port)])
            .args(["--channel", &channel.to_string(), "--bw", &opts.bandwidth_mhz.to_string()])
            .arg("--stop-file")
            .arg(&stop_file)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if opts.fd_on_stdin {
            cmd.args(["--fd", "0"]).stdin(Stdio::inherit());
        }
        // usbfwd goes when we do, however we go, so it never keeps the adapter from the next run:
        // it watches for its parent to go. Not PR_SET_PDEATHSIG: that fires when the spawning *thread* exits, and Link::start
        // runs on a tokio blocking thread that exits after 10 idle seconds, killing a healthy
        // usbfwd with it.
        let mut set = |k: &str, v: Option<String>| {
            if let Some(v) = v {
                cmd.env(k, v);
            }
        };
        set("USBFWD_DATA_VHT", opts.data_vht.clone());
        set("USBFWD_RATES", opts.rates.clone());
        set("USBFWD_ACK_VHT", opts.ack_vht.clone());
        set("USBFWD_TX_POWER", opts.tx_power.map(|p| p.to_string()));
        set("USBFWD_REORDER_MS", opts.reorder_ms.map(|v| v.to_string()));
        set("USBFWD_ACK_QUIET_US", opts.ack_quiet_us.map(|v| v.to_string()));
        set("USBFWD_ACK_HOLD_US", opts.ack_hold_us.map(|v| v.to_string()));
        set("USBFWD_AMPDU", opts.ampdu.clone());
        set("USBFWD_VID", opts.usb_id.map(|(v, _)| format!("0x{v:04x}")));
        set("USBFWD_PID", opts.usb_id.map(|(_, p)| format!("0x{p:04x}")));
        for (k, v) in &opts.env {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn()?;
        RUNNING.store(child.id(), std::sync::atomic::Ordering::Release);
        let (ready_tx, ready_rx) = mpsc::channel();
        forward(child.stderr.take().unwrap(), "usbfwd", true, Some(ready_tx));
        forward(child.stdout.take().unwrap(), "usbfwd-out", false, None);
        let mut usbfwd = Usbfwd { child, stop_file };
        let deadline = Instant::now() + opts.ready_timeout;
        loop {
            match ready_rx.recv_timeout(Duration::from_millis(200)) {
                Ok(line) => {
                    tracing::info!("{line}");
                    return Ok(usbfwd);
                }
                Err(mpsc::RecvTimeoutError::Disconnected) | Err(mpsc::RecvTimeoutError::Timeout) if !usbfwd.is_running() => {
                    return Err(io::Error::other(
                        "usbfwd exited during bring-up; is the adapter plugged in, and USB access allowed?",
                    ));
                }
                Err(_) if Instant::now() >= deadline => {
                    return Err(io::Error::new(io::ErrorKind::TimedOut, "usbfwd did not bring the radio up in time"));
                }
                Err(_) => {}
            }
        }
    }

    pub fn is_running(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    /// Tells usbfwd to let go of the adapter, and kills it if it hasn't within 5 seconds.
    pub fn stop(self) {}
}

impl Drop for Usbfwd {
    fn drop(&mut self) {
        if self.is_running() {
            let _ = std::fs::write(&self.stop_file, b"");
            let deadline = Instant::now() + Duration::from_secs(5);
            while self.is_running() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(100));
            }
            if self.is_running() {
                let _ = self.child.kill();
                let _ = self.child.wait();
            }
        }
        // Kept until now, so that a shutdown that can't wait for the loop above kills it.
        let _ = RUNNING.compare_exchange(
            self.child.id(),
            0,
            std::sync::atomic::Ordering::AcqRel,
            std::sync::atomic::Ordering::Relaxed,
        );
        let _ = std::fs::remove_file(&self.stop_file);
    }
}

/// Logs the child's lines (stderr as info, stdout as debug) and hands the ready line to `ready`.
fn forward(out: impl Read + Send + 'static, name: &'static str, info: bool, ready: Option<mpsc::Sender<String>>) {
    let _ = std::thread::Builder::new().name(name.into()).spawn(move || {
        let mut reader = BufReader::new(out);
        let mut buf = Vec::new();
        let mut ready = ready;
        loop {
            buf.clear();
            match reader.read_until(b'\n', &mut buf) {
                Ok(0) | Err(_) => return,
                Ok(_) => {}
            }
            let line = String::from_utf8_lossy(&buf).trim_end().to_string();
            if line.starts_with(READY)
                && let Some(tx) = ready.take()
            {
                let _ = tx.send(line);
                continue;
            }
            if info {
                tracing::info!(target: "wirdrop::usbfwd", "{name}: {line}");
            } else {
                tracing::debug!(target: "wirdrop::usbfwd", "{name}: {line}");
            }
        }
    });
}
