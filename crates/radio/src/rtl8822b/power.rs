//! The transmit power of an adapter we haven't tried: from the calibration its maker stored in it,
//! and within the limits Linux keeps everywhere in the world (rtw88's rtw_phy_get_tx_power_index
//! with RTW_REGD_WW). The same power index means a different power on each board, and too much for
//! one with an amplifier of its own.
//!
//! Powers are in half dBm, as one step of the index is. On 5 GHz only for 80 MHz: of the two 80 MHz
//! we use (channels 36-48 and 149-161) the lower limit counts, so a hop between them leaves the
//! registers alone. On 2.4 GHz only for channel 6, the one AWDL uses there.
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
/// Channel 6's bases, for CCK and the rest, and what to add for OFDM and HT with one and two streams.
const CCK_CH6: usize = 2;
const BASE_CH6: usize = 6 + 2;
const DIFF_2G_1S: usize = 11;
const DIFF_2G_2S: usize = 12;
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

/// The same for channel 6, where every kind of board we take has the same: at the slowest rate, then
/// the lowest limit.
const CCK: (i16, i16) = (38, 28);
const OFDM: (i16, i16) = (42, 30);
const HT: [(i16, i16); 2] = [(40, 30), (40, 18)];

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

/// The power index `step` rates above the slowest of a kind of frame, which has power `full` within
/// `limit`: each faster one gets 2 less. `base` is the calibrated index for the rate at `last`.
fn index(base: i16, (full, limit): (i16, i16), step: usize, last: usize) -> i16 {
    let power = |step: usize| full - 2 * step as i16;
    (base + power(step).min(limit) - power(last)).clamp(0, MAX_INDEX)
}

/// The power index for each rate on `path` (0 or 1), for the 80 MHz of `channel` or channel 6.
pub fn calibrated(efuse: &Efuse, path: usize, channel: u8) -> io::Result<[u8; RATES]> {
    let board = board(efuse.rfe_option)?;
    let at = |i: usize| efuse.map[TABLE + path * PATH_SIZE + i];
    // Four bits, signed.
    let low = |i: usize| ((at(i) << 4) as i8 >> 4) as i16;
    let high = |i: usize| (at(i) as i8 >> 4) as i16;
    let missing = || err("the adapter has no calibrated transmit power, so it is not supported");
    if channel <= 14 {
        if channel != 6 {
            return Err(err("on 2.4 GHz only channel 6 is supported"));
        }
        let (cck, base) = (at(CCK_CH6) as i16, at(BASE_CH6) as i16);
        // An empty efuse reads 0xff.
        if cck > MAX_INDEX || base > MAX_INDEX {
            return Err(missing());
        }
        let one = base + high(DIFF_2G_1S);
        let two = one + low(DIFF_2G_2S);
        return Ok(std::array::from_fn(|rate| match rate {
            0..4 => index(cck, CCK, rate, 3),
            4..12 => index(base + low(DIFF_2G_1S), OFDM, rate - 4, 7),
            12..20 => index(one, HT[0], rate - 12, 7),
            20..28 => index(two, HT[1], rate - 20, 7),
            // VHT is for 5 GHz.
            _ => 0,
        } as u8));
    }
    let mut lowest = [MAX_INDEX; RATES];
    for (below, above) in GROUPS {
        let (below, above) = (at(AT_5G + below) as i16, at(AT_5G + above) as i16);
        if below > MAX_INDEX || above > MAX_INDEX {
            return Err(missing());
        }
        let ofdm = below + low(OFDM_DIFF);
        let one = (below + above) / 2 + high(VHT_1S_DIFF);
        let two = one + high(VHT_2S_DIFF);
        for (rate, lowest) in lowest.iter_mut().enumerate() {
            // The base is for the power of the fastest OFDM rate, or of MCS 7.
            *lowest = (*lowest).min(match rate {
                4..12 => index(ofdm, (board.ofdm, board.limit_ofdm), rate - 4, 7),
                12..20 => index(one, (board.mcs0, board.limit_ht[0]), rate - 12, 7),
                20..28 => index(two, (board.mcs0, board.limit_ht[1]), rate - 20, 7),
                44..54 => index(one, (board.mcs0, board.limit_vht[0]), rate - 44, 7),
                54..64 => index(two, (board.mcs0, board.limit_vht[1]), rate - 54, 7),
                // CCK is for 2.4 GHz, and the chip has no third stream.
                _ => 0,
            });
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
            // Channel 6: CCK 34, HT 32 (40 MHz); OFDM +1, 20 MHz +2, and another -1 with two streams.
            p[CCK_CH6] = 34 + 4 * path as u8;
            p[BASE_CH6] = 32 + 4 * path as u8;
            p[DIFF_2G_1S] = 0x21;
            p[DIFF_2G_2S] = 0x7f;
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
        let a = calibrated(&efuse(3), 0, 44).unwrap();
        // The lower of the two 80 MHz. OFDM 6 Mbit/s: 32 + min(40, 30) - 26; 54 Mbit/s: 32 + 26 - 26.
        assert_eq!((a[4], a[11]), (36, 32));
        // VHT MCS 0, 5, 7 and 9 with one stream: 30 + min(38 - 2 * MCS, 20) - 24.
        assert_eq!((a[44], a[49], a[51], a[53]), (26, 26, 26, 26));
        // With two: 28 + min(38 - 2 * MCS, 18) - 24.
        assert_eq!((a[54], a[63]), (22, 22));
        // HT MCS 0 and 7: 30 + 22 - 24; MCS 8: 28 + 20 - 24.
        assert_eq!((a[12], a[19], a[20]), (28, 28, 24));
        assert!(
            calibrated(&efuse(3), 1, 44)
                .unwrap()
                .iter()
                .zip(a)
                .all(|(&b, a)| b == a + 4 || a == 0 && b == 0)
        );
        // With an amplifier: 30 + min(44 - 2 * MCS, 26) - 30.
        let ext = calibrated(&efuse(2), 0, 44).unwrap();
        assert_eq!((ext[44], ext[53], ext[4]), (26, 26, 30));
    }

    #[test]
    fn channel_6_has_its_own() {
        for rfe in [2, 3, 5] {
            let a = calibrated(&efuse(rfe), 0, 6).unwrap();
            // CCK 1 and 11 Mbit/s: 34 + min(38 or 32, 28) - 32.
            assert_eq!((a[0], a[3]), (30, 30));
            // OFDM 6 and 54 Mbit/s: 33 + min(42 or 28, 30) - 28.
            assert_eq!((a[4], a[11]), (35, 33));
            // HT MCS 0, 5 and 7: 34 + min(40 - 2 * MCS, 30) - 26; MCS 8 and 15: 33 + 18 - 26.
            assert_eq!((a[12], a[17], a[19], a[20], a[27]), (38, 38, 34, 25, 25));
            assert!(a[28..].iter().all(|&i| i == 0));
            let b = calibrated(&efuse(rfe), 1, 6).unwrap();
            assert!(a[..28].iter().zip(b).all(|(a, b)| a + 4 == b));
        }
        let mut empty = efuse(3);
        empty.map[TABLE + BASE_CH6] = 0xff;
        assert!(calibrated(&empty, 0, 6).is_err());
        assert!(calibrated(&efuse(3), 0, 11).is_err());
    }

    #[test]
    fn refuses_what_it_cannot_know() {
        assert!(calibrated(&efuse(0), 0, 44).is_err());
        let mut empty = efuse(3);
        empty.map[TABLE + AT_5G + 11] = 0xff;
        assert!(calibrated(&empty, 0, 44).is_err());
        assert!(calibrated(&empty, 1, 44).is_ok());
        // Never past the register's six bits.
        let mut strong = efuse(5);
        for group in [0, 1, 10, 11] {
            strong.map[TABLE + AT_5G + group] = 0x3f;
        }
        assert!(calibrated(&strong, 0, 44).unwrap().iter().all(|&i| i <= 0x3f));
    }
}
