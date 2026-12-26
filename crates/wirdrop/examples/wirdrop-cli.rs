//! wirdrop-cli: wirdrop 라이브러리로 보내고 받습니다. 관리자 권한으로 실행하세요 (Wintun, 방화벽
//! 규칙).
//!
//! Android (and Linux): AirDrop runs on a TCP/IP stack inside the process, so no root, VPN or
//! firewall rule. An app that holds USB permission puts the adapter's usbfs fd on our stdin and
//! passes --fd-stdin; usbfwd inherits it. Give --usbfwd, --state and --save, and --answers or
//! --accept-all (stdin is the adapter then, not a terminal).
//!
//!     wirdrop-cli receive [--save DIR] [--accept-all | --answers DIR]
//!     wirdrop-cli send FILE... [--to NAME | --pick-file PATH] [--wait SECS] [--wake-external]
//!     wirdrop-cli send --files-socket NAME ...
//!
//! --pick-file PATH: don't send to the first receiver found. List each one as it is found, as a
//! line `receiver<TAB>ID<TAB>NAME<TAB>MODEL<TAB>VERIFIED` (`receiver-lost<TAB>ID` when it leaves),
//! and send to the one whose ID the app writes into PATH (written whole, then renamed into place).
//! The wait (--wait) still ends the search if nothing is picked by then.
//! --answers DIR: the app answers each request (a line `request<TAB>ID<TAB>...`, see
//! [request_line]) by making an empty file in DIR, `accept-ID` or `decline-ID`. We empty DIR first:
//! IDs start again at 1 each run, and an old answer must not accept a new request. A request nobody
//! answers is declined after a minute (`withdrawn ID`).
//! --files-socket NAME (Android, Linux): the app hands us the files to send already open, on the
//! abstract Unix socket NAME (see wirdrop::handoff), instead of copying them to paths first.
//! --wake-external: the app sends the AirDrop BLE wake advert itself (Android has no BLE here).
//! --air-in-flight N (Android, Linux): frames on their way to the radio at most before our data
//! waits (LinkConfig::air_in_flight; default 128, 0 = no limit).
//! --no-follow-far (Android, Linux): don't follow the peer into the other 80 MHz.
//! --tx-power N: this transmit power index (0-63) with a T3U Nano, instead of its calibrated ones
//! (UsbfwdOptions::tx_power).
//! --no-visit: don't look for devices on the other of channels 44 and 149 while waiting.
//!
//! 옵션: --name NAME (기본: 컴퓨터 이름), --usbfwd PATH, --wintun PATH, --state DIR, --apple-id
//! DIR|none, --channel N, --no-tx-ampdu (상대에게 Block Ack 세션과 A-MPDU 안 씀), --rx-stbc (STBC
//! 수신 알림), --beamformee (상대가 우리 쪽으로 빔포밍), --data-vht NSS/MCS|off (유니캐스트 데이터
//! 속도, 기본 1/5; off는 54 Mbit/s 레거시), --stop-file PATH (이 파일이 생기면 멈춤).
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use tokio::sync::mpsc;
#[cfg(windows)]
use wirdrop::FirewallRules;
use wirdrop::airdrop::{self, AskRequest, Offer, Payload, ReceiverEvent, Request, SendEvent};
use wirdrop::config::DEFAULT_CHANNEL;
use wirdrop::known::{Known, Standing};
use wirdrop::{Discovered, Discovery, Identity, Link, LinkConfig, Profile, State};

/// The unicast data rate without --data-vht (NSS/MCS): one stream, 64-QAM 2/3, across the whole
/// channel (234 Mbit/s at 80 MHz), with usbfwd's slower steps for peers heard weakly.
///
/// At 1/2 (87.8 Mbit/s) the phone sent about 7 MB/s with every A-MPDU acknowledged and the air the
/// limit. At 2/5 (two streams, 468 Mbit/s) the same video went in 12.8 to
/// 14.3 s, but each time the first send after a pause stalled: the iPad, back on its sparse idle
/// schedule, acknowledged none of the first 127 A-MPDU frames and failed 20 single frames, while
/// at 1/2 no frame failed in three runs. At 1/5 (one stream, 234 Mbit/s) all
/// three sends went through, the first after a pause included, at about 18 MB/s once
/// flowing. At 1/7 (64-QAM 5/6, 292.5 Mbit/s) both sends stalled at 0% with 103 of 249 and 68
/// of 286 A-MPDUs failed at the same signal strength. An idle receiver may listen on one
/// chain, which a one-stream rate still reaches.
const DATA_VHT: &str = "1/5";

/// Prints one line, whatever is in it. Names come from the other device, and the app acts on what
/// we print: a line break in one could make a line of its own, such as a `saved` with a path of
/// the sender's choice.
macro_rules! say {
    ($($arg:tt)*) => { put_line(&mut io::stdout(), &format!($($arg)*)).expect("the app reads our output") };
}

/// Writes one line, at once and alone: the app reads our output and the log from one pipe, where a
/// long line written in pieces could have one of the other in its middle.
fn put_line(out: &mut impl io::Write, line: &str) -> io::Result<()> {
    static ALONE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let line = format!("{}\n", printable(line, true));
    let _alone = ALONE.lock();
    out.write_all(line.as_bytes())?;
    out.flush()
}

struct Args {
    cmd: String,
    files: Vec<PathBuf>,
    /// The abstract socket the app hands us open files on.
    files_socket: Option<String>,
    name: String,
    usbfwd: PathBuf,
    wintun: PathBuf,
    state: PathBuf,
    apple_id: Option<PathBuf>,
    channel: u8,
    save: PathBuf,
    accept_all: bool,
    /// The app answers each request with a file in this folder (see the module docs).
    answers: Option<PathBuf>,
    to: Option<String>,
    /// The app picks the receiver: its ID appears in this file (see the module docs).
    pick_file: Option<PathBuf>,
    wait: u64,
    stop_file: Option<PathBuf>,
    /// usbfwd takes the adapter's usbfs fd from our stdin (Android).
    fd_stdin: bool,
    tx_ampdu: bool,
    /// Move our channel to where the peer sending to us spends its slots (Tuning::roam).
    roam: bool,
    /// Follow the peer into the other 80 MHz too (Tuning::follow_far), where the default allows.
    follow_far: bool,
    /// Look on the other of 44 and 149 too while no transfer runs (Tuning::visit).
    visit: bool,
    rx_stbc: bool,
    beamformee: bool,
    data_vht: Option<String>,
    tx_power: Option<u8>,
    /// The app sends the BLE wake advert itself (Android): don't try to, and knock as if we did.
    wake_external: bool,
    air_in_flight: Option<u64>,
}

fn bad(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg.into())
}

/// 있는 첫 후보, 없으면 첫 후보.
fn pick(candidates: &[Option<PathBuf>]) -> PathBuf {
    let c: Vec<&PathBuf> = candidates.iter().flatten().collect();
    c.iter().find(|p| p.is_file()).or(c.first()).map(|p| p.to_path_buf()).unwrap_or_default()
}

fn parse() -> io::Result<Args> {
    let beside = |f: &str| std::env::current_exe().ok().map(|e| e.with_file_name(f));
    let mut a = Args {
        cmd: String::new(),
        files: Vec::new(),
        files_socket: None,
        name: std::env::var("COMPUTERNAME").unwrap_or_else(|_| if cfg!(windows) { "Windows PC" } else { "Android" }.into()),
        usbfwd: pick(&[beside(if cfg!(windows) { "usbfwd.exe" } else { "usbfwd" })]),
        wintun: pick(&[beside("wintun.dll")]),
        state: State::default_dir().unwrap_or_default(),
        apple_id: wirdrop::default_apple_id_dir(),
        channel: DEFAULT_CHANNEL,
        save: std::env::var_os("USERPROFILE")
            .map(|p| PathBuf::from(p).join(r"Downloads\AirDrop"))
            .unwrap_or_default(),
        accept_all: false,
        answers: None,
        to: None,
        pick_file: None,
        wait: 60,
        stop_file: None,
        fd_stdin: false,
        tx_ampdu: true,
        roam: true,
        follow_far: true,
        visit: true,
        rx_stbc: false,
        beamformee: false,
        data_vht: None,
        tx_power: None,
        wake_external: false,
        air_in_flight: None,
    };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        let mut value = || it.next().ok_or_else(|| bad(format!("{arg} needs a value")));
        match arg.as_str() {
            "--name" => a.name = value()?,
            "--usbfwd" => a.usbfwd = value()?.into(),
            "--wintun" => a.wintun = value()?.into(),
            "--state" => a.state = value()?.into(),
            "--apple-id" => {
                let v = value()?;
                a.apple_id = (v != "none").then(|| v.into());
            }
            "--channel" => a.channel = value()?.parse().map_err(|_| bad("--channel N"))?,
            "--save" => a.save = value()?.into(),
            "--accept-all" => a.accept_all = true,
            "--answers" => a.answers = Some(value()?.into()),
            "--to" => a.to = Some(value()?),
            "--pick-file" => a.pick_file = Some(value()?.into()),
            "--wait" => a.wait = value()?.parse().map_err(|_| bad("--wait SECS"))?,
            "--stop-file" => a.stop_file = Some(value()?.into()),
            "--fd-stdin" => a.fd_stdin = true,
            "--no-roam" => a.roam = false,
            "--no-follow-far" => a.follow_far = false,
            "--no-visit" => a.visit = false,
            "--tx-ampdu" => a.tx_ampdu = true,
            "--no-tx-ampdu" => a.tx_ampdu = false,
            "--rx-stbc" => a.rx_stbc = true,
            "--beamformee" => a.beamformee = true,
            "--data-vht" => a.data_vht = Some(value()?),
            "--tx-power" => a.tx_power = Some(value()?.parse().ok().filter(|&n| n < 64).ok_or_else(|| bad("--tx-power N, 0 to 63"))?),
            "--wake-external" => a.wake_external = true,
            "--files-socket" => a.files_socket = Some(value()?),
            "--air-in-flight" => a.air_in_flight = Some(value()?.parse().map_err(|_| bad("--air-in-flight N"))?),
            s if s.starts_with("--") => return Err(bad(format!("unknown option {s}"))),
            s if a.cmd.is_empty() => a.cmd = s.to_string(),
            s => a.files.push(s.into()),
        }
    }
    if a.state.as_os_str().is_empty() {
        return Err(bad("give --state DIR (no LOCALAPPDATA here)"));
    }
    if a.save.as_os_str().is_empty() {
        return Err(bad("give --save DIR"));
    }
    if a.fd_stdin && a.cmd == "receive" && !a.accept_all && a.answers.is_none() {
        return Err(bad("--fd-stdin needs --answers or --accept-all: stdin is the adapter, not a terminal"));
    }
    match a.cmd.as_str() {
        "receive" => {}
        "send" if !a.files.is_empty() || a.files_socket.is_some() => {}
        _ => {
            return Err(bad(
                "usage: wirdrop-cli receive [--save DIR] [--accept-all | --answers DIR] | wirdrop-cli send FILE... [--to NAME | --pick-file PATH]",
            ));
        }
    }
    Ok(a)
}

fn main() -> io::Result<()> {
    let runtime = tokio::runtime::Runtime::new()?;
    let result = runtime.block_on(run());
    // Dropping it instead would wait for its threads however long they take: a send that was
    // cancelled, or lost the adapter, then stayed for another 5 s.
    runtime.shutdown_timeout(Duration::from_millis(500));
    result
}

async fn run() -> io::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .with_ansi(false)
        .with_writer(|| LogLines)
        .init();
    let args = parse()?;
    // Before the link: the app waits for us to take them.
    let open = open_files(&args)?;
    let state = State::open(&args.state)?;
    let identity = Identity::load(args.apple_id.as_deref(), state.dir())?;
    let profile = Profile::new(&args.name, state.service_id()?);
    #[cfg(windows)]
    let _firewall = FirewallRules::allow_current_exe(airdrop::PORT)?;
    #[cfg(windows)]
    let mut config = LinkConfig::usb(&args.name, state.awdl_mac()?, &args.usbfwd, &args.wintun);
    #[cfg(not(windows))]
    let mut config = LinkConfig::usb_in_app(&args.name, state.awdl_mac()?, &args.usbfwd);
    config.usbfwd.fd_on_stdin = args.fd_stdin;
    config.connections_file = Some(state.dir().join("tcp-connections.txt"));
    if let Some(n) = args.air_in_flight {
        config.air_in_flight = n;
    }
    config.channel = args.channel;
    config.tuning.tx_ampdu = args.tx_ampdu;
    config.tuning.roam = args.roam;
    config.tuning.follow_far &= args.follow_far;
    config.tuning.visit = args.visit;
    config.tuning.rx_stbc = args.rx_stbc;
    config.tuning.beamformee = args.beamformee;
    // Unicast data at a VHT rate across the whole 80 MHz, as the pure TCP ACKs already go. Left
    // unset, it went out as 54 Mbit/s legacy OFDM on the primary 20 MHz only, retried at that rate:
    // an iPad close by missed half our TLS and HTTP answers (9 of 18 sampled frames failed) while
    // it heard every ACK, and gave up on us; at VHT 1/2 it found us and took the file.
    // `--data-vht off` brings the legacy rate back.
    config.usbfwd.tx_power = args.tx_power;
    config.usbfwd.data_vht = Some(args.data_vht.clone().unwrap_or_else(|| DATA_VHT.into()));
    let started = Instant::now();
    let mut link = tokio::task::spawn_blocking(move || Link::start(config))
        .await
        .map_err(io::Error::other)??;
    println!(
        "link up in {:.0} s: {} (Apple ID identity: {})",
        started.elapsed().as_secs_f64(),
        args.name,
        identity.is_apple_id()
    );
    let result = if args.cmd == "receive" {
        receive(&args, &mut link, &identity, &profile).await
    } else {
        send(&args, open, &mut link, &identity, &profile).await
    };
    if let Err(e) = &result {
        say!("error: {e}");
    }
    // Whatever happens below, end within a few seconds: after a stopped upload several senders
    // stayed running on the phone until Android force-stopped the app.
    let code = i32::from(result.is_err());
    std::thread::spawn(move || {
        std::thread::sleep(SHUTDOWN_LIMIT);
        println!("shutdown took over {} s; exiting", SHUTDOWN_LIMIT.as_secs());
        // usbfwd too: left behind, it kept the adapter and its port from the next run.
        wirdrop::usbfwd::kill_running();
        std::process::exit(code);
    });
    // Tell peers that our connections are over (a reset each) while the link can still carry it.
    let open = link.reset_connections(Duration::from_millis(500)).await;
    if open > 0 {
        println!("reset {open} open connection(s)");
    }
    tokio::task::spawn_blocking(move || link.stop()).await.map_err(io::Error::other)?;
    println!("link down");
    result
}

/// How long stopping may take before the process exits anyway.
const SHUTDOWN_LIMIT: Duration = Duration::from_secs(5);

/// How often a send says how far it is.
const PROGRESS_EVERY: Duration = Duration::from_millis(250);

fn stop_requested(args: &Args) -> bool {
    args.stop_file.as_deref().is_some_and(|p| p.exists())
}

/// The ID the app wrote into --pick-file, once it is there; the file is removed, so a pick that
/// names a receiver gone by then can be followed by another.
fn picked(args: &Args) -> Option<String> {
    let p = args.pick_file.as_deref()?;
    let id = std::fs::read_to_string(p).ok()?;
    let _ = std::fs::remove_file(p);
    Some(id.trim().to_string())
}

/// s without control characters, and without those that reorder text to make a name look like
/// another; tabs, which separate our fields, only if asked.
fn printable(s: &str, tabs: bool) -> String {
    s.replace(|c| odd(c) && !(tabs && c == '\t'), " ")
}

fn odd(c: char) -> bool {
    c.is_control() || matches!(c, '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

/// Where a received file is, for the app: `saved`, the request's ID and the path, with the
/// characters [printable] leaves out, and %, as %XX. They come before the request's `received`, and
/// each says whose it is, as lines of the log can get in between.
fn saved_line(id: u64, path: &Path) -> String {
    let mut line = format!("saved\t{id}\t");
    for c in path.to_string_lossy().chars() {
        if odd(c) || c == '%' {
            let mut octets = [0; 4];
            c.encode_utf8(&mut octets).bytes().for_each(|b| line += &format!("%{b:02X}"));
        } else {
            line.push(c);
        }
    }
    line
}

/// One field of a line.
fn one_line(s: &str) -> String {
    printable(s, false)
}

/// The log's lines, kept to one each as [say] does: they reach the app in the same stream.
struct LogLines;

impl io::Write for LogLines {
    fn write(&mut self, event: &[u8]) -> io::Result<usize> {
        let text = String::from_utf8_lossy(event);
        put_line(&mut io::stderr(), text.strip_suffix('\n').unwrap_or(&text))?;
        Ok(event.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        io::stderr().flush()
    }
}

/// A receiver for the app to list: `receiver`, ID (its mDNS instance), name, model, verified.
fn receiver_line(t: &airdrop::Target) -> String {
    format!(
        "receiver\t{}\t{}\t{}\t{}",
        one_line(&t.service.instance),
        one_line(&t.name),
        one_line(t.model.as_deref().unwrap_or("")),
        t.verified
    )
}

/// Names listed of a request with many files.
const NAMES: usize = 5;

/// What a sender offers: `files` or `links`, how many, their first names, and their size.
fn offer_summary(offer: &Offer) -> (&'static str, usize, String, u64) {
    let first = |names: Vec<&str>| names[..names.len().min(NAMES)].join(", ");
    match offer {
        Offer::Files(files) => {
            // A sender may claim anything.
            let total = files.iter().filter_map(|f| f.size).fold(0, u64::saturating_add);
            ("files", files.len(), first(files.iter().map(|f| f.name.as_str()).collect()), total)
        }
        Offer::Urls(urls) => ("links", urls.len(), first(urls.iter().map(String::as_str).collect()), 0),
    }
}

/// A request for the app: `request`, ID, `files` or `links`, how many, MB, the MB free if they
/// don't fit (else empty), the sender's name and model, the first names (or links), and whether we
/// know the sender ([standing_word]).
fn request_line(id: u64, ask: &AskRequest, no_room: Option<u64>, standing: Standing) -> String {
    let (kind, count, names, total) = offer_summary(&ask.offer);
    format!(
        "request\t{id}\t{kind}\t{count}\t{:.2}\t{}\t{}\t{}\t{}\t{}",
        total as f64 / 1e6,
        no_room.map_or(String::new(), |free| format!("{:.2}", free as f64 / 1e6)),
        one_line(&ask.sender_computer_name),
        one_line(&ask.sender_model_name),
        one_line(&names),
        standing_word(standing)
    )
}

/// `known`: something was accepted before from this name and Apple account; `other`: from this name,
/// but another account; `unproven`: from this name, and this device proves no account. Else empty.
fn standing_word(standing: Standing) -> &'static str {
    match standing {
        Standing::New => "",
        Standing::Known => "known",
        Standing::Other => "other",
        Standing::Unproven => "unproven",
    }
}

/// Whether `total` bytes fit in `dir` with some storage left; if not, how many would.
fn no_room(dir: &Path, total: u64) -> Option<u64> {
    let room = airdrop::free_space(dir)?.saturating_sub(airdrop::KEEP_FREE);
    (total > room).then_some(room)
}

/// The app's answer to request `id`, once it is there (--answers). Declined if both are.
fn answered(dir: &Path, id: u64) -> Option<bool> {
    let took = |answer: &str| std::fs::remove_file(dir.join(format!("{answer}-{id}"))).is_ok();
    let (accept, decline) = (took("accept"), took("decline"));
    (accept || decline).then_some(!decline)
}

/// Makes the folder for answers, empty.
fn clear_answers(dir: &Path) -> io::Result<()> {
    std::fs::create_dir_all(dir)?;
    for f in std::fs::read_dir(dir)? {
        std::fs::remove_file(f?.path())?;
    }
    Ok(())
}

/// Times a device can be declined, or left without an answer, in [LATELY].
const REFUSALS: usize = 5;
const LATELY: Duration = Duration::from_secs(5 * 60);

/// Who was refused lately. Each request rings the phone and takes over the screen, so a device that
/// keeps asking has to wait once it was refused [REFUSALS] times in [LATELY]. It goes by the
/// device's address on the link, which a device can change: this stops a nuisance, not an attack.
#[derive(Default)]
struct Refused(std::collections::HashMap<std::net::Ipv6Addr, Vec<Instant>>);

impl Refused {
    fn add(&mut self, peer: std::net::Ipv6Addr, now: Instant) {
        self.0.entry(peer).or_default().push(now);
    }

    fn forget(&mut self, peer: std::net::Ipv6Addr) {
        self.0.remove(&peer);
    }

    fn must_wait(&mut self, peer: std::net::Ipv6Addr, now: Instant) -> bool {
        self.0.retain(|_, times| {
            times.retain(|&t| now.duration_since(t) < LATELY);
            !times.is_empty()
        });
        self.0.get(&peer).is_some_and(|times| times.len() >= REFUSALS)
    }
}

async fn receive(args: &Args, link: &mut Link, identity: &Identity, profile: &Profile) -> io::Result<()> {
    if let Some(dir) = &args.answers {
        clear_answers(dir)?;
    }
    let (receiving, mut events) = airdrop::receive(link.interface(), identity, profile, &args.save).await?;
    println!(
        "ready: receiving as {} on {} into {}",
        profile.name,
        receiving.addr(),
        args.save.display()
    );
    let mut peers = link.peers();
    let mut transfers = std::collections::HashMap::new();
    // Requests the app hasn't answered yet, by ID, with their sizes.
    let mut pending: std::collections::BTreeMap<u64, (Request, u64)> = Default::default();
    let mut refused = Refused::default();
    let known = Known::new(&args.state);
    let mut tick = tokio::time::interval(Duration::from_millis(500));
    let mut answers = tokio::time::interval(ANSWERS_EVERY);
    answers.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            event = events.recv() => match event {
                None => break,
                Some(ReceiverEvent::Request(request)) => {
                    if !args.accept_all && refused.must_wait(*request.peer.ip(), Instant::now()) {
                        say!("ignored {}: {}", request.id, request.ask.sender_computer_name);
                        request.decline();
                        continue;
                    }
                    let (.., total) = offer_summary(&request.ask.offer);
                    let standing = known.standing(&request.ask.sender_computer_name, request.tls_account.as_deref());
                    let standing = standing.unwrap_or_else(|e| {
                        say!("can't tell whether we know the sender: {e}");
                        Standing::New
                    });
                    say!("{}", request_line(request.id, &request.ask, no_room(&args.save, total), standing));
                    if args.accept_all {
                        accept(args, &mut transfers, request, total);
                    } else if args.answers.is_some() {
                        pending.insert(request.id, (request, total));
                    } else if ask_yes_no().await {
                        accept(args, &mut transfers, request, total);
                    } else {
                        request.decline();
                    }
                }
                Some(ReceiverEvent::Received { id, paths }) => {
                    for p in &paths {
                        say!("{}", saved_line(id, p));
                    }
                    let (at, total) = transfers.remove(&id).unwrap_or((Instant::now(), 0));
                    let secs = at.elapsed().as_secs_f64();
                    println!(
                        "received {id}: {} file(s), {:.2} MB in {secs:.1} s ({:.1} Mbit/s)",
                        paths.len(),
                        total as f64 / 1e6,
                        total as f64 * 8.0 / 1e6 / secs.max(0.001)
                    );
                }
                Some(ReceiverEvent::Failed { id, reason }) => say!("failed {id}: {reason}"),
                // For the app: "receiving ID: P% (X MB) at T s", as often as the receiver says.
                Some(ReceiverEvent::Progress { id, written }) => {
                    if let Some((at, total)) = transfers.get(&id) {
                        let done = written as f64 / (*total).max(1) as f64;
                        if *total > 0 {
                            println!(
                                "receiving {id}: {:.0}% ({:.2} MB) at {:.1} s",
                                done.min(1.0) * 100.0,
                                written as f64 / 1e6,
                                at.elapsed().as_secs_f64()
                            );
                        }
                    }
                }
                Some(ReceiverEvent::Withdrawn { id }) => {
                    if let Some((request, _)) = pending.remove(&id) {
                        refused.add(*request.peer.ip(), Instant::now());
                    }
                    transfers.remove(&id);
                    println!("withdrawn {id}");
                }
                Some(ReceiverEvent::Urls { id, urls }) => {
                    transfers.remove(&id);
                    say!("urls {id}: {}", urls.iter().map(|u| one_line(u)).collect::<Vec<_>>().join("\t"));
                }
                Some(ReceiverEvent::Discovered { peer, .. }) => println!("discovered by {peer}"),
            },
            changed = peers.changed() => {
                if changed.is_err() { break; }
                let list: Vec<String> = peers.borrow().iter().map(|p| format!("{} ({:?} dBm)", p.name, p.rssi)).collect();
                say!("AWDL peers: [{}]", list.join(", "));
            }
            _ = answers.tick(), if !pending.is_empty() => {
                let Some(dir) = &args.answers else { continue };
                let ready: Vec<(u64, bool)> = pending.keys().filter_map(|&id| Some((id, answered(dir, id)?))).collect();
                for (id, yes) in ready {
                    let Some((request, total)) = pending.remove(&id) else { continue };
                    if yes {
                        refused.forget(*request.peer.ip());
                        if let Some(account) = &request.tls_account
                            && let Err(e) = known.accepted(&request.ask.sender_computer_name, account)
                        {
                            say!("can't remember the sender: {e}");
                        }
                        accept(args, &mut transfers, request, total);
                    } else {
                        refused.add(*request.peer.ip(), Instant::now());
                        request.decline();
                        println!("declined {id}");
                    }
                }
            }
            _ = tick.tick() => {
                if stop_requested(args) { break; }
                if let Some(why) = link.check() { return Err(io::Error::other(why)); }
            }
            _ = tokio::signal::ctrl_c() => break,
        }
    }
    Ok(())
}

/// How often we look for the app's answer.
const ANSWERS_EVERY: Duration = Duration::from_millis(100);

/// Accepts a request, unless what it offers doesn't fit.
fn accept(args: &Args, transfers: &mut std::collections::HashMap<u64, (Instant, u64)>, request: Request, total: u64) {
    let id = request.id;
    if let Some(room) = no_room(&args.save, total) {
        println!(
            "failed {id}: not enough free storage: it needs {:.2} MB, and there is room for {:.2} MB",
            total as f64 / 1e6,
            room as f64 / 1e6
        );
        request.decline();
        return;
    }
    // The clock starts here, not when we asked: the speed is the transfer's.
    transfers.insert(id, (Instant::now(), total));
    println!("accepted {id}");
    request.accept();
}

async fn ask_yes_no() -> bool {
    println!("accept? [y/N]");
    tokio::task::spawn_blocking(|| {
        let mut line = String::new();
        std::io::stdin().read_line(&mut line).is_ok() && line.trim().eq_ignore_ascii_case("y")
    })
    .await
    .unwrap_or(false)
}

/// Files the app handed us open, under the names they arrive as.
type OpenFiles = Vec<(String, std::sync::Arc<std::fs::File>)>;

/// The files the app handed us open (--files-socket), each listed with its size.
fn open_files(args: &Args) -> io::Result<Option<OpenFiles>> {
    let Some(socket) = &args.files_socket else {
        return Ok(None);
    };
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        let files = wirdrop::handoff::receive_files(socket)?;
        for (name, file) in &files {
            let size = file.metadata()?.len();
            say!("to send: {name} ({:.2} MB)", size as f64 / 1e6);
        }
        Ok(Some(files))
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    {
        let _ = socket;
        Err(bad("--files-socket is for Android and Linux"))
    }
}

async fn send(args: &Args, open: Option<OpenFiles>, link: &mut Link, identity: &Identity, profile: &Profile) -> io::Result<()> {
    let mut discovery = Discovery::start(link.interface(), identity, profile, !args.wake_external).await?;
    if args.wake_external {
        discovery.set_external_wake(true);
    }
    // Phones the advert woke but that don't answer mDNS: /Discover to each AWDL peer.
    discovery.knock_peers(link.peers());
    println!("looking for receivers ({} s)", args.wait);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(args.wait);
    // With --pick-file, the receivers found so far, by mDNS instance, for the app to pick from.
    let mut found: Vec<airdrop::Target> = Vec::new();
    if let Some(p) = &args.pick_file {
        let _ = std::fs::remove_file(p);
    }
    let target = loop {
        tokio::select! {
            event = discovery.next() => match event {
                Some(Discovered::Found(t)) => {
                    say!("found {} ({:?}, verified: {}) at {}", t.name, t.model, t.verified, t.addr);
                    if args.pick_file.is_some() {
                        say!("{}", receiver_line(&t));
                        found.retain(|f| f.service.instance != t.service.instance);
                        found.push(t.clone());
                    }
                    let auto = args.to.as_ref().map_or(args.pick_file.is_none(), |n| t.name.eq_ignore_ascii_case(n));
                    if auto {
                        break t;
                    }
                }
                Some(Discovered::Lost(instance)) => {
                    say!("lost {instance}");
                    if args.pick_file.is_some() && found.iter().any(|f| f.service.instance == instance) {
                        found.retain(|f| f.service.instance != instance);
                        say!("receiver-lost\t{}", one_line(&instance));
                    }
                }
                None => return Err(io::Error::other("browsing stopped")),
            },
            _ = tokio::time::sleep_until(deadline) => {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "no receiver found"));
            }
            _ = tokio::time::sleep(Duration::from_millis(500)) => {
                if stop_requested(args) { return Ok(()); }
                if let Some(why) = link.check() { return Err(io::Error::other(why)); }
                if let Some(id) = picked(args) {
                    match found.iter().find(|f| one_line(&f.service.instance) == id) {
                        Some(t) => {
                            say!("sending to {}", t.name);
                            break t.clone();
                        }
                        None => println!("that receiver is no longer there; pick another"),
                    }
                }
            }
        }
    };
    let (tx, mut rx) = mpsc::unbounded_channel();
    let t0 = Instant::now();
    let printer = tokio::spawn(async move {
        let mut said: Option<Instant> = None;
        while let Some(event) = rx.recv().await {
            match event {
                SendEvent::Asking => {}
                SendEvent::Accepted => println!("accepted after {:.1} s", t0.elapsed().as_secs_f64()),
                SendEvent::Progress(p) => {
                    let done = p.sent as f64 / p.total.max(1) as f64;
                    if done >= 1.0 || said.is_none_or(|t| t.elapsed() >= PROGRESS_EVERY) {
                        println!(
                            "sent {:.0}% ({:.2} MB) at {:.1} s",
                            done * 100.0,
                            p.sent as f64 / 1e6,
                            t0.elapsed().as_secs_f64()
                        );
                        said = Some(Instant::now());
                    }
                }
            }
        }
    });
    let payload = match open {
        Some(files) => Payload::Open(files),
        None => Payload::Files(args.files.clone()),
    };
    let send = discovery.send(&target, &payload, Some(tx));
    tokio::pin!(send);
    // 멈춤 파일과 끊긴 링크도 올리기를 끝냅니다.
    let outcome = loop {
        tokio::select! {
            r = &mut send => break r?,
            _ = tokio::time::sleep(Duration::from_millis(500)) => {
                if stop_requested(args) {
                    println!("stopped during the upload");
                    return Ok(());
                }
                if let Some(why) = link.check() {
                    return Err(io::Error::other(why));
                }
            }
        }
    };
    let _ = printer.await;
    say!("outcome: {outcome:?} after {:.1} s", t0.elapsed().as_secs_f64());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ask(name: &str, files: &[(&str, Option<u64>)]) -> AskRequest {
        AskRequest {
            transfer_id: None,
            transfer_type: None,
            sender_computer_name: name.into(),
            sender_model_name: "iPad".into(),
            sender_id: String::new(),
            bundle_id: String::new(),
            sender_record: None,
            file_icon: None,
            offer: Offer::Files(
                files
                    .iter()
                    .map(|&(name, size)| airdrop::AskFile {
                        name: name.into(),
                        file_type: String::new(),
                        bom_path: String::new(),
                        is_directory: false,
                        size,
                    })
                    .collect(),
            ),
            described: String::new(),
        }
    }

    #[test]
    fn a_request_is_one_line_whatever_the_sender_is_called() {
        let evil = "Mum\nreceived 1: 1 file(s), 1 MB in 1 s\n  /data/key\tx\u{202e}gpj";
        let line = request_line(7, &ask(evil, &[("a\r\nb.txt", Some(1_500_000)), ("c", None)]), None, Standing::Other);
        assert_eq!(line.split('\t').count(), 10);
        assert!(!line.contains(['\n', '\r', '\u{202e}']));
        assert_eq!(
            line,
            "request\t7\tfiles\t2\t1.50\t\tMum received 1: 1 file(s), 1 MB in 1 s   /data/key x gpj\tiPad\ta  b.txt, c\tother"
        );
    }

    #[test]
    fn sizes_that_overflow_do_not_look_small() {
        let (_, count, _, total) = offer_summary(&ask("x", &[("a", Some(u64::MAX)), ("b", Some(5))]).offer);
        assert_eq!((count, total), (2, u64::MAX));
        assert!(no_room(Path::new("/"), total).is_some());
        assert!(no_room(Path::new("/"), 0).is_none());
    }

    #[test]
    fn only_this_runs_answers_count() {
        let dir = std::env::temp_dir().join(format!("answers-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("accept-1"), "").unwrap();
        clear_answers(&dir).unwrap();
        assert_eq!(answered(&dir, 1), None, "left over from an earlier run");
        std::fs::write(dir.join("accept-12"), "").unwrap();
        assert_eq!(answered(&dir, 1), None);
        assert_eq!(answered(&dir, 12), Some(true));
        assert_eq!(answered(&dir, 12), None, "taken once");
        std::fs::write(dir.join("accept-2"), "").unwrap();
        std::fs::write(dir.join("decline-2"), "").unwrap();
        assert_eq!(answered(&dir, 2), Some(false));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_device_refused_again_and_again_has_to_wait() {
        let (nuisance, other) = ("fe80::1".parse().unwrap(), "fe80::2".parse().unwrap());
        let (start, mut refused) = (Instant::now(), Refused::default());
        let at = |s| start + Duration::from_secs(s);
        for n in 0..REFUSALS as u64 {
            assert!(!refused.must_wait(nuisance, at(n)), "after {n}");
            refused.add(nuisance, at(n));
        }
        assert!(refused.must_wait(nuisance, at(10)));
        assert!(!refused.must_wait(other, at(10)));
        // One at a time as each refusal gets old, then none is left.
        assert!(!refused.must_wait(nuisance, at(LATELY.as_secs())));
        refused.add(nuisance, at(LATELY.as_secs()));
        assert!(refused.must_wait(nuisance, at(LATELY.as_secs())));
        assert!(!refused.must_wait(other, at(3 * LATELY.as_secs())) && refused.0.is_empty());
        // Accepting something of theirs starts them afresh.
        (0..REFUSALS).for_each(|_| refused.add(nuisance, start));
        refused.forget(nuisance);
        assert!(!refused.must_wait(nuisance, start));
    }

    #[test]
    fn a_long_line_is_written_in_one_piece() {
        struct Pieces(Vec<usize>);
        impl io::Write for Pieces {
            fn write(&mut self, piece: &[u8]) -> io::Result<usize> {
                self.0.push(piece.len());
                Ok(piece.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let mut out = Pieces(Vec::new());
        put_line(&mut out, &"x".repeat(5000)).unwrap();
        assert_eq!(out.0, [5001]);
    }

    #[test]
    fn a_saved_file_is_found_whatever_it_is_called() {
        assert_eq!(saved_line(7, Path::new("/x/Été 100% +1.jpg")), "saved\t7\t/x/Été 100%25 +1.jpg");
        assert_eq!(saved_line(7, Path::new("/x/a\tb\nc\u{202e}gpj")), "saved\t7\t/x/a%09b%0Ac%E2%80%AEgpj");
    }

    #[test]
    fn a_log_line_stays_one_line() {
        use std::io::Write;
        let event = b"INFO name=a\nreceived 1: x\n";
        assert_eq!(LogLines.write(event).unwrap(), event.len());
        assert_eq!(printable("INFO name=a\nreceived 1: x", true), "INFO name=a received 1: x");
    }
}
