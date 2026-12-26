//! Regression tests that run a sender against a receiver inside this computer (::1), without a
//! radio: they check that the AirDrop side (TLS, /Ask, the compressed archive, saving received
//! files) still works, with the settings the app uses ([airdrop::receiver_config],
//! [airdrop::sender_config]).
//!
//! The speed check is run by hand:
//! cargo test -p wirdrop --release --test loopback -- --ignored --nocapture
use std::net::{Ipv6Addr, SocketAddrV6};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use tokio::sync::mpsc;
use wirdrop::airdrop::{self, Outcome, Payload, ReceiverEvent};
use wirdrop::owly_airdrop::driver::receiver::{Options, Receiver};
use wirdrop::owly_airdrop::driver::sender::Sender;
use wirdrop::owly_airdrop::proto::mdns::RECEIVER_FLAGS;
use wirdrop::{Identity, Profile, Seat};

/// A temporary folder for one test, deleted when it ends.
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Scratch {
        let dir = std::env::temp_dir().join(format!("wirdrop-loopback-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Scratch(dir)
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.0.join(rel)
    }

    /// Writes `bytes` to `rel` and returns its path (makes the folder too).
    fn write(&self, rel: &str, bytes: &[u8]) -> PathBuf {
        let path = self.path(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, bytes).unwrap();
        path
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Content that hardly compresses, like photos and videos (xorshift).
fn noise(len: usize, seed: u64) -> Vec<u8> {
    let mut x = seed | 1;
    let mut out = Vec::with_capacity(len + 8);
    while out.len() < len {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        out.extend_from_slice(&x.to_le_bytes());
    }
    out.truncate(len);
    out
}

/// The result of one transfer.
struct Run {
    outcome: Outcome,
    /// What was received (if accepted).
    received: Option<Vec<PathBuf>>,
    /// The time from starting to send until the end: compression runs while it waits to be
    /// accepted, so it is measured from the start and not from the acceptance.
    secs: f64,
}

/// Sends `payload`. The receiving side answers as `accept` says.
async fn transfer(scratch: &Scratch, payload: Payload, accept: bool) -> Run {
    wirdrop::init_tls();
    std::fs::create_dir_all(scratch.path("pc")).unwrap();
    std::fs::create_dir_all(scratch.path("phone")).unwrap();
    let identity = Identity::anonymous(&scratch.path("pc")).unwrap();
    let config = airdrop::receiver_config(&identity, &Profile::new("PC", "aaaaaaaaaaaa"), &Seat::default());
    let any = SocketAddrV6::new(Ipv6Addr::LOCALHOST, 0, 0, 0);
    let (receiver, mut events) = Receiver::bind(any, identity.tls(), Options::new(config, scratch.path("in")))
        .await
        .unwrap();
    let addr = receiver.local_addr().unwrap();
    tokio::spawn(receiver.run());

    let sender = Sender::new(airdrop::sender_config(&Profile::new("Phone", "bbbbbbbbbbbb"), Default::default())).unwrap();
    let (tx, mut progress) = mpsc::unbounded_channel();
    let started = Instant::now();
    let mut send = tokio::spawn(async move { sender.send(addr, &payload, RECEIVER_FLAGS, Some(tx)).await });

    let run = async {
        let (mut outcome, mut received, mut progress_open) = (None, None, true);
        loop {
            tokio::select! {
                event = events.recv() => match event.expect("the receiver stopped") {
                    ReceiverEvent::Request(r) if accept => r.accept(),
                    ReceiverEvent::Request(r) => r.decline(),
                    ReceiverEvent::Received { paths, .. } => received = Some(paths),
                    ReceiverEvent::Failed { reason, .. } => panic!("receiving failed: {reason}"),
                    _ => {}
                },
                event = progress.recv(), if progress_open => match event {
                    Some(_) => {}
                    None => progress_open = false,
                },
                done = &mut send, if outcome.is_none() => outcome = Some(done.unwrap().expect("sending failed")),
            }
            if let Some(outcome) = &outcome
                && (received.is_some() || !accept)
            {
                return Run {
                    outcome: outcome.clone(),
                    received,
                    secs: started.elapsed().as_secs_f64(),
                };
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(120), run)
        .await
        .expect("the transfer took over two minutes")
}

/// The one named `name` among what was received.
fn find<'a>(received: &'a [PathBuf], name: &str) -> &'a Path {
    received
        .iter()
        .find(|p| p.file_name().is_some_and(|n| n == name))
        .unwrap_or_else(|| panic!("{name} didn't arrive: {received:?}"))
}

#[tokio::test(flavor = "multi_thread")]
async fn files_and_a_folder_arrive_whole_with_their_accented_names() {
    let s = Scratch::new("whole");
    let video = noise(6 << 20, 7);
    let photo = noise(300_000, 11);
    let memo = "Mémo\ndeuxième ligne".as_bytes();
    let files = vec![s.write("out/vidéo 1.mov", &video), s.write("out/mémo.txt", memo)];
    s.write("out/été/photo à 1.heic", &photo);
    let payload = Payload::Files([files, vec![s.path("out/été")]].concat());

    let run = transfer(&s, payload, true).await;
    assert_eq!(run.outcome, Outcome::Delivered);
    let got = run.received.expect("nothing was received");
    assert_eq!(std::fs::read(find(&got, "vidéo 1.mov")).unwrap(), video);
    assert_eq!(std::fs::read(find(&got, "mémo.txt")).unwrap(), memo);
    assert_eq!(std::fs::read(find(&got, "été").join("photo à 1.heic")).unwrap(), photo);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_declined_ask_writes_nothing() {
    let s = Scratch::new("declined");
    let file = s.write("out/été.jpg", &noise(200_000, 3));
    let run = transfer(&s, Payload::Files(vec![file]), false).await;
    assert_eq!(run.outcome, Outcome::Declined);
    let left = std::fs::read_dir(s.path("in")).map(|d| d.count()).unwrap_or(0);
    assert_eq!(left, 0, "a declined transfer left files behind");
}

/// Speed check: sends one large file and prints MB/s. Fails if it is slower than WIRDROP_MIN_MBPS,
/// if that is set.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "a speed check: run it by hand with --release"]
async fn loopback_throughput() {
    let s = Scratch::new("speed");
    let size = 256usize << 20;
    let file = s.write("out/grande vidéo.mov", &noise(size, 5));
    let run = transfer(&s, Payload::Files(vec![file]), true).await;
    assert_eq!(run.outcome, Outcome::Delivered);
    let mbps = size as f64 / 1e6 / run.secs.max(0.001);
    println!(
        "LOOPBACK {:.1} MB in {:.2} s from the start ({mbps:.1} MB/s)",
        size as f64 / 1e6,
        run.secs
    );
    if let Some(min) = std::env::var("WIRDROP_MIN_MBPS").ok().and_then(|v| v.parse::<f64>().ok()) {
        assert!(mbps >= min, "loopback {mbps:.1} MB/s is under the floor of {min} MB/s");
    }
}
