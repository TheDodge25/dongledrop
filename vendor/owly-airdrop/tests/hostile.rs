//! What anyone nearby can send: requests, archives and mDNS messages cut short, changed at random
//! or made to do harm. Everything must be taken without a panic, nothing may be written outside
//! the folder for received files, and nothing without an accepted request.

mod harness;

use std::collections::HashSet;
use std::io::Write;
use std::sync::Arc;

use harness::{b64, vectors};
use owly_airdrop::proto::archive::Unpacked;
use owly_airdrop::proto::archive::Unpacker;
use owly_airdrop::proto::archive::compress::Compressor;
use owly_airdrop::proto::archive::extract::{Allowed, Limits, RelPath, Rules};
use owly_airdrop::proto::receiver::{Config, Connection, Event};
use owly_airdrop::proto::{mdns, plist};

/// xorshift64: the same input every run, so a failure comes back.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }

    /// `b` with a few octets changed, cut out, repeated or added.
    fn mutate(&mut self, b: &mut Vec<u8>) {
        for _ in 0..1 + self.below(5) {
            let at = self.below(b.len());
            match self.below(8) {
                0 => b.truncate(at),
                1 | 2 if !b.is_empty() => b[at] ^= 1 << self.below(8),
                3 if !b.is_empty() => b[at] = [0, 0xff, 0x7f, 0x80, b'/', b'.'][self.below(6)],
                4 if !b.is_empty() => b[at] = self.next() as u8,
                5 => b.insert(at, self.next() as u8),
                6 => {
                    let end = (at + self.below(60)).min(b.len());
                    let part = b[at..end].to_vec();
                    b.splice(at..at, part);
                }
                _ => {
                    let end = (at + self.below(30)).min(b.len());
                    b.drain(at..end);
                }
            }
        }
    }
}

/// A path the receiver may write to: inside the folder, and a name that reads as what it is.
fn safe(p: &RelPath) {
    assert!(!p.components().is_empty());
    for c in p.components() {
        assert!(!c.is_empty() && c != "." && c != "..", "{c:?}");
        assert!(!c.contains(['/', '\\', '\0', '\n', '\r', '\u{202e}']), "{c:?}");
    }
}

/// Runs `input` through a connection, in pieces, as the driver would. Returns whether an upload
/// completed. `accept`: what the person answers.
fn serve(rng: &mut Rng, config: &Arc<Config>, input: &[u8], accept: bool) -> bool {
    let mut conn = Connection::new(config.clone());
    let (mut complete, mut accepted, mut data) = (false, false, 0u64);
    let mut rest = input;
    let mut eof = false;
    // Every round takes input or ends: more than this and it hangs.
    for _ in 0..input.len() + 100 {
        while let Some(event) = conn.poll() {
            match event {
                Event::Ask(_) => {
                    accepted = accept;
                    if accept { conn.accept() } else { conn.decline() }
                }
                Event::UploadStarted { .. } => assert!(accepted, "an upload nobody accepted"),
                Event::CreateDir(p) | Event::CreateFile(p) => {
                    assert!(accepted);
                    safe(&p);
                }
                Event::Data(d) => {
                    assert!(accepted);
                    data += d.len() as u64;
                    assert!(data <= config.limits.extract.max_total, "more than the limit");
                }
                Event::UploadComplete => {
                    complete = true;
                    conn.finish_upload(Ok(()));
                }
                Event::Urls(_) => assert!(accepted),
                Event::Close => return complete,
                _ => {}
            }
        }
        if rest.is_empty() {
            if eof {
                return complete;
            }
            eof = true;
            conn.receive_eof();
            continue;
        }
        let n = 1 + rng.below(rest.len().min(4096));
        conn.receive(&rest[..n]);
        rest = &rest[n..];
    }
    panic!("the connection never ended");
}

#[test]
fn changed_requests_do_no_harm() {
    let v = vectors();
    let mut seeds: Vec<Vec<u8>> = Vec::new();
    for group in ["discover", "ask"] {
        for r in v[group].as_array().unwrap() {
            seeds.push(b64(&r["request_b64"]));
        }
    }
    for up in v["upload"].as_array().unwrap() {
        let ask = v["ask"].as_array().unwrap().iter().find(|a| a["name"] == up["after_ask"]).unwrap();
        let mut both = b64(&ask["request_b64"]);
        both.extend(b64(&up["request_b64"]));
        seeds.push(both);
    }
    let mut config = Config::new("Phone");
    config.allow_dvzip_archive_boundary = true;
    config.limits.extract.max_total = 1 << 20;
    let config = Arc::new(config);
    let mut rng = Rng(0x5eed_0002);
    let whole = seeds.iter().filter(|s| serve(&mut rng, &config, s, true)).count();
    assert!(whole >= 2, "only {whole} of the unchanged uploads went through");
    for s in &seeds {
        assert!(!serve(&mut rng, &config, s, false), "an upload went through after a decline");
    }
    for n in 0..60_000 {
        let mut b = seeds[n % seeds.len()].clone();
        rng.mutate(&mut b);
        serve(&mut rng, &config, &b, n % 5 != 0);
    }
}

/// An old-style (odc) cpio entry.
fn odc(name: &str, mode: u32, nlink: u32, claimed: u64, data: &[u8]) -> Vec<u8> {
    let mut e = format!(
        "070707{:06o}{:06o}{mode:06o}{:06o}{:06o}{nlink:06o}{:06o}{:011o}{:06o}{claimed:011o}",
        1, 1, 0, 0, 0, 0, name.len() + 1
    )
    .into_bytes();
    e.extend(name.as_bytes());
    e.push(0);
    e.extend(data);
    e
}

fn gzip(b: &[u8]) -> Vec<u8> {
    let mut z = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    z.write_all(b).unwrap();
    z.finish().unwrap()
}

/// What unpacking `archive` would write, for a request that offered `offered`, and whether it was
/// all taken. At most `max_total` octets.
fn unpack(archive: &[u8], offered: &[(&str, bool)], max_total: u64) -> (Vec<String>, u64, bool) {
    let limits = Limits { max_total, ..Limits::default() };
    let allowed = offered
        .iter()
        .map(|&(p, is_directory)| Allowed { path: RelPath::parse(p).unwrap(), is_directory })
        .collect();
    let mut u = Unpacker::new(Compressor::Gzip, Rules::new(allowed, limits), &limits, 1 << 20);
    let (mut names, mut octets, mut rest) = (Vec::new(), 0, archive);
    loop {
        match u.next(rest) {
            Err(_) => return (names, octets, false),
            Ok((n, step)) => {
                rest = &rest[n..];
                match step {
                    None => return (names, octets, false),
                    Some(Unpacked::Complete) => return (names, octets, true),
                    Some(Unpacked::Dir(p) | Unpacked::File(p)) => {
                        safe(&p);
                        names.push(p.to_string());
                    }
                    Some(Unpacked::Data(d)) => octets += d.len() as u64,
                    Some(Unpacked::EndFile) => {}
                }
            }
        }
    }
}

const FILE: u32 = 0o100644;

#[test]
fn an_archive_cannot_write_elsewhere() {
    let end = odc("TRAILER!!!", 0, 1, 0, b"");
    let archive = |e: Vec<u8>| gzip(&[e, end.clone()].concat());
    let offered = [("a.jpg", false), ("album", true)];
    let good = archive([odc("./a.jpg", FILE, 1, 2, b"hi"), odc("./album", 0o040755, 2, 0, b"")].concat());
    assert_eq!(unpack(&good, &offered, 1 << 20), (vec!["a.jpg".into(), "album".into()], 2, true));
    for name in [
        "../a.jpg",
        "/data/data/app/files/key",
        "album/../../key",
        "album/..",
        "album/./x",
        "./../a.jpg",
        "album//x",
        "album/a\\..\\b",
        "b.jpg",
        "album2/x",
        "a.jpg/x",
        "album/x\u{202e}gpj.apk",
        "album/x\nreceived 1: 1 file(s)",
    ] {
        let (names, octets, all) = unpack(&archive(odc(name, FILE, 1, 2, b"hi")), &offered, 1 << 20);
        assert!(!all && names.is_empty() && octets == 0, "{name:?} wrote {names:?}");
    }
    // Links and devices, which would lead a later entry elsewhere.
    for mode in [0o120777, 0o020666, 0o060660, 0o010644, 0o140755] {
        let (names, ..) = unpack(&archive(odc("album/x", mode, 1, 2, b"hi")), &offered, 1 << 20);
        assert!(names.is_empty(), "mode {mode:o}");
    }
    let (names, ..) = unpack(&archive(odc("album/x", FILE, 2, 2, b"hi")), &offered, 1 << 20);
    assert!(names.is_empty(), "a hard link");
}

#[test]
fn an_archive_cannot_fill_the_storage() {
    // 64 MB of zeros in 64 KB, and an entry that claims more than the limit.
    let bomb = gzip(&[odc("a.jpg", FILE, 1, 64 << 20, &vec![0; 64 << 20]), odc("TRAILER!!!", 0, 1, 0, b"")].concat());
    assert!(bomb.len() < 1 << 20);
    let (_, octets, all) = unpack(&bomb, &[("a.jpg", false)], 1 << 20);
    assert!(!all && octets <= 1 << 20, "{octets} octets");
    // Many small files instead of a large one.
    let mut many = Vec::new();
    for n in 0..5_000 {
        many.extend(odc(&format!("album/{n}"), FILE, 1, 0, b""));
    }
    let (names, _, all) = unpack(&gzip(&many), &[("album", true)], 1 << 20);
    assert!(!all && names.len() <= Limits::default().max_entries as usize);
}

#[test]
fn changed_archives_do_no_harm() {
    let mut rng = Rng(0x5eed_0003);
    let offered = [("a.jpg", false), ("album", true)];
    let seed = [
        odc(".", 0o040755, 2, 0, b""),
        odc("./a.jpg", FILE, 1, 40, &[7; 40]),
        odc("./album", 0o040755, 2, 0, b""),
        odc("./album/b.txt", FILE, 1, 5, b"hello"),
        odc("TRAILER!!!", 0, 1, 0, b""),
    ]
    .concat();
    assert!(unpack(&gzip(&seed), &offered, 1 << 20).2);
    let mut seen = HashSet::new();
    for _ in 0..30_000 {
        let mut b = seed.clone();
        rng.mutate(&mut b);
        seen.extend(unpack(&gzip(&b), &offered, 1 << 20).0);
    }
    assert!(seen.len() > 20, "the changes hardly reached the names: {seen:?}");
}

#[test]
fn changed_mdns_and_plists_do_no_harm() {
    let mut rng = Rng(0x5eed_0004);
    let question = {
        // _airdrop._tcp.local PTR, then a name that points back at it.
        let mut m = vec![0, 0, 0x84, 0, 0, 1, 0, 1, 0, 0, 0, 0];
        m.extend(b"\x08_airdrop\x04_tcp\x05local\x00\x00\x0c\x00\x01");
        m.extend(b"\xc0\x0c\x00\x0c\x00\x01\x00\x00\x00\x78\x00\x0f\x0cabcdefabcdef\xc0\x0c");
        m
    };
    assert!(mdns::Message::decode(&question).is_ok());
    let body = b64(&vectors()["ask"][0]["body_b64"]);
    assert!(plist::from_bytes(&body, &plist::Limits::default()).is_ok());
    for _ in 0..100_000 {
        let mut b = question.clone();
        rng.mutate(&mut b);
        let _ = mdns::Message::decode(&b);
        let mut b = body.clone();
        rng.mutate(&mut b);
        let _ = plist::from_bytes(&b, &plist::Limits::default());
    }
}
