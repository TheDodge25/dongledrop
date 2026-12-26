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

/// Joins the two stacks, moving `per_ms` packets each way per millisecond, and counts the octets
/// that reached `b`. One data packet in `lose_every` is lost on the way (0: none).
async fn wire(mut a: UserNetif, mut b: UserNetif, per_ms: usize, lose_every: u64, arrived: Arc<AtomicU64>) {
    let mut tick = tokio::time::interval(Duration::from_millis(1));
    let mut data = 0u64;
    loop {
        tick.tick().await;
        for _ in 0..per_ms {
            if let Some(p) = a.try_recv() {
                data += u64::from(p.data.len() > 1000);
                if lose_every == 0 || p.data.len() <= 1000 || !data.is_multiple_of(lose_every) {
                    arrived.fetch_add(p.data.len() as u64, Relaxed);
                    b.deliver(p);
                }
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
    wire: tokio::task::AbortHandle,
    receiving: airdrop::Receiving,
    /// The receiver's end, to start it again.
    b: Interface,
}

/// A receiver that saves to `scratch`/in, and a sender that has found it, over a [wire].
async fn ends(scratch: &Scratch, n: u8, per_ms: usize, lose_every: u64) -> Ends {
    let (net_a, addr_a, netif_a) = wirdrop::usernet::start([2, 0, 0, 0, n, 0x0a], 1450, true);
    let (net_b, addr_b, netif_b) = wirdrop::usernet::start([2, 0, 0, 0, n, 0x0b], 1450, true);
    let arrived = Arc::new(AtomicU64::new(0));
    let wire = tokio::spawn(wire(netif_a, netif_b, per_ms, lose_every, arrived.clone())).abort_handle();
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
    let (receiving, events) = airdrop::receive(b.clone(), &id_b, &Profile::new("B", "0123456789ab"), scratch.0.join("in"))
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
        wire,
        receiving,
        b,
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
    let mut ends = ends(&scratch, 1, PER_MS, 0).await;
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
    let mut ends = ends(&scratch, 2, PER_MS, 0).await;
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

/// An iPhone that was found refused the send's connection a moment later, and took the next one:
/// the send goes on trying for a while.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_receiver_that_refuses_at_first_still_gets_the_file() {
    let scratch = Scratch::new("refused");
    let ends = ends(&scratch, 5, PER_MS, 0).await;
    let port = ends.target.addr.port();
    drop((ends.receiving, ends.events));
    tokio::time::sleep(Duration::from_millis(200)).await;
    let refused = ends.discovery.sender();
    let source = scratch.0.join("photo.bin");
    std::fs::write(&source, noise(300_000)).unwrap();
    let target = ends.target.clone();
    let send = tokio::spawn(async move { refused.send(&target, &Payload::Files(vec![source]), None).await });
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(!send.is_finished(), "gave up: {:?}", send.await);

    let id = Identity::anonymous(&scratch.0.join("b")).unwrap();
    let (receiving, mut events) = airdrop::receive(ends.b, &id, &Profile::new("B", "0123456789ab"), scratch.0.join("in"))
        .await
        .unwrap();
    assert_eq!(receiving.addr().port(), port);
    timeout(LONG, async {
        loop {
            if let ReceiverEvent::Request(request) = events.recv().await.unwrap() {
                return request.accept();
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(timeout(LONG, send).await.unwrap().unwrap().unwrap(), Outcome::Delivered);
}

/// More than 4 GB: sizes past 32 bits, and TCP's sequence numbers start over on the way, with
/// losses to mend all along. It writes 10 GB and takes minutes:
/// `cargo test --release -p wirdrop --test transfer -- --ignored`.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "writes 10 GB"]
async fn a_file_of_more_than_4_gb_arrives() {
    use std::io::{Read, Write};
    const BLOCK: usize = 1 << 20;
    const BLOCKS: u64 = 4500;
    let scratch = Scratch::new("large");
    let mut ends = ends(&scratch, 3, 100, 2000).await;
    let source = scratch.0.join("film.bin");
    // The same noise in every block, but for its number: gzip looks back 32 KB, so it stays noise.
    let mut block = noise(BLOCK);
    {
        let mut out = std::fs::File::create(&source).unwrap();
        for n in 0..BLOCKS {
            block[..8].copy_from_slice(&n.to_le_bytes());
            out.write_all(&block).unwrap();
        }
    }
    let (sender, target) = (ends.discovery.sender(), ends.target.clone());
    let start = std::time::Instant::now();
    let send = tokio::spawn(async move { sender.send(&target, &Payload::Files(vec![source]), None).await });
    let paths = loop {
        match timeout(LONG, ends.events.recv()).await.expect("stalled").unwrap() {
            ReceiverEvent::Request(request) => request.accept(),
            ReceiverEvent::Received { paths, .. } => break paths,
            ReceiverEvent::Failed { reason, .. } => panic!("{reason}"),
            _ => {}
        }
    };
    let (gb, secs) = (BLOCKS as f64 * BLOCK as f64 / 1e9, start.elapsed().as_secs_f64());
    eprintln!("{gb:.2} GB in {secs:.0} s, {:.0} MB/s", gb * 1e3 / secs);
    assert_eq!(timeout(LONG, send).await.unwrap().unwrap().unwrap(), Outcome::Delivered);
    assert!(ends.arrived.load(Relaxed) > u64::from(u32::MAX), "it was compressed");
    let mut saved = std::fs::File::open(&paths[0]).unwrap();
    assert_eq!(saved.metadata().unwrap().len(), BLOCKS * BLOCK as u64);
    let mut got = vec![0; BLOCK];
    for n in 0..BLOCKS {
        saved.read_exact(&mut got).unwrap();
        block[..8].copy_from_slice(&n.to_le_bytes());
        assert!(got == block, "block {n} arrived changed");
    }
}

/// The adapter is pulled out, or the person cancels, in the middle of an upload.
#[test]
fn a_send_cut_short_lets_the_process_end() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let scratch = Scratch::new("cut");
    let source = scratch.0.join("film.bin");
    std::fs::write(&source, noise(40_000_000)).unwrap();
    rt.block_on(async {
        let mut ends = ends(&scratch, 4, PER_MS, 0).await;
        let payload = Payload::Files(vec![source]);
        let (progress, mut sent) = mpsc::unbounded_channel();
        let send = ends.discovery.send(&ends.target, &payload, Some(progress));
        tokio::pin!(send);
        loop {
            tokio::select! {
                r = &mut send => panic!("over already: {r:?}"),
                event = ends.events.recv() => if let Some(ReceiverEvent::Request(request)) = event { request.accept() },
                event = sent.recv() => if let Some(SendEvent::Progress(p)) = event && p.sent > 5_000_000 { break },
            }
        }
        // The link goes first, as when the program ends.
        ends.wire.abort();
        tokio::time::sleep(Duration::from_millis(300)).await;
    });
    let start = std::time::Instant::now();
    drop(rt);
    assert!(start.elapsed() < Duration::from_secs(1), "took {:?} to end", start.elapsed());
}
