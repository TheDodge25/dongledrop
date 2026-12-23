//! What anyone in radio range can send: frames cut short, changed at random or made up. The node
//! must take them all without a panic, and keep no more peers than it says.

use owly_awdl::channel::SLOTS;
use owly_awdl::election::Election;
use owly_awdl::frame::{self, subtype};
use owly_awdl::tlv::{self, HtCapabilities, Own};
use owly_awdl::{Channel, Config, Input, MAX_PEERS, MacAddr, Node, Presence, RadioConstraints, Sequence, Time};

const US: MacAddr = MacAddr([0x02, 0, 0, 0, 0, 0x01]);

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
        for _ in 0..1 + self.below(6) {
            let at = self.below(b.len());
            match self.below(7) {
                0 => b.truncate(at),
                1 if !b.is_empty() => b[at] ^= 1 << self.below(8),
                2 if !b.is_empty() => b[at] = [0, 0xff, 0x7f, 0x80, 1][self.below(5)],
                3 if !b.is_empty() => b[at] = self.next() as u8,
                4 => b.insert(at, self.next() as u8),
                5 => {
                    let end = (at + self.below(40)).min(b.len());
                    let part = b[at..end].to_vec();
                    b.splice(at..at, part);
                }
                _ => {
                    let end = (at + self.below(20)).min(b.len());
                    b.drain(at..end);
                }
            }
        }
    }
}

fn node() -> Node {
    let radio = RadioConstraints { channel: Channel(149), presence: Presence::Fixed };
    Node::new(Config::new(US, "test", radio), Time(10_000_000))
}

/// An action frame as an Apple device sends it.
fn action(mac: MacAddr, kind: u8) -> Vec<u8> {
    let mut e = Election::own(mac);
    e.self_metric = 600;
    e.master_metric = 600;
    let sequence = Sequence::fixed(Channel(149));
    assert_eq!(sequence.slots.len(), SLOTS);
    let own = Own {
        addr: mac,
        name: "iPhone",
        devclass: tlv::devclass::IOS,
        channel: 149,
        master_channel: Channel(149),
        next_tu: 16,
        aw_counter: 4,
        psf_interval_tu: 110,
        sequence: &sequence,
        election: &e,
        ht: Some(HtCapabilities::ONE_STREAM),
        vht: None,
        country: *b"X0",
        infra_channel: None,
        ext_flags: 0,
    };
    frame::action_frame(mac, 1, kind, 0, |out| tlv::put_all(out, &own, kind == subtype::MIF))
}

#[test]
fn changed_frames_do_no_harm() {
    let mut rng = Rng(0x5eed_0001);
    let mut node = node();
    let mac = MacAddr([0x86, 0x08, 0x04, 0x8a, 0x2b, 0xf4]);
    let mut data = action(mac, subtype::MIF)[..24].to_vec();
    data[0] = 0x88;
    data.extend([0, 0, 0xaa, 0xaa, 3, 0, 0x17, 0xf2, 8, 0, 3, 4, 0, 0, 0, 0, 0x86, 0xdd, 0x60]);
    data.extend([0; 60]);
    let mut block_ack = action(mac, subtype::MIF)[..24].to_vec();
    block_ack.extend([3, 0, 1, 2, 16, 0, 0, 0, 0]);
    let seeds = [action(mac, subtype::MIF), action(mac, subtype::PSF), data, block_ack];
    let mut now = 10_000_000;
    let mut understood = 0;
    for n in 0..150_000 {
        let mut b = seeds[n % seeds.len()].clone();
        rng.mutate(&mut b);
        if n % 3 == 0 && b.len() >= 10 {
            b[4..10].copy_from_slice(&US.0);
        }
        understood += usize::from(frame::parse(&b).is_ok());
        now += rng.next() % 3_000;
        let input = Input::Frame { rx_time: Time(now), rssi: Some(-40), bytes: &b };
        node.handle(input).for_each(drop);
    }
    assert!(understood > 10_000, "only {understood} frames got through");
}

#[test]
fn made_up_peers_do_not_fill_the_memory() {
    let mut node = node();
    for n in 0..5_000u32 {
        let [_, a, b, c] = n.to_be_bytes();
        let f = action(MacAddr([0x86, 0, 0, a, b, c]), subtype::MIF);
        let input = Input::Frame { rx_time: Time(10_000_000 + n as u64), rssi: Some(-40), bytes: &f };
        node.handle(input).for_each(drop);
    }
    let peers = node.peers().count();
    assert!(peers > 100 && peers <= MAX_PEERS, "{peers} peers");
}
