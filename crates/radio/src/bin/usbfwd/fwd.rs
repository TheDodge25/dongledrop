//! usbfwd: carries AWDL frames between a USB adapter (driven from user mode by wirdrop-radio) and
//! the wirdrop engine on the same device, over loopback UDP.
//!
//!     radio -> host: [u8 1][i8 rssi, -128 if unknown][u16 le length] + 802.11 frame (no FCS)
//!     host -> radio: [u8 1][u8 rate: in 500 kb/s, or 0x80|MCS][u8 flags: bit0 no ACK][u8 0] + frame
//!
//! One radio -> host datagram holds the frames of one USB transfer, one after the other in that
//! form. Host -> radio may also hold several, each as `[u8 2][rate][flags][u8 0][u16 le length]` +
//! frame. With one datagram per frame, receiving 1.26 GB took hundreds of thousands of system calls
//! on the two sides.
//!
//! The adapter's hardware answers frames to --mac with ACKs and Block Acks, so an iPhone can send
//! acknowledged A-MPDUs back to back.
//!
//!     usbfwd --mac aa:bb:cc:dd:ee:ff [--port 7770] [--peer 127.0.0.1:7771] [--channel 149]
//!            [--bw 20|40|80] [--stop-file PATH]
//!
//! Environment variables:
//!
//!     USBFWD_VID / USBFWD_PID       the adapter (default: the one plugged in, an RTL8912AU 0bda:8912
//!                                   first, else 2357:012e, TP-Link Archer T3U Nano)
//!     USBFWD_COUNTRY=KR             RTL8912AU: the country whose transmit power limits apply (two
//!                                   letters, ISO 3166)
//!     USBFWD_RETRY_LIMIT            how often the hardware resends a unicast frame (default 32)
//!     USBFWD_FAST_HOPS=0            RTL8822B: don't hop to another 80 MHz it was on before by writing
//!                                   only the registers that differ (default on; off, every hop is a
//!                                   channel change with IQK, about 90 ms)
//!     USBFWD_TX_POWER               one TXAGC index for every rate
//!     USBFWD_DATA_VHT=nss/mcs[/sgi[/ldpc]]  unicast data at this VHT rate, across the whole channel
//!                                   (on 2.4 GHz at the HT rate with as many streams)
//!     USBFWD_RATES=best|survey  RTL8822B: measure how well several rates work while a transfer runs,
//!                               and send the peer's data at the best one, or go through all of them
//!                               for the log (see rates.rs; default: USBFWD_DATA_VHT throughout)
//!     USBFWD_FAR_VHT=...            the rate for a peer heard more weakly than USBFWD_FAR_RSSI (on
//!                                   rtw88's scale of 0 to 100, default 50: -50 dBm); default 2/5
//!                                   (still weaker peers get slower rates: see WEAKER)
//!     USBFWD_ACK_VHT=...            the rate for pure TCP ACKs (default: the data rate)
//!     USBFWD_DATA_HE=nss/mcs        RTL8912AU: unicast data to peers with a strong signal at this HE
//!                                   (Wi-Fi 6) rate (MCS 0-11, 0.8 us guard interval, LDPC; default
//!                                   2/11, 0 = off). Weak peers and pure TCP ACKs keep the VHT rates
//!     USBFWD_TX_BA=1                send A-MPDUs, under owly's Block Ack agreements
//!     USBFWD_AMPDU=tid/max[/density] at most this many MPDUs in one A-MPDU (default 16), spaced by
//!                                   this 802.11 density code (default 6, 8 us)
//!     USBFWD_TX_AGG=frames[/kb]     RTL8912AU: how many frames and KB go into one USB transfer
//!                                   (default 16/20, 1 = a transfer for each frame)
//!     USBFWD_BFEE=1                 answer the channel soundings of a sending peer (SU beamformee)
//!     USBFWD_REORDER_MS (80), USBFWD_ACK_QUIET_US (200, RTL8912AU 300),
//!     USBFWD_ACK_HOLD_US (2000, RTL8912AU 1500)
//!     USBFWD_ACK_EOF_US             RTL8912AU: send held TCP ACKs this long (us) after the peer's PPDU
//!                                   ends (default 60, 0 = don't look): one ACK frame for each PPDU
//!     USBFWD_ACK_POLL=0             sleep while ACKs are held instead of polling (default: poll)
//!     USBFWD_TX_AMSDU=bytes         RTL8912AU: join data frames the host sends one after the other to
//!                                   one peer into an A-MSDU of up to this size (default 7935, 0 = off)
//!     USBFWD_IGI                    a fixed initial gain instead of the dynamic one
//!     USBFWD_EDCCA=1                let the energy detection threshold follow the gain (rtw88's
//!                                   adaptivity mode); default off
//!     USBFWD_PWRTRACK=1             track the transmit power by temperature (default off)
//!     USBFWD_TX_REPORT=N            ask the firmware whether every Nth unicast data frame was
//!                                   acknowledged (default 8; 0 = never)
//!     USBFWD_SW_BAR=0               don't send Block Ack Requests from here when the peer's receive
//!                                   window stops at a frame the hardware gave up (default: send them)
//!     USBFWD_ACK_VO=1               pure TCP ACKs through the voice queue: it waits a fixed 34 us for
//!                                   the channel, less than the 43 us of the earliest best effort
//!                                   sender, so it never starts at the same time as the data it answers
//!     USBFWD_ACK_WAIT               RTL8912AU: while ACKs are held for the end of a PPDU, 0 = poll (40%
//!                                   of a core), 1 = sleep until it ends (default), n = poll for n us,
//!                                   then sleep
//!     USBFWD_UP_BATCH=0             don't join the frames of one USB transfer into one datagram
use std::collections::HashMap;
use std::io;
use std::net::{SocketAddr, SocketAddrV4, UdpSocket};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU8, AtomicU64, Ordering::Relaxed, Ordering::SeqCst};
use std::time::{Duration, Instant};

use wirdrop_radio::dm::{Dm, rssi_of};
use wirdrop_radio::radio::{AWDL_BSSID, C2h, RATE_CODES, Tuned, mac_str, rate_name, rate_streams};
use wirdrop_radio::rtl8822b::{RXERR_MAC_DROP, RXERR_VHT_OK};
use wirdrop_radio::{Config, Radio, RxFrame, TxFrame, TxRate, Usb, UsbId, rtl8922a};

use crate::rates::{Change, Mode, Rates, WAYS, Way};
use crate::sys::{self, pending, raise_thread, readable, sock_tune, wait};

macro_rules! log {
    ($($t:tt)*) => {{
        eprintln!("usbfwd: {}", format!($($t)*));
    }};
}

fn env_num<T: std::str::FromStr>(k: &str) -> Option<T> {
    std::env::var(k).ok().and_then(|v| {
        let v = v.trim();
        if let Some(h) = v.strip_prefix("0x") {
            u64::from_str_radix(h, 16).ok().and_then(|n| n.to_string().parse().ok())
        } else {
            v.parse().ok()
        }
    })
}

#[derive(Clone, Copy)]
struct Vht {
    nss: u8,
    mcs: u8,
    sgi: bool,
    ldpc: bool,
}

impl Vht {
    const fn new(nss: u8, mcs: u8) -> Vht {
        Vht {
            nss,
            mcs,
            sgi: false,
            ldpc: false,
        }
    }

    /// The PHY rate at 80 MHz with a long guard interval (in 100 kb/s), to compare rates.
    fn speed(self) -> u32 {
        const ONE_STREAM: [u32; 10] = [293, 585, 878, 1170, 1755, 2340, 2633, 2925, 3510, 3900];
        ONE_STREAM[usize::from(self.mcs.min(9))] * u32::from(self.nss)
    }

    fn name(self) -> String {
        format!("VHT {}/{}", self.nss, self.mcs)
    }

    /// How to send at it on a channel of this width (the code of [TxRate::bw]). VHT is for 5 GHz: on
    /// 2.4 GHz it's HT with as many streams, at 20 MHz and up to MCS 7.
    fn on(self, bw_code: u8, on_2g: bool) -> TxRate {
        if on_2g {
            TxRate::ht(self.nss, self.mcs, self.sgi, self.ldpc)
        } else {
            TxRate::vht(self.nss, self.mcs, bw_code, self.sgi, self.ldpc)
        }
    }
}

impl From<Way> for Vht {
    fn from(w: Way) -> Vht {
        Vht {
            nss: w.nss,
            mcs: w.mcs,
            sgi: w.sgi,
            ldpc: w.ldpc,
        }
    }
}

/// A peer heard more weakly than far_rssi gets a slower rate, one step for each threshold it is
/// below (rtw88's scale of 0 to 100, about dBm + 100). The hardware resends only at the rate it was
/// given, so at a rate the link can't carry, frames are simply lost: a phone at -75 dBm never got
/// our TCP SYN at 2/5. The values follow the rates at which Apple devices send to us at those
/// signals (2SS MCS1-3 at about -60 to -70 dBm).
const WEAKER: [(f32, Vht); 3] = [(40.0, Vht::new(2, 3)), (32.0, Vht::new(2, 1)), (26.0, Vht::new(1, 1))];

/// nss/mcs[/sgi[/ldpc]].
fn parse_vht(k: &str) -> Option<Vht> {
    let v = std::env::var(k).ok()?;
    let p: Vec<u8> = v.split('/').filter_map(|x| x.trim().parse().ok()).collect();
    if p.len() >= 2 && (1..=2).contains(&p[0]) && p[1] <= 9 {
        Some(Vht {
            nss: p[0],
            mcs: p[1],
            sgi: p.get(2) == Some(&1),
            ldpc: p.get(3) == Some(&1),
        })
    } else {
        log!("ignoring {k}='{v}' (want nss/mcs[/sgi[/ldpc]])");
        None
    }
}

fn now_ns() -> i64 {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_nanos() as i64
}

/// Bytes put into one radio -> host datagram (under UDP's limit of 65507).
const UP_MAX: usize = 60_000;

#[derive(Default)]
struct Stats {
    rx_all: AtomicU64,
    rx_bad: AtomicU64,
    rx_fwd: AtomicU64,
    rx_to_us: AtomicU64,
    rx_retry: AtomicU64,
    rx_aggr: AtomicU64,
    tx: AtomicU64,
    tx_fail: AtomicU64,
    tx_vht: AtomicU64,
    tx_agg: AtomicU64,
    ba_open: AtomicU64,
    ba_closed: AtomicU64,
    ro_held: AtomicU64,
    ro_dup: AtomicU64,
    ro_old: AtomicU64,
    ro_skip: AtomicU64,
    ro_bar: AtomicU64,
    ack_paced: AtomicU64,
    ack_merged: AtomicU64,
    ndpa_to_us: AtomicU64,
    ndpa_other: AtomicU64,
    ppdu_frames: AtomicU64,
    ppdu_count: AtomicU64,
    /// PPDUs seen to end (the RTL8912AU's PPDU status reports).
    ppdu_ends: AtomicU64,
    rpt_ampdu_ok: AtomicU64,
    rpt_ampdu_fail: AtomicU64,
    rpt_single_ok: AtomicU64,
    rpt_single_fail: AtomicU64,
    rpt_lost: AtomicU64,
    ba_rx: AtomicU64,
    ba_rx_holes: AtomicU64,
    bar_sent: AtomicU64,
    /// Of those, the ones that moved in two steps, as the peer's window was 2048 or more behind our
    /// next sequence number.
    bar_far: AtomicU64,
    /// How often it was logged that a peer's receive window moved after a long stop.
    ba_moved_logged: AtomicU64,
    /// How often a Block Ack was logged whose window start jumped by more than 64, or back.
    ba_jump_logged: AtomicU64,
    /// Block Acks for a TID other than 0 (not taken as a window, as our data is all TID 0).
    ba_rx_other_tid: AtomicU64,
    /// A-MSDUs made by joining the host's data frames, and the MSDUs in them.
    tx_amsdu: AtomicU64,
    tx_amsdu_msdus: AtomicU64,
    rx_to_us_bytes: AtomicU64,
    /// Primary channel moves the host asked for ([Radio::set_primary]): how many, how long they
    /// took (total and longest, µs), and failures.
    moves: AtomicU64,
    move_us: AtomicU64,
    move_max_us: AtomicU64,
    move_fail: AtomicU64,
    /// Of those, moves to another 80 MHz ([Radio::tune]): switches with an IQK, and hops (their
    /// time, summed and the longest, µs).
    home_moves: AtomicU64,
    hops: AtomicU64,
    hop_us: AtomicU64,
    hop_max_us: AtomicU64,
    /// Data frames to us that came while we were on a primary channel other than the first.
    rx_to_us_moved: AtomicU64,
}

/// A peer's receive window, as the Block Acks it sent us show it.
#[derive(Clone, Copy)]
struct BaView {
    ssn: u16,
    bitmap: u64,
    /// When the window's start last moved.
    moved: Instant,
    /// When the last Block Ack came.
    last: Instant,
    /// When a Block Ack Request was last sent for this window start.
    bar_at: Option<Instant>,
}

/// Block Ack for one peer (USBFWD_TX_BA): owly asks every Apple peer for an agreement on TID 0, and
/// the peer's ADDBA response seen here opens it. QoS data gets its sequence numbers here, per
/// receiver, on its way to the radio, so ACKs that the pacer merged away leave no holes in the
/// peer's reordering window, and our ADDBA request carries the number the session starts at.
#[derive(Clone, Copy, Default)]
struct BaPeer {
    mac: [u8; 6],
    used: bool,
    up: bool,
    amsdu: bool,
    window: u16,
    next_sn: u16,
    /// The last sequence number sent inside an A-MPDU, and when.
    last_agg_sn: u16,
    last_agg_at: Option<Instant>,
}

#[derive(Default)]
struct BaTable([BaPeer; 8]);

impl BaTable {
    fn peer(&mut self, mac: &[u8]) -> &mut BaPeer {
        if let Some(i) = self.0.iter().position(|p| p.used && p.mac == mac[..6]) {
            return &mut self.0[i];
        }
        let i = self.0.iter().position(|p| !p.used).unwrap_or(0);
        // The peer's sequence numbers start again from 0: if this slot was taken over from another,
        // that one's too.
        static NEW_LOGGED: AtomicU64 = AtomicU64::new(0);
        if NEW_LOGGED.fetch_add(1, Relaxed) < 20 {
            log!(
                "sequence numbers for {} start at 0 in slot {i}{}",
                mac_str(&mac[..6]),
                if self.0[i].used {
                    format!(", taking it from {}", mac_str(&self.0[i].mac))
                } else {
                    String::new()
                }
            );
        }
        self.0[i] = BaPeer {
            used: true,
            ..Default::default()
        };
        self.0[i].mac.copy_from_slice(&mac[..6]);
        &mut self.0[i]
    }
}

// --- 802.11 receive reordering (what mac80211's reorder buffer does in a Block Ack session) ---
// The adapter answers an iPhone's A-MPDUs with Block Acks in hardware, so an MPDU that the bitmap
// lacked, and the iPhone resent, comes later than those after it, and one whose Block Ack the
// iPhone missed comes twice. Passed on as they come, TCP would see segments out of order and twice,
// and the iPhone's fast retransmits would shrink its window. So unicast QoS data to us goes on in
// the order of its sequence numbers for each (TA, TID), without duplicates. A hole waits for
// USBFWD_REORDER_MS at most, and Block Ack Requests move the window.
const WIN: usize = 64;
/// Senders (with their TIDs) whose frames we put in order at a time; others' go up as they come.
const RO_SENDERS: usize = 64;

struct Held {
    d: Vec<u8>,
    t: Instant,
    used: bool,
}

struct Reorder {
    head: u16,
    last: Instant,
    stored: usize,
    old_run: usize,
    /// Which of the last 64 to 128 sequence numbers went to the host: a frame behind the window is
    /// a true duplicate (dropped) only if we passed it on.
    rel: [u64; 2],
    rel_block: i32,
    slot: Vec<Held>,
}

impl Reorder {
    fn new(head: u16, now: Instant) -> Reorder {
        Reorder {
            head,
            last: now,
            stored: 0,
            old_run: 0,
            rel: [0; 2],
            rel_block: -1,
            slot: (0..WIN)
                .map(|_| Held {
                    d: Vec::new(),
                    t: now,
                    used: false,
                })
                .collect(),
        }
    }
    fn rel_test(&self, sn: u16) -> bool {
        (self.rel[((sn >> 6) & 1) as usize] >> (sn & 63)) & 1 != 0
    }
    fn rel_mark(&mut self, sn: u16) {
        let block = (sn >> 6) as i32;
        if block != self.rel_block {
            self.rel[(block & 1) as usize] = 0;
            self.rel_block = block;
        }
        self.rel[(block & 1) as usize] |= 1u64 << (sn & 63);
    }
}

/// A frame whose transmit report was asked for.
#[derive(Clone, Copy)]
struct Asked {
    ampdu: bool,
    at: Instant,
}

struct Relay {
    ours: [u8; 6],
    sock: UdpSocket,
    /// The host (--peer): frames go to it, and only its are taken. Any program on the machine can
    /// send to our port, and would otherwise reach the air, or have the host's frames sent to it.
    peer: SocketAddr,
    last_rssi: AtomicI64,
    last_rx_ns: AtomicI64,
    /// When a PPDU was last seen to end (now_ns).
    eof_ns: AtomicI64,
    stats: Stats,
    tx_ba: bool,
    /// Pure TCP ACKs through the voice queue (USBFWD_ACK_VO).
    ack_vo: bool,
    /// The data rate for peers heard more weakly than far_rssi (see also WEAKER), and the step each
    /// peer's last frame went at (logged when it changes).
    far_vht: Vht,
    far_rssi: f32,
    rate_step: Mutex<HashMap<[u8; 6], usize>>,
    /// USBFWD_RATES, how well each rate does for each peer, and the changes logged in this second.
    rates_mode: Option<Mode>,
    rates: Mutex<HashMap<[u8; 6], Rates>>,
    rates_logged: Mutex<(Instant, u32)>,
    ba: Mutex<BaTable>,
    reorder_ms: u64,
    ro: Mutex<HashMap<u64, Reorder>>,
    bfee: bool,
    bfer_want: Mutex<Option<[u8; 6]>>,
    bfer_dirty: AtomicBool,
    rate_hist: Mutex<HashMap<u8, u64>>,
    bw_hist: [AtomicU64; 4],
    path: Mutex<PathStats>,
    last_ppdu: Mutex<i32>,
    ndpa_logged: AtomicU64,
    stop: AtomicBool,
    /// A safeguard for the RTL8912AU: when a peer with a strong signal sends nearly every frame
    /// again and again, it isn't getting our responses (ACK, Block Ack). So this counts recent
    /// unicast frames to us and the resent ones among them (start of the window, count, resent), to
    /// notice that and bring the adapter up again. The known cause (a peer's CMAC table left empty,
    /// [rtl8922a::Rtl8922a::add_peer]) is fixed.
    answers: Mutex<AnswerWindow>,
    check_answers: bool,
    /// No looking until then (after too many restarts).
    answers_paused: Mutex<Option<Instant>>,
    /// The adapter has to be brought up again (set together with stop).
    restart: AtomicBool,
    /// How long it has to be quiet before a pure TCP ACK is sent (µs; 0 sends it at once).
    ack_quiet_us: i64,
    /// The channel whose 80 MHz we're on (the first one, or where the host moved us with
    /// [Radio::tune]) and the primary channel now ([Radio::set_primary] within that 80 MHz).
    home: AtomicU8,
    primary: AtomicU8,
    /// Each AWDL peer's smoothed RSSI (0 to 100) and when it was last heard: the weakest sets the
    /// limit for the receive gain.
    peers: Mutex<HashMap<[u8; 6], (f32, Instant)>>,
    /// Peers that recently sent us unicast data: the links the DIG cares about.
    data_peers: Mutex<HashMap<[u8; 6], Instant>>,
    /// Transmit reports asked for, by number.
    reports: Mutex<HashMap<u8, Asked>>,
    reports_logged: AtomicU64,
    /// Each peer's window, as its Block Acks show it.
    ba_view: Mutex<HashMap<[u8; 6], BaView>>,
    sw_bar: bool,
    /// When each peer was last heard (a frame to us or one of AWDL's): what is sent then reaches
    /// it.
    heard: Mutex<HashMap<[u8; 6], Instant>>,
    /// The signal of the data a peer sends (0 to 100), when it last came, and how many frames since
    /// the last watchdog: the receive gain has to suit the peer that is transferring.
    data_rssi: Mutex<HashMap<[u8; 6], (f32, Instant, u32)>>,
    presence: Mutex<Presence>,
    /// MPDUs the PHY received since the last statistics line, with a good and a bad CRC (all
    /// senders: OFDM, HT, VHT).
    crc: Mutex<[(u64, u64); 3]>,
    /// When a data frame (with a payload) last came, and how long after it the host's TCP ACK was
    /// back on the air (µs): the ACK loop that the sender's window waits for.
    last_data_ns: AtomicI64,
    ack_host_us: Mutex<Vec<u32>>,
    ack_air_us: Mutex<Vec<u32>>,
    /// This statistics period, counting only file content from peers ([Bulk]).
    bulk: Mutex<Bulk>,
    /// The PPDU counter of the last frame received, and whether this PPDU already had a large data
    /// frame counted: burst sizes are counted by PPDU.
    prev_ppdu: AtomicU8,
    ppdu_bulk: AtomicBool,
    /// Frames being gathered for radio -> host (those of one USB transfer, up to [UP_MAX]), and
    /// whether to gather them.
    up: Mutex<Vec<u8>>,
    up_batch: bool,
    /// Set when a peer's PPDU ends, but only while tx_loop sleeps with ACKs held (eof_wanted).
    eof_event: wait::Event,
    eof_wanted: AtomicBool,
}

/// Unicast frames received within a window of 1 s, the resent ones among them, and how often each
/// (sender, sequence number) came: when the chip can't answer, the peer sends every frame up to its
/// retry limit (an iPhone, seven or eight times).
struct AnswerWindow {
    start: Instant,
    frames: u32,
    retries: u32,
    seen: HashMap<([u8; 6], u16), u8>,
}

impl AnswerWindow {
    fn new() -> AnswerWindow {
        AnswerWindow {
            start: Instant::now(),
            frames: 0,
            retries: 0,
            seen: HashMap::new(),
        }
    }
}

/// How much of the time a peer we exchange data with stays on our channel: an AWDL peer looks after
/// its own Wi-Fi network's channel too, so every gap between frames during a transfer is time
/// without data.
#[derive(Default)]
struct Presence {
    last: Option<Instant>,
    /// While a transfer runs (data within 200 ms): the total time, and the gaps over 4 ms.
    active: Duration,
    away: Duration,
    gaps: u64,
    /// Gaps by length: 4-12, 12-24, 24-48, 48-100, 100-200 ms.
    hist: [u32; 5],
    /// When the present flow of data started, and the time and gaps of its first second.
    run_start: Option<Instant>,
    first_active: Duration,
    first_away: Duration,
}

#[derive(Default)]
struct PathStats {
    n: i64,
    pwr: [i64; 2],
    snr: [i64; 2],
    evm: [i64; 2],
}

/// Data frames larger than this are taken to be file content. A peer's TCP ACKs for our data and
/// its Null frames are small, not aggregated and sometimes 20 MHz, and blur the "rx rate" line of
/// totals.
const BULK: usize = 1000;
/// The number of rate codes ([rate_name]: up to VHT with 4 streams and HE with 2).
const RATES: usize = RATE_CODES;

/// One statistics period, counting only large data frames to us: at what rates and in what bursts
/// the peer sends, and how often frames with as many streams arrive broken. If a peer picks one
/// stream over two, this tells whether the reason is our reception (two-stream frames arrive
/// broken) or our acknowledgements (many frames resent).
struct Bulk {
    frames: u64,
    bytes: u64,
    /// Frames with the retry bit set: the peer didn't get our acknowledgement.
    retries: u64,
    /// PPDUs with at least one large data frame.
    ppdus: u64,
    /// Bytes received at each rate code.
    bytes_at: [u64; RATES],
    /// The PPDUs' bandwidth (only a PPDU's first MPDU has PHY status): 20, 40, 80, 160 MHz.
    bw: [u64; 4],
    /// HT and VHT MPDUs with a good and a broken CRC at each rate code. A broken frame's addresses
    /// can't be trusted, so this counts every sender (during a transfer nearly all are that peer).
    ok_at: [u64; RATES],
    bad_at: [u64; RATES],
    /// Channel soundings to us (VHT NDPA): a peer asking so that it can beamform towards us.
    ndpa: u64,
}

impl Bulk {
    const EMPTY: Bulk = Bulk {
        frames: 0,
        bytes: 0,
        retries: 0,
        ppdus: 0,
        bytes_at: [0; RATES],
        bw: [0; 4],
        ok_at: [0; RATES],
        bad_at: [0; RATES],
        ndpa: 0,
    };

    /// One line of statistics: how much came, each stream count's share with its most used rate and
    /// how much of it was broken, bandwidth, burst size, resent frames, soundings.
    fn summary(&self) -> String {
        let pct = |part: u64, whole: u64| 100.0 * part as f64 / whole.max(1) as f64;
        let mut per_stream = Vec::new();
        for nss in 1..=2u8 {
            let codes = || (0..RATES as u8).filter(move |&c| rate_streams(c) == Some(nss));
            let bytes: u64 = codes().map(|c| self.bytes_at[c as usize]).sum();
            let (ok, bad) = codes().fold((0, 0), |(o, b), c| (o + self.ok_at[c as usize], b + self.bad_at[c as usize]));
            let top = codes()
                .filter(|&c| self.bytes_at[c as usize] > 0)
                .max_by_key(|&c| self.bytes_at[c as usize])
                .map(rate_name)
                .unwrap_or_else(|| "-".into());
            let lost = if ok + bad > 0 {
                format!("{:.0}%", pct(bad, ok + bad))
            } else {
                "-".into()
            };
            per_stream.push(format!("{nss}SS {:.0}% (mostly {top}, CRC lost {lost})", pct(bytes, self.bytes)));
        }
        format!(
            "bulk to us: {} frames {:.1} MB | {} | PPDU bw 20/40/80/160 {}/{}/{}/{} | {:.1} MPDU per PPDU | retry {:.0}% | NDPA {}",
            self.frames,
            self.bytes as f64 / 1e6,
            per_stream.join(" | "),
            self.bw[0],
            self.bw[1],
            self.bw[2],
            self.bw[3],
            self.frames as f64 / self.ppdus.max(1) as f64,
            pct(self.retries, self.frames),
            self.ndpa
        )
    }
}

impl Relay {
    /// The weaker the peer, the slower the rate: the configured rate was measured at arm's length,
    /// and the hardware doesn't lower it when resending (DISDATAFB). Never faster than `v`.
    fn rate_for(&self, dst: &[u8], v: Vht) -> Vht {
        let Some(rssi) = self.peers.lock().unwrap().get(dst).map(|(r, _)| *r) else {
            return v;
        };
        // The slowest of the steps the signal is below (if slower than `v`). Step 0 is `v` itself.
        let (step, rate) = std::iter::once((self.far_rssi, self.far_vht))
            .chain(WEAKER)
            .enumerate()
            .filter(|(_, (below, r))| rssi < *below && r.speed() < v.speed())
            .min_by_key(|(_, (_, r))| r.speed())
            .map_or((0, v), |(i, (_, r))| (i + 1, r));
        let Ok(peer) = <[u8; 6]>::try_from(dst) else { return rate };
        if self.rate_step.lock().unwrap().insert(peer, step) != Some(step) {
            log!("{} heard at RSSI {rssi:.0}: data at {}", mac_str(dst), rate.name());
        }
        rate
    }

    /// The rate for a data frame: `v`, or slower for a weak peer ([Relay::rate_for]). For the others,
    /// the one that works best (USBFWD_RATES), if the frame is part of a Block Ack session: `sn` is
    /// its number there.
    fn data_rate(&self, dst: &[u8], v: Vht, sn: Option<u16>) -> Vht {
        let rate = self.rate_for(dst, v);
        let (Some(mode), Some(sn), Ok(peer)) = (self.rates_mode, sn, <[u8; 6]>::try_from(dst)) else {
            return rate;
        };
        if rate.speed() < v.speed() {
            return rate;
        }
        let now = Instant::now();
        let mut rates = self.rates.lock().unwrap();
        let r = rates.entry(peer).or_insert_with(|| Rates::new(mode));
        let change = r.stuck(now);
        let way = WAYS[r.next(sn, now)];
        drop(rates);
        self.log_change(&peer, change, "no Block Ack came");
        way.into()
    }

    fn log_change(&self, peer: &[u8; 6], change: Option<Change>, why: &str) {
        const PER_SECOND: u32 = 5;
        let Some(Change { from, to, missing }) = change else { return };
        let mut logged = self.rates_logged.lock().unwrap();
        if logged.0.elapsed() >= Duration::from_secs(1) {
            *logged = (Instant::now(), 0);
        }
        logged.1 += 1;
        if logged.1 > PER_SECOND {
            return;
        }
        let part = |p: Option<u32>| p.map_or_else(|| "not measured".into(), |p| format!("{p}% missing"));
        log!(
            "data to {} at {} ({}) instead of {} ({}){}{why}",
            mac_str(peer),
            to.name(),
            part(missing.1),
            from.name(),
            part(missing.0),
            if why.is_empty() { "" } else { ": " }
        );
    }

    /// How each rate did for each peer since the last call.
    fn log_rates(&self) {
        for (peer, r) in self.rates.lock().unwrap().iter_mut() {
            let ways: Vec<String> = r
                .take_totals()
                .into_iter()
                .map(|(w, t)| {
                    format!(
                        "{}: {} frames, {:.0}% missing, {:.0} per A-MPDU, {:.1} per ms",
                        w.name(),
                        t.tried,
                        100.0 * f64::from(t.missing) / f64::from(t.tried),
                        f64::from(t.tried) / f64::from(t.acks.max(1)),
                        t.speed()
                    )
                })
                .collect();
            let (mixed, arrived) = r.take_mixed();
            if !ways.is_empty() {
                log!(
                    "rates to {}, now {}: {} | {mixed} Block Acks for more than one rate ({arrived} with frames of each)",
                    mac_str(peer),
                    r.using().name(),
                    ways.join("; ")
                );
            }
        }
    }

    fn add_crc(&self, c: &wirdrop_radio::rtl8822b::phy::PhyCounters) {
        let mut t = self.crc.lock().unwrap();
        for (i, (ok, bad)) in [c.ofdm, c.ht, c.vht].into_iter().enumerate() {
            t[i].0 += ok as u64;
            t[i].1 += bad as u64;
        }
    }

    fn send_up(&self, d: &[u8]) {
        if !self.up_batch {
            if self.sock.send_to(d, self.peer).is_ok() {
                self.stats.rx_fwd.fetch_add(1, Relaxed);
            }
            return;
        }
        let mut up = self.up.lock().unwrap();
        if up.len() + d.len() > UP_MAX {
            self.send_batch(&mut up);
        }
        up.extend_from_slice(d);
        self.stats.rx_fwd.fetch_add(1, Relaxed);
    }

    /// Sends the gathered frames to the host (after a whole USB transfer, or once the reorder
    /// buffer let some go).
    fn flush_up(&self) {
        if self.up_batch {
            self.send_batch(&mut self.up.lock().unwrap());
        }
    }

    fn send_batch(&self, up: &mut Vec<u8>) {
        if !up.is_empty() {
            let _ = self.sock.send_to(up, self.peer);
            up.clear();
        }
    }

    fn on_ba_action(&self, f: &[u8]) {
        if f[25] == 1 && f.len() >= 33 {
            let status = u16::from_le_bytes([f[27], f[28]]);
            let params = u16::from_le_bytes([f[29], f[30]]);
            if (params >> 2) & 0x0f != 0 {
                return;
            }
            let mut t = self.ba.lock().unwrap();
            let p = t.peer(&f[10..16]);
            p.up = status == 0;
            p.amsdu = params & 1 != 0;
            p.window = (params >> 6) & 0x3ff;
            if p.up {
                if let Some(r) = self.rates.lock().unwrap().get_mut(&f[10..16]) {
                    r.new_session();
                }
                self.stats.ba_open.fetch_add(1, Relaxed);
                // A new session's window starts at the number in our ADDBA request: forget the last
                // session's (ba, then ba_view: the same order as stalled_windows).
                let mut mac = [0u8; 6];
                mac.copy_from_slice(&f[10..16]);
                self.ba_view.lock().unwrap().remove(&mac);
            }
            log!(
                "Block Ack to {} {} (status {status}, window {}, A-MSDU {})",
                mac_str(&f[10..16]),
                if p.up { "open" } else { "refused" },
                p.window,
                if p.amsdu { "yes" } else { "no" }
            );
        } else if f[25] == 2 && f.len() >= 28 {
            let params = u16::from_le_bytes([f[26], f[27]]);
            // Initiator is set: the peer is ending its own session (the one we receive), not ours.
            if (params >> 12) != 0 || params & 0x0800 != 0 {
                return;
            }
            let mut t = self.ba.lock().unwrap();
            let p = t.peer(&f[10..16]);
            if p.up {
                self.stats.ba_closed.fetch_add(1, Relaxed);
            }
            p.up = false;
            let reason = f.get(28..30).map_or(0, |r| u16::from_le_bytes([r[0], r[1]]));
            log!("Block Ack to {} closed by the peer (reason {reason})", mac_str(&f[10..16]));
        }
    }

    /// Whether a Block Ack agreement with this peer is open and allows A-MSDUs.
    fn amsdu_ok(&self, dst: &[u8]) -> bool {
        let mut t = self.ba.lock().unwrap();
        let p = t.peer(dst);
        p.up && p.amsdu
    }

    /// Numbers a frame on its way to the radio, and says whether it may go into an A-MPDU.
    fn prepare_tx(&self, f: &mut [u8]) -> bool {
        let n = f.len();
        if n >= 33 && f[0] == 0xd0 && f[24] == 3 && f[25] == 1 {
            // Our answer to a peer's Block Ack request: it sets how much the peer may send at once.
            let params = u16::from_le_bytes([f[29], f[30]]);
            log!(
                "Block Ack answered to {}: status {}, window {}, A-MSDU {}",
                mac_str(&f[4..10]),
                u16::from_le_bytes([f[27], f[28]]),
                (params >> 6) & 0x3ff,
                if params & 1 != 0 { "yes" } else { "no" }
            );
        }
        if !self.tx_ba || n < 24 || f[4] & 1 != 0 {
            return false;
        }
        if f[0] == 0xd0 && n >= 33 && f[24] == 3 && f[25] == 0 {
            // Our ADDBA request: a new one replaces the agreement
            let mut t = self.ba.lock().unwrap();
            let p = t.peer(&f[4..10]);
            p.up = false;
            let ssc = p.next_sn << 4;
            f[31..33].copy_from_slice(&ssc.to_le_bytes());
            return false;
        }
        if f[0] != 0x88 || n < 26 || f[24] & 0x0f != 0 {
            return false;
        }
        let mut t = self.ba.lock().unwrap();
        let p = t.peer(&f[4..10]);
        let sn = p.next_sn;
        f[22..24].copy_from_slice(&(sn << 4).to_le_bytes());
        p.next_sn = (p.next_sn + 1) & 0x0fff;
        let normal_ack = (f[24] >> 5) & 3 == 0;
        let amsdu = f[24] & 0x80 != 0;
        let agg = p.up && normal_ack && (!amsdu || p.amsdu);
        if agg {
            p.last_agg_sn = sn;
            p.last_agg_at = Some(Instant::now());
        }
        agg
    }

    // ---- Reorder buffer

    fn ro_emit(&self, r: &mut Reorder, i: usize) {
        let d = std::mem::take(&mut r.slot[i].d);
        self.send_up(&d);
        r.slot[i].used = false;
        r.stored -= 1;
    }

    fn ro_release(&self, r: &mut Reorder) {
        while r.slot[r.head as usize % WIN].used {
            let h = r.head;
            r.rel_mark(h);
            self.ro_emit(r, h as usize % WIN);
            r.head = (r.head + 1) & 0xfff;
        }
    }

    fn ro_advance(&self, r: &mut Reorder, to: u16) {
        while r.head != to {
            let i = r.head as usize % WIN;
            if r.slot[i].used {
                let h = r.head;
                r.rel_mark(h);
                self.ro_emit(r, i);
            } else {
                self.stats.ro_skip.fetch_add(1, Relaxed);
            }
            r.head = (r.head + 1) & 0xfff;
        }
    }

    fn ro_input(&self, dg: &[u8], ta: &[u8], tid: u8, sn: u16, now: Instant) {
        let mut map = self.ro.lock().unwrap();
        let fresh = !map.contains_key(&ro_key(ta, tid));
        if fresh && map.len() >= RO_SENDERS {
            self.send_up(dg);
            return;
        }
        let r = map.entry(ro_key(ta, tid)).or_insert_with(|| Reorder::new(sn, now));
        if fresh || (r.stored == 0 && now - r.last > Duration::from_secs(1)) {
            r.head = sn;
        }
        r.last = now;
        let mut d = sn.wrapping_sub(r.head) & 0xfff;
        if d >= 2048 {
            // Behind the window
            if r.rel_test(sn) {
                self.stats.ro_dup.fetch_add(1, Relaxed);
                return;
            }
            self.stats.ro_old.fetch_add(1, Relaxed);
            self.send_up(dg);
            r.old_run += 1;
            if r.old_run < WIN {
                return;
            }
            let to = (r.head + WIN as u16) & 0xfff;
            self.ro_advance(r, to); // the peer started its numbers again: line up with it
            r.head = sn;
            d = 0;
        }
        r.old_run = 0;
        let i = sn as usize % WIN;
        if d == 0 && !r.slot[i].used {
            r.rel_mark(sn);
            self.send_up(dg);
            r.head = (r.head + 1) & 0xfff;
            self.ro_release(r);
            return;
        }
        if d as usize >= WIN {
            let to = sn.wrapping_sub(WIN as u16 - 1) & 0xfff;
            self.ro_advance(r, to);
        }
        if r.slot[i].used {
            self.stats.ro_dup.fetch_add(1, Relaxed);
            return;
        }
        r.slot[i] = Held {
            d: dg.to_vec(),
            t: now,
            used: true,
        };
        r.stored += 1;
        if sn != r.head {
            self.stats.ro_held.fetch_add(1, Relaxed);
        }
        self.ro_release(r);
    }

    fn ro_bar(&self, ta: &[u8], tid: u8, ssn: u16) {
        let mut map = self.ro.lock().unwrap();
        let Some(r) = map.get_mut(&ro_key(ta, tid)) else { return };
        if ssn.wrapping_sub(r.head) & 0xfff >= 2048 {
            return;
        }
        self.stats.ro_bar.fetch_add(1, Relaxed);
        self.ro_advance(r, ssn);
        self.ro_release(r);
    }

    fn ro_tick(&self, now: Instant) {
        let limit = Duration::from_millis(self.reorder_ms);
        let mut map = self.ro.lock().unwrap();
        for r in map.values_mut() {
            while r.stored > 0 {
                let oldest = r.slot.iter().filter(|h| h.used).map(|h| h.t).min().unwrap_or(now);
                if now - oldest < limit {
                    break;
                }
                let i = r.head as usize % WIN;
                if r.slot[i].used {
                    let h = r.head;
                    r.rel_mark(h);
                    self.ro_emit(r, i);
                } else {
                    self.stats.ro_skip.fetch_add(1, Relaxed);
                }
                r.head = (r.head + 1) & 0xfff;
                self.ro_release(r);
            }
        }
    }

    // ---- Receiving

    fn on_rx(&self, p: &RxFrame) {
        let s = &self.stats;
        if p.ampdu_end {
            // A peer's PPDU ended: time to send the held TCP ACKs (tx_loop).
            self.eof_ns.store(now_ns(), SeqCst);
            if self.eof_wanted.load(SeqCst) {
                self.eof_event.set();
            }
            s.ppdu_ends.fetch_add(1, Relaxed);
        }
        if p.data.is_empty() {
            // A marker that says only that it ended.
            return;
        }
        s.rx_all.fetch_add(1, Relaxed);
        self.last_rx_ns.store(now_ns(), Relaxed);
        if self.prev_ppdu.swap(p.ppdu_cnt, Relaxed) != p.ppdu_cnt {
            self.ppdu_bulk.store(false, Relaxed);
        }
        let ht = rate_streams(p.rate).is_some();
        if p.crc_err || p.icv_err {
            s.rx_bad.fetch_add(1, Relaxed);
            if p.crc_err && ht {
                self.bulk.lock().unwrap().bad_at[p.rate as usize] += 1;
            }
            return;
        }
        if ht {
            self.bulk.lock().unwrap().ok_at[p.rate as usize] += 1;
        }
        let streams = rate_streams(p.rate);
        if let Some(phy) = p.phy {
            self.last_rssi.store(phy.power[0] as i64, Relaxed);
        }
        let f = p.data;
        let len = f.len();
        if !(24..=9000).contains(&len) {
            return;
        }
        let ty = (f[0] >> 2) & 3;
        let to_us = f[4..10] == self.ours;
        if to_us && ty != 1 && f[10] & 1 == 0 && self.check_answers {
            self.check_answered(f);
        }
        if to_us || f[16..22] == AWDL_BSSID {
            let mut ta = [0u8; 6];
            ta.copy_from_slice(&f[10..16]);
            let now = Instant::now();
            self.heard.lock().unwrap().insert(ta, now);
            if let Some(n) = streams
                && self.rates_mode.is_some()
                && let Some(r) = self.rates.lock().unwrap().get_mut(&ta)
            {
                r.heard(n, now);
            }
            // Whether a peer that sends data is there: the gaps between frames while data flows.
            if self
                .data_peers
                .lock()
                .unwrap()
                .get(&ta)
                .is_some_and(|t| now - *t < Duration::from_millis(200))
            {
                let mut p = self.presence.lock().unwrap();
                if let Some(last) = p.last {
                    let gap = now - last;
                    if gap < Duration::from_millis(200) {
                        let first = p.run_start.is_some_and(|s| now - s <= Duration::from_secs(1));
                        p.active += gap;
                        if first {
                            p.first_active += gap;
                        }
                        if gap > Duration::from_millis(4) {
                            p.away += gap;
                            p.gaps += 1;
                            if first {
                                p.first_away += gap;
                            }
                            let ms = gap.as_millis();
                            let b = [12, 24, 48, 100].iter().position(|&e| ms < e).unwrap_or(4);
                            p.hist[b] += 1;
                        }
                    } else {
                        p.run_start = Some(now);
                    }
                } else {
                    p.run_start = Some(now);
                }
                p.last = Some(now);
            }
        }
        if ty != 1
            && let Some(phy) = p.phy
            && (to_us || f[16..22] == AWDL_BSSID)
        {
            // rtw88 keeps an ewma(rssi, 10, 16) for each station.
            let rssi = rssi_of(&phy.power) as f32;
            let mut ta = [0u8; 6];
            ta.copy_from_slice(&f[10..16]);
            let mut peers = self.peers.lock().unwrap();
            let e = peers.entry(ta).or_insert((rssi, Instant::now()));
            e.0 += (rssi - e.0) / 16.0;
            e.1 = Instant::now();
        }
        if ty == 1 {
            // A compressed Block Ack to us: the peer's receive window.
            let tid = f.get(17).map_or(0, |b| b >> 4);
            if to_us && f[0] == 0x94 && len >= 28 && u16::from_le_bytes([f[16], f[17]]) & 0x0004 != 0 && tid != 0 {
                s.ba_rx_other_tid.fetch_add(1, Relaxed);
            }
            if to_us && f[0] == 0x94 && len >= 28 && u16::from_le_bytes([f[16], f[17]]) & 0x0004 != 0 && tid == 0 {
                let ssn = u16::from_le_bytes([f[18], f[19]]) >> 4;
                let bitmap = u64::from_le_bytes(f[20..28].try_into().unwrap());
                s.ba_rx.fetch_add(1, Relaxed);
                // Frames received after a missing one: the hole the peer is waiting for.
                if bitmap != 0 && (bitmap >> bitmap.trailing_ones()) != 0 {
                    s.ba_rx_holes.fetch_add(1, Relaxed);
                }
                let mut ta = [0u8; 6];
                ta.copy_from_slice(&f[10..16]);
                let now = Instant::now();
                if self.rates_mode.is_some() {
                    let change = self.rates.lock().unwrap().get_mut(&ta).and_then(|r| r.block_ack(ssn, bitmap, now));
                    self.log_change(&ta, change, "");
                }
                // Locks ba before ba_view (the same order as stalled_windows).
                let next = self.ba.lock().unwrap().0.iter().find(|p| p.used && p.mac == ta).map(|p| p.next_sn);
                let mut views = self.ba_view.lock().unwrap();
                let v = views.entry(ta).or_insert(BaView {
                    ssn,
                    bitmap,
                    moved: now,
                    last: now,
                    bar_at: None,
                });
                if v.ssn != ssn
                    && let Some(next) = next
                {
                    // The numbers we sent can't explain a window start that jumps ahead by more
                    // than 64 at once, or goes back: log it with our next number.
                    let step = ssn.wrapping_sub(v.ssn) & 0xfff;
                    if (step > WIN as u16 || step >= 2048) && s.ba_jump_logged.fetch_add(1, Relaxed) < 30 {
                        let (dir, by) = if step < 2048 { ("ahead", step) } else { ("back", 4096 - step) };
                        log!(
                            "{}'s receive window jumped {dir} {by}: {} -> {ssn} (bitmap {bitmap:016x}); our next sequence {next}, window start {} behind it",
                            mac_str(&ta),
                            v.ssn,
                            next.wrapping_sub(ssn) & 0xfff
                        );
                    }
                }
                if v.ssn != ssn {
                    // A window that had stopped for long: how far our sequence numbers went ahead
                    // meanwhile (at 2048 or more, the peer takes our new frames for old ones and
                    // drops them).
                    let still = now - v.moved;
                    if still >= Duration::from_millis(300)
                        && let Some(next) = next
                        && s.ba_moved_logged.fetch_add(1, Relaxed) < 20
                    {
                        log!(
                            "{}'s receive window moved {} -> {ssn} after {} ms still; our next sequence {next}, {} ahead of where it stood",
                            mac_str(&ta),
                            v.ssn,
                            still.as_millis(),
                            next.wrapping_sub(v.ssn) & 0xfff
                        );
                    }
                    v.moved = now;
                    v.bar_at = None;
                }
                v.ssn = ssn;
                v.bitmap = bitmap;
                v.last = now;
            }
            // Control frames stay on the air, and a Block Ack Request to us moves the window
            if self.reorder_ms > 0 && to_us && f[0] == 0x84 && len >= 20 {
                self.ro_bar(&f[10..16], f[17] >> 4, u16::from_le_bytes([f[18], f[19]]) >> 4);
            }
            if f[0] == 0x54 && len >= 19 {
                // VHT NDPA: a peer that sounds the channel
                if to_us {
                    s.ndpa_to_us.fetch_add(1, Relaxed);
                    self.bulk.lock().unwrap().ndpa += 1;
                    if self.ndpa_logged.fetch_add(1, Relaxed) < 3 {
                        let info = u16::from_le_bytes([f[17], f[18]]);
                        log!(
                            "NDPA from {}: AID {}, {} feedback, Nc {}",
                            mac_str(&f[10..16]),
                            info & 0xfff,
                            if (info >> 12) & 1 != 0 { "MU" } else { "SU" },
                            (info >> 13) + 1
                        );
                    }
                } else {
                    s.ndpa_other.fetch_add(1, Relaxed);
                }
            }
            return;
        }
        if !to_us && f[16..22] != AWDL_BSSID {
            return;
        }
        if self.tx_ba && to_us && f[0] == 0xd0 && len >= 26 && f[24] == 3 {
            self.on_ba_action(f);
        }
        if to_us && f[0] == 0xd0 && len >= 33 && f[24] == 3 && f[25] == 0 {
            // The peer's Block Ack request: the window it wants.
            let params = u16::from_le_bytes([f[27], f[28]]);
            log!(
                "Block Ack asked by {}: TID {}, window {}, A-MSDU {}",
                mac_str(&f[10..16]),
                (params >> 2) & 0x0f,
                (params >> 6) & 0x3ff,
                if params & 1 != 0 { "yes" } else { "no" }
            );
        }
        if to_us && ty == 2 {
            s.rx_to_us.fetch_add(1, Relaxed);
            s.rx_to_us_bytes.fetch_add(len as u64, Relaxed);
            if self.primary.load(Relaxed) != self.home.load(Relaxed) {
                s.rx_to_us_moved.fetch_add(1, Relaxed);
            }
            if len > 200 {
                self.last_data_ns.store(now_ns(), Relaxed);
            }
            if len >= BULK {
                let mut b = self.bulk.lock().unwrap();
                b.frames += 1;
                b.bytes += len as u64;
                if f[1] & 0x08 != 0 {
                    b.retries += 1;
                }
                if !self.ppdu_bulk.swap(true, Relaxed) {
                    b.ppdus += 1;
                }
                if let Some(at) = b.bytes_at.get_mut(p.rate as usize) {
                    *at += len as u64;
                }
                if let Some(phy) = p.phy {
                    b.bw[(phy.bw as usize).min(3)] += 1;
                }
            }
            let mut ta = [0u8; 6];
            ta.copy_from_slice(&f[10..16]);
            self.data_peers.lock().unwrap().insert(ta, Instant::now());
            if let Some(phy) = p.phy {
                let rssi = rssi_of(&phy.power) as f32;
                let mut m = self.data_rssi.lock().unwrap();
                let e = m.entry(ta).or_insert((rssi, Instant::now(), 0));
                e.0 += (rssi - e.0) / 16.0;
                e.1 = Instant::now();
                e.2 += 1;
            }
            if f[1] & 0x08 != 0 {
                s.rx_retry.fetch_add(1, Relaxed);
            }
            *self.rate_hist.lock().unwrap().entry(p.rate).or_insert(0) += 1;
            if self.bfee && f[0] == 0x88 {
                let mut want = self.bfer_want.lock().unwrap();
                if want.map(|m| m[..] != f[10..16]).unwrap_or(true) {
                    let mut m = [0u8; 6];
                    m.copy_from_slice(&f[10..16]);
                    *want = Some(m);
                    self.bfer_dirty.store(true, Relaxed);
                }
            }
            if let Some(phy) = p.phy {
                self.bw_hist[(phy.bw as usize).min(3)].fetch_add(1, Relaxed);
                let mut ps = self.path.lock().unwrap();
                ps.n += 1;
                for i in 0..2 {
                    ps.pwr[i] += phy.power[i] as i64;
                    ps.snr[i] += phy.snr[i] as i64;
                    ps.evm[i] += phy.evm[i] as i64;
                }
            }
            s.ppdu_frames.fetch_add(1, Relaxed);
            let mut last = self.last_ppdu.lock().unwrap();
            if p.ppdu_cnt as i32 != *last {
                *last = p.ppdu_cnt as i32;
                s.ppdu_count.fetch_add(1, Relaxed);
            } else {
                s.rx_aggr.fetch_add(1, Relaxed);
            }
        }
        let mut out = Vec::with_capacity(len + 4);
        out.push(1);
        out.push(self.last_rssi.load(Relaxed) as i8 as u8);
        out.extend_from_slice(&(len as u16).to_le_bytes());
        out.extend_from_slice(f);
        // Unicast QoS data to us (subtype 8 only) goes through the reorder buffer, with any ACK
        // policy but No Ack.
        if self.reorder_ms > 0 && to_us && f[0] == 0x88 && len >= 26 && (f[24] >> 5) & 3 != 1 {
            self.ro_input(&out, &f[10..16], f[24] & 0x0f, u16::from_le_bytes([f[22], f[23]]) >> 4, Instant::now());
        } else {
            self.send_up(&out);
        }
    }

    /// One unicast frame to us: when at least three different frames each come more than five times
    /// within a window of 1 s, the peer isn't getting our responses. The share of resent frames
    /// alone doesn't decide it: towards the end of a transfer, MPDUs that a Block Ack lacked (and
    /// that get here after one or two more tries) can be most of what is left. Right after a
    /// restart the peer sends what had piled up as resent frames, so it doesn't look for a while
    /// (see the restart in run), and it leaves out peers with a weak signal (RSSI under 40), as
    /// they miss our ACKs because of that.
    fn check_answered(&self, f: &[u8]) {
        if self.answers_paused.lock().unwrap().is_some_and(|t| Instant::now() < t) {
            return;
        }
        let mut ta = [0u8; 6];
        ta.copy_from_slice(&f[10..16]);
        if self.peers.lock().unwrap().get(&ta).is_none_or(|(rssi, _)| *rssi < 40.0) {
            return;
        }
        let seq = u16::from_le_bytes([f[22], f[23]]) >> 4;
        let mut a = self.answers.lock().unwrap();
        if a.start.elapsed() >= Duration::from_secs(1) {
            *a = AnswerWindow::new();
        }
        a.frames += 1;
        if f[1] & 0x08 != 0 {
            a.retries += 1;
        }
        let (frames, retries) = (a.frames, a.retries);
        let n = a.seen.entry((ta, seq)).or_default();
        *n = n.saturating_add(1);
        let repeated = if *n == 5 {
            a.seen.iter().filter(|((t, _), c)| *t == ta && **c >= 5).count()
        } else {
            0
        };
        if repeated >= 3 {
            *a = AnswerWindow::new();
            log!(
                "the adapter isn't answering: {retries} of {frames} frames came again ({repeated} of them 5 times or more), last from {}; bringing it up again",
                mac_str(&ta)
            );
            self.restart.store(true, Relaxed);
            self.stop.store(true, Relaxed);
        }
    }

    fn print_stats(&self, radio: &Radio) {
        let s = &self.stats;
        let g = |a: &AtomicU64| a.load(Relaxed);
        log!(
            "rx {} bad {} fwd {} | data_to_us {} retry {} aggr {} | tx {} fail {} vht {} | rssi {}",
            g(&s.rx_all),
            g(&s.rx_bad),
            g(&s.rx_fwd),
            g(&s.rx_to_us),
            g(&s.rx_retry),
            g(&s.rx_aggr),
            g(&s.tx),
            g(&s.tx_fail),
            g(&s.tx_vht),
            self.last_rssi.load(Relaxed)
        );
        let moves = g(&s.moves);
        if let Some(avg) = g(&s.move_us).checked_div(moves) {
            log!(
                "primary channel moves {moves} (avg {avg} us, max {} us, failed {}, to another 80 MHz {}) | data to us off channel {} {}",
                g(&s.move_max_us),
                g(&s.move_fail),
                g(&s.home_moves),
                self.home.load(Relaxed),
                g(&s.rx_to_us_moved)
            );
        }
        let hops = g(&s.hops);
        if let Some(avg) = g(&s.hop_us).checked_div(hops) {
            log!("hops to another 80 MHz {hops} (avg {avg} us, max {} us)", g(&s.hop_max_us));
        }
        if self.reorder_ms > 0 {
            log!(
                "reorder held {} dup {} old {} skip {} bar {}",
                g(&s.ro_held),
                g(&s.ro_dup),
                g(&s.ro_old),
                g(&s.ro_skip),
                g(&s.ro_bar)
            );
        }
        log!(
            "ack paced {} merged {} | PPDU ends {} | host frames merged into {} A-MSDUs of {} MSDUs",
            g(&s.ack_paced),
            g(&s.ack_merged),
            g(&s.ppdu_ends),
            g(&s.tx_amsdu),
            g(&s.tx_amsdu_msdus)
        );
        {
            let pct = |v: &mut Vec<u32>| -> Option<(u32, u32, u32)> {
                if v.len() < 20 {
                    v.clear();
                    return None;
                }
                v.sort_unstable();
                let at = |q: usize| v[(v.len() - 1) * q / 100];
                let r = (at(50), at(90), at(99));
                v.clear();
                Some(r)
            };
            let host = pct(&mut self.ack_host_us.lock().unwrap());
            let air = pct(&mut self.ack_air_us.lock().unwrap());
            if let (Some(h), Some(a)) = (host, air) {
                log!(
                    "TCP ACK after the data it acknowledges: back from the host p50 {} p90 {} p99 {} us | on the air p50 {} p90 {} p99 {} us",
                    h.0,
                    h.1,
                    h.2,
                    a.0,
                    a.1,
                    a.2
                );
            }
        }
        {
            let mut p = self.presence.lock().unwrap();
            if p.active > Duration::from_millis(500) {
                log!(
                    "data peer on our channel {:.0}% of {:.1} s of transfer ({} gaps over 4 ms, {:.0} ms away)",
                    100.0 * (1.0 - p.away.as_secs_f64() / p.active.as_secs_f64()),
                    p.active.as_secs_f64(),
                    p.gaps,
                    p.away.as_secs_f64() * 1000.0
                );
                let h = p.hist;
                let first = if p.first_active > Duration::from_millis(200) {
                    format!(
                        "{:.0}% of the first {:.1} s",
                        100.0 * (1.0 - p.first_away.as_secs_f64() / p.first_active.as_secs_f64()),
                        p.first_active.as_secs_f64()
                    )
                } else {
                    "-".into()
                };
                log!(
                    "gaps 4-12/12-24/24-48/48-100/100-200 ms: {}/{}/{}/{}/{} | on our channel in each run's first second: {first}",
                    h[0],
                    h[1],
                    h[2],
                    h[3],
                    h[4]
                );
            }
            let (last, run_start) = (p.last, p.run_start);
            *p = Presence {
                last,
                run_start,
                ..Presence::default()
            };
        }
        {
            let mut rp = self.reports.lock().unwrap();
            let before = rp.len();
            rp.retain(|_, a| a.at.elapsed() < Duration::from_secs(2));
            s.rpt_lost.fetch_add((before - rp.len()) as u64, Relaxed);
        }
        if g(&s.rpt_ampdu_ok) + g(&s.rpt_ampdu_fail) + g(&s.rpt_single_ok) + g(&s.rpt_single_fail) + g(&s.rpt_lost) > 0 {
            log!(
                "tx reports: A-MPDU ok {} fail {} | single ok {} fail {} | no report {}",
                g(&s.rpt_ampdu_ok),
                g(&s.rpt_ampdu_fail),
                g(&s.rpt_single_ok),
                g(&s.rpt_single_fail),
                g(&s.rpt_lost)
            );
        }
        if self.tx_ba {
            log!(
                "tx A-MPDU-marked {} | Block Ack sessions opened {} closed {} | Block Acks in {} (gap in the bitmap {}, other TID {}) | Block Ack Requests out {} (far behind {})",
                g(&s.tx_agg),
                g(&s.ba_open),
                g(&s.ba_closed),
                g(&s.ba_rx),
                g(&s.ba_rx_holes),
                g(&s.ba_rx_other_tid),
                g(&s.bar_sent),
                g(&s.bar_far)
            );
        }
        self.log_rates();
        let mut ps = self.path.lock().unwrap();
        if ps.n > 0 {
            let n = ps.n as f64;
            log!(
                "rx paths ({} PPDUs): A {:.1} dBm SNR {:.1} dB | B {:.1} dBm SNR {:.1} dB | EVM {:.1} / {:.1} dB | IGI 0x{:02x}",
                ps.n,
                ps.pwr[0] as f64 / n,
                ps.snr[0] as f64 / (2.0 * n),
                ps.pwr[1] as f64 / n,
                ps.snr[1] as f64 / (2.0 * n),
                ps.evm[0] as f64 / (2.0 * n),
                ps.evm[1] as f64 / (2.0 * n),
                radio.rtw88().and_then(|c| c.igi().ok()).unwrap_or(0)
            );
            *ps = PathStats::default();
        }
        if self.bfee {
            log!("NDPA to us {}, to others {}", g(&s.ndpa_to_us), g(&s.ndpa_other));
        }
        let hist = self.rate_hist.lock().unwrap();
        let tot: u64 = hist.values().sum();
        if tot > 0 {
            let mut v: Vec<_> = hist.iter().collect();
            v.sort_by(|a, b| b.1.cmp(a.1));
            let top = v
                .iter()
                .take(3)
                .map(|(r, n)| format!("{} {}%", rate_name(**r), 100 * **n / tot))
                .collect::<Vec<_>>();
            let pc = g(&s.ppdu_count);
            log!(
                "rx rate {} | bw 20/40/80/160 {}/{}/{}/{} | mean aggregate {:.1} MPDU of {:.0} bytes",
                top.join(", "),
                g(&self.bw_hist[0]),
                g(&self.bw_hist[1]),
                g(&self.bw_hist[2]),
                g(&self.bw_hist[3]),
                if pc > 0 { g(&s.ppdu_frames) as f64 / pc as f64 } else { 0.0 },
                g(&s.rx_to_us_bytes) as f64 / g(&s.rx_to_us).max(1) as f64
            );
        }
        {
            // This period's file content: logged only if there was a transfer, and cleared every
            // period.
            let b = std::mem::replace(&mut *self.bulk.lock().unwrap(), Bulk::EMPTY);
            // What arrived fine over the air but the MAC dropped (the FIFO filled faster than USB
            // empties it).
            let mac = radio
                .rtw88()
                .and_then(|c| c.rx_reports(&[RXERR_MAC_DROP, RXERR_VHT_OK]).ok())
                .unwrap_or_default();
            let at = |i: usize| mac.get(i).copied().unwrap_or(0);
            if b.frames >= 200 {
                log!("{}", b.summary());
            }
            if at(0) > 0 || b.frames >= 200 {
                log!("MAC rx report: dropped {} after receiving them | VHT ok {}", at(0), at(1));
            }
        }
        {
            let mut c = self.crc.lock().unwrap();
            if c.iter().map(|(ok, bad)| ok + bad).sum::<u64>() >= 100 {
                let f = |(ok, bad): (u64, u64)| format!("ok {ok} failed {bad} ({:.0}%)", 100.0 * bad as f64 / (ok + bad).max(1) as f64);
                log!("PHY CRC, all senders: VHT {} | HT {} | OFDM {}", f(c[2]), f(c[1]), f(c[0]));
            }
            *c = Default::default();
        }
    }
}

fn ro_key(ta: &[u8], tid: u8) -> u64 {
    ta[..6].iter().fold(0u64, |k, &b| (k << 8) | b as u64) << 4 | tid as u64
}

impl Relay {
    fn on_c2h(&self, m: C2h) {
        if let C2h::TxReport { sn, ok, raw } = m {
            if self.reports_logged.fetch_add(1, Relaxed) < 4 {
                log!("tx report {sn}: {} (raw {:02x?})", if ok { "acked" } else { "FAILED" }, raw);
            }
            let Some(Asked { ampdu, .. }) = self.reports.lock().unwrap().remove(&sn) else {
                return;
            };
            let s = &self.stats;
            match (ampdu, ok) {
                (true, true) => &s.rpt_ampdu_ok,
                (true, false) => &s.rpt_ampdu_fail,
                (false, true) => &s.rpt_single_ok,
                (false, false) => &s.rpt_single_fail,
            }
            .fetch_add(1, Relaxed);
        }
    }

    /// Drops what we keep on senders not heard for a while. Anyone in range can send under as many
    /// addresses as they like, and each would otherwise stay in memory for good.
    fn forget_silent(&self) {
        const SILENT: Duration = Duration::from_secs(10);
        self.heard.lock().unwrap().retain(|_, t| t.elapsed() < SILENT);
        self.data_peers.lock().unwrap().retain(|_, t| t.elapsed() < SILENT);
        self.ba_view.lock().unwrap().retain(|_, v| v.last.elapsed() < SILENT);
        self.rates.lock().unwrap().retain(|_, r| r.is_live(Instant::now()));
        self.ro.lock().unwrap().retain(|_, r| r.stored > 0 || r.last.elapsed() < SILENT);
    }

    /// Block Ack Requests for stopped windows: when the hardware gives up on one MPDU of an A-MPDU
    /// (while the peer was away, say), the peer's reorder buffer waits for it and holds everything
    /// after it, and the TCP flow stops. Stopped means: while we send frames beyond its start, the
    /// peer answers our A-MPDUs (with a Block Ack within 30 ms) with the same window start for 50
    /// ms. Then we send a BAR that moves the window past the hole and the frames after it that the
    /// peer already has, and TCP resends what was lost.
    ///
    /// If more than 2048 frames were sent while the peer was away, our next sequence number falls
    /// into the half behind its window start, and it drops new frames as old ones (802.11 receive
    /// reordering). Then, once the peer is heard again (even without a Block Ack), two BARs move
    /// the window to our last 64: it accepts them only in steps of less than 2048.
    fn stalled_windows(&self) -> Vec<([u8; 6], u16)> {
        if !self.sw_bar {
            return Vec::new();
        }
        let now = Instant::now();
        let ba = self.ba.lock().unwrap();
        let heard = self.heard.lock().unwrap();
        let mut views = self.ba_view.lock().unwrap();
        let mut out = Vec::new();
        for (mac, v) in views.iter_mut() {
            let Some(p) = ba.0.iter().find(|p| p.used && p.up && p.mac == *mac) else {
                continue;
            };
            // Only while the peer is on our channel: heard within the last 3 ms.
            if heard.get(mac).is_none_or(|t| now - *t > Duration::from_millis(3)) {
                continue;
            }
            let sending = p.last_agg_at.is_some_and(|t| now - t < Duration::from_millis(100));
            let ahead = p.last_agg_sn.wrapping_sub(v.ssn) & 0xfff;
            let answering = now - v.last < Duration::from_millis(30);
            let stalled = sending && answering && now - v.moved > Duration::from_millis(50);
            let again = v.bar_at.is_none_or(|t| now - t > Duration::from_millis(100));
            if (2..2048).contains(&ahead) && stalled && again {
                // Past the hole at the window's start and the run after it that the peer already
                // has.
                let run = (v.bitmap >> 1).trailing_ones() as u16;
                let to = (v.ssn + 1 + run).min(v.ssn + ahead) & 0xfff;
                v.bar_at = Some(now);
                out.push((*mac, to));
                continue;
            }
            let recent = now - v.last < Duration::from_secs(5);
            if let Some((mid, to)) = far_bars(v.ssn, p.next_sn)
                && sending
                && recent
                && now - v.moved > Duration::from_millis(50)
                && again
            {
                let far = p.next_sn.wrapping_sub(v.ssn) & 0xfff;
                let n = self.stats.bar_far.fetch_add(1, Relaxed);
                if n < 5 || n.is_multiple_of(100) {
                    log!(
                        "{}'s receive window at {} is {far} behind our next sequence {}; Block Ack Requests to {mid}, then {to}",
                        mac_str(mac),
                        v.ssn,
                        p.next_sn
                    );
                }
                v.bar_at = Some(now);
                out.push((*mac, mid));
                out.push((*mac, to));
            }
        }
        out
    }
}

/// Notes how long after the last data frame a TCP ACK got here (within 20 ms: during a transfer).
fn ack_latency(relay: &Relay, into: &Mutex<Vec<u32>>) {
    let d = now_ns() - relay.last_data_ns.load(Relaxed);
    if (0..20_000_000).contains(&d) {
        let mut v = into.lock().unwrap();
        if v.len() < 200_000 {
            v.push((d / 1000) as u32);
        }
    }
}

/// If a peer's window start `ssn` is 2048 or more behind our next sequence number `next` (so that
/// our new frames look old to it): the starting numbers of the two BARs that move the window to our
/// last [WIN]. A receiver accepts only a BAR 1..2048 ahead of its window start, so each goes half
/// the way.
fn far_bars(ssn: u16, next: u16) -> Option<(u16, u16)> {
    if next.wrapping_sub(ssn) & 0xfff < 2048 {
        return None;
    }
    let to = next.wrapping_sub(WIN as u16) & 0xfff;
    let d = to.wrapping_sub(ssn) & 0xfff;
    Some(((ssn + d / 2) & 0xfff, to))
}

/// A compressed Block Ack Request for TID 0 (802.11 header, BAR control, starting sequence number).
fn bar_frame(ra: &[u8; 6], ta: &[u8; 6], ssn: u16) -> Vec<u8> {
    let mut f = Vec::with_capacity(20);
    f.extend_from_slice(&[0x84, 0x00, 0x00, 0x00]);
    f.extend_from_slice(ra);
    f.extend_from_slice(ta);
    f.extend_from_slice(&0x0004u16.to_le_bytes()); // normal ACK, compressed bitmap, TID 0
    f.extend_from_slice(&(ssn << 4).to_le_bytes());
    f
}

/// The TCP header inside an AWDL data frame (802.11 header, LLC/SNAP with Apple's OUI, 6-byte AWDL
/// data header, ethertype, then IPv6), if there is one.
fn awdl_tcp(f: &[u8]) -> Option<usize> {
    let len = f.len();
    if len < 26 || f[0] & 0x0c != 0x08 {
        return None;
    }
    let mut h = if f[0] & 0x80 != 0 {
        26 + if f[1] & 0x80 != 0 { 4 } else { 0 }
    } else {
        24
    };
    if f[0] & 0x80 != 0 && f[24] & 0x80 != 0 {
        h += 14; // A-MSDU subframe header
    }
    let (mut et, mut ip) = (h + 6, h + 8);
    if len > h + 6 && f[h..h + 6] == [0xaa, 0xaa, 0x03, 0x00, 0x17, 0xf2] {
        et = h + 14;
        ip = h + 16;
    }
    if len < ip + 40 + 20 || f[et] != 0x86 || f[et + 1] != 0xdd || f[ip + 6] != 6 {
        return None;
    }
    Some(ip + 40)
}

/// A pure cumulative TCP ACK (no payload, no SYN, FIN or RST): its ACK number.
fn pure_ack(f: &[u8]) -> Option<u32> {
    let tcp = awdl_tcp(f)?;
    let ip = tcp - 40;
    let plen = ((f[ip + 4] as usize) << 8 | f[ip + 5] as usize).checked_sub(((f[tcp + 12] >> 4) as usize) * 4)?;
    if plen != 0 || f[tcp + 13] & 0x07 != 0 || f[tcp + 13] & 0x10 == 0 {
        return None;
    }
    Some(u32::from_be_bytes(f[tcp + 8..tcp + 12].try_into().unwrap()))
}

fn parse_mac(s: &str) -> Option<[u8; 6]> {
    let v: Vec<u8> = s.split(':').map(|x| u8::from_str_radix(x, 16)).collect::<Result<_, _>>().ok()?;
    let m: [u8; 6] = v.try_into().ok()?;
    (m[0] & 1 == 0).then_some(m)
}

fn usage() -> io::Error {
    eprintln!("usage: usbfwd --mac aa:bb:cc:dd:ee:ff [--port 7770] [--peer 127.0.0.1:7771] [--channel 149] [--bw 80] [--stop-file PATH] [--fd N]");
    io::Error::other("bad arguments")
}

/// The frame that starts at `off` in a host -> radio datagram: (rate, no ACK, frame, next off).
fn host_record(d: &[u8], off: usize) -> Option<(u8, bool, &[u8], usize)> {
    match d.get(off)? {
        1 if off == 0 && d.len() >= 4 + 10 => Some((d[1], d[2] & 1 != 0, &d[4..], d.len())),
        2 if d.len() >= off + 6 => {
            let len = u16::from_le_bytes([d[off + 4], d[off + 5]]) as usize;
            let end = off + 6 + len;
            (len >= 10 && end <= d.len()).then(|| (d[off + 1], d[off + 2] & 1 != 0, &d[off + 6..end], end))
        }
        _ => None,
    }
}

pub fn main() {
    // The driver's own progress lines (bring-up, calibration) go to stderr like ours.
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_target(false)
        .with_level(false)
        .without_time()
        .with_ansi(false)
        .init();
    if let Err(e) = run() {
        log!("{e}");
        std::process::exit(1);
    }
}

/// How long to wait for the port while another usbfwd still holds it.
const BIND_WAIT: Duration = Duration::from_secs(15);

/// Binds our UDP port, waiting up to [BIND_WAIT] while it is taken: an earlier usbfwd can take
/// seconds to go after its run ends (one stuck sending to the adapter outlived its parent by 9 s),
/// and it lets go of the adapter as it goes. A new run started then failed at once.
fn bind_waiting(port: u16) -> io::Result<UdpSocket> {
    let start = Instant::now();
    let mut said = false;
    loop {
        match UdpSocket::bind(SocketAddrV4::new([127, 0, 0, 1].into(), port)) {
            Ok(sock) => {
                if said {
                    log!("port {port} free after {} ms", start.elapsed().as_millis());
                }
                return Ok(sock);
            }
            Err(e) if e.kind() == io::ErrorKind::AddrInUse && start.elapsed() < BIND_WAIT => {
                if !said {
                    said = true;
                    log!(
                        "UDP 127.0.0.1:{port} is taken (an earlier usbfwd still stopping?); waiting up to {} s",
                        BIND_WAIT.as_secs()
                    );
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(e) => return Err(io::Error::other(format!("cannot bind UDP 127.0.0.1:{port} ({e})"))),
        }
    }
}

fn run() -> io::Result<()> {
    sys::exit_with_parent();
    let mut args = std::env::args().skip(1);
    let (mut mac, mut port, mut peer, mut channel, mut bw, mut stop_file) = (None, 7770u16, "127.0.0.1:7771".to_string(), 149u8, 80u16, None);
    while let Some(a) = args.next() {
        let v = args.next().ok_or_else(usage)?;
        match a.as_str() {
            "--mac" => mac = parse_mac(&v),
            "--port" => port = v.parse().map_err(|_| usage())?,
            "--peer" => peer = v,
            "--channel" => channel = v.parse().map_err(|_| usage())?,
            "--bw" => bw = v.parse().map_err(|_| usage())?,
            "--stop-file" => stop_file = Some(std::path::PathBuf::from(v)),
            // Android: the usbfs fd of the adapter, from the app that holds USB permission.
            "--fd" => wirdrop_radio::usb::use_fd(v.parse().map_err(|_| usage())?),
            _ => return Err(usage()),
        }
    }
    let ours = mac.ok_or_else(|| {
        log!("--mac must be a unicast aa:bb:cc:dd:ee:ff");
        usage()
    })?;
    // The adapter: the one the environment names, else an RTL8912AU if plugged in, else the T3U
    // Nano.
    let usb = match (env_num("USBFWD_VID"), env_num("USBFWD_PID")) {
        (Some(vid), Some(pid)) => UsbId { vid, pid },
        _ if Usb::present(UsbId::RTL8912AU) => UsbId::RTL8912AU,
        _ => UsbId::T3U_NANO,
    };
    let rtw89 = rtl8922a::USB_IDS.contains(&usb);
    if !([20, 40, 80].contains(&bw) || rtw89 && bw == 160) {
        return Err(usage());
    }
    let bw_code = match bw {
        160 => 3,
        80 => 2,
        40 => 1,
        _ => 0,
    };
    let vht = parse_vht("USBFWD_DATA_VHT");
    let ack_vht = parse_vht("USBFWD_ACK_VHT").or(vht);
    let far_vht = parse_vht("USBFWD_FAR_VHT").unwrap_or(Vht::new(2, 5));
    let rates_mode = match std::env::var("USBFWD_RATES").as_deref() {
        // The RTL8912AU has its own: HE.
        _ if rtw89 || vht.is_none() => None,
        Ok("best") => Some(Mode::Best),
        Ok("survey") => Some(Mode::Survey),
        _ => None,
    };
    // The RTL8912AU sends data to peers with a strong signal at HE 2SS MCS11: a 1.26 GB video to an
    // iPhone went from 35.8 MB/s at VHT 2SS MCS7 to 50.2 MB/s (with no MPDU missing from a Block
    // Ack).
    let he_data = match std::env::var("USBFWD_DATA_HE") {
        Ok(s) => {
            let p: Vec<u8> = s.split('/').filter_map(|x| x.trim().parse().ok()).collect();
            (p.len() >= 2 && (1..=2).contains(&p[0]) && p[1] <= 11).then(|| (p[0], p[1]))
        }
        Err(_) => Some((2, 11)),
    }
    .filter(|_| rtw89);
    let reorder_ms = env_num::<u64>("USBFWD_REORDER_MS").unwrap_or(80);
    // Gathers pure TCP ACKs until the peer has been quiet this long, and for `hold` at most. The
    // RTL8912AU sends them when the peer's PPDU ends (USBFWD_ACK_EOF_US), so these two matter only
    // when that end was missed: too short, and ACKs also go out in the gaps while a PPDU comes in
    // pieces over USB, about three ACK frames for each PPDU. Receiving a 1.26 GB video, 100/500 us
    // gave 44.0 MB/s, 300/1500 gave 47.1, and with the PPDU's end 51 to 57. The T3U keeps 200/2000.
    let ack_quiet_us = env_num::<i64>("USBFWD_ACK_QUIET_US").unwrap_or(if rtw89 { 300 } else { 200 }).max(0);
    let ack_hold_us = env_num::<u64>("USBFWD_ACK_HOLD_US").unwrap_or(if rtw89 { 1500 } else { 2000 }).max(100);
    let tx_ba = env_num::<u32>("USBFWD_TX_BA").unwrap_or(0) != 0;
    let ack_vo = env_num::<u32>("USBFWD_ACK_VO").unwrap_or(0) != 0;
    let bfee = env_num::<u32>("USBFWD_BFEE").unwrap_or(0) != 0;

    let sock = bind_waiting(port)?;
    sock_tune(&sock);
    let peer_addr: SocketAddr = peer.parse().map_err(|_| usage())?;

    let ampdu_spec = std::env::var("USBFWD_AMPDU").unwrap_or_default();
    let ampdu_field = |i: usize| ampdu_spec.split('/').nth(i).and_then(|m| m.trim().parse::<u8>().ok());
    let ampdu_max = ampdu_field(1).unwrap_or(16);
    let ampdu_density = ampdu_field(2).unwrap_or(6).min(7);
    let country = std::env::var("USBFWD_COUNTRY")
        .ok()
        .and_then(|s| match s.trim().to_ascii_uppercase().as_bytes() {
            &[a, b] if a.is_ascii_alphabetic() && b.is_ascii_alphabetic() => Some([a, b]),
            _ => None,
        });
    // RTL8912AU: frames/KB put into one USB transfer (1: one each).
    let agg_spec = std::env::var("USBFWD_TX_AGG").unwrap_or_default();
    let agg_field = |i: usize| agg_spec.split('/').nth(i).and_then(|m| m.trim().parse::<usize>().ok());
    let usb_tx_agg = wirdrop_radio::rtl8922a::TxAgg::new(agg_field(0).unwrap_or(16), agg_field(1).unwrap_or(20) << 10);
    let cfg = Config {
        usb,
        channel,
        bw_mhz: bw,
        mac: ours,
        tx_power: env_num("USBFWD_TX_POWER"),
        // RTL8912AU: 32. An AWDL peer leaves the channel for tens of ms between its slots. Frames
        // waiting in the chip then used up 8 tries quickly and were dropped, and TCP halved its
        // speed (about 70 fast retransmits while sending 1.26 GB to an iPhone, at 23.2 MB/s). With
        // 32, the longer backoff lasts until the peer is back (1 fast retransmit): 35.8 MB/s with
        // the same settings. RTL8822BU too: sending a 270 MB video from the phone to an iPad with
        // 8, every TCP loss came as 25 segments (one A-MPDU, by our guess the chip's time limit of
        // 0x70 at VHT 1/2) or two to four times that, clustered in the slots where the iPad was on
        // a channel we can't follow (6, 149): 11,000 to 38,000 segments resent.
        retry_limit: env_num("USBFWD_RETRY_LIMIT").unwrap_or(32),
        igi: env_num("USBFWD_IGI"),
        ampdu_max,
        ampdu_density,
        country,
        usb_tx_agg,
        fast_hops: env_num::<u8>("USBFWD_FAST_HOPS").unwrap_or(1) != 0,
        ..Config::default()
    };
    let mut radio = Radio::open(cfg.clone())?;
    log!("adapter {} ({:04x}:{:04x})", radio.name(), radio.usb_id().vid, radio.usb_id().pid);
    let relay = Relay {
        ours,
        sock,
        peer: peer_addr,
        last_rssi: AtomicI64::new(-128),
        last_rx_ns: AtomicI64::new(0),
        eof_ns: AtomicI64::new(0),
        stats: Stats::default(),
        tx_ba,
        ack_vo,
        far_vht,
        far_rssi: env_num::<f32>("USBFWD_FAR_RSSI").unwrap_or(50.0),
        rate_step: Mutex::new(HashMap::new()),
        rates_mode,
        rates: Mutex::new(HashMap::new()),
        rates_logged: Mutex::new((Instant::now(), 0)),
        ba: Mutex::new(BaTable::default()),
        reorder_ms,
        ro: Mutex::new(HashMap::new()),
        bfee,
        bfer_want: Mutex::new(None),
        bfer_dirty: AtomicBool::new(false),
        rate_hist: Mutex::new(HashMap::new()),
        bw_hist: Default::default(),
        path: Mutex::new(PathStats::default()),
        last_ppdu: Mutex::new(-1),
        ndpa_logged: AtomicU64::new(0),
        stop: AtomicBool::new(false),
        peers: Mutex::new(HashMap::new()),
        data_peers: Mutex::new(HashMap::new()),
        reports: Mutex::new(HashMap::new()),
        reports_logged: AtomicU64::new(0),
        ba_view: Mutex::new(HashMap::new()),
        sw_bar: env_num::<u32>("USBFWD_SW_BAR").unwrap_or(1) != 0,
        heard: Mutex::new(HashMap::new()),
        data_rssi: Mutex::new(HashMap::new()),
        presence: Mutex::new(Presence::default()),
        crc: Mutex::new(Default::default()),
        last_data_ns: AtomicI64::new(0),
        ack_host_us: Mutex::new(Vec::new()),
        ack_air_us: Mutex::new(Vec::new()),
        bulk: Mutex::new(Bulk::EMPTY),
        prev_ppdu: AtomicU8::new(0),
        ppdu_bulk: AtomicBool::new(false),
        answers: Mutex::new(AnswerWindow::new()),
        check_answers: radio.rtw89().is_some(),
        answers_paused: Mutex::new(None),
        restart: AtomicBool::new(false),
        ack_quiet_us,
        home: AtomicU8::new(channel),
        primary: AtomicU8::new(channel),
        up: Mutex::new(Vec::with_capacity(UP_MAX)),
        up_batch: env_num::<u32>("USBFWD_UP_BATCH").unwrap_or(1) != 0,
        eof_event: wait::Event::new(),
        eof_wanted: AtomicBool::new(false),
    };
    if tx_ba {
        if radio.rtw89().is_some() {
            log!(
                "Block Ack mode on: A-MPDU of up to {ampdu_max} MPDUs to peers that agree, USB transfers of up to {} frames / {} KB",
                usb_tx_agg.frames,
                usb_tx_agg.bytes >> 10
            );
        } else {
            log!("Block Ack mode on: A-MPDU of up to {ampdu_max} MPDUs to peers that agree, USB TX aggregation 3");
        }
    }
    // AIFSN 2 without backoff: a best effort sender waits for AIFSN 3 and a backoff.
    let voice_access = |radio: &Radio| {
        if ack_vo {
            match radio.set_voice_access(34, 0, 2) {
                Ok(()) => log!("pure TCP ACKs through the voice queue: 34 us, no backoff"),
                Err(e) => log!("voice queue access: {e}"),
            }
        }
    };
    voice_access(&radio);
    let fmt_vht = |v: Option<Vht>| v.map(Vht::name).unwrap_or_else(|| "off".into());
    log!(
        "ch {channel}/{bw} MHz, mac {}, ack responder armed, retries {}, data {}{}, ack {}, far {}, reorder {reorder_ms} ms, ack pacing {ack_quiet_us}/{ack_hold_us} us, UDP 127.0.0.1:{port} <-> {peer}",
        mac_str(&ours),
        radio.cfg.retry_limit,
        he_data.map_or_else(|| fmt_vht(vht), |(n, m)| format!("HE {n}/{m}")),
        match rates_mode {
            Some(Mode::Best) => " at first, then the best rate measured",
            Some(Mode::Survey) => " at first, then all rates in turn",
            None => "",
        },
        fmt_vht(ack_vht),
        far_vht.name()
    );

    // When it was restarted: five times in 2 minutes, and we take it for a distant peer's weak link
    // and not the chip, and don't look for 2 minutes.
    let mut restarts: Vec<Instant> = Vec::new();
    loop {
        std::thread::scope(|s| {
            let rx_thread = std::thread::Builder::new().name("rx".into()).spawn_scoped(s, || {
                raise_thread();
                let mut rx = match radio.receiver(8) {
                    Ok(rx) => rx,
                    Err(e) => {
                        log!("{e}");
                        relay.stop.store(true, Relaxed);
                        return;
                    }
                };
                while !relay.stop.load(Relaxed) {
                    if let Err(e) = rx.next(|buf| radio.parse_with_c2h(buf, |f| relay.on_rx(&f), |m| relay.on_c2h(m))) {
                        if !relay.stop.load(Relaxed) {
                            log!("receive: {e}");
                        }
                        relay.stop.store(true, Relaxed);
                    }
                    relay.flush_up();
                }
            });
            let rx_thread = match rx_thread {
                Ok(t) => t,
                Err(e) => {
                    log!("receive thread: {e}");
                    relay.stop.store(true, Relaxed);
                    return;
                }
            };
            let _ = std::thread::Builder::new()
                .name("watchdog".into())
                .spawn_scoped(s, || watchdog(&radio, &relay));
            raise_thread();
            tx_loop(&radio, &relay, stop_file.clone(), bw_code, vht, ack_vht, he_data, ack_hold_us);
            relay.stop.store(true, Relaxed);
            radio.abort_rx();
            let _ = rx_thread.join();
        });
        if !relay.restart.swap(false, Relaxed) {
            break;
        }
        restarts.retain(|t| t.elapsed() < Duration::from_secs(120));
        restarts.push(Instant::now());
        if restarts.len() >= 5 {
            log!("brought the adapter up again 5 times in 2 minutes: it's the link, not the adapter; not checking for 2 minutes");
            *relay.answers_paused.lock().unwrap() = Some(Instant::now() + Duration::from_secs(120));
            restarts.clear();
        }
        let t = Instant::now();
        // The peers still remember us and send RTS or A-MPDUs right away, so the earlier address
        // CAM and Block Ack agreements go into the new chip.
        let peers = radio.peers();
        radio.close();
        radio = Radio::open(cfg.clone())?;
        // Back where the host had moved us, if it had.
        let home = relay.home.load(Relaxed);
        if home != radio.home()
            && let Err(e) = radio.tune(home)
        {
            log!("channel {home}: {e}; on {} again", radio.home());
            relay.home.store(radio.home(), Relaxed);
        }
        relay.primary.store(relay.home.load(Relaxed), Relaxed);
        radio.restore_peers(peers);
        voice_access(&radio);
        *relay.answers.lock().unwrap() = AnswerWindow::new();
        // Frames that piled up meanwhile come in as resent ones.
        let mut paused = relay.answers_paused.lock().unwrap();
        let hold = Instant::now() + Duration::from_secs(4);
        if paused.is_none_or(|t| t < hold) {
            *paused = Some(hold);
        }
        drop(paused);
        relay.stop.store(false, Relaxed);
        log!("adapter up again in {} ms", t.elapsed().as_millis());
    }
    relay.print_stats(&radio);
    radio.close();
    log!("stopped");
    Ok(())
}

/// The watchdog, every 2 s: the dynamic initial gain, limited by the weakest AWDL peer heard in the
/// last 10 s (coverage mode if none was). With the RTL8822B also the EDCCA threshold that follows
/// it, and transmit power tracking.
fn watchdog(radio: &Radio, relay: &Relay) {
    let mut dm = Dm::default();
    dm.edcca = env_num::<u32>("USBFWD_EDCCA").unwrap_or(0) != 0;
    dm.pwr_track = env_num::<u32>("USBFWD_PWRTRACK").unwrap_or(0) != 0;
    let tx_power = radio.cfg.tx_power.unwrap_or(0x3f);
    let mut runs = 0u32;
    let mut logged_igi = 0u8;
    while !relay.stop.load(Relaxed) {
        for _ in 0..20 {
            if relay.stop.load(Relaxed) {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        relay.forget_silent();
        let min_rssi = {
            // The weakest of the peers that are transferring (tens of data frames in 2 s), else the
            // weakest that recently sent data, else the weakest AWDL peer heard: with a gain set
            // for a weak idle device, a phone at arm's length overdrives the receiver.
            let mut data = relay.data_rssi.lock().unwrap();
            data.retain(|_, (_, t, _)| t.elapsed() < Duration::from_secs(10));
            let mut peers = relay.peers.lock().unwrap();
            peers.retain(|_, (_, t)| t.elapsed() < Duration::from_secs(10));
            let busy = data.values().filter(|(_, _, n)| *n >= 20).map(|(r, _, _)| *r as u8).min();
            let linked = data.values().map(|(r, _, _)| *r as u8).min();
            data.values_mut().for_each(|e| e.2 = 0);
            busy.or(linked).or_else(|| peers.values().map(|(r, _)| *r as u8).min())
        };
        if let Some(chip) = radio.rtw89() {
            if radio.cfg.igi.is_none() {
                match chip.watchdog(radio.cfg.bw_mhz, min_rssi) {
                    Ok(rep) => {
                        runs += 1;
                        if runs % 15 == 1 || rep.pd.abs_diff(logged_igi) >= 2 {
                            logged_igi = rep.pd;
                            log!(
                                "watchdog: packet detect floor {} (weakest peer RSSI {})",
                                if rep.pd == 0 {
                                    "off".to_string()
                                } else {
                                    format!("{} dBm", rep.floor_dbm)
                                },
                                min_rssi.map(|r| r.to_string()).unwrap_or_else(|| "-".into())
                            );
                        }
                    }
                    Err(e) => log!("watchdog: {e}"),
                }
            }
            continue;
        }
        let Some(chip) = radio.rtw88() else { continue };
        if radio.cfg.igi.is_some() {
            if let Ok(c) = chip.counters() {
                relay.add_crc(&c);
            }
            continue;
        }
        match chip.watchdog(&mut dm, min_rssi, tx_power) {
            Ok(rep) => {
                relay.add_crc(&rep.counters);
                runs += 1;
                if rep.iqk || runs % 15 == 1 || rep.igi.abs_diff(logged_igi) >= 4 {
                    logged_igi = rep.igi;
                    log!(
                        "watchdog: false alarms {} | IGI 0x{:02x} (weakest peer RSSI {}) | thermal {} (efuse {}){}",
                        rep.false_alarms,
                        rep.igi,
                        min_rssi.map(|r| r.to_string()).unwrap_or_else(|| "-".into()),
                        rep.thermal.map(|t| t.to_string()).unwrap_or_else(|| "-".into()),
                        chip.efuse.thermal_meter,
                        if rep.iqk { ", IQK again" } else { "" }
                    );
                }
            }
            Err(e) => log!("watchdog: {e}"),
        }
    }
}

/// Moves the radio to the channel the host asked for ([Radio::tune]) and counts the time it
/// took: within our 80 MHz only the primary channel; elsewhere, our new home.
fn move_primary(radio: &Radio, relay: &Relay, ch: u8) {
    if relay.primary.load(Relaxed) == ch {
        return;
    }
    let s = &relay.stats;
    let t = Instant::now();
    match radio.tune(ch) {
        Ok(Tuned::Switched) => {
            let from = relay.home.swap(ch, Relaxed);
            relay.primary.store(ch, Relaxed);
            s.home_moves.fetch_add(1, Relaxed);
            log!("moved from channel {from} to channel {ch} in {} ms", t.elapsed().as_millis());
        }
        Ok(Tuned::Hopped) => {
            let us = t.elapsed().as_micros() as u64;
            let from = relay.home.swap(ch, Relaxed);
            relay.primary.store(ch, Relaxed);
            s.hop_us.fetch_add(us, Relaxed);
            s.hop_max_us.fetch_max(us, Relaxed);
            if s.hops.fetch_add(1, Relaxed) < 3 {
                log!("hopped from channel {from} to channel {ch} in {us} us");
            }
        }
        Ok(Tuned::Primary) => {
            let us = t.elapsed().as_micros() as u64;
            relay.primary.store(ch, Relaxed);
            s.move_us.fetch_add(us, Relaxed);
            s.move_max_us.fetch_max(us, Relaxed);
            if s.moves.fetch_add(1, Relaxed) < 3 {
                log!("moved to primary channel {ch} in {us} us");
            }
        }
        Err(e) => {
            if s.move_fail.fetch_add(1, Relaxed) < 3 {
                log!("primary channel {ch}: {e}");
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn tx_loop(
    radio: &Radio,
    relay: &Relay,
    stop_file: Option<std::path::PathBuf>,
    bw_code: u8,
    vht: Option<Vht>,
    ack_vht: Option<Vht>,
    he_data: Option<(u8, u8)>,
    ack_hold_us: u64,
) {
    const BATCH: usize = 32;
    let mut buf = vec![0u8; 65536];
    // Frame, rate, A-MPDU, no ACK, transmit report number
    type Queued = (Vec<u8>, TxRate, bool, bool, Option<u8>, bool);
    let mut pool: Vec<Queued> = Vec::with_capacity(BATCH);
    // Joins data frames that the host sends one after the other to one peer into an A-MSDU of up to
    // this size (MPDU bytes; 0 = don't): the limit is how many frames the chip takes in a USB
    // transfer and an A-MPDU, so with 4 or 5 MSDUs in each, sending to an iPhone goes from 46.8 to
    // about 73 MB/s.
    let amsdu_max = env_num::<usize>("USBFWD_TX_AMSDU")
        .unwrap_or(if radio.rtw89().is_some() { 7935 } else { 0 })
        .min(7935);
    // While TCP ACKs are held, keeps looking for what came in and for the time to send them,
    // instead of sleeping in recv_from (whose timeout of 1 ms is really about 1.5 ms).
    let ack_poll = env_num::<u32>("USBFWD_ACK_POLL").unwrap_or(1) != 0;
    // The A-MSDU being joined: frame, receiver, number of MSDUs, rate, no ACK.
    type Merging = (Vec<u8>, [u8; 6], usize, u8, bool);
    let mut merge: Option<Merging> = None;
    // What was joined, as a frame to send: in its original form if it is only one.
    let merged = |m: Merging| -> (Vec<u8>, u8, bool) {
        let (mut f, _, k, rate, noack) = m;
        if k == 1 {
            let mut d = Vec::with_capacity(f.len() - 14);
            d.extend_from_slice(&f[..26]);
            d[24] &= !0x80;
            d.extend_from_slice(&f[26 + 14..]);
            return (d, rate, noack);
        }
        relay.stats.tx_amsdu.fetch_add(1, Relaxed);
        relay.stats.tx_amsdu_msdus.fetch_add(k as u64, Relaxed);
        f.shrink_to_fit();
        (f, rate, noack)
    };
    // Only the RTL8822B's firmware answers transmit reports.
    let report_every = if radio.has_tx_reports() {
        env_num::<u32>("USBFWD_TX_REPORT").unwrap_or(8)
    } else {
        0
    };
    let (rpt_count, rpt_sn) = (std::cell::Cell::new(0u32), std::cell::Cell::new(0u8));
    let mut last = Instant::now();
    let mut last_stop = last;
    let mut last_bf = last;
    let mut bfer_armed: Option<[u8; 6]> = None;
    // The ACK waiting for a quiet moment. Only this thread sends.
    let mut pend: Option<(Vec<u8>, u8, bool, u32)> = None;
    let mut pend_since = Instant::now();
    // Sends the held ACKs this long after a peer's PPDU ends (0 = don't look): by then the host's
    // ACKs for its data (after about 35 us, in the median) are all here, so it is once for each
    // PPDU.
    let ack_eof = env_num::<i64>("USBFWD_ACK_EOF_US")
        .unwrap_or(if radio.rtw89().is_some() { 60 } else { 0 })
        .max(0)
        * 1000;
    if ack_eof > 0 {
        log!("TCP ACKs let go {} us after a PPDU ends", ack_eof / 1000);
    }
    // When ACKs were last sent (now_ns): only PPDUs that ended after it count.
    let mut released_ns = 0i64;
    // How to wait for the end of a PPDU with ACKs held (USBFWD_ACK_WAIT). Polling takes 40% of a
    // core while receiving. Sleeping, the rx thread wakes us when the PPDU ends, and we poll only
    // for ack_eof after that. What the host sent meanwhile is read on waking: it couldn't have gone
    // out anyway, with the peer's PPDU on the air. The RTL8822B doesn't show the end of a PPDU and
    // has to measure the quiet in µs, so it polls.
    let ack_wait = if ack_eof > 0 {
        env_num::<i64>("USBFWD_ACK_WAIT").unwrap_or(1).max(0)
    } else {
        0
    };
    let timer = wait::Timer::new();
    // Frames taken from the host so far, and the count last told to it (TAKEN_REPORT).
    let (mut taken, mut told, mut told_at) = (0u64, 0u64, Instant::now());
    let mut strangers = 0u64;
    // How often to wake up with nothing to do (ms), to look at the reorder buffer's deadline (80
    // ms) and at stopped windows. What the host sends wakes us at once. With USBFWD_ACK_POLL=0, 1
    // ms while ACKs are held.
    const IDLE_MS: i32 = 10;
    let release = |pend_since: Instant, released_ns: i64| -> bool {
        let now = now_ns();
        let eof = relay.eof_ns.load(Relaxed);
        (ack_eof > 0 && eof > released_ns && now - eof >= ack_eof)
            || now - relay.last_rx_ns.load(Relaxed) >= relay.ack_quiet_us * 1000
            || pend_since.elapsed() >= Duration::from_micros(ack_hold_us)
    };
    let flush = |pool: &mut Vec<Queued>| {
        if pool.is_empty() {
            return;
        }
        let frames: Vec<TxFrame> = pool
            .iter()
            .map(|(d, r, a, n, rp, v)| TxFrame {
                data: d,
                rate: *r,
                ampdu: *a,
                no_ack: *n,
                report: *rp,
                voice: *v,
            })
            .collect();
        let n = frames.len() as u64;
        match radio.send(&frames) {
            Ok(ok) => {
                relay.stats.tx.fetch_add(ok as u64, Relaxed);
                relay.stats.tx_fail.fetch_add(n - ok as u64, Relaxed);
            }
            Err(e) => {
                relay.stats.tx_fail.fetch_add(n, Relaxed);
                log!("send: {e}");
            }
        }
        pool.clear();
    };
    // Pure TCP ACKs go as plain data outside the Block Ack session: inside it, one ACK that the
    // half-duplex link lost would hold all the ACKs after it in the peer's reorder buffer.
    let air = |pool: &mut Vec<Queued>, f: &[u8], rate: u8, noack: bool, v: Option<Vht>, pure: bool| {
        if pool.len() == BATCH {
            flush(pool);
        }
        let unicast_data = f.len() >= 24 && f[0] & 0x0c == 0x08 && f[4] & 1 == 0;
        let mut d = if relay.tx_ba && pure && f.len() >= 26 && f[0] == 0x88 && f[24] & 0x80 == 0 {
            let mut d = Vec::with_capacity(f.len() - 2);
            d.extend_from_slice(&f[..24]);
            d[0] = 0x08; // QoS data -> data, without the QoS control field
            d.extend_from_slice(&f[26..]);
            d
        } else {
            f.to_vec()
        };
        let session = relay.prepare_tx(&mut d);
        let use_vht = v.filter(|_| unicast_data).map(|v| {
            if pure {
                relay.rate_for(&f[4..10], v)
            } else {
                let sn = session.then(|| u16::from_le_bytes([d[22], d[23]]) >> 4);
                relay.data_rate(&f[4..10], v, sn)
            }
        });
        let agg = session && use_vht.is_some();
        let r = match use_vht {
            // Data to a peer whose rate wasn't lowered (a strong signal) goes as HE.
            Some(rv) if !pure && v.is_some_and(|v| (v.nss, v.mcs) == (rv.nss, rv.mcs)) && he_data.is_some() => {
                let (nss, mcs) = he_data.unwrap_or((2, 7));
                TxRate::he(nss, mcs, bw_code, true, true)
            }
            Some(v) => v.on(bw_code, relay.home.load(Relaxed) <= 14),
            None => TxRate::legacy(rate),
        };
        if use_vht.is_some() {
            relay.stats.tx_vht.fetch_add(1, Relaxed);
        }
        if agg {
            relay.stats.tx_agg.fetch_add(1, Relaxed);
        }
        // Asks the firmware whether every Nth unicast data frame was acknowledged.
        let mut report = None;
        if unicast_data && report_every > 0 {
            rpt_count.set(rpt_count.get() + 1);
            if rpt_count.get() % report_every == 0 {
                let sn = (rpt_sn.get() + 1) & 0x3f;
                rpt_sn.set(sn);
                relay.reports.lock().unwrap().insert(
                    sn,
                    Asked {
                        ampdu: agg,
                        at: Instant::now(),
                    },
                );
                report = Some(sn);
            }
        }
        pool.push((d, r, agg, noack, report, pure && relay.ack_vo));
    };
    while !relay.stop.load(Relaxed) {
        let got = if ack_poll && pend.is_some() {
            loop {
                if pending(&relay.sock) {
                    break relay.sock.recv_from(&mut buf);
                }
                if release(pend_since, released_ns) {
                    break Err(io::Error::from(io::ErrorKind::WouldBlock));
                }
                let eof_seen = relay.eof_ns.load(SeqCst) > released_ns;
                if ack_wait == 0 || eof_seen || ack_wait > 1 && pend_since.elapsed() < Duration::from_micros(ack_wait as u64) {
                    std::thread::yield_now();
                    continue;
                }
                // Until a PPDU ends, or the quiet time or the holding limit is reached.
                relay.eof_wanted.store(true, SeqCst);
                if relay.eof_ns.load(SeqCst) <= released_ns {
                    let quiet = relay.last_rx_ns.load(Relaxed) + relay.ack_quiet_us * 1000 - now_ns();
                    let hold = ack_hold_us as i64 * 1000 - pend_since.elapsed().as_nanos() as i64;
                    timer.wait(&relay.eof_event, quiet.min(hold) / 1000);
                }
                relay.eof_wanted.store(false, SeqCst);
            }
        } else if readable(&relay.sock, if pend.is_some() { 1 } else { IDLE_MS }) {
            relay.sock.recv_from(&mut buf)
        } else {
            Err(io::Error::from(io::ErrorKind::WouldBlock))
        };
        let now = Instant::now();
        let ack_quiet_us = relay.ack_quiet_us;
        if relay.reorder_ms > 0 {
            let before = relay.stats.rx_fwd.load(Relaxed);
            relay.ro_tick(now);
            if relay.stats.rx_fwd.load(Relaxed) != before {
                relay.flush_up();
            }
        }
        for (peer, ssn) in relay.stalled_windows() {
            let n = relay.stats.bar_sent.fetch_add(1, Relaxed);
            if n < 5 || n.is_multiple_of(100) {
                log!("{}'s receive window stalled; Block Ack Request to sequence {ssn}", mac_str(&peer));
            }
            pool.push((bar_frame(&peer, &relay.ours, ssn), TxRate::legacy(48), false, false, None, false));
        }
        if let Some((d, rate, noack, _)) = pend.as_ref()
            && release(pend_since, released_ns)
        {
            relay.stats.ack_paced.fetch_add(1, Relaxed);
            let (d, rate, noack) = (d.clone(), *rate, *noack);
            pend = None;
            released_ns = now_ns();
            ack_latency(relay, &relay.ack_air_us);
            air(&mut pool, &d, rate, noack, ack_vht, true);
        }
        if now - last >= Duration::from_secs(10) {
            last = now;
            relay.print_stats(radio);
        }
        if now - last_stop >= Duration::from_millis(500) {
            last_stop = now;
            if stop_file.as_ref().is_some_and(|p| p.exists()) {
                break;
            }
        }
        if relay.bfee && relay.bfer_dirty.load(Relaxed) && now - last_bf >= Duration::from_secs(1) {
            last_bf = now;
            relay.bfer_dirty.store(false, Relaxed);
            let want = *relay.bfer_want.lock().unwrap();
            if let Some(m) = want
                && bfer_armed != Some(m)
            {
                let ok = radio.arm_beamformee(m).is_ok();
                bfer_armed = Some(m);
                log!("beamformee for {} {}", mac_str(&m), if ok { "armed" } else { "REFUSED" });
            }
        }
        match got {
            Ok((_, from)) if from != relay.peer => {
                strangers += 1;
                if strangers.is_power_of_two() {
                    log!(
                        "ignored {strangers} datagram(s) that aren't from the host ({}), last from {from}",
                        relay.peer
                    );
                }
            }
            Ok((n, _)) => {
                if n == 4 && buf[0] == 3 {
                    // The host asks to move to another primary channel in the same 80 MHz: frames
                    // received before that go out first.
                    if let Some((d, r, na)) = merge.take().map(merged) {
                        air(&mut pool, &d, r, na, vht, false);
                    }
                    flush(&mut pool);
                    move_primary(radio, relay, buf[1]);
                    continue;
                }
                let mut off = 0;
                while let Some((rate, noack, f, next)) = host_record(&buf[..n], off) {
                    off = next;
                    taken += 1;
                    let ack = (f[4] & 1 == 0).then(|| pure_ack(f)).flatten();
                    if ack.is_some() {
                        ack_latency(relay, &relay.ack_host_us);
                    }
                    match ack.filter(|_| ack_quiet_us > 0) {
                        Some(ackno) => {
                            // Cumulative: keep the one further ahead.
                            let newer = pend.as_ref().is_none_or(|p| ackno.wrapping_sub(p.3) as i32 >= 0);
                            if pend.is_some() {
                                relay.stats.ack_merged.fetch_add(1, Relaxed);
                            } else {
                                pend_since = now;
                            }
                            if newer {
                                pend = Some((f.to_vec(), rate, noack, ackno));
                            }
                        }
                        None => {
                            if let Some((d, rate, noack, _)) = pend.take() {
                                relay.stats.ack_paced.fetch_add(1, Relaxed);
                                released_ns = now_ns();
                                ack_latency(relay, &relay.ack_air_us);
                                air(&mut pool, &d, rate, noack, ack_vht, true);
                            }
                            if ack.is_some() {
                                ack_latency(relay, &relay.ack_air_us);
                            }
                            let dst: [u8; 6] = f[4..10].try_into().unwrap();
                            // Large QoS data that isn't a pure ACK (TID 0, no +HTC, not an A-MSDU
                            // yet), to a unicast peer whose Block Ack agreement allows A-MSDUs.
                            let mergeable = amsdu_max > 0
                                && relay.tx_ba
                                && ack.is_none()
                                && f.len() >= BULK
                                && f[0] == 0x88
                                && f[1] & 0x80 == 0
                                && dst[0] & 1 == 0
                                && f[24] & 0x8f == 0
                                && relay.amsdu_ok(&dst);
                            if mergeable {
                                // A subframe: DA, SA, length (big endian), payload, and padding to
                                // 4 bytes before the next.
                                let payload = &f[26..];
                                let fits = merge.as_ref().is_some_and(|(m, d, k, ..)| {
                                    *d == dst && *k < 8 && 26 + (m.len() - 26).next_multiple_of(4) + 14 + payload.len() <= amsdu_max
                                });
                                if fits {
                                    let m = merge.as_mut().unwrap();
                                    while !(m.0.len() - 26).is_multiple_of(4) {
                                        m.0.push(0);
                                    }
                                    m.0.extend_from_slice(&f[4..16]);
                                    m.0.extend_from_slice(&(payload.len() as u16).to_be_bytes());
                                    m.0.extend_from_slice(payload);
                                    m.2 += 1;
                                } else {
                                    if let Some((d, r, na)) = merge.take().map(merged) {
                                        air(&mut pool, &d, r, na, vht, false);
                                    }
                                    let mut m = Vec::with_capacity(amsdu_max);
                                    m.extend_from_slice(&f[..26]);
                                    m[24] |= 0x80;
                                    m.extend_from_slice(&f[4..16]);
                                    m.extend_from_slice(&(payload.len() as u16).to_be_bytes());
                                    m.extend_from_slice(payload);
                                    merge = Some((m, dst, 1, rate, noack));
                                }
                            } else {
                                if let Some((d, r, na)) = merge.take().map(merged) {
                                    air(&mut pool, &d, r, na, vht, false);
                                }
                                air(&mut pool, f, rate, noack, vht, false);
                            }
                        }
                    }
                }
                // Frames already waiting join this batch, so that the radio gets them all at once.
                if pool.len() < BATCH && pending(&relay.sock) {
                    continue;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut => {}
            Err(_) => {}
        }
        if let Some((d, r, na)) = merge.take().map(merged) {
            air(&mut pool, &d, r, na, vht, false);
        }
        flush(&mut pool);
        // Tell the host how many of its frames the radio has taken, so that it keeps no more than
        // it chooses on their way here: what it sends faster than the air carries otherwise waits
        // in this socket's buffer (megabytes), where it can't put a TCP resend first.
        // Said again now and then even with nothing new, so that a lost report can't leave the host
        // waiting, and it knows we report.
        let since = told_at.elapsed();
        if taken != told && (taken - told >= TAKEN_EVERY || since >= TAKEN_GAP) || since >= TAKEN_AGAIN {
            let mut m = [0u8; 12];
            m[0] = TAKEN_REPORT;
            m[4..].copy_from_slice(&taken.to_le_bytes());
            let _ = relay.sock.send_to(&m, relay.peer);
            (told, told_at) = (taken, Instant::now());
        }
    }
    flush(&mut pool);
}

/// To the host: 4, 0, 0, 0, then the number of its frames (records) handed to the radio so far
/// (u64 LE). A host that doesn't know it ignores it.
const TAKEN_REPORT: u8 = 4;
/// Told after this many more frames, or this long after the last time if fewer.
const TAKEN_EVERY: u64 = 16;
const TAKEN_GAP: Duration = Duration::from_millis(1);
/// Told at least this often.
const TAKEN_AGAIN: Duration = Duration::from_millis(50);

#[cfg(test)]
mod tests {
    use super::*;

    /// The rule by which 802.11 receive reordering takes a BAR: 1..2048 ahead of the window start,
    /// it moves there.
    fn take_bar(win: u16, ssn: u16) -> u16 {
        if (1..2048).contains(&(ssn.wrapping_sub(win) & 0xfff)) {
            ssn
        } else {
            win
        }
    }

    #[test]
    fn far_behind_window_moves_to_our_last_frames_in_two_steps() {
        for ssn in [0u16, 1, 100, 2047, 2048, 4000, 4095] {
            for gap in [2048u16, 2400, 3000, 4000, 4095] {
                let next = (ssn + gap) & 0xfff;
                let (mid, to) = far_bars(ssn, next).unwrap();
                let win = take_bar(take_bar(ssn, mid), to);
                assert_eq!(win, to, "ssn {ssn} gap {gap}");
                // Our next frame is inside the peer's window (in the half ahead).
                assert_eq!(next.wrapping_sub(win) & 0xfff, WIN as u16);
            }
        }
    }

    #[test]
    fn data_on_channel_6_goes_as_ht() {
        let name = |v: Vht, on_2g| (rate_name(v.on(2, on_2g).rate), v.on(2, on_2g).bw);
        assert_eq!(name(Vht::new(2, 5), false), ("VHT2SS_MCS5".into(), 2));
        assert_eq!(name(Vht::new(2, 5), true), ("HT_MCS13".into(), 0));
        assert_eq!(name(Vht::new(1, 2), true), ("HT_MCS2".into(), 0));
        assert_eq!(name(Vht::new(2, 9), true), ("HT_MCS15".into(), 0));
    }

    #[test]
    fn near_window_is_left_to_the_stall_check() {
        assert_eq!(far_bars(10, 10), None);
        assert_eq!(far_bars(10, 10 + 2047), None);
        assert_eq!(far_bars(4000, 100), None);
    }
}
