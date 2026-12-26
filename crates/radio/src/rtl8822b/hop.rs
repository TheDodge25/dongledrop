//! Fast channel hops between a fixed set of channels, for following an AWDL peer from one 80 MHz
//! block to another (for example 44/48 and 149).
//!
//! [Rtl8822b::set_channel] reads registers back and rewrites a few dozen of them, and every access
//! is its own synchronous USB control transfer. For hops between channels known in advance we run
//! set_channel once per channel while recording the register writes it makes
//! ([Rtl8822b::record_channel]). A hop then writes only the registers whose final value differs
//! between the two channels ([plan]), with no reads ([Rtl8822b::apply_hop]).
//!
//! Known limits: the replayed values are the ones set_channel wrote at record time, so a register
//! that something else changes later goes back to its recorded value on each hop. [plan_lean] leaves
//! out the one we change, the initial gain (dynamic gain control adjusts it, set_channel only nudges
//! it). No calibration (IQK) runs on a hop.

use std::collections::HashMap;
use std::io;

use super::Rtl8822b;
use super::phy::Channel;
use crate::chip::{RF_SIPI, delay_us};

/// One register write: address, value, length in bytes.
pub type Write = (u16, u32, usize);

/// The register writes [Rtl8822b::set_channel] made for one channel.
#[derive(Debug, Clone)]
pub struct ChannelWrites {
    pub chan: Channel,
    pub writes: Vec<Write>,
}

/// What a write sets. RF registers are all written through one serial-interface register per path
/// (RF_SIPI), with the RF register's address in bits 20-27 of the value.
fn key(w: &Write) -> (u16, u32) {
    if is_rf(w.0) { (w.0, (w.1 >> 20) & 0xff) } else { (w.0, u32::MAX) }
}

fn is_rf(addr: u16) -> bool {
    RF_SIPI.contains(&(addr as u32))
}

impl ChannelWrites {
    /// The value each register is left with.
    fn finals(&self) -> HashMap<(u16, u32), (u32, usize)> {
        self.writes.iter().map(|w| (key(w), (w.1, w.2))).collect()
    }

    /// The RF channel word (RF 0x18) this channel leaves on path A, to check that a hop landed.
    pub fn rf18(&self) -> Option<u32> {
        self.writes
            .iter()
            .rev()
            .find(|w| w.0 as u32 == RF_SIPI[0] && (w.1 >> 20) & 0xff == 0x18)
            .map(|w| w.1 & 0xfffff)
    }
}

/// The writes that take the radio from `from` to `to`, in `to`'s order: each write whose register
/// ends on a different value than `from` left it. A register that `to` writes more than once (a
/// toggle such as RF_XTALX2, or the gain nudge), or whose bytes overlap another register written
/// with a different width (a byte write inside a dword), is replayed in full.
pub fn plan(from: &ChannelWrites, to: &ChannelWrites) -> Vec<Write> {
    let before = from.finals();
    let mut count: HashMap<(u16, u32), usize> = HashMap::new();
    for w in &to.writes {
        *count.entry(key(w)).or_default() += 1;
    }
    let spans: Vec<((u16, u32), u32, u32)> = from
        .writes
        .iter()
        .chain(&to.writes)
        .filter(|w| !is_rf(w.0))
        .map(|w| (key(w), w.0 as u32, w.0 as u32 + w.2 as u32))
        .collect();
    let overlaps = |k: (u16, u32)| -> bool {
        let Some(&(_, s, e)) = spans.iter().find(|x| x.0 == k) else {
            return false;
        };
        spans.iter().any(|&(k2, s2, e2)| k2 != k && s2 < e && s < e2)
    };
    to.writes
        .iter()
        .filter(|w| count[&key(w)] > 1 || overlaps(key(w)) || before.get(&key(w)) != Some(&(w.1, w.2)))
        .copied()
        .collect()
}

/// Like [plan], but only the end state: each register whose final value differs, written once with
/// that value, in the order `to` last wrote them. Toggles whose end value doesn't change (the gain
/// nudge, RF_XTALX2, REG_CCK_CHECK) are dropped, and so is the gain itself, which stays as it is
/// now: the two channels may have been recorded with different ones. Registers whose bytes overlap are written together
/// when any of them changes.
pub fn plan_lean(from: &ChannelWrites, to: &ChannelWrites) -> Vec<Write> {
    plan_keeping(from, to, &[])
}

/// What [plan_lean] can keep of set_channel's toggles, to find which ones the radio needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Keep {
    /// RF_XTALX2 bit 19 off and on (path A), after the RF channel word.
    Xtal,
    /// The initial-gain nudge down and back (REG_RXIGI_A/B).
    Igi,
    /// REG_RXPSEL's RX path byte cleared and set again.
    RxPsel,
    /// REG_CCK_CHECK and 0xcbc, rewritten with the same values.
    Cck,
}

impl Keep {
    fn matches(self, k: (u16, u32)) -> bool {
        match self {
            Keep::Xtal => k == (RF_SIPI[0] as u16, 0xb8),
            Keep::Igi => k.0 == 0x0c50 || k.0 == 0x0e50,
            Keep::RxPsel => k.0 == 0x0808,
            Keep::Cck => k.0 == 0x0454 || k.0 == 0x0cbc,
        }
    }

    pub fn parse(s: &str) -> Option<Keep> {
        Some(match s {
            "xtal" => Keep::Xtal,
            "igi" => Keep::Igi,
            "rxpsel" => Keep::RxPsel,
            "cck" => Keep::Cck,
            _ => return None,
        })
    }
}

/// [plan_lean], but every write `to` makes to a register in `keep` is replayed in full, in order.
pub fn plan_keeping(from: &ChannelWrites, to: &ChannelWrites, keep: &[Keep]) -> Vec<Write> {
    let before = from.finals();
    let after = to.finals();
    let kept = |k: (u16, u32)| keep.iter().any(|x| x.matches(k));
    let span = |k: &(u16, u32)| -> Option<(u32, u32)> {
        let (_, len) = after.get(k)?;
        (!is_rf(k.0)).then_some((k.0 as u32, k.0 as u32 + *len as u32))
    };
    let keys: Vec<(u16, u32)> = after.keys().copied().collect();
    let mut changed: HashMap<(u16, u32), bool> = keys.iter().map(|k| (*k, before.get(k) != after.get(k))).collect();
    // Overlapping registers go together.
    for a in &keys {
        for b in &keys {
            if a != b
                && changed[b]
                && let (Some((s, e)), Some((s2, e2))) = (span(a), span(b))
                && s2 < e
                && s < e2
            {
                changed.insert(*a, true);
            }
        }
    }
    let last: HashMap<(u16, u32), usize> = to.writes.iter().enumerate().map(|(i, w)| (key(w), i)).collect();
    to.writes
        .iter()
        .enumerate()
        .filter(|&(i, w)| kept(key(w)) || (changed[&key(w)] && last[&key(w)] == i && !Keep::Igi.matches(key(w))))
        .map(|(_, w)| *w)
        .collect()
}

impl Rtl8822b {
    /// Switches to `c` with [Rtl8822b::set_channel] and [Rtl8822b::set_tx_power], and returns the
    /// register writes they made. The transmit power differs only between 2.4 and 5 GHz.
    pub fn record_channel(&self, c: Channel, tx_power: Option<u8>) -> io::Result<ChannelWrites> {
        self.regs.usb.trace_start();
        let r = self.set_channel(c).and_then(|()| self.set_tx_power(tx_power, c));
        let writes = self.regs.usb.trace_take();
        r?;
        Ok(ChannelWrites { chan: c, writes })
    }

    /// Makes the writes of a [plan], without reading anything back.
    pub fn apply_hop(&self, plan: &[Write]) -> io::Result<()> {
        self.apply_hop_timed(plan, None)
    }

    /// [Rtl8822b::apply_hop], pushing each write's time in µs (with its RF settle delay) to `us`.
    pub fn apply_hop_timed(&self, plan: &[Write], mut us: Option<&mut Vec<u64>>) -> io::Result<()> {
        for &(a, v, len) in plan {
            let t = std::time::Instant::now();
            self.regs.usb.write(a, v, len)?;
            if is_rf(a) {
                // As rf_write: give the serial interface time to clock the word out.
                delay_us(13);
            }
            if let Some(us) = us.as_deref_mut() {
                us.push(t.elapsed().as_micros() as u64);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cw(writes: Vec<Write>) -> ChannelWrites {
        ChannelWrites {
            chan: Channel::new(149, 80),
            writes,
        }
    }

    #[test]
    fn plan_writes_only_what_changes() {
        let sipi = RF_SIPI[0] as u16;
        let a = cw(vec![
            (0x808, 1, 4),
            (sipi, (0x18 << 20) | 42, 4),
            (sipi, (0x40 << 20) | 7, 4),
            (0xc50, 0x20, 4),
            (0xc50, 0x22, 4),
        ]);
        let b = cw(vec![
            (0x808, 1, 4),
            (sipi, (0x18 << 20) | 155, 4),
            (sipi, (0x40 << 20) | 7, 4),
            (0xc50, 0x20, 4),
            (0xc50, 0x22, 4),
        ]);
        // 0x808 is unchanged, RF 0x40 is unchanged, RF 0x18 changes, 0xc50 is a toggle.
        assert_eq!(plan(&a, &b), vec![(sipi, (0x18 << 20) | 155, 4), (0xc50, 0x20, 4), (0xc50, 0x22, 4)]);
        assert_eq!(b.rf18(), Some(155));
    }

    #[test]
    fn lean_plan_drops_toggles() {
        let sipi = RF_SIPI[0] as u16;
        let x = |v: u32| (sipi, (0xb8 << 20) | v, 4);
        let a = cw(vec![
            (0x808, 1, 4),
            (sipi, (0x18 << 20) | 42, 4),
            x(0),
            x(1),
            (0xc50, 0x20, 4),
            (0xc50, 0x22, 4),
        ]);
        let b = cw(vec![
            (0x808, 1, 4),
            (sipi, (0x18 << 20) | 155, 4),
            x(0),
            x(1),
            (0xc50, 0x20, 4),
            (0xc50, 0x22, 4),
        ]);
        assert_eq!(plan_lean(&a, &b), vec![(sipi, (0x18 << 20) | 155, 4)]);
        // A byte inside a changed dword is rewritten after it.
        let a = cw(vec![(0x808, 0x1111_1111, 4), (0x80a, 0x22, 1)]);
        let b = cw(vec![(0x808, 0x3333_3333, 4), (0x80a, 0x22, 1)]);
        assert_eq!(plan_lean(&a, &b), b.writes);
    }

    #[test]
    fn lean_plan_leaves_the_gain_alone() {
        // Recorded with another gain than the channel before, and with another transmit power.
        let a = cw(vec![
            (0xc50, 0x20, 4),
            (0xc50, 0x22, 4),
            (0x1d04, 0x2626_2626, 4),
            (0x1d0c, 0x1c1c_1c1c, 4),
        ]);
        let b = cw(vec![
            (0xc50, 0x26, 4),
            (0xc50, 0x28, 4),
            (0x1d04, 0x2323_2323, 4),
            (0x1d0c, 0x1c1c_1c1c, 4),
        ]);
        assert_eq!(plan_lean(&a, &b), vec![(0x1d04, 0x2323_2323, 4)]);
    }

    #[test]
    fn keeping_a_toggle_replays_it_in_order() {
        let sipi = RF_SIPI[0] as u16;
        let x = |v: u32| (sipi, (0xb8 << 20) | v, 4);
        let a = cw(vec![(sipi, (0x18 << 20) | 42, 4), x(0), x(1), (0xc50, 0x20, 4), (0xc50, 0x22, 4)]);
        let b = cw(vec![(sipi, (0x18 << 20) | 155, 4), x(0), x(1), (0xc50, 0x20, 4), (0xc50, 0x22, 4)]);
        assert_eq!(plan_keeping(&a, &b, &[Keep::Xtal]), vec![(sipi, (0x18 << 20) | 155, 4), x(0), x(1)]);
        assert_eq!(
            plan_keeping(&a, &b, &[Keep::Igi]),
            vec![(sipi, (0x18 << 20) | 155, 4), (0xc50, 0x20, 4), (0xc50, 0x22, 4)]
        );
    }

    #[test]
    fn plan_replays_overlapping_writes() {
        // A byte write inside a dword: the dword changes, the byte doesn't, both must be written
        // or the dword write would clobber the byte.
        let a = cw(vec![(0x808, 0x1111_1111, 4), (0x80a, 0x22, 1)]);
        let b = cw(vec![(0x808, 0x3333_3333, 4), (0x80a, 0x22, 1)]);
        assert_eq!(plan(&a, &b), b.writes);
    }
}
