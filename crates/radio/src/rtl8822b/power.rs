//! The transmit power of an adapter we haven't tried: from the calibration its maker stored in it,
//! and within the limits Linux keeps everywhere in the world (rtw88's rtw_phy_get_tx_power_index
//! with RTW_REGD_WW). The same power index means a different power on each board, and too much for
//! one with an amplifier of its own.
//!
//! Powers are in half dBm, as one step of the index is. Only 5 GHz, and only 80 MHz: of the
//! two 80 MHz we use (channels 36-48 and 149-161) the lower limit counts, so a hop leaves the
//! registers alone.
use std::io;

use super::Efuse;
use crate::chip::err;

/// Rates the chip's power registers are for: CCK, OFDM, HT MCS0-15, then VHT with one and two streams.
pub const RATES: usize = 0x54;
const MAX_INDEX: i16 = 0x3f;

/// Where the calibration of path A starts in the efuse map, and its size for each path: 18 bytes for
/// 2.4 GHz, then the bases for 14 groups of 5 GHz channels and what to add for each kind of frame.
const TABLE: usize = 0x10;
const PATH_SIZE: usize = 42;
const AT_5G: usize = 18;
const OFDM_DIFF: usize = AT_5G + 14;
const VHT_1S_DIFF: usize = AT_5G + 20;
const VHT_2S_DIFF: usize = AT_5G + 21;
/// The groups below and above the center of each 80 MHz (channels 42 and 155).
const GROUPS: [(usize, usize); 2] = [(0, 1), (10, 11)];

/// Powers for one kind of board (rtw8822b_bb_pg_type* and rtw8822b_txpwr_lmt_type*).
struct Board {
    /// At the slowest OFDM rate and at MCS 0; each faster one gets 2 less.
    ofdm: i16,
    mcs0: i16,
    /// The lowest limits: OFDM, and HT and VHT with one and two streams.
    limit_ofdm: i16,
    limit_ht: [i16; 2],
    limit_vht: [i16; 2],
}

fn board(rfe_option: u8) -> io::Result<Board> {
    match rfe_option {
        // An amplifier of its own for 5 GHz.
        2 => Ok(Board {
            ofdm: 46,
            mcs0: 44,
            limit_ofdm: 30,
            limit_ht: [28, 20],
            limit_vht: [26, 20],
        }),
        3 | 5 => Ok(Board {
            ofdm: 40,
            mcs0: 38,
            limit_ofdm: 30,
            limit_ht: [22, 20],
            limit_vht: [20, 18],
        }),
        t => Err(err(format!("RFE type {t} is not supported"))),
    }
}

/// The power index for each rate on `path` (0 or 1).
pub fn calibrated(efuse: &Efuse, path: usize) -> io::Result<[u8; RATES]> {
    let board = board(efuse.rfe_option)?;
    let at = |i: usize| efuse.map[TABLE + path * PATH_SIZE + i];
    // Four bits, signed.
    let low = |i: usize| ((at(i) << 4) as i8 >> 4) as i16;
    let high = |i: usize| (at(i) as i8 >> 4) as i16;
    let mut lowest = [MAX_INDEX; RATES];
    for (below, above) in GROUPS {
        let (below, above) = (at(AT_5G + below) as i16, at(AT_5G + above) as i16);
        // An empty efuse reads 0xff.
        if below > MAX_INDEX || above > MAX_INDEX {
            return Err(err("the adapter has no calibrated transmit power, so it is not supported"));
        }
        let ofdm = below + low(OFDM_DIFF);
        let one = (below + above) / 2 + high(VHT_1S_DIFF);
        let two = one + high(VHT_2S_DIFF);
        for (rate, index) in lowest.iter_mut().enumerate() {
            // The base is for the power of the fastest OFDM rate, or of MCS 7.
            let (base, full, step, last, limit) = match rate {
                4..12 => (ofdm, board.ofdm, rate - 4, 7, board.limit_ofdm),
                12..20 => (one, board.mcs0, rate - 12, 7, board.limit_ht[0]),
                20..28 => (two, board.mcs0, rate - 20, 7, board.limit_ht[1]),
                44..54 => (one, board.mcs0, rate - 44, 7, board.limit_vht[0]),
                54..64 => (two, board.mcs0, rate - 54, 7, board.limit_vht[1]),
                // CCK is for 2.4 GHz, and the chip has no third stream.
                _ => (0, 0, 0, 0, 0),
            };
            let power = |step: usize| full - 2 * step as i16;
            *index = (*index).min(base + power(step).min(limit) - power(last)).max(0);
        }
    }
    Ok(lowest.map(|i| i as u8))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 5 GHz bases 40 (36-42), 42 (44-50), 30 (149-155) and 32 (157-161); OFDM +2, 80 MHz -1 with
    /// one stream and another -2 with two. Path B has 4 more.
    fn efuse(rfe_option: u8) -> Efuse {
        let mut map = vec![0xff; 768];
        for path in 0..2 {
            let p = &mut map[TABLE + path * PATH_SIZE..][..PATH_SIZE];
            p.fill(0);
            for (group, base) in [(0, 40), (1, 42), (10, 30), (11, 32)] {
                p[AT_5G + group] = base + 4 * path as u8;
            }
            p[OFDM_DIFF] = 0x72;
            p[VHT_1S_DIFF] = 0xf7;
            p[VHT_2S_DIFF] = 0xe7;
        }
        Efuse {
            rfe_option,
            map,
            ..Efuse::default()
        }
    }

    #[test]
    fn follows_the_calibration_within_the_limits() {
        let a = calibrated(&efuse(3), 0).unwrap();
        // The lower of the two 80 MHz. OFDM 6 Mbit/s: 32 + min(40, 30) - 26; 54 Mbit/s: 32 + 26 - 26.
        assert_eq!((a[4], a[11]), (36, 32));
        // VHT MCS 0, 5, 7 and 9 with one stream: 30 + min(38 - 2 * MCS, 20) - 24.
        assert_eq!((a[44], a[49], a[51], a[53]), (26, 26, 26, 26));
        // With two: 28 + min(38 - 2 * MCS, 18) - 24.
        assert_eq!((a[54], a[63]), (22, 22));
        // HT MCS 0 and 7: 30 + 22 - 24; MCS 8: 28 + 20 - 24.
        assert_eq!((a[12], a[19], a[20]), (28, 28, 24));
        assert!(
            calibrated(&efuse(3), 1)
                .unwrap()
                .iter()
                .zip(a)
                .all(|(&b, a)| b == a + 4 || a == 0 && b == 0)
        );
        // With an amplifier: 30 + min(44 - 2 * MCS, 26) - 30.
        let ext = calibrated(&efuse(2), 0).unwrap();
        assert_eq!((ext[44], ext[53], ext[4]), (26, 26, 30));
    }

    #[test]
    fn refuses_what_it_cannot_know() {
        assert!(calibrated(&efuse(0), 0).is_err());
        let mut empty = efuse(3);
        empty.map[TABLE + AT_5G + 11] = 0xff;
        assert!(calibrated(&empty, 0).is_err());
        assert!(calibrated(&empty, 1).is_ok());
        // Never past the register's six bits.
        let mut strong = efuse(5);
        for group in [0, 1, 10, 11] {
            strong.map[TABLE + AT_5G + group] = 0x3f;
        }
        assert!(calibrated(&strong, 0).unwrap().iter().all(|&i| i <= 0x3f));
    }
}
