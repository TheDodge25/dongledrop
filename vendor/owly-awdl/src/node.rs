//! [`Node`]: an AWDL node as a state machine driven by explicit time.
//!
//! It runs what legacy's daemon ran on its event loop: a
//! PSF every 110 TU and a MIF in the middle of every slot, the peer table
//! swept and the election run every second, the channel sequence derived
//! from the sync master's, and data sent only in the slots a peer shares
//! with us, clear of the slot edges. Beyond legacy it holds a peer's TCP SYN
//! until the peer is valid, and sends each valid peer an ICMPv6 echo now
//! and then.

use alloc::collections::{BTreeMap, BTreeSet, VecDeque};
use alloc::string::String;
use alloc::vec::Vec;

use crate::channel::{Channel, SLOTS, Sequence};
use crate::election::{Election, Ranking};
use crate::frame::{self, Frame, Received};
use crate::ip::Ipv6Packet;
use crate::peer::{Peer, PeerInfo};
use crate::rate::TxRate;
use crate::sync::{Clock, MULTICAST_GUARD_US, SLOT_US, UNICAST_GUARD_US};
use crate::tlv::{self, Advert, HtCapabilities, Own};
use crate::{MacAddr, TU, Time};

/// What a node is given.
#[derive(Debug)]
pub enum Input<'a> {
    /// A frame the radio received at `rx_time`, from its 802.11 MAC header
    /// on, without FCS, with its signal strength if the radio reports it.
    Frame {
        rx_time: Time,
        rssi: Option<i8>,
        bytes: &'a [u8],
    },
    /// A timestamped radio frame processed later, e.g. after USB buffering.
    /// Synchronization uses reception time; scheduling uses the current time.
    FrameAt {
        now: Time,
        rx_time: Time,
        rssi: Option<i8>,
        bytes: &'a [u8],
    },
    /// The timer the node last asked for expired; or just the time now.
    Timer(Time),
    /// A packet the IP stack wants sent.
    Outbound { now: Time, packet: Ipv6Packet },
}

/// What a node asks of its host, in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Send `frame` now. `at` is the time the node decided to, from the
    /// input it was handling.
    Transmit { at: Time, frame: Frame },
    /// Call back with [`Input::Timer`] at this time, replacing any timer
    /// asked for before. Every input's actions end with one.
    ArmTimer(Time),
    /// A peer turned valid: give it a neighbour entry (NET-2), before the
    /// packets that follow.
    PeerUp(PeerInfo),
    /// A valid peer went quiet and was dropped.
    PeerDown(MacAddr),
    /// Hand this packet to the IP stack.
    Deliver(Ipv6Packet),
    /// Move the radio to this channel, after the frames handed to it so far: one of
    /// [Config::follow], its own channel again, or a new own channel in another 80 MHz
    /// ([Config::roam]), which takes a full channel switch.
    Tune(Channel),
}

/// How a radio is present on AWDL: the one channel it stays on, and how.
/// Neither presence hops; a
/// radio that does would bring a third.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RadioConstraints {
    pub channel: Channel,
    pub presence: Presence,
}

/// How the radio's channel relates to the slots it advertises.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Presence {
    /// The radio stays on `channel`, which it shares with something else
    /// (an AP), and advertises the master's slots on it and no others
    /// (AWDL-12). It ranks masters by counter first, as legacy did in shared
    /// mode.
    Share,
    /// The radio stays on `channel` and has it to itself: it advertises it
    /// in every slot (AWDL-12), sends multicast in any slot and unicast in
    /// every slot a peer is there. It ranks masters by metric first, as Apple
    /// devices do (AWDL-9), so it can impose its schedule.
    Fixed,
}

impl Presence {
    /// How a radio present this way ranks masters.
    pub const fn ranking(self) -> Ranking {
        match self {
            Presence::Share => Ranking::CounterFirst,
            Presence::Fixed => Ranking::MetricFirst,
        }
    }
}

/// A node's settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// The AWDL address (AWDL-2).
    pub addr: MacAddr,
    /// The host name for the ARPA TLV.
    pub name: String,
    pub radio: RadioConstraints,
    /// The data rate towards peers that receive it (see [`TxRate::for_peer`]).
    pub rate: TxRate,
    /// Send unicast data once, without waiting for an ACK. On by default
    /// for [`Presence::Fixed`], as legacy sent on every fixed radio (patch
    /// `owl-05`): a peer visits our channel for a slot or two, and a frame
    /// the hardware retries past the visit (15 times over 75-140 ms on an
    /// AX201) holds up every frame behind it. Lost, it costs a TCP
    /// retransmission instead.
    pub no_ack: bool,
    /// Accept a peer's Block Ack session (AWDL-15).
    pub accept_addba: bool,
    /// Largest Block Ack window we grant (1-64).
    pub addba_window: u16,
    /// Set "A-MSDU supported" in our ADDBA response.
    pub addba_amsdu: bool,
    /// Send unicast packets to one peer as A-MSDUs, up to the peer's limit.
    pub amsdu: bool,
    /// The largest frame the radio takes, MAC header included.
    pub max_frame: usize,
    /// Peers heard more weakly than this, in dBm, aren't taken on; known
    /// ones are kept down to 5 dB below. `None` takes any.
    pub rssi_threshold: Option<i8>,
    /// Send each valid peer an ICMPv6 echo every few seconds.
    pub neighbour_echo: bool,
    /// Most peers tracked: [`MAX_PEERS`] by default.
    pub max_peers: usize,
    /// The VHT Capabilities element body to advertise (802.11 container TLV). Apple peers
    /// send one on 5 GHz; without it an iPhone won't exchange data with us there.
    pub vht_caps: Option<[u8; 12]>,
    /// What the MIFs' HT Capabilities TLV announces. With one stream here, an iPad on channel 6
    /// sent to us at MCS 7 at most.
    pub ht: HtCapabilities,
    /// Country code in the Data Path State TLV. Legacy sent "X0".
    pub country: [u8; 2],
    /// Infrastructure channel announced in Data Path State (None: no infrastructure).
    pub infra_channel: Option<u8>,
    /// Data Path State extension flags ([crate::tlv::ext_flag]).
    pub ext_flags: u16,
    /// Ask Apple peers for a Block Ack session on TID 0 for what we send them, and send them all
    /// unicast as QoS data. For radios that aggregate and take the Block Ack in hardware (usbfwd
    /// with USBFWD_TX_BA).
    pub tx_addba: bool,
    /// Channels a [Presence::Fixed] radio can also move to between two slots, quickly: those
    /// sharing its own channel's 80 MHz, where only the primary channel changes. While TCP flows
    /// with a peer, the node spends the slots that peer spends on one of these there too, and
    /// announces them. An iPhone on a Wi-Fi network on channel 161 spends half its slots there,
    /// away from our 149, and data with it moved at a third of the speed. Empty: never moves.
    pub follow: Vec<Channel>,
    /// 80 MHz channels, each as its primary channels (36, 40, 44, 48), that a [Presence::Fixed]
    /// radio may move its own channel to. When the peer sending to us spends more of its slots
    /// in another of them than in ours, while a bulk transfer runs with it, the node moves
    /// there: its own channel becomes the peer's most used primary channel there, and
    /// [Config::follow] (if set) the others. [ROAM_TRANSFER_IDLE_US] after the transfer's last
    /// bulk segment it goes back to the channel it started on.
    /// An iPad on a Wi-Fi network on 44 spent 5 of its 16 slots on our 149 and 10 on 44 and
    /// 48: 50 MB came at 1.6 MB/s on 149 and 12.9 MB/s on 44. Empty: never moves.
    pub roam: Vec<Vec<Channel>>,
    /// Non-zero: [Config::follow] covers the channels of [Config::roam]'s other 80 MHz too, for a
    /// radio that moves there in about this long (µs), and unicast keeps this far from the start
    /// of a slot the radio moved to from another 80 MHz. An iPad on a Wi-Fi network on 44 spent
    /// up to 5 of its 16 slots on 149 while we sent to it, slots a radio that takes 90 ms to
    /// move between the two (longer than a slot) loses, and loses the frames it sends into them.
    pub far_hop_us: u64,
    /// With [Config::roam], for a [Presence::Fixed] radio that moves between two 80 MHz well within
    /// a slot: slots, each with a channel, to spend there if it's in another 80 MHz than our own,
    /// while no transfer runs. Not every Apple device uses both 44 and 149: an iPhone was seen with
    /// 44 only, `[44, 44, 44, 0, 0, 0, 0, 0, 6, 44, 44, 0, 0, 0, 0, 0]`, which a radio staying on
    /// 149 never hears, and others have 149 in the same slots. Channel 6 works too, as a
    /// block of its own in [Config::roam]. Multicast goes out on each of the channels, and a peer
    /// that sends to us with no slot in our 80 MHz moves our own channel to its.
    /// Empty: always on our own channel.
    pub visit: Vec<(usize, Channel)>,
}

impl Config {
    /// Legacy's defaults.
    pub fn new(addr: MacAddr, name: &str, radio: RadioConstraints) -> Config {
        let no_ack = radio.presence == Presence::Fixed;
        Config {
            addr,
            name: name.into(),
            radio,
            rate: TxRate::BASIC,
            no_ack,
            accept_addba: false,
            addba_window: 64,
            addba_amsdu: false,
            amsdu: false,
            max_frame: 2304,
            rssi_threshold: Some(-65),
            neighbour_echo: true,
            max_peers: MAX_PEERS,
            vht_caps: None,
            ht: HtCapabilities::ONE_STREAM,
            country: *b"X0",
            infra_channel: None,
            ext_flags: 0,
            tx_addba: false,
            follow: Vec::new(),
            roam: Vec::new(),
            far_hop_us: 0,
            visit: Vec::new(),
        }
    }
}

/// Counters, for diagnostics.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Stats {
    pub rx_action: u64,
    pub rx_data: u64,
    pub rx_malformed: u64,
    pub tx_action: u64,
    pub tx_unicast: u64,
    pub tx_multicast: u64,
    pub tx_amsdu: u64,
    pub delivered: u64,
    pub dropped_no_peer: u64,
    pub dropped_queue_full: u64,
    pub dropped_expired: u64,
    pub syn_held: u64,
    pub syn_released: u64,
    pub no_overlap: u64,
    pub peers_evicted: u64,
    pub addba_requests: u64,
    pub addba_up: u64,
    pub addba_refused: u64,
    /// Times the radio was moved to another channel ([Action::Tune]).
    pub tunes: u64,
    /// Times our own channel moved to another 80 MHz ([Config::roam]).
    pub roams: u64,
    /// Action frames ignored for coming in below the RSSI threshold, and the last such sender.
    pub rx_too_weak: u64,
    pub last_too_weak: Option<(MacAddr, i8)>,
}

/// Announced in the Version TLV: macOS, as legacy announced.
const DEVCLASS: u8 = tlv::devclass::MACOS;
/// PSFs every 110 TU (§3.2).
const PSF_INTERVAL_TU: u16 = 110;
/// Peers unheard for this long are dropped: 5 s, as legacy patch `owl-07`
/// raised it from 2, since a busy iPhone can miss several of our slots in a
/// row.
const PEER_TIMEOUT_US: u64 = 5_000_000;
/// Our Block Ack request goes again if unanswered after ADDBA_RETRY_US, up to ADDBA_TRIES times;
/// a peer that refuses or never answers is asked again after ADDBA_BACKOFF_US, or after only
/// ADDBA_AGAIN_US if it has agreed before. A peer that misses a lot can end a session in the middle
/// of a transfer and not answer for a while: waiting the full minute then, each frame went out on
/// its own, at 5 to 6 MB/s and not 12.
const ADDBA_RETRY_US: u64 = 1_000_000;
const ADDBA_TRIES: u8 = 3;
const ADDBA_BACKOFF_US: u64 = 60_000_000;
const ADDBA_AGAIN_US: u64 = 1_000_000;
/// A Block Ack session is asked for when a packet at least this long goes to the peer: a bulk
/// transfer. Peers end idle sessions after a few seconds; small packets don't renew them.
const ADDBA_BULK: usize = 1000;
/// How often the peer table is swept and the election run.
const TICK_US: u64 = 1_000_000;
/// How often each valid peer gets an ICMPv6 echo.
const ECHO_US: u64 = 3_000_000;
/// The echoes' identifier and payload.
const ECHO_ID: u16 = 0x4f77;
const ECHO_PAYLOAD: &[u8] = b"owly";
/// How far [Config::visit]'s slots move each time round while nobody is heard. Apple devices are on
/// a 5 GHz channel in two runs of slots, 2 and 3 long when idle: with 5, one is met within 5 rounds
/// wherever its schedule is, 2 on average; with 1, it could take 7.
const VISIT_STEP: usize = 5;
/// [Config::visit] pauses once a TCP run with a peer has this many full-size segments, a small
/// photo's worth (a /Discover has 3 to 6), until none came for [VISIT_HOLD_US]: longer than TCP
/// waits to send a lost one again.
const VISIT_BULK: u32 = 12;
const VISIT_HOLD_US: u64 = 3_000_000;
/// Packets waiting longer than this for their slot are dropped.
const PACKET_EXPIRY_US: u64 = 2_000_000;
/// A held SYN waits this long for its peer to turn valid.
const SYN_HOLD_US: u64 = 2_000_000;
/// TCP segments this long or longer (IPv6 packet bytes) are a bulk transfer's, while they come or
/// go at most BULK_GAP_US apart; a run of FOLLOW_BULK of them (about 90 KB) is a transfer worth
/// following a peer's slots for ([Config::follow]). The /Discover handshake every nearby iPhone
/// answers has a handful: counting any TCP, an iPhone on a Wi-Fi on 153 that was only being
/// discovered was followed while the one sending to us stayed on 149.
const BULK_SEGMENT: usize = 1000;
const BULK_GAP_US: u64 = 1_000_000;
const FOLLOW_BULK: u32 = 64;
/// A peer is followed until this long after its last bulk segment; another in a bulk transfer
/// takes its place once it's been quiet FOLLOW_KEEP_US.
const FOLLOW_IDLE_US: u64 = 1_500_000;
const FOLLOW_KEEP_US: u64 = 300_000;
/// How often whom to follow, and where, is looked at again.
const FOLLOW_CHECK_US: u64 = 50_000;
/// [Config::roam]: how often where to be is looked at again; the least time between two moves,
/// each of which costs the radio about a tenth of a second; and how long after a peer last sent
/// to us the node still stays where that peer is.
const ROAM_CHECK_US: u64 = 250_000;
const ROAM_DWELL_US: u64 = 5_000_000;
/// The same between primary channels of one 80 MHz, a move that costs the radio about 1 ms.
const ROAM_DWELL_NEAR_US: u64 = 1_000_000;
pub const ROAM_IDLE_US: u64 = 20_000_000;
/// [Config::roam]: how long after a transfer's last bulk segment our own channel stays in the
/// peer's 80 MHz before going back where it started.
pub const ROAM_TRANSFER_IDLE_US: u64 = 8_000_000;
/// Unicast packets waiting for their peer's slot at most. Beyond it the
/// oldest is dropped, so a host should stop handing in packets while
/// [`Node::backlog`] is this long, as legacy stopped reading `awdl0`.
pub const UNICAST_QUEUE: usize = 128;
/// Multicast packets waiting at most, as many as legacy kept.
const MULTICAST_QUEUE: usize = 16;
const HELD_SYNS: usize = 128;
/// Most peers tracked by default. A new one beyond this takes the place of
/// the peer heard from longest ago, so spoofed peers can't lock a real one
/// out: a real peer is heard every few hundred milliseconds, and keeping
/// hundreds of fakes fresher than that takes more airtime than the channel
/// has (SEC-11).
pub const MAX_PEERS: usize = 512;
/// Frames sent for one input at most; the rest follow half a millisecond
/// later, so the host's queue isn't flooded.
const BURST: usize = 64;
const BURST_PAUSE_US: u64 = 500;
/// The most packets in one A-MSDU.
const AMSDU_PACKETS: usize = 8;
/// What a peer that announces no HT capabilities is assumed to take.
const AMSDU_DEFAULT_MAX: usize = 3839;

struct Queued {
    packet: Ipv6Packet,
    at: Time,
}

/// A TCP segment (no IPv6 extension headers before it, as AirDrop's never have).
fn is_tcp(p: &Ipv6Packet) -> bool {
    p.data.get(6) == Some(&6)
}

/// [Config::roam]: where to move our own channel `home` to, given the sequence of the peer that
/// sends to us: the primary channel of `blocks` where it spends the most slots, if that is more
/// than it spends on ours. None: stay. A slot on 2.4 GHz counts for a sixth of one on 5 GHz, by what
/// it carries: at most 144 Mbit/s in 20 MHz, against 867 in 80 MHz (two streams).
///
/// The primary channel, not only its 80 MHz: unicast waits for a slot where both are on the same
/// channel ([Node::same_channel]), so on 48 while an iPad spends its 36-48 slots on 44 we could
/// send it nothing at all (an AirDrop accept never came).
fn roam_target(blocks: &[Vec<Channel>], home: Channel, theirs: &Sequence) -> Option<Channel> {
    let slots_on = |c: Channel| theirs.count(c.0) * if c.0 <= 14 { 1 } else { 6 };
    // The first of the most used, so ties go to the lower channel.
    let to = blocks.iter().flatten().copied().rev().max_by_key(|&c| slots_on(c))?;
    (slots_on(to) > slots_on(home)).then_some(to)
}

/// Whether two channels share one of `blocks`' 80 MHz.
fn same_block(blocks: &[Vec<Channel>], a: Channel, b: Channel) -> bool {
    blocks.iter().any(|blk| blk.contains(&a) && blk.contains(&b))
}

/// Whether something, however small, is on its way to or from `peer` ([VISIT_BULK]).
fn moving(peer: &Peer, now: Time) -> bool {
    peer.moving.is_some_and(|t| now.since(t) < VISIT_HOLD_US)
}

/// Counts a packet to or from `peer` toward its bulk transfer, if it's a full-size TCP segment.
fn note_bulk(peer: &mut Peer, packet: &Ipv6Packet, now: Time) {
    if !is_tcp(packet) || packet.data.len() < BULK_SEGMENT {
        return;
    }
    peer.bulk = Some(match peer.bulk {
        Some((t, n)) if now.since(t) <= BULK_GAP_US => (now, n.saturating_add(1)),
        _ => (now, 1),
    });
    if peer.bulk.is_some_and(|(_, n)| n >= VISIT_BULK) || moving(peer, now) {
        peer.moving = Some(now);
    }
}

/// An AWDL node.
pub struct Node {
    cfg: Config,
    clock: Clock,
    election: Election,
    sequence: Sequence,
    peers: BTreeMap<MacAddr, Peer>,
    unicast: VecDeque<Queued>,
    multicast: VecDeque<Queued>,
    /// A copy of each for every other 80 MHz that [Config::visit] spends slots in, with the channel.
    multicast_away: VecDeque<(Channel, Queued)>,
    /// A transfer runs with a peer that has slots in our own 80 MHz: no [Config::visit].
    busy: bool,
    held: VecDeque<Queued>,
    seq: u16,
    awdl_seq: u16,
    echo_seq: u16,
    next_psf: Time,
    next_mif: Time,
    next_tick: Time,
    next_echo: Time,
    /// Set when a burst was cut short.
    resume: Option<Time>,
    /// The sync master and its channel, while its sequence has no slot on
    /// ours (a shared radio).
    no_overlap: Option<(MacAddr, u8)>,
    stats: Stats,
    /// Our Block Ack sessions toward peers (Config::tx_addba).
    ba_tx: BTreeMap<MacAddr, BaTx>,
    /// The peers that have agreed to one.
    ba_agreed: BTreeSet<MacAddr>,
    ba_token: u8,
    /// The peer whose slots on [Config::follow] channels we spend with it, and the sequence we
    /// announce meanwhile.
    follow: Option<(MacAddr, Sequence)>,
    next_follow: Time,
    /// The channel the radio was last moved to.
    tuned: u8,
    /// [Config::roam]: the channel we started on, whether [Config::follow] was set, when to look
    /// again, and when our own channel last moved.
    origin: Channel,
    follow_on: bool,
    next_roam: Time,
    roamed_at: Option<Time>,
}

/// Our Block Ack session toward a peer.
#[derive(Debug, Clone, Copy)]
enum BaTx {
    Asked { at: Time, tries: u8 },
    Up,
    Refused { until: Time },
}

impl Node {
    pub fn new(cfg: Config, now: Time) -> Node {
        let clock = Clock::new(now);
        let tuned = cfg.radio.channel.0;
        let cfg_channel = cfg.radio.channel;
        let follow_on = !cfg.follow.is_empty();
        Node {
            election: Election::own(cfg.addr),
            sequence: Sequence::fixed(cfg.radio.channel),
            next_psf: now.plus(PSF_INTERVAL_TU as u64 * TU),
            next_mif: now,
            next_tick: now.plus(TICK_US),
            next_echo: now.plus(ECHO_US),
            clock,
            cfg,
            peers: BTreeMap::new(),
            unicast: VecDeque::new(),
            multicast: VecDeque::new(),
            multicast_away: VecDeque::new(),
            busy: false,
            held: VecDeque::new(),
            seq: 0,
            awdl_seq: 0,
            echo_seq: 0,
            resume: None,
            no_overlap: None,
            stats: Stats::default(),
            ba_tx: BTreeMap::new(),
            ba_agreed: BTreeSet::new(),
            ba_token: 0,
            follow: None,
            next_follow: now,
            tuned,
            origin: cfg_channel,
            follow_on,
            next_roam: now,
            roamed_at: None,
        }
    }

    /// Takes one input and returns what to do about it, ending with the
    /// time to be called back.
    pub fn handle(&mut self, input: Input) -> impl Iterator<Item = Action> + use<> {
        let mut out = Vec::new();
        let now = match input {
            Input::Frame {
                rx_time,
                rssi,
                bytes,
            } => {
                self.receive(rx_time, rssi, bytes, &mut out);
                rx_time
            }
            Input::FrameAt {
                now,
                rx_time,
                rssi,
                bytes,
            } => {
                self.receive(rx_time.min(now), rssi, bytes, &mut out);
                now
            }
            Input::Timer(now) => now,
            Input::Outbound { now, packet } => {
                self.enqueue(now, packet, &mut out);
                now
            }
        };
        self.service(now, &mut out);
        out.push(Action::ArmTimer(self.deadline(now)));
        out.into_iter()
    }

    pub fn config(&self) -> &Config {
        &self.cfg
    }

    pub fn peers(&self) -> impl Iterator<Item = &Peer> {
        self.peers.values()
    }

    pub fn peer(&self, mac: MacAddr) -> Option<&Peer> {
        self.peers.get(&mac)
    }

    pub fn election(&self) -> &Election {
        &self.election
    }

    /// The channel sequence it advertises.
    pub fn sequence(&self) -> &Sequence {
        &self.sequence
    }

    pub fn clock(&self) -> &Clock {
        &self.clock
    }

    pub fn stats(&self) -> &Stats {
        &self.stats
    }

    /// Whether a frame to `to` may go now: for a host that couldn't send
    /// one when asked and wants to try again.
    pub fn may_send(&self, to: MacAddr, now: Time) -> bool {
        self.send_wait(to, now) == Some(0)
    }

    /// How long until a frame to `to` may go, 0 for now; `None` when `to`
    /// is no longer a peer, so the frame never will.
    pub fn send_wait(&self, to: MacAddr, now: Time) -> Option<u64> {
        if to.is_multicast() {
            return Some(self.multicast_wait(now));
        }
        self.peers.get(&to).map(|p| self.unicast_wait(p, now))
    }

    /// Unicast packets waiting for their peer's slot (see [`UNICAST_QUEUE`]).
    pub fn backlog(&self) -> usize {
        self.unicast.len()
    }

    /// While the radio shares its channel and the sync master's sequence has
    /// no slot on it: the master, and the channel it's on most. The node
    /// keeps advertising what it had meanwhile.
    pub fn no_overlap(&self) -> Option<(MacAddr, u8)> {
        self.no_overlap
    }

    /// The peer whose slots on other channels we follow ([Config::follow]), and our sequence
    /// meanwhile.
    pub fn following(&self) -> Option<(MacAddr, Sequence)> {
        self.follow
    }

    /// Our own channel now: the one we started on, or where [Config::roam] moved us.
    pub fn channel(&self) -> Channel {
        self.cfg.radio.channel
    }

    fn next_seq(&mut self) -> u16 {
        let s = self.seq;
        self.seq = (s + 1) & 0x0fff;
        s
    }

    /// AWDL-15 as the originator: asks dst for a Block Ack session when it has none and it's time.
    fn ask_block_ack(&mut self, now: Time, dst: MacAddr, out: &mut Vec<Action>) {
        let tries = match self.ba_tx.get(&dst).copied() {
            None => 1,
            Some(BaTx::Up) => return,
            Some(BaTx::Refused { until }) if now < until => return,
            Some(BaTx::Refused { .. }) => 1,
            Some(BaTx::Asked { at, .. }) if now.since(at) < ADDBA_RETRY_US => return,
            Some(BaTx::Asked { tries, .. }) if tries >= ADDBA_TRIES => {
                let until = now.plus(self.ask_again_after(dst));
                self.ba_tx.insert(dst, BaTx::Refused { until });
                self.stats.addba_refused += 1;
                return;
            }
            Some(BaTx::Asked { tries, .. }) => tries + 1,
        };
        self.ba_token = self.ba_token.wrapping_add(1).max(1);
        let seq = self.next_seq();
        let bytes = frame::addba_request(self.cfg.addr, dst, seq, self.ba_token, self.cfg.amsdu, 64, 0);
        self.ba_tx.insert(dst, BaTx::Asked { at: now, tries });
        self.stats.addba_requests += 1;
        out.push(Action::Transmit {
            at: now,
            frame: Frame {
                bytes,
                to: dst,
                rate: TxRate::BASIC,
                no_ack: false,
            },
        });
    }

    /// How long to leave a peer alone that refused a Block Ack session or didn't answer.
    fn ask_again_after(&self, peer: MacAddr) -> u64 {
        if self.ba_agreed.contains(&peer) {
            ADDBA_AGAIN_US
        } else {
            ADDBA_BACKOFF_US
        }
    }

    fn fixed(&self) -> bool {
        self.cfg.radio.presence == Presence::Fixed
    }

    fn receive(&mut self, now: Time, rssi: Option<i8>, bytes: &[u8], out: &mut Vec<Action>) {
        let parsed = match frame::parse(bytes) {
            Ok(p) => p,
            Err(_) => {
                self.stats.rx_malformed += 1;
                return;
            }
        };
        match parsed {
            Received::Action {
                header,
                subtype,
                tlvs,
                ..
            } if header.src != self.cfg.addr => {
                self.rx_action(now, rssi, header.src, subtype, tlvs, out)
            }
            Received::AddBaRequest {
                header,
                token,
                params,
                timeout,
            } if self.cfg.accept_addba
                && header.dst == self.cfg.addr
                && self.peers.contains_key(&header.src) =>
            {
                let seq = self.next_seq();
                let bytes = frame::addba_response_with(
                    self.cfg.addr,
                    header.src,
                    seq,
                    token,
                    params,
                    timeout,
                    self.cfg.addba_window,
                    self.cfg.addba_amsdu,
                );
                out.push(Action::Transmit {
                    at: now,
                    frame: Frame {
                        bytes,
                        to: header.src,
                        rate: TxRate::BASIC,
                        no_ack: false,
                    },
                });
            }
            Received::AddBaResponse {
                header,
                status,
                params,
                ..
            } if header.dst == self.cfg.addr
                && (params >> 2) & 0x0f == 0
                && matches!(self.ba_tx.get(&header.src), Some(BaTx::Asked { .. })) =>
            {
                if status == 0 {
                    self.ba_tx.insert(header.src, BaTx::Up);
                    self.ba_agreed.insert(header.src);
                    self.stats.addba_up += 1;
                } else {
                    let until = now.plus(self.ask_again_after(header.src));
                    self.ba_tx.insert(header.src, BaTx::Refused { until });
                    self.stats.addba_refused += 1;
                }
            }
            // Sent by the recipient (initiator bit clear): our session on TID 0 is over.
            Received::DelBa { header, params }
                if header.dst == self.cfg.addr && params >> 12 == 0 && params & 0x0800 == 0 =>
            {
                self.ba_tx.remove(&header.src);
            }
            Received::Data {
                header,
                amsdu,
                body,
            } if header.src != self.cfg.addr => self.rx_data(now, &header, amsdu, body, out),
            _ => {}
        }
    }

    fn rx_action(
        &mut self,
        now: Time,
        rssi: Option<i8>,
        src: MacAddr,
        subtype: u8,
        tlvs: &[u8],
        out: &mut Vec<Action>,
    ) {
        let known = self.peers.contains_key(&src);
        if let (Some(threshold), Some(r)) = (self.cfg.rssi_threshold, rssi) {
            let floor = if known {
                threshold.saturating_sub(5)
            } else {
                threshold
            };
            if r < floor {
                self.stats.rx_too_weak += 1;
                self.stats.last_too_weak = Some((src, r));
                return;
            }
        }
        // Parsed whole before anything changes.
        let Ok(advert) = Advert::parse(tlvs) else {
            self.stats.rx_malformed += 1;
            return;
        };
        if !known && self.peers.len() >= self.cfg.max_peers.max(1) {
            self.evict_stalest(out);
        }
        self.stats.rx_action += 1;
        let ours = self.election.sync == src;
        let peer = self.peers.entry(src).or_insert_with(|| Peer::new(src, now));
        peer.last_seen = now;
        if rssi.is_some() {
            peer.rssi = rssi;
        }
        let up = peer.absorb(&advert, subtype == frame::subtype::MIF);
        if let Some(s) = advert.sync {
            peer.sync_offset_us =
                Some(self.clock.error_tu(now, s.next_tu, s.aw_counter) * TU as i64);
            // AWDL-7: follow the master's schedule.
            if ours {
                self.clock.update(now, s.next_tu, s.aw_counter);
            }
        }
        if up {
            let info = peer.info();
            out.push(Action::PeerUp(info));
            self.release_syns(src, out);
        }
    }

    fn rx_data(
        &mut self,
        now: Time,
        header: &frame::Header,
        amsdu: bool,
        body: &[u8],
        out: &mut Vec<Action>,
    ) {
        let msdus = match frame::msdus(header, amsdu, body) {
            Ok(m) => m,
            Err(_) => {
                self.stats.rx_malformed += 1;
                return;
            }
        };
        self.stats.rx_data += 1;
        let src = header.src;
        let peer = self.peers.get_mut(&src);
        let (known, valid) = match peer {
            Some(p) => {
                // Data proves a peer is still there: an iPhone deep in a
                // transfer can go seconds between the action frames we hear
                // (patch `owl-07`).
                p.last_seen = now;
                (true, p.valid)
            }
            None => (false, false),
        };
        for m in msdus {
            // NET-3: IPv6 only. And never another node's unicast, which a
            // monitor hears too.
            if m.ethertype != 0x86dd || !(m.dst == self.cfg.addr || m.dst.is_multicast()) {
                continue;
            }
            if let Some(p) = self.peers.get_mut(&src) {
                if m.dst.is_multicast() {
                    p.rx_multicast = p.rx_multicast.wrapping_add(1);
                } else {
                    p.rx_unicast = p.rx_unicast.wrapping_add(1);
                }
            }
            let packet = Ipv6Packet {
                dst: m.dst,
                src: m.src,
                data: m.payload.to_vec(),
            };
            if packet.dst == self.cfg.addr
                && let Some(p) = self.peers.get_mut(&src)
            {
                note_bulk(p, &packet, now);
                // Not the answers to our own echoes, which every peer sends.
                if !packet.is_echo_reply(ECHO_ID) {
                    p.last_to_us = Some(now);
                }
            }
            if valid {
                if packet.dst == self.cfg.addr && packet.is_echo_reply(ECHO_ID) {
                    continue;
                }
                self.stats.delivered += 1;
                out.push(Action::Deliver(packet));
            } else if packet.is_bare_syn_to(self.cfg.addr) {
                // A phone can open its connection before the MIF that makes
                // it valid. Delivered now, the kernel's answer would wait on
                // a neighbour entry that doesn't exist yet.
                self.hold_syn(now, packet);
            } else if known {
                // Legacy handed on data from any peer in its table.
                self.stats.delivered += 1;
                out.push(Action::Deliver(packet));
            }
        }
    }

    fn hold_syn(&mut self, now: Time, packet: Ipv6Packet) {
        if self.held.iter().any(|q| q.packet == packet) {
            return;
        }
        if self.held.len() == HELD_SYNS {
            self.held.pop_front();
        }
        self.stats.syn_held += 1;
        self.held.push_back(Queued { packet, at: now });
    }

    fn release_syns(&mut self, src: MacAddr, out: &mut Vec<Action>) {
        let held = core::mem::take(&mut self.held);
        for q in held {
            if q.packet.src == src {
                self.stats.syn_released += 1;
                self.stats.delivered += 1;
                out.push(Action::Deliver(q.packet));
            } else {
                self.held.push_back(q);
            }
        }
    }

    fn enqueue(&mut self, now: Time, packet: Ipv6Packet, out: &mut Vec<Action>) {
        if packet.dst == self.cfg.addr {
            out.push(Action::Deliver(packet));
            return;
        }
        let queue = if packet.dst.is_multicast() {
            if self.visits() {
                for i in 0..self.cfg.visit.len() {
                    let c = self.cfg.visit[i].1;
                    if !self.apart(c) {
                        continue;
                    }
                    if self.multicast_away.iter().filter(|(a, _)| *a == c).count() == MULTICAST_QUEUE
                        && let Some(oldest) = self.multicast_away.iter().position(|(a, _)| *a == c)
                    {
                        self.multicast_away.remove(oldest);
                    }
                    self.multicast_away.push_back((c, Queued { packet: packet.clone(), at: now }));
                }
            }
            if self.multicast.len() == MULTICAST_QUEUE {
                self.multicast.pop_front();
                self.stats.dropped_queue_full += 1;
            }
            &mut self.multicast
        } else {
            if !self.peers.contains_key(&packet.dst) {
                self.stats.dropped_no_peer += 1;
                return;
            }
            if let Some(p) = self.peers.get_mut(&packet.dst) {
                note_bulk(p, &packet, now);
            }
            if self.unicast.len() == UNICAST_QUEUE {
                self.unicast.pop_front();
                self.stats.dropped_queue_full += 1;
            }
            &mut self.unicast
        };
        queue.push_back(Queued { packet, at: now });
    }

    fn service(&mut self, now: Time, out: &mut Vec<Action>) {
        self.service_roam(now, out);
        self.service_follow(now, out);
        if now >= self.next_tick {
            self.tick(now, out);
            while self.next_tick <= now {
                self.next_tick = self.next_tick.plus(TICK_US);
            }
        }
        if now >= self.next_psf {
            let f = self.action_frame(now, frame::subtype::PSF);
            out.push(Action::Transmit { at: now, frame: f });
            let interval = PSF_INTERVAL_TU as u64 * TU;
            while self.next_psf <= now {
                self.next_psf = self.next_psf.plus(interval);
            }
        }
        if now >= self.next_mif {
            // In the middle of the slot.
            let f = self.action_frame(now, frame::subtype::MIF);
            out.push(Action::Transmit { at: now, frame: f });
            self.next_mif = now.plus(self.clock.next_slot_us(now) + SLOT_US / 2);
        }
        if self.cfg.neighbour_echo && now >= self.next_echo {
            self.next_echo = now.plus(ECHO_US);
            self.echo_seq = self.echo_seq.wrapping_add(1);
            let peers: Vec<MacAddr> = self
                .peers
                .values()
                .filter(|p| p.valid)
                .map(|p| p.mac)
                .collect();
            for mac in peers {
                let p = Ipv6Packet::echo_request(
                    self.cfg.addr,
                    mac,
                    ECHO_ID,
                    self.echo_seq,
                    ECHO_PAYLOAD,
                );
                self.enqueue(now, p, out);
            }
        }
        self.resume = None;
        let mut sent = 0;
        self.send_multicast(now, &mut sent, out);
        self.send_unicast(now, &mut sent, out);
        if sent >= BURST {
            self.resume = Some(now.plus(BURST_PAUSE_US));
        }
    }

    /// Drops the peer heard from longest ago. The election runs without it
    /// at the next tick, as for one that timed out.
    fn evict_stalest(&mut self, out: &mut Vec<Action>) {
        let Some(stalest) = self.peers.values().min_by_key(|p| p.last_seen) else {
            return;
        };
        let (mac, valid) = (stalest.mac, stalest.valid);
        self.peers.remove(&mac);
        self.stats.peers_evicted += 1;
        if valid {
            out.push(Action::PeerDown(mac));
        }
    }

    fn tick(&mut self, now: Time, out: &mut Vec<Action>) {
        let gone: Vec<(MacAddr, bool)> = self
            .peers
            .values()
            .filter(|p| now.since(p.last_seen) > PEER_TIMEOUT_US)
            .map(|p| (p.mac, p.valid))
            .collect();
        for (mac, valid) in gone {
            self.peers.remove(&mac);
            if valid {
                out.push(Action::PeerDown(mac));
            }
        }
        let peers = &self.peers;
        self.ba_tx.retain(|mac, _| peers.contains_key(mac));
        self.ba_agreed.retain(|mac| peers.contains_key(mac));
        // Packets for a peer that's gone never go, and would hold up the
        // host until they expired.
        let before = self.unicast.len();
        let peers = &self.peers;
        self.unicast.retain(|q| peers.contains_key(&q.packet.dst));
        self.stats.dropped_no_peer += (before - self.unicast.len()) as u64;
        let expired = |q: &Queued, limit: u64| now.since(q.at) >= limit;
        let before = self.unicast.len() + self.multicast.len();
        self.unicast.retain(|q| !expired(q, PACKET_EXPIRY_US));
        self.multicast.retain(|q| !expired(q, PACKET_EXPIRY_US));
        self.multicast_away.retain(|(_, q)| !expired(q, PACKET_EXPIRY_US));
        self.stats.dropped_expired += (before - self.unicast.len() - self.multicast.len()) as u64;
        self.held.retain(|q| !expired(q, SYN_HOLD_US));
        let ranking = self.cfg.radio.presence.ranking();
        self.election.run(
            self.peers.values().filter(|p| p.valid).map(|p| &p.election),
            ranking,
        );
        self.adopt_sequence(now);
    }

    /// [Config::roam]: moves our own channel to the 80 MHz where the peer sending to us (the one
    /// we follow, else the one that sent last) spends the most slots, while a bulk transfer runs
    /// with it, and back to where we started [ROAM_TRANSFER_IDLE_US] after it stops. Within one
    /// 80 MHz, any peer that sent to us in the last [ROAM_IDLE_US] moves us.
    fn service_roam(&mut self, now: Time, out: &mut Vec<Action>) {
        if self.cfg.roam.is_empty() || !self.fixed() || now < self.next_roam {
            return;
        }
        self.next_roam = now.plus(ROAM_CHECK_US);
        let since = self.roamed_at.map_or(u64::MAX, |t| now.since(t));
        if since < ROAM_DWELL_NEAR_US {
            return;
        }
        let talking = |p: &&Peer| p.valid && p.sequence.is_some() && p.last_to_us.is_some_and(|t| now.since(t) < ROAM_IDLE_US);
        let peer = self
            .follow
            .and_then(|(m, _)| self.peers.get(&m))
            .filter(talking)
            .or_else(|| self.peers.values().filter(talking).max_by_key(|p| p.last_to_us));
        let to = match peer.and_then(|p| p.sequence) {
            Some(theirs) => roam_target(&self.cfg.roam, self.cfg.radio.channel, &theirs),
            None => Some(self.origin),
        };
        let home = self.cfg.radio.channel;
        // A peer with no slot in the 80 MHz we started in hears us only in the slots we visit it in
        // ([Config::visit]): we go to it as soon as it talks to us, and stay while it does.
        let elsewhere = !self.cfg.visit.is_empty()
            && peer.and_then(|p| p.sequence).is_some_and(|theirs| !self.meets(&theirs, self.origin));
        // For the others, another 80 MHz only for a transfer. An iPad on a Wi-Fi network on 44,
        // idle, has 44 in four slots and 149 in two: with us on 44 it held its connection requests
        // for 7 to 11 s (they came 7 or 8 copies at once) three times in seven, and once never sent
        // them in 17 s ("Waiting"); with us on 149 all four came at once.
        let transfer = peer.is_some_and(|p| p.bulk.is_some_and(|(t, n)| n >= FOLLOW_BULK && now.since(t) < ROAM_TRANSFER_IDLE_US));
        let to = if transfer || elsewhere {
            to
        } else if !same_block(&self.cfg.roam, home, self.origin) {
            Some(self.origin)
        } else {
            to.filter(|&c| same_block(&self.cfg.roam, c, home))
        };
        if let Some(to) = to
            && to != home
        {
            let near = same_block(&self.cfg.roam, to, home);
            // Within the 80 MHz, following ([Config::follow]) already covers the peer's other
            // channels during a transfer.
            if near && self.follow.is_some() {
                return;
            }
            if !near && since < ROAM_DWELL_US {
                return;
            }
            self.move_home(now, to, out);
        }
    }

    /// Makes `to` our own channel ([Config::roam]) and moves the radio there.
    fn move_home(&mut self, now: Time, to: Channel, out: &mut Vec<Action>) {
        self.cfg.radio.channel = to;
        if self.follow_on {
            self.cfg.follow = self
                .cfg
                .roam
                .iter()
                .find(|b| b.contains(&to))
                .map_or_else(Vec::new, |b| b.iter().copied().filter(|&c| c != to).collect());
        }
        self.follow = None;
        self.sequence = Sequence::fixed(to);
        self.roamed_at = Some(now);
        self.stats.roams += 1;
        self.tuned = to.0;
        self.stats.tunes += 1;
        out.push(Action::Tune(to));
    }

    /// [Config::follow]: picks the peer to follow, the one in a bulk transfer with us (the same one
    /// while it lasts), announces its slots on those channels as ours, and moves the radio at each slot
    /// whose channel differs from the one before. An iPhone may put any slot there, slot 0 too;
    /// if none would be left on our own channel, slot 10 (where Apple devices meet on it) stays,
    /// so the others keep hearing us.
    fn service_follow(&mut self, now: Time, out: &mut Vec<Action>) {
        if (self.cfg.follow.is_empty() && self.cfg.visit.is_empty()) || !self.fixed() {
            return;
        }
        let home = self.cfg.radio.channel;
        if now >= self.next_follow {
            self.next_follow = now.plus(FOLLOW_CHECK_US);
            let active = |p: &&Peer| p.valid && p.bulk.is_some_and(|(t, n)| n >= FOLLOW_BULK && now.since(t) < FOLLOW_IDLE_US);
            let kept = self
                .follow
                .and_then(|(m, _)| self.peers.get(&m))
                .filter(active)
                .filter(|p| p.bulk.is_some_and(|(t, _)| now.since(t) < FOLLOW_KEEP_US));
            let peer = kept.or_else(|| self.peers.values().filter(active).max_by_key(|p| p.bulk.map(|(t, _)| t)));
            let next = peer.and_then(|p| {
                let theirs = p.sequence?;
                let mut ours = Sequence::fixed(home);
                let mut moved = 0;
                for i in 0..SLOTS {
                    let c = theirs.channel(i);
                    if c != home.0 && (self.cfg.follow.iter().any(|f| f.0 == c) || self.far(home, Channel(c))) {
                        ours.slots[i] = Channel(c).slot();
                        moved += 1;
                    }
                }
                if ours.count(home.0) == 0 {
                    ours.slots[10] = home.slot();
                    moved -= 1;
                }
                (moved > 0).then_some((p.mac, ours))
            });
            self.busy = self
                .peers
                .values()
                .filter(|p| p.valid && moving(p, now))
                .any(|p| p.sequence.is_some_and(|theirs| self.meets(&theirs, home)));
            self.follow = next;
        }
        // Every time: while nobody is around, [Config::visit]'s slots change.
        self.sequence = self.follow.map_or_else(|| self.waiting_sequence(now), |(_, s)| s);
        let want = self.own_channel(self.clock.slot(now));
        if want != 0 && want != self.tuned {
            self.tuned = want;
            self.stats.tunes += 1;
            out.push(Action::Tune(Channel(want)));
        }
    }

    /// The sequence to advertise: derived from the sync master's, as the
    /// radio's presence allows.
    fn adopt_sequence(&mut self, now: Time) {
        let home = self.cfg.radio.channel;
        let master = if self.election.is_master() {
            None
        } else {
            self.peers.get(&self.election.sync).and_then(|p| p.sequence)
        };
        self.no_overlap = None;
        self.sequence = match (self.cfg.radio.presence, master) {
            (Presence::Fixed, _) | (_, None) => self.follow.map_or_else(|| self.waiting_sequence(now), |(_, s)| s),
            (Presence::Share, Some(theirs)) => {
                let (ours, kept) = theirs.intersect(home.0);
                if kept == 0 {
                    // Rather than announce that we're never available,
                    // which would have the phone stop addressing us, keep
                    // what we had.
                    self.stats.no_overlap += 1;
                    self.no_overlap = Some((self.election.sync, theirs.dominant(0)));
                    return;
                }
                ours
            }
        };
    }

    fn action_frame(&mut self, now: Time, subtype: u8) -> Frame {
        let seq = self.next_seq();
        let own = Own {
            addr: self.cfg.addr,
            name: &self.cfg.name,
            devclass: DEVCLASS,
            channel: self.cfg.radio.channel.0,
            master_channel: self.cfg.radio.channel,
            next_tu: self.clock.next_slot_tu(now),
            aw_counter: self.clock.current_aw(now),
            psf_interval_tu: PSF_INTERVAL_TU,
            sequence: &self.sequence,
            election: &self.election,
            ht: Some(self.cfg.ht),
            vht: self.cfg.vht_caps,
            country: self.cfg.country,
            infra_channel: self.cfg.infra_channel,
            ext_flags: self.cfg.ext_flags,
        };
        let mif = subtype == frame::subtype::MIF;
        let bytes = frame::action_frame(self.cfg.addr, seq, subtype, now.micros() as u32, |out| {
            tlv::put_all(out, &own, mif)
        });
        self.stats.tx_action += 1;
        Frame {
            bytes,
            to: MacAddr::BROADCAST,
            rate: TxRate::BASIC,
            no_ack: false,
        }
    }

    /// Our sequence while we follow nobody: our own channel, but for the slots we visit the other
    /// 80 MHz in ([Config::visit]). With no peer to be in step with, those slots mean nothing to
    /// a device out there, and one always at the same point of its schedule could be one where it's
    /// away, for good: they move on by [VISIT_STEP] each time round until someone is heard.
    fn waiting_sequence(&self, now: Time) -> Sequence {
        let mut s = Sequence::fixed(self.cfg.radio.channel);
        if self.visits() {
            let turn = if self.peers.values().any(|p| p.valid) {
                0
            } else {
                self.clock.current_eaw(now) as usize / SLOTS * VISIT_STEP
            };
            for &(slot, c) in &self.cfg.visit {
                if self.apart(c) {
                    s.slots[(slot + turn) % SLOTS] = c.slot();
                }
            }
        }
        s
    }

    /// Whether we spend slots in the other 80 MHz now ([Config::visit]).
    fn visits(&self) -> bool {
        self.fixed() && self.follow.is_none() && !self.busy && self.cfg.visit.iter().any(|&(_, c)| self.apart(c))
    }

    /// Whether `c` is in another of [Config::roam]'s 80 MHz than our own channel.
    fn apart(&self, c: Channel) -> bool {
        let home = self.cfg.radio.channel;
        let known = |c| self.cfg.roam.iter().any(|b| b.contains(&c));
        known(home) && known(c) && !same_block(&self.cfg.roam, home, c)
    }

    /// Whether a peer with this sequence has a slot in `c`'s 80 MHz.
    fn meets(&self, theirs: &Sequence, c: Channel) -> bool {
        theirs.channels().iter().any(|&t| same_block(&self.cfg.roam, Channel(t), c))
    }

    /// The channel we're on in slot `slot` as far as sending goes.
    fn own_channel(&self, slot: usize) -> u8 {
        self.sequence.channel(slot)
    }

    /// Whether `c`, outside `home`'s 80 MHz, is one [Config::far_hop_us] lets [Config::follow] cover.
    fn far(&self, home: Channel, c: Channel) -> bool {
        self.cfg.far_hop_us > 0 && self.cfg.roam.iter().any(|b| b.contains(&c)) && !same_block(&self.cfg.roam, home, c)
    }

    /// Whether the radio moved to another 80 MHz at the start of the slot `t` is in.
    fn hopped_far(&self, t: Time) -> bool {
        let before = self.own_channel(self.clock.slot(t.minus(SLOT_US)));
        let now = self.own_channel(self.clock.slot(t));
        before != 0 && now != 0 && before != now && !same_block(&self.cfg.roam, Channel(before), Channel(now))
    }

    fn same_channel(&self, peer: &Peer, t: Time) -> bool {
        let slot = self.clock.slot(t);
        let own = self.own_channel(slot);
        let theirs = peer.sequence.map_or(0, |s| s.channel(slot));
        own != 0 && own == theirs
    }

    /// AWDL-16: how long until unicast to `peer` may go, 0 for now: in a
    /// slot both are on the same channel, clear of the 3 TU guard at its
    /// edges unless the neighbouring slot is shared too.
    fn unicast_wait(&self, peer: &Peer, now: Time) -> u64 {
        let next = self.clock.next_slot_us(now);
        if !self.same_channel(peer, now) {
            return next;
        }
        let far = self.cfg.far_hop_us;
        if far > 0 && SLOT_US - next < far && self.hopped_far(now) {
            return far - (SLOT_US - next);
        }
        let g = UNICAST_GUARD_US;
        if next < g {
            if self.same_channel(peer, now.plus(SLOT_US)) {
                0
            } else {
                next + g
            }
        } else if SLOT_US - next < g {
            if self.same_channel(peer, now.minus(SLOT_US)) {
                0
            } else {
                g - (SLOT_US - next)
            }
        } else {
            0
        }
    }

    /// AWDL-16: how long until multicast may go: in slots 0 and 10, where
    /// Apple devices send it, clear of a 16 TU guard. A fixed radio sends
    /// it in any slot with the unicast guard, since the first AW may be all
    /// a peer spends on its channel (patch `owl-03`).
    fn multicast_wait(&self, now: Time) -> u64 {
        let guard = if self.fixed() {
            UNICAST_GUARD_US
        } else {
            MULTICAST_GUARD_US
        };
        let wait = self.clock.edge_wait(now, guard);
        if wait > 0 || self.fixed() || matches!(self.clock.slot(now), 0 | 10) {
            return wait;
        }
        self.clock.next_slot_us(now) + guard
    }

    /// The same for the copies that go in the slots we visit another 80 MHz in (`away`), and for
    /// the packets themselves, which go in the others.
    fn multicast_wait_on(&self, now: Time, away: bool) -> u64 {
        let here = Channel(self.own_channel(self.clock.slot(now)));
        let visiting = self.visits() && self.apart(here);
        let open = if away {
            visiting && self.multicast_away.iter().any(|(c, _)| *c == here)
        } else {
            !visiting
        };
        if open {
            self.multicast_wait(now)
        } else {
            self.clock.next_slot_us(now) + UNICAST_GUARD_US
        }
    }

    fn send_multicast(&mut self, now: Time, sent: &mut usize, out: &mut Vec<Action>) {
        let here = Channel(self.own_channel(self.clock.slot(now)));
        for away in [false, true] {
            if self.multicast_wait_on(now, away) > 0 {
                continue;
            }
            while *sent < BURST {
                let q = if away {
                    let next = self.multicast_away.iter().position(|(c, _)| *c == here);
                    next.and_then(|i| self.multicast_away.remove(i)).map(|(_, q)| q)
                } else {
                    self.multicast.pop_front()
                };
                let Some(q) = q else { break };
                self.send_one_multicast(now, q, out);
                *sent += 1;
            }
        }
    }

    fn send_one_multicast(&mut self, now: Time, q: Queued, out: &mut Vec<Action>) {
        let seq = self.next_seq();
        let awdl_seq = self.awdl_seq;
        self.awdl_seq = self.awdl_seq.wrapping_add(1);
        let bytes = frame::data_frame(self.cfg.addr, q.packet.dst, seq, awdl_seq, &q.packet.data);
        self.stats.tx_multicast += 1;
        out.push(Action::Transmit {
            at: now,
            frame: Frame {
                bytes,
                to: q.packet.dst,
                rate: self.cfg.rate.for_peer(None),
                no_ack: false,
            },
        });
    }

    fn send_unicast(&mut self, now: Time, sent: &mut usize, out: &mut Vec<Action>) {
        if self.unicast.is_empty() {
            return;
        }
        let mut waiting: VecDeque<Queued> = VecDeque::new();
        let mut items: VecDeque<Queued> = core::mem::take(&mut self.unicast);
        let mut blocked: Vec<MacAddr> = Vec::new();
        while let Some(q) = items.pop_front() {
            let dst = q.packet.dst;
            let open = *sent < BURST
                && !blocked.contains(&dst)
                && self
                    .peers
                    .get(&dst)
                    .is_some_and(|p| self.unicast_wait(p, now) == 0);
            if !open {
                if !blocked.contains(&dst) {
                    blocked.push(dst);
                }
                waiting.push_back(q);
                continue;
            }
            let peer = &self.peers[&dst];
            let rate = self.cfg.rate.for_peer(peer.ht.as_ref());
            let ht = peer.ht.is_some();
            let mut batch = Vec::from([q]);
            if self.cfg.amsdu && peer.ht.is_some() {
                let limit = peer
                    .ht
                    .map_or(AMSDU_DEFAULT_MAX, |h| h.max_amsdu())
                    .min(self.cfg.max_frame.saturating_sub(frame::HEADER_LEN + 2));
                let mut len = frame::amsdu_subframe_len(batch[0].packet.data.len());
                let mut rest = VecDeque::new();
                // Only the packets that come next for this peer: once one doesn't fit, the batch is
                // done. Picking a later, smaller one past it (a TCP stream's short tail segment)
                // would reorder the stream; the peer then reports the packets it skipped as lost and
                // the sender resends them all and halves its window.
                let mut full = false;
                while let Some(next) = items.pop_front() {
                    if next.packet.dst != dst {
                        rest.push_back(next);
                        continue;
                    }
                    let add = frame::amsdu_subframe_len(next.packet.data.len()) + 3;
                    if !full && batch.len() < AMSDU_PACKETS && len + add <= limit {
                        len += add;
                        batch.push(next);
                    } else {
                        full = true;
                        rest.push_back(next);
                    }
                }
                items = rest;
            }
            if self.cfg.tx_addba && ht && batch[0].packet.data.len() >= ADDBA_BULK {
                self.ask_block_ack(now, dst, out);
            }
            let seq = self.next_seq();
            let awdl_seq = self.awdl_seq;
            self.awdl_seq = self.awdl_seq.wrapping_add(batch.len() as u16);
            let bytes = if batch.len() == 1 {
                let packet = &batch[0].packet.data;
                if self.cfg.tx_addba && ht {
                    frame::qos_data_frame(self.cfg.addr, dst, seq, awdl_seq, packet)
                } else {
                    frame::data_frame(self.cfg.addr, dst, seq, awdl_seq, packet)
                }
            } else {
                let packets: Vec<&[u8]> = batch.iter().map(|q| q.packet.data.as_slice()).collect();
                self.stats.tx_amsdu += 1;
                frame::amsdu_frame(self.cfg.addr, dst, seq, awdl_seq, &packets)
            };
            self.stats.tx_unicast += batch.len() as u64;
            *sent += 1;
            out.push(Action::Transmit {
                at: now,
                frame: Frame {
                    bytes,
                    to: dst,
                    rate,
                    no_ack: self.cfg.no_ack,
                },
            });
        }
        self.unicast = waiting;
    }

    /// When to be called back.
    fn deadline(&self, now: Time) -> Time {
        let mut t = self.next_tick.min(self.next_psf).min(self.next_mif);
        if self.cfg.neighbour_echo {
            t = t.min(self.next_echo);
        }
        if let Some(r) = self.resume {
            t = t.min(r);
        }
        // At the next slot's start, to move the radio if its channel differs.
        if self.follow.is_some() || !self.cfg.visit.is_empty() || self.tuned != self.cfg.radio.channel.0 {
            t = t.min(now.plus(self.clock.next_slot_us(now)));
        }
        if !self.multicast.is_empty() {
            t = t.min(now.plus(self.multicast_wait_on(now, false).max(1)));
        }
        if !self.multicast_away.is_empty() {
            t = t.min(now.plus(self.multicast_wait_on(now, true).max(1)));
        }
        let mut seen: Vec<MacAddr> = Vec::new();
        for q in &self.unicast {
            if seen.contains(&q.packet.dst) {
                continue;
            }
            seen.push(q.packet.dst);
            if let Some(p) = self.peers.get(&q.packet.dst) {
                t = t.min(now.plus(self.unicast_wait(p, now).max(1)));
            }
        }
        t.max(now)
    }
}
