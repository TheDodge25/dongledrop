//! Which rate to send a peer's data at, measured while a transfer runs (USBFWD_RATES).
//!
//! How well a rate works changes from one second to the next, above all with two streams: whether
//! the two can be told apart depends on where the devices are and what is around them. Sending 520
//! MB with two streams at 64-QAM 2/3 went at 20 MB/s for some seconds, against 15 with one, and lost
//! half the frames in others. Apple devices sending to us move between one and two streams as well.
//!
//! So a transfer starts at one stream, 64-QAM 2/3, which has worked everywhere. Once it runs, a
//! short burst now and then goes at another rate. The Block Acks tell how many of the frames sent at
//! each rate got there, and the rate that should carry the most is the one used. (It is the idea of
//! minstrel_ht in the Linux kernel.)

use std::time::{Duration, Instant};

/// A way to send: spatial streams, MCS (VHT's numbers), LDPC instead of the convolutional code, and
/// the short guard interval.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Way {
    pub nss: u8,
    pub mcs: u8,
    pub ldpc: bool,
    pub sgi: bool,
}

const fn way(nss: u8, mcs: u8, ldpc: bool) -> Way {
    Way { nss, mcs, ldpc, sgi: false }
}

/// All the ways, each slower one before the faster ones, and each without LDPC before the same with.
pub const WAYS: [Way; 13] = [
    way(1, 3, false),
    way(1, 3, true),
    way(1, 5, false),
    way(1, 5, true),
    way(1, 7, false),
    way(1, 7, true),
    way(2, 4, false),
    way(2, 4, true),
    way(2, 5, false),
    way(2, 5, true),
    way(2, 7, false),
    way(2, 7, true),
    Way {
        nss: 2,
        mcs: 7,
        ldpc: true,
        sgi: true,
    },
];
/// Where a transfer starts (1/5), and the same with LDPC.
pub const BASE: usize = 2;
const BASE_LDPC: usize = 3;
/// What [Mode::Survey] goes through.
const SURVEY: [usize; 9] = [2, 3, 4, 5, 7, 8, 9, 11, 12];

impl Way {
    pub fn name(self) -> String {
        format!(
            "{}/{}{}{}",
            self.nss,
            self.mcs,
            if self.ldpc { " LDPC" } else { "" },
            if self.sgi { " short GI" } else { "" }
        )
    }

    /// The time on the air of one full-size frame in an A-MPDU at 80 MHz, in µs. (At 40 MHz each
    /// takes 2.2 times as long, which changes little in the order.)
    fn frame_us(self) -> f32 {
        const ONE_STREAM: [f32; 10] = [29.3, 58.5, 87.8, 117.0, 175.5, 234.0, 263.3, 292.5, 351.0, 390.0];
        let mbps = ONE_STREAM[usize::from(self.mcs.min(9))] * f32::from(self.nss) * if self.sgi { 1.11 } else { 1.0 };
        1560.0 * 8.0 / mbps
    }

    /// How many frames per ms get through when this part of them (0 to 1) goes missing. A missing
    /// frame costs more than its own time: those after it wait for it, and the next A-MPDUs get
    /// shorter. The power is from sends at 2/5 and 1/5 in turns: with about half missing, 2/5 gave
    /// 0.7 of what 1/5 did, and 1.3 with few missing.
    fn score(self, missing: f32) -> f32 {
        /// Frames in an A-MPDU, and the time each A-MPDU takes besides them (preamble, waiting for
        /// the channel, Block Ack), in µs.
        const FRAMES: f32 = 24.0;
        const AROUND: f32 = 300.0;
        1000.0 * FRAMES * (1.0 - missing).max(0.0).powf(1.5) / (AROUND + FRAMES * self.frame_us())
    }
}

/// Frames in a burst that tries another way: about 4% of what goes out between two. (Two or more
/// A-MPDUs, because one with frames sent two ways tells nothing.)
const BURST: u32 = 64;
/// The same in a survey, where nothing else goes out.
const SURVEY_BURST: u32 = 256;
const PROBE_EVERY: Duration = Duration::from_millis(100);
/// Block Acks (none more than [SILENCE] after the last) before anything but [BASE] is tried: an idle
/// peer hardly hears us at first.
const STEADY: u32 = 32;
/// After this long without a Block Ack, a transfer starts over. A peer's schedule can leave it away
/// for half a second.
const SILENCE: Duration = Duration::from_secs(1);
/// Two streams only for a peer that sent with two itself this recently: it has two antennas, and
/// they are on.
const TWO_STREAMS_WITHIN: Duration = Duration::from_secs(5);
/// A way counts as measured from this many frames on, for this long.
const ENOUGH: f32 = 20.0;
const FRESH: Duration = Duration::from_secs(3);
/// About how many of the newest frames count, and how many of those before a break of [BREAK].
const LATEST: f32 = 400.0;
const BEFORE_BREAK: f32 = 20.0;
const BREAK: Duration = Duration::from_millis(200);
/// Another way has to look better by this factor.
const BETTER: f32 = 1.1;
/// How long until a way is tried again: at first, and at most, after several times in vain. (If
/// nothing at all got there, at once the longest: the frames are tried 32 times each, up to 0.1 s.)
const AGAIN: Duration = Duration::from_millis(300);
const AGAIN_MAX: Duration = Duration::from_secs(8);
/// So many frames without a Block Ack: nothing gets through.
const UNANSWERED_MAX: u32 = 256;
/// With this part missing at the way in use, go slower even if nothing better is known.
const TOO_MANY_MISSING: f32 = 0.4;
/// A Block Ack covers this many numbers, and no frame this far behind the newest is still on its way.
const WINDOW: u16 = 64;
/// The time between two Block Acks counts as sending up to this; the peer was away otherwise.
const NEXT_ACK: Duration = Duration::from_millis(10);
/// How often to look at which way is best.
const LOOK_EVERY: Duration = Duration::from_millis(20);

/// What to do with the measurements.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Use the best way.
    Best,
    /// Go through many of them in turn, to see how each does.
    Survey,
}

/// Everything seen of a way, for the log.
#[derive(Clone, Copy, Debug)]
pub struct Total {
    pub tried: u32,
    pub missing: u32,
    /// Block Acks, each for one A-MPDU.
    pub acks: u32,
    /// Frames that got there in A-MPDUs right after another one sent this way, and the time from
    /// each Block Ack to the next: how fast the way really is.
    pub timed: u32,
    pub time: Duration,
}

impl Total {
    const NOTHING: Total = Total {
        tried: 0,
        missing: 0,
        acks: 0,
        timed: 0,
        time: Duration::ZERO,
    };

    /// Frames per ms.
    pub fn speed(&self) -> f32 {
        self.timed as f32 / (1000.0 * self.time.as_secs_f32()).max(0.001)
    }
}

/// How a way has done lately.
#[derive(Clone, Copy, Debug)]
struct Seen {
    tried: f32,
    missing: f32,
    at: Option<Instant>,
    /// When it may be tried next, and how long after that if it does badly again.
    next: Option<Instant>,
    again: Duration,
    /// Since the last [Rates::take_totals].
    total: Total,
}

impl Seen {
    const NOTHING: Seen = Seen {
        tried: 0.0,
        missing: 0.0,
        at: None,
        next: None,
        again: AGAIN,
        total: Total::NOTHING,
    };

    fn add(&mut self, tried: u32, missing: u32, now: Instant) {
        if self.at.is_some_and(|t| now.saturating_duration_since(t) >= BREAK) {
            self.keep(BEFORE_BREAK);
        }
        self.at = Some(now);
        self.tried += tried as f32;
        self.missing += missing as f32;
        self.keep(LATEST);
        self.total.tried += tried;
        self.total.missing += missing;
    }

    /// Lets what was seen count as no more than this many frames.
    fn keep(&mut self, most: f32) {
        if self.tried > most {
            self.missing *= most / self.tried;
            self.tried = most;
        }
    }

    /// Wait before trying it (again), longer each time until it does well.
    fn wait(&mut self, now: Instant) {
        self.next = Some(now + self.again);
        self.again = (self.again * 2).min(AGAIN_MAX);
    }

    /// The part missing (0 to 1), if there is enough to go by.
    fn part(&self, now: Instant) -> Option<f32> {
        let fresh = self.at.is_some_and(|t| now.saturating_duration_since(t) < FRESH);
        (fresh && self.tried >= ENOUGH).then(|| self.missing / self.tried)
    }

    fn forget(&mut self) {
        (self.tried, self.missing, self.at) = (0.0, 0.0, None);
    }
}

/// A change of the way in use.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Change {
    pub from: Way,
    pub to: Way,
    /// The part missing at each, in percent.
    pub missing: (Option<u32>, Option<u32>),
}

/// One peer.
pub struct Rates {
    mode: Mode,
    using: usize,
    seen: [Seen; WAYS.len()],
    /// The peer takes LDPC: [BASE_LDPC] did as well as [BASE].
    ldpc: bool,
    burst: Option<(usize, u32)>,
    last_burst: Option<Instant>,
    survey_at: usize,
    steady: u32,
    unanswered: u32,
    last_ba: Option<Instant>,
    last_look: Option<Instant>,
    two_streams: Option<Instant>,
    /// The way each sequence number last went ([NONE]: not known), whether it got there, and the
    /// newest one a Block Ack showed.
    sent: Box<[u8; 4096]>,
    got: Box<[u64; 64]>,
    newest: Option<u16>,
    /// Block Acks for frames sent more than one way, and those of them where some of each got there.
    mixed: u32,
    mixed_arrived: u32,
    /// The way of the last A-MPDU, if known, and when its Block Ack came.
    last_ampdu: Option<(usize, Instant)>,
}

const NONE: u8 = 0xff;

impl Rates {
    pub fn new(mode: Mode) -> Rates {
        Rates {
            mode,
            using: BASE,
            seen: [Seen::NOTHING; WAYS.len()],
            ldpc: false,
            burst: None,
            last_burst: None,
            survey_at: 0,
            steady: 0,
            unanswered: 0,
            last_ba: None,
            last_look: None,
            two_streams: None,
            sent: Box::new([NONE; 4096]),
            got: Box::new([0; 64]),
            newest: None,
            mixed: 0,
            mixed_arrived: 0,
            last_ampdu: None,
        }
    }

    /// A frame came from the peer, sent with this many streams.
    pub fn heard(&mut self, streams: u8, now: Instant) {
        if streams >= 2 {
            self.two_streams = Some(now);
        }
    }

    /// A new Block Ack session: its numbers start anew.
    pub fn new_session(&mut self) {
        self.sent.fill(NONE);
        self.got.fill(0);
        self.newest = None;
        self.unanswered = 0;
    }

    /// The way for the next frame of a Block Ack session, which has this sequence number.
    pub fn next(&mut self, sn: u16, now: Instant) -> usize {
        if self.last_ba.is_none_or(|t| now.saturating_duration_since(t) >= SILENCE) {
            self.start_over();
        }
        let way = self.pick(now);
        let sn = sn & 0xfff;
        self.sent[usize::from(sn)] = way as u8;
        self.got[usize::from(sn >> 6)] &= !(1 << (sn & 63));
        self.unanswered = self.unanswered.saturating_add(1);
        way
    }

    fn pick(&mut self, now: Instant) -> usize {
        if let Some((way, left)) = self.burst {
            self.burst = (left > 1).then(|| (way, left - 1));
            return way;
        }
        let waited = self.last_burst.is_none_or(|t| now.saturating_duration_since(t) >= PROBE_EVERY);
        if self.steady < STEADY || self.mode == Mode::Best && !waited {
            return self.using;
        }
        let way = match self.mode {
            Mode::Survey => {
                self.survey_at = (self.survey_at + 1) % SURVEY.len();
                Some(SURVEY[self.survey_at])
            }
            Mode::Best => self.to_try(now),
        };
        let Some(way) = way else { return self.using };
        self.last_burst = Some(now);
        self.seen[way].wait(now);
        let frames = if self.mode == Mode::Survey { SURVEY_BURST } else { BURST };
        self.burst = Some((way, frames - 1));
        way
    }

    /// Whether a way is worth considering for this peer.
    fn allowed(&self, way: usize, now: Instant) -> bool {
        let w = WAYS[way];
        let coding = w.ldpc == self.ldpc || way == BASE_LDPC;
        let streams = w.nss < 2 || self.two_streams.is_some_and(|t| now.saturating_duration_since(t) < TWO_STREAMS_WITHIN);
        coding && streams
    }

    /// The way to try next: of those that would be better than the one in use if they lost nothing,
    /// the one that has waited longest. But first, whether the peer takes LDPC.
    fn to_try(&self, now: Instant) -> Option<usize> {
        let current = WAYS[self.using].score(self.seen[self.using].part(now).unwrap_or(0.0));
        if !self.ldpc && self.seen[BASE_LDPC].next.is_none_or(|t| now >= t) {
            return Some(BASE_LDPC);
        }
        (0..WAYS.len())
            .filter(|&i| i != self.using && self.allowed(i, now))
            .filter(|&i| WAYS[i].score(0.0) > BETTER * current)
            .filter(|&i| self.seen[i].next.is_none_or(|t| now >= t))
            .min_by_key(|&i| self.seen[i].next)
    }

    /// A Block Ack came: bit `i` of the bitmap is set if the frame numbered `start + i` got there.
    /// What lies past the last set bit may not have been sent yet, and isn't counted.
    pub fn block_ack(&mut self, start: u16, bitmap: u64, now: Instant) -> Option<Change> {
        if self.last_ba.is_some_and(|t| now.saturating_duration_since(t) >= SILENCE) {
            self.start_over();
        }
        self.last_ba = Some(now);
        self.unanswered = 0;
        self.steady = self.steady.saturating_add(1);
        // The frames of the A-MPDU are those that hadn't got there before. If they were not all sent
        // the same way, there is no telling which way it went.
        let mut count = [(0u32, 0u32); WAYS.len()];
        let span = (u64::BITS - bitmap.leading_zeros()) as u16;
        let (mut arrived, mut missing) = (0u16, 0u16);
        for i in 0..span {
            let sn = start.wrapping_add(i) & 0xfff;
            let way = usize::from(self.sent[usize::from(sn)]);
            let (word, bit) = (usize::from(sn >> 6), 1u64 << (sn & 63));
            if way >= WAYS.len() || self.got[word] & bit != 0 {
                continue;
            }
            count[way].0 += 1;
            if bitmap >> i & 1 != 0 {
                self.got[word] |= bit;
                arrived |= 1 << way;
            } else {
                count[way].1 += 1;
                missing |= 1 << way;
            }
        }
        if (arrived | missing).count_ones() > 1 {
            count = [(0, 0); WAYS.len()];
            self.mixed += 1;
            self.mixed_arrived += u32::from(arrived.count_ones() > 1);
            self.last_ampdu = None;
        } else if arrived != 0 {
            let way = arrived.trailing_zeros() as usize;
            let total = &mut self.seen[way].total;
            total.acks += 1;
            if let Some((last, at)) = self.last_ampdu
                && last == way
                && now.saturating_duration_since(at) < NEXT_ACK
            {
                total.timed += count[way].0 - count[way].1;
                total.time += now.saturating_duration_since(at);
            }
            self.last_ampdu = Some((way, now));
        }
        if span > 0 {
            self.pass(start.wrapping_add(span - 1) & 0xfff, &mut count);
        }
        for (way, (tried, missing)) in count.into_iter().enumerate() {
            if tried > 0 {
                self.seen[way].add(tried, missing, now);
            }
            if tried > BURST && tried == missing && way != self.using {
                self.seen[way].again = AGAIN_MAX;
                self.seen[way].wait(now);
            }
        }
        if self.mode == Mode::Survey || self.last_look.is_some_and(|t| now.saturating_duration_since(t) < LOOK_EVERY) {
            return None;
        }
        self.last_look = Some(now);
        self.look(now)
    }

    /// The newest frame that got there is now `sn`: those more than a window behind it that never
    /// did were given up after many tries.
    fn pass(&mut self, sn: u16, count: &mut [(u32, u32)]) {
        const TRIES: u32 = 8;
        let Some(before) = self.newest else {
            self.newest = Some(sn);
            return;
        };
        let ahead = sn.wrapping_sub(before) & 0xfff;
        if ahead == 0 || ahead >= 2048 {
            return;
        }
        self.newest = Some(sn);
        for i in 1..=ahead {
            let old = before.wrapping_add(i).wrapping_sub(WINDOW) & 0xfff;
            let way = std::mem::replace(&mut self.sent[usize::from(old)], NONE);
            if self.got[usize::from(old >> 6)] >> (old & 63) & 1 == 0
                && let Some(c) = count.get_mut(usize::from(way))
            {
                c.0 += TRIES;
                c.1 += TRIES;
            }
        }
    }

    /// Which way is best now.
    fn look(&mut self, now: Instant) -> Option<Change> {
        self.learn_ldpc(now);
        let current = self.seen[self.using].part(now);
        let score = WAYS[self.using].score(current.unwrap_or(0.0));
        let mut best = None;
        for (i, w) in WAYS.iter().enumerate() {
            if i == self.using || self.burst.is_some_and(|(b, _)| b == i) || !self.allowed(i, now) {
                continue;
            }
            let Some(part) = self.seen[i].part(now) else { continue };
            let s = w.score(part);
            if s > BETTER * score && best.is_none_or(|(_, b)| s > b) {
                best = Some((i, s));
            }
        }
        if let Some((i, _)) = best {
            return Some(self.switch(i, now));
        }
        // Nothing better is known: what is slower should at least lose less.
        if current.is_some_and(|p| p >= TOO_MANY_MISSING) {
            let slower = if self.using > BASE_LDPC { BASE } else { 0 };
            let slower = slower + usize::from(self.ldpc);
            if slower < self.using && self.seen[slower].part(now).is_none() {
                return Some(self.switch(slower, now));
            }
        }
        None
    }

    /// Compares [BASE_LDPC] with [BASE], once both are measured.
    fn learn_ldpc(&mut self, now: Instant) {
        if !self.ldpc
            && let (Some(with), Some(without)) = (self.seen[BASE_LDPC].part(now), self.seen[BASE].part(now))
        {
            self.ldpc = with <= without + 0.1;
        }
    }

    fn switch(&mut self, to: usize, now: Instant) -> Change {
        let from = self.using;
        let percent = |s: &Seen| s.part(now).map(|p| (100.0 * p).round() as u32);
        let missing = (percent(&self.seen[from]), percent(&self.seen[to]));
        // What we leave did badly, unless it was only slower.
        if to < from {
            self.seen[from].wait(now);
        } else {
            self.seen[to].again = AGAIN;
        }
        self.using = to;
        Change {
            from: WAYS[from],
            to: WAYS[to],
            missing,
        }
    }

    /// Nothing gets through any more: back to where a transfer starts. Called before each frame.
    pub fn stuck(&mut self, now: Instant) -> Option<Change> {
        if self.unanswered < UNANSWERED_MAX {
            return None;
        }
        self.unanswered = 0;
        self.steady = 0;
        self.burst = None;
        if self.using == BASE || self.mode == Mode::Survey {
            return None;
        }
        let c = self.switch(BASE, now);
        for (way, s) in self.seen.iter_mut().enumerate() {
            s.forget();
            if way > BASE_LDPC && s.next.is_none_or(|t| t <= now) {
                s.wait(now);
            }
        }
        Some(c)
    }

    fn start_over(&mut self) {
        self.using = BASE;
        self.steady = 0;
        self.burst = None;
        self.seen.iter_mut().for_each(Seen::forget);
    }

    /// The way in use.
    pub fn using(&self) -> Way {
        WAYS[self.using]
    }

    /// What was seen of each way since the last call, those never used left out.
    pub fn take_totals(&mut self) -> Vec<(Way, Total)> {
        self.seen
            .iter_mut()
            .zip(WAYS)
            .map(|(s, w)| (w, std::mem::replace(&mut s.total, Total::NOTHING)))
            .filter(|(_, t)| t.tried > 0)
            .collect()
    }

    /// Block Acks for frames sent more than one way since the last call, and those of them where some
    /// of each got there: whether the adapter puts them in one A-MPDU.
    pub fn take_mixed(&mut self) -> (u32, u32) {
        (std::mem::take(&mut self.mixed), std::mem::take(&mut self.mixed_arrived))
    }

    /// Whether there is anything worth remembering.
    pub fn is_live(&self, now: Instant) -> bool {
        self.last_ba.is_some_and(|t| now.saturating_duration_since(t) < Duration::from_secs(60))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A sender's hardware and a peer: A-MPDUs of up to 32 frames, the missing ones first, no more
    /// than 64 numbers ahead of the oldest missing one, and a frame dropped after 32 tries.
    struct Link {
        rates: Rates,
        /// The part of the frames that goes missing each way.
        missing: fn(Way) -> f32,
        now: Instant,
        random: u64,
        /// Number, way, tries.
        waiting: Vec<(u16, usize, u32)>,
        next: u16,
        got: Vec<bool>,
        arrived: u64,
        changes: Vec<Change>,
        /// The rate stays the same whatever is measured.
        fixed: Option<usize>,
    }

    impl Link {
        fn new(mode: Mode, missing: fn(Way) -> f32) -> Link {
            Link {
                rates: Rates::new(mode),
                missing,
                now: Instant::now(),
                random: 0x9e37_79b9_7f4a_7c15,
                waiting: Vec::new(),
                next: 0,
                got: vec![false; 4096],
                arrived: 0,
                changes: Vec::new(),
                fixed: None,
            }
        }

        fn chance(&mut self, p: f32) -> bool {
            self.random ^= self.random << 13;
            self.random ^= self.random >> 7;
            self.random ^= self.random << 17;
            (self.random >> 40) as f32 / (1u64 << 24) as f32 <= p && p > 0.0
        }

        /// One A-MPDU and its Block Ack, if one comes.
        fn exchange(&mut self) {
            let oldest = self.waiting.first().map_or(self.next, |w| w.0);
            while self.waiting.len() < 32 && self.next.wrapping_sub(oldest) & 0xfff < 64 {
                self.changes.extend(self.rates.stuck(self.now));
                let way = self.rates.next(self.next, self.now);
                self.waiting.push((self.next, self.fixed.unwrap_or(way), 0));
                self.got[usize::from(self.next)] = false;
                self.next = (self.next + 1) & 0xfff;
            }
            let way = WAYS[self.waiting[0].1];
            let us = 300.0 + self.waiting.len() as f32 * way.frame_us();
            self.now += Duration::from_micros(us as u64);
            let (start, p) = (self.waiting[0].0, (self.missing)(way));
            let mut any = false;
            for mut w in std::mem::take(&mut self.waiting) {
                if !self.chance(p) {
                    any = true;
                    self.arrived += 1;
                    self.got[usize::from(w.0)] = true;
                } else if w.2 < 31 {
                    w.2 += 1;
                    self.waiting.push(w);
                }
            }
            if any {
                let set = |i: u16| u64::from(self.got[usize::from(start.wrapping_add(i) & 0xfff)]);
                let ahead = self.next.wrapping_sub(start) & 0xfff;
                let bitmap = (0..ahead.min(64)).fold(0, |b, i| b | set(i) << i);
                self.rates.heard(2, self.now);
                self.changes.extend(self.rates.block_ack(start, bitmap, self.now));
            }
        }

        /// Sends for this long: frames that arrived per ms.
        fn run(&mut self, ms: u64) -> f32 {
            let (from, before) = (self.now, self.arrived);
            while self.now < from + Duration::from_millis(ms) {
                self.exchange();
            }
            (self.arrived - before) as f32 / (self.now - from).as_secs_f32() / 1000.0
        }

        fn using(&self) -> Way {
            self.rates.using()
        }
    }

    /// What one way alone gives on the same link.
    fn alone(missing: fn(Way) -> f32, way: usize) -> f32 {
        let mut l = Link::new(Mode::Best, missing);
        l.fixed = Some(way);
        l.run(3000)
    }

    #[test]
    fn ways_are_in_order() {
        for (i, w) in WAYS.iter().enumerate() {
            assert!(i == 0 || WAYS[i - 1].score(0.0) <= w.score(0.0), "{}", w.name());
        }
        assert_eq!((WAYS[BASE], WAYS[BASE_LDPC]), (way(1, 5, false), way(1, 5, true)));
    }

    #[test]
    fn a_clean_link_gets_the_fastest_way_within_a_second() {
        let clean = |_| 0.01;
        let mut l = Link::new(Mode::Best, clean);
        l.run(1000);
        assert_eq!((l.using().nss, l.using().mcs, l.using().ldpc), (2, 7, true), "{:?}", l.changes);
        let (speed, base) = (l.run(3000), alone(clean, BASE));
        assert!(speed > 1.6 * base, "{speed} against {base}");
    }

    /// Where two streams can't be told apart, one stays in use, and trying two costs little.
    #[test]
    fn two_streams_that_lose_half_are_not_used() {
        let bad = |w: Way| {
            if w.nss == 2 {
                0.5
            } else if w.mcs > 5 {
                0.4
            } else {
                0.02
            }
        };
        let mut l = Link::new(Mode::Best, bad);
        l.run(2000);
        let speed = l.run(5000);
        assert_eq!((l.using().nss, l.using().mcs), (1, 5), "{:?}", l.changes);
        let base = alone(bad, BASE);
        assert!(speed > 0.95 * base, "{speed} against {base}");
    }

    /// A peer that doesn't take LDPC gets none of those frames at all.
    #[test]
    fn without_ldpc_the_others_are_still_used() {
        let none = |w: Way| if w.ldpc { 1.0 } else { 0.02 };
        let mut l = Link::new(Mode::Best, none);
        l.run(4000);
        assert!(!l.rates.ldpc);
        assert_eq!((l.using().nss, l.using().ldpc), (2, false), "{:?}", l.changes);
        let (speed, best) = (l.run(5000), alone(none, 10));
        assert!(speed > 0.9 * best, "{speed} against {best}");
    }

    #[test]
    fn a_link_that_gets_worse_is_noticed_at_once_and_better_again_soon() {
        let clean = |_| 0.01;
        let bad = |w: Way| if w.nss == 2 { 0.6 } else { 0.05 };
        let mut l = Link::new(Mode::Best, clean);
        l.run(2000);
        assert_eq!(l.using().nss, 2);
        l.missing = bad;
        l.run(300);
        assert_eq!(l.using().nss, 1, "{:?}", l.changes);
        l.run(10_000);
        assert_eq!(l.using().nss, 1);
        l.missing = clean;
        l.run(9000);
        assert_eq!(l.using().nss, 2, "{:?}", l.changes);
    }

    #[test]
    fn a_bad_link_gets_a_slower_way() {
        let bad = |w: Way| if w.nss == 1 && w.mcs == 3 { 0.05 } else { 0.7 };
        let mut l = Link::new(Mode::Best, bad);
        l.run(2000);
        assert_eq!((l.using().nss, l.using().mcs), (1, 3), "{:?}", l.changes);
    }

    /// One that sends with one stream itself may have only one antenna.
    #[test]
    fn a_peer_that_sends_one_stream_gets_one() {
        let now = Instant::now();
        let mut r = Rates::new(Mode::Best);
        for i in 0..200u16 {
            let at = now + u32::from(i) * Duration::from_millis(3);
            r.heard(1, at);
            for k in 0..32 {
                assert_eq!(WAYS[r.next((i * 32 + k) & 0xfff, at)].nss, 1);
            }
            r.block_ack((i * 32) & 0xfff, 0xffff_ffff, at);
        }
    }

    /// A transfer starts at the base rate, also after a pause.
    #[test]
    fn a_pause_starts_over() {
        let mut l = Link::new(Mode::Best, |_| 0.0);
        assert_eq!(l.rates.next(0, l.now), BASE);
        l.run(2000);
        assert_ne!(l.rates.using, BASE);
        l.now += SILENCE;
        for i in 0..200 {
            assert_eq!(l.rates.next(l.next + i, l.now), BASE);
        }
    }

    /// As in the old stalled transfers: nothing gets through, and no Block Ack comes.
    #[test]
    fn when_nothing_gets_through_it_goes_back_to_the_start() {
        let mut l = Link::new(Mode::Best, |_| 0.0);
        l.run(2000);
        l.missing = |w| if w.nss == 2 { 1.0 } else { 0.0 };
        l.run(500);
        assert_eq!(l.using().nss, 1, "{:?}", l.changes);
        let speed = l.run(3000);
        assert!(speed > 0.85 * alone(l.missing, BASE), "{speed}");
    }

    #[test]
    fn a_survey_measures_every_way() {
        let mut l = Link::new(Mode::Survey, |w| if w.nss == 2 { 0.3 } else { 0.1 });
        l.run(5000);
        assert!(l.changes.is_empty());
        let totals = l.rates.take_totals();
        assert_eq!(totals.len(), SURVEY.len());
        for (w, t) in totals {
            let part = t.missing as f32 / t.tried as f32;
            assert!(t.tried > 1000 && (part - (l.missing)(w)).abs() < 0.06, "{}: {t:?}", w.name());
            let alone = alone(l.missing, WAYS.iter().position(|x| *x == w).unwrap());
            assert!((t.speed() / alone - 1.0).abs() < 0.15, "{}: {} against {alone}", w.name(), t.speed());
        }
        assert!(l.rates.take_totals().is_empty());
    }
}
