//! Whole transfers between two of our own ends, each on its in-app stack (src/usernet.rs): found
//! by mDNS, asked, answered, and carried over TLS, as on the phone but for the radio.
#![cfg(not(windows))]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::Duration;

use owly_awdl::driver::Netif;
use tokio::sync::mpsc;
use tokio::time::timeout;
use wirdrop::airdrop::{self, Discovered, Discovery, Outcome, Payload, Profile, ReceiverEvent, SendEvent, Target};
use wirdrop::identity::Identity;
use wirdrop::link::Interface;
use wirdrop::usernet::UserNetif;

const LONG: Duration = Duration::from_secs(60);
/// Packets moved each way per millisecond: about 11 MB/s.
const PER_MS: usize = 8;

/// Joins the two stacks, and counts the octets that reached `b`.
async fn wire(mut a: UserNetif, mut b: UserNetif, arrived: Arc<AtomicU64>) {
    let mut tick = tokio::time::interval(Duration::from_millis(1));
    loop {
        tick.tick().await;
        for _ in 0..PER_MS {
            if let Some(p) = a.try_recv() {
                arrived.fetch_add(p.data.len() as u64, Relaxed);
                b.deliver(p);
            }
            if let Some(p) = b.try_recv() {
                a.deliver(p);
            }
        }
    }
}

/// A folder of this test's own, deleted afterwards.
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Scratch {
        let dir = std::env::temp_dir().join(format!("dongledrop-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Scratch(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Everything in `dir`, however deep.
fn files(dir: &Path) -> Vec<PathBuf> {
    let mut all = Vec::new();
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() { all.extend(files(&path)) } else { all.push(path) }
    }
    all
}

struct Ends {
    events: mpsc::Receiver<ReceiverEvent>,
    discovery: Discovery,
    target: Target,
    arrived: Arc<AtomicU64>,
    _receiving: airdrop::Receiving,
}

/// A receiver that saves to `scratch`/in, and a sender that has found it.
async fn ends(scratch: &Scratch, n: u8) -> Ends {
    let (net_a, addr_a, netif_a) = wirdrop::usernet::start([2, 0, 0, 0, n, 0x0a], 1450, true);
    let (net_b, addr_b, netif_b) = wirdrop::usernet::start([2, 0, 0, 0, n, 0x0b], 1450, true);
    let arrived = Arc::new(AtomicU64::new(0));
    tokio::spawn(wire(netif_a, netif_b, arrived.clone()));
    let a = Interface {
        index: 0,
        addr: addr_a,
        net: net_a,
    };
    let b = Interface {
        index: 0,
        addr: addr_b,
        net: net_b,
    };
    let (id_a, id_b) = (
        Identity::anonymous(&scratch.0.join("a")).unwrap(),
        Identity::anonymous(&scratch.0.join("b")).unwrap(),
    );
    let (receiving, events) = airdrop::receive(b, &id_b, &Profile::new("B", "0123456789ab"), scratch.0.join("in"))
        .await
        .unwrap();
    let mut discovery = Discovery::start(a, &id_a, &Profile::new("A", "486ac2a94ac6"), false).await.unwrap();
    let target = timeout(LONG, async {
        loop {
            if let Discovered::Found(target) = discovery.next().await.unwrap() {
                return target;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(target.name, "B");
    Ends {
        events,
        discovery,
        target,
        arrived,
        _receiving: receiving,
    }
}

/// Octets that don't compress, so that progress can be held against what the wire carried.
fn noise(len: usize) -> Vec<u8> {
    let mut x = 0x9e37_79b9_7f4a_7c15u64;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 32) as u8
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_accepted_file_arrives_and_progress_shows_only_what_arrived() {
    let scratch = Scratch::new("accepted");
    let mut ends = ends(&scratch, 1).await;
    let data = noise(12_000_000);
    let source = scratch.0.join("video.bin");
    std::fs::write(&source, &data).unwrap();

    let before = ends.arrived.load(Relaxed);
    let (progress, mut sent) = mpsc::unbounded_channel();
    let (sender, target, arrived) = (ends.discovery.sender(), ends.target.clone(), ends.arrived.clone());
    let send = tokio::spawn(async move { sender.send(&target, &Payload::Files(vec![source]), Some(progress)).await });
    let watch = tokio::spawn(async move {
        let (mut last, mut seen) = (0, 0);
        while let Some(event) = sent.recv().await {
            if let SendEvent::Progress(p) = event {
                let carried = arrived.load(Relaxed) - before;
                assert!(p.sent <= carried, "{} of {} said, {carried} carried", p.sent, p.total);
                assert!(p.sent >= last && p.sent <= p.total);
                (last, seen) = (p.sent, seen + 1);
                if p.sent == p.total {
                    break;
                }
            }
        }
        (last, seen)
    });

    let mut asked = false;
    let paths = timeout(LONG, async {
        loop {
            match ends.events.recv().await.unwrap() {
                ReceiverEvent::Request(request) => {
                    assert!(files(&scratch.0.join("in")).is_empty(), "written before the answer");
                    asked = true;
                    request.accept();
                }
                ReceiverEvent::Received { paths, .. } => return paths,
                ReceiverEvent::Failed { reason, .. } => panic!("{reason}"),
                _ => {}
            }
        }
    })
    .await
    .unwrap();
    assert!(asked);
    assert_eq!(paths.len(), 1);
    assert!(std::fs::read(&paths[0]).unwrap() == data, "the file arrived changed");
    assert_eq!(timeout(LONG, send).await.unwrap().unwrap().unwrap(), Outcome::Delivered);
    let (last, seen) = timeout(LONG, watch).await.unwrap().unwrap();
    assert!(last > 11_000_000 && seen > 5, "progress ended at {last} after {seen} reports");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_declined_file_leaves_nothing() {
    let scratch = Scratch::new("declined");
    let mut ends = ends(&scratch, 2).await;
    let source = scratch.0.join("photo.bin");
    std::fs::write(&source, noise(3_000_000)).unwrap();
    let (sender, target) = (ends.discovery.sender(), ends.target.clone());
    let send = tokio::spawn(async move { sender.send(&target, &Payload::Files(vec![source]), None).await });
    timeout(LONG, async {
        loop {
            if let ReceiverEvent::Request(request) = ends.events.recv().await.unwrap() {
                return request.decline();
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(timeout(LONG, send).await.unwrap().unwrap().unwrap(), Outcome::Declined);
    assert!(files(&scratch.0.join("in")).is_empty());
}
