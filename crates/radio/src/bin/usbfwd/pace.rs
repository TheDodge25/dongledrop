//! When a peer's data goes at the faster rate (USBFWD_FAST_VHT, two streams): only while a transfer
//! to it runs well.
//!
//! Sent at VHT 2/5 from start to end, a 270 MB video took 12.8 to 14.3 s, against 16.7 to 17.0 at
//! 1/5. But the first transfer after a pause stalled each time: the peer, not yet awake for it,
//! acknowledged next to none of it. Once one was running, 2 to 4 of 2,400 sampled frames failed. So
//! a transfer starts at the slower rate, goes faster after a number of Block Acks, and falls back
//! when frames get lost.
//!
//! It's off unless asked for, because it didn't gain anything overall. Sending 520 MB this way took
//! 104.7, 41.7 and 34.6 s, against 43.6 s at 1/5 in between. Within one of these sends 2/5 was the
//! faster rate (17.5 MB/s against 14.7), and in another the slower one (9.8 against 13.9), with a
//! third to a half of the frames missing from the Block Acks before each fall back. In the first,
//! the peer hardly answered for 20 s and then ended the Block Ack session.

use std::time::{Duration, Instant};

/// Block Acks in a row (none more than [SILENCE] after the last) before going faster: about 0.2 s of
/// a transfer.
const STEADY: u32 = 64;
/// After this long without a Block Ack, a transfer starts over. A peer's schedule can leave it away
/// for half a second.
const SILENCE: Duration = Duration::from_secs(1);
/// The peer has to have sent something with two streams this recently: then both its antennas are on.
const TWO_STREAMS_WITHIN: Duration = Duration::from_secs(2);
/// Every this many Block Acks, the part of the frames they leave out has to be under
/// [MISSING_MAX] percent: resending half would eat up the gain.
const LOOK_EVERY: u32 = 64;
const MISSING_MAX: u32 = 30;
/// Of this many transmit reports, fewer than [FAILED_MAX] may be of a frame that never got through.
const REPORTS: u32 = 32;
const FAILED_MAX: u32 = 4;
/// So many frames without a Block Ack: nothing gets through.
const UNANSWERED_MAX: u32 = 512;
/// How long to stay at the slower rate after falling back: at first, and at most. It doubles each
/// time, until the faster rate has lasted for [LASTED].
const HOLD: Duration = Duration::from_secs(2);
const HOLD_MAX: Duration = Duration::from_secs(64);
const LASTED: Duration = Duration::from_secs(10);

/// Why it went back to the slower rate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Why {
    /// This part (in percent) of the frames was missing from the Block Acks.
    Missing(u32),
    /// So many of the sampled frames never got through.
    Failed(u32),
    Unanswered,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Change {
    Faster,
    Slower(Why, Duration),
}

/// One peer.
#[derive(Clone, Copy, Debug)]
pub struct Pace {
    /// Going at the faster rate, since then.
    fast: Option<Instant>,
    steady: u32,
    last_ba: Instant,
    two_streams: Option<Instant>,
    /// Since the last look: Block Acks, the frames they covered, and those missing.
    looked: u32,
    covered: u32,
    missing: u32,
    reports: u32,
    failed: u32,
    unanswered: u32,
    hold: Duration,
    held_until: Option<Instant>,
}

impl Pace {
    pub fn new(now: Instant) -> Pace {
        Pace {
            fast: None,
            steady: 0,
            last_ba: now,
            two_streams: None,
            looked: 0,
            covered: 0,
            missing: 0,
            reports: 0,
            failed: 0,
            unanswered: 0,
            hold: HOLD,
            held_until: None,
        }
    }

    /// Whether the next frame goes at the faster rate.
    pub fn is_fast(&self, now: Instant) -> bool {
        self.fast.is_some() && now.saturating_duration_since(self.last_ba) < SILENCE
    }

    /// A frame came from the peer, sent with this many streams.
    pub fn heard(&mut self, streams: u8, now: Instant) {
        if streams >= 2 {
            self.two_streams = Some(now);
        }
    }

    /// A Block Ack came: bit `i` of the bitmap is set if the frame `i` after its first number got
    /// there. What lies past the last set bit may not have been sent yet, and isn't counted.
    pub fn block_ack(&mut self, bitmap: u64, now: Instant) -> Option<Change> {
        if now.saturating_duration_since(self.last_ba) >= SILENCE {
            self.start_over();
        }
        self.last_ba = now;
        self.unanswered = 0;
        self.steady += 1;
        self.looked += 1;
        let span = (u64::BITS - bitmap.leading_zeros()).max(1);
        self.covered += span;
        self.missing += span - bitmap.count_ones();
        if self.looked >= LOOK_EVERY {
            let part = 100 * self.missing / self.covered;
            (self.looked, self.covered, self.missing) = (0, 0, 0);
            if part >= MISSING_MAX {
                if self.fast.is_some() {
                    return Some(self.slower(Why::Missing(part), now));
                }
                // Not good enough at the slower rate either.
                self.steady = 0;
            }
        }
        let ready = self.fast.is_none()
            && self.steady >= STEADY
            && self.held_until.is_none_or(|t| now >= t)
            && self.two_streams.is_some_and(|t| now.saturating_duration_since(t) < TWO_STREAMS_WITHIN);
        if ready {
            self.start_over();
            self.fast = Some(now);
            return Some(Change::Faster);
        }
        None
    }

    /// A frame went out at the faster rate.
    pub fn sent_fast(&mut self, now: Instant) -> Option<Change> {
        self.fast?;
        self.unanswered += 1;
        (self.unanswered >= UNANSWERED_MAX).then(|| self.slower(Why::Unanswered, now))
    }

    /// Whether a frame that went out at the faster rate was acknowledged in the end.
    pub fn report(&mut self, ok: bool, now: Instant) -> Option<Change> {
        self.fast?;
        self.reports += 1;
        self.failed += u32::from(!ok);
        if self.failed >= FAILED_MAX {
            return Some(self.slower(Why::Failed(self.failed), now));
        }
        if self.reports >= REPORTS {
            (self.reports, self.failed) = (0, 0);
        }
        None
    }

    /// Whether there is anything left to remember.
    pub fn is_live(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.last_ba) < HOLD_MAX || self.held_until.is_some_and(|t| now < t)
    }

    fn slower(&mut self, why: Why, now: Instant) -> Change {
        if self.fast.is_some_and(|t| now.saturating_duration_since(t) >= LASTED) {
            self.hold = HOLD;
        }
        let hold = self.hold;
        self.held_until = Some(now + hold);
        self.hold = (hold * 2).min(HOLD_MAX);
        self.start_over();
        Change::Slower(why, hold)
    }

    fn start_over(&mut self) {
        self.fast = None;
        self.steady = 0;
        (self.looked, self.covered, self.missing) = (0, 0, 0);
        (self.reports, self.failed) = (0, 0);
        self.unanswered = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    /// A peer that has sent with two streams, and a clock.
    fn peer() -> (Pace, Instant) {
        let now = Instant::now();
        let mut p = Pace::new(now);
        p.heard(2, now);
        (p, now)
    }

    /// `n` Block Acks 3 ms apart: the change they brought, if any.
    fn block_acks(p: &mut Pace, now: &mut Instant, n: u32, bitmap: u64) -> Option<Change> {
        let mut change = None;
        for _ in 0..n {
            *now += 3 * MS;
            p.heard(2, *now);
            change = change.or(p.block_ack(bitmap, *now));
        }
        change
    }

    fn fast() -> (Pace, Instant) {
        let (mut p, mut now) = peer();
        assert_eq!(block_acks(&mut p, &mut now, STEADY, 0xffff), Some(Change::Faster));
        assert!(p.is_fast(now));
        (p, now)
    }

    #[test]
    fn a_transfer_starts_at_the_slower_rate() {
        let (mut p, mut now) = peer();
        assert!(!p.is_fast(now));
        assert_eq!(block_acks(&mut p, &mut now, STEADY - 1, 0xffff), None);
        assert!(!p.is_fast(now));
        assert_eq!(block_acks(&mut p, &mut now, 1, 0xffff), Some(Change::Faster));
        assert!(p.is_fast(now));
    }

    /// One that only ever sends with one stream may have only one antenna.
    #[test]
    fn a_peer_that_sends_one_stream_gets_one() {
        let mut now = Instant::now();
        let mut p = Pace::new(now);
        for _ in 0..1000 {
            now += 3 * MS;
            p.heard(1, now);
            assert_eq!(p.block_ack(0xffff, now), None);
        }
        assert!(!p.is_fast(now));
    }

    /// The peer's schedule leaves it away for half a second: that's no reason to start over. A
    /// second is a pause.
    #[test]
    fn a_pause_starts_over() {
        let (mut p, mut now) = fast();
        now += 550 * MS;
        assert!(p.is_fast(now));
        assert_eq!(block_acks(&mut p, &mut now, 1, 0xffff), None);
        assert!(p.is_fast(now));
        now += SILENCE;
        assert!(!p.is_fast(now));
        assert_eq!(block_acks(&mut p, &mut now, STEADY - 1, 0xffff), None);
        assert!(!p.is_fast(now));
        assert_eq!(block_acks(&mut p, &mut now, 1, 0xffff), Some(Change::Faster));
    }

    /// A few missing frames are resent for less than the slower rate would cost.
    #[test]
    fn some_missing_frames_are_fine_and_many_are_not() {
        let (mut p, mut now) = fast();
        // 2 of 16 missing.
        assert_eq!(block_acks(&mut p, &mut now, 10 * LOOK_EVERY, 0b1111_0111_1110_1111), None);
        assert!(p.is_fast(now));
        // Every other one.
        assert_eq!(
            block_acks(&mut p, &mut now, LOOK_EVERY, 0b1010_1010_1010_1010),
            Some(Change::Slower(Why::Missing(50), HOLD))
        );
        assert!(!p.is_fast(now));
    }

    /// As on the old stalled transfers: nothing sent comes through, and no Block Ack comes back.
    #[test]
    fn frames_that_never_get_through_bring_it_back() {
        let (mut p, now) = fast();
        assert_eq!(p.report(true, now), None);
        for _ in 1..FAILED_MAX {
            assert_eq!(p.report(false, now), None);
        }
        assert_eq!(p.report(false, now), Some(Change::Slower(Why::Failed(FAILED_MAX), HOLD)));
        assert!(!p.is_fast(now));
        // Reports of frames still on their way then change nothing.
        assert_eq!(p.report(false, now), None);

        let (mut p, now) = fast();
        for _ in 1..UNANSWERED_MAX {
            assert_eq!(p.sent_fast(now), None);
        }
        assert_eq!(p.sent_fast(now), Some(Change::Slower(Why::Unanswered, HOLD)));
    }

    /// A lost frame now and then, over a long transfer, doesn't add up.
    #[test]
    fn rare_failures_do_not_add_up() {
        let (mut p, now) = fast();
        for i in 0..100 * REPORTS {
            assert_eq!(p.report(i % REPORTS != 0, now), None);
        }
        assert!(p.is_fast(now));
    }

    #[test]
    fn it_waits_longer_each_time_until_the_faster_rate_lasts() {
        let (mut p, mut now) = fast();
        let drop = |p: &mut Pace, now: Instant| (0..FAILED_MAX).filter_map(|_| p.report(false, now)).next();
        let mut hold = HOLD;
        for _ in 0..8 {
            assert_eq!(drop(&mut p, now), Some(Change::Slower(Why::Failed(FAILED_MAX), hold)));
            let from = now;
            while !p.is_fast(now) {
                block_acks(&mut p, &mut now, 1, 0xffff);
            }
            assert!(now - from >= hold && now - from < hold + 10 * MS, "{:?}", now - from);
            hold = (hold * 2).min(HOLD_MAX);
        }
        assert_eq!(hold, HOLD_MAX);
        block_acks(&mut p, &mut now, 4000, 0xffff);
        assert_eq!(drop(&mut p, now), Some(Change::Slower(Why::Failed(FAILED_MAX), HOLD)));
    }
}
