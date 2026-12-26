//! Adjustments made from time to time (rtw88's watchdog, every 2 s): the dynamic initial gain, set
//! by false alarms and the weakest peer's signal (rtw_phy_dig in phy.c), the EDCCA threshold that
//! follows it (rtw8822b_adaptivity), and tracking of the transmit power by the chip's temperature,
//! with another IQK once it has drifted far (rtw8822b_pwr_track). Ported from rtw88 under
//! BSD-3-Clause.
use std::io;

use crate::rtl8822b::Rtl8822b;

const DIG_PERF_FA_TH_LOW: u32 = 250;
const DIG_PERF_FA_TH_HIGH: u32 = 500;
const DIG_PERF_FA_TH_EXTRA_HIGH: u32 = 750;
const DIG_PERF_MAX: u8 = 0x5a;
const DIG_PERF_MID: u8 = 0x40;
const DIG_CVRG_FA_TH_LOW: u32 = 2000;
const DIG_CVRG_FA_TH_HIGH: u32 = 4000;
const DIG_CVRG_FA_TH_EXTRA_HIGH: u32 = 5000;
const DIG_CVRG_MAX: u8 = 0x2a;
const DIG_CVRG_MID: u8 = 0x26;
const DIG_CVRG_MIN: u8 = 0x1c;
const DIG_RSSI_GAIN_OFFSET: u8 = 15;
/// rtw8822b dig_min
const DIG_MIN: u8 = 0x1c;
const EDCCA_TH_L2H_LB: i32 = 48;
const EDCCA_IGI_L2H_DIFF: i32 = 8;
const EDCCA_L2H_H2L_DIFF_NORMAL: i32 = 8;
const IQK_THRESHOLD: u8 = 8;
const RF_T_METER: u32 = 0x42;
/// 5 GHz power tracking (the same for both of the 8822B's paths and every 5 GHz band; the table for
/// RFE type 0): transmit power index steps by how much colder (n) or hotter (p) the chip is than
/// when it was calibrated.
const PWRTRK_5G_N: [u8; 30] = [
    0, 1, 2, 2, 3, 4, 5, 5, 6, 7, 8, 8, 9, 10, 11, 11, 12, 13, 14, 14, 15, 16, 17, 17, 18, 19, 20, 20, 21, 22,
];
const PWRTRK_5G_P: [u8; 30] = [
    0, 1, 2, 2, 3, 4, 5, 5, 6, 7, 8, 9, 9, 10, 11, 12, 13, 14, 14, 15, 16, 17, 18, 19, 19, 20, 21, 22, 22, 23,
];
const TXSCALE: [u32; 37] = [
    0x081, 0x088, 0x090, 0x099, 0x0a2, 0x0ac, 0x0b6, 0x0c0, 0x0cc, 0x0d8, 0x0e5, 0x0f2, 0x101, 0x110, 0x120, 0x131, 0x143, 0x156, 0x16a, 0x180,
    0x197, 0x1af, 0x1c8, 0x1e3, 0x200, 0x21e, 0x23e, 0x261, 0x285, 0x2ab, 0x2d3, 0x2fe, 0x32b, 0x35c, 0x38e, 0x3c4, 0x3fe,
];

/// rtw_phy_rf_power_2_rssi: each path's power (dBm) as rtw88's RSSI of 0 to 100.
pub fn rssi_of(power: &[i8]) -> u8 {
    let lin: f32 = power.iter().map(|&p| 10f32.powf(p.clamp(-100, 0) as f32 / 10.0)).sum::<f32>() / power.len() as f32;
    (100.0 + 10.0 * lin.log10()).clamp(0.0, 100.0) as u8
}

/// What the adjustments carry from one run to the next.
#[derive(Debug, Default)]
pub struct Dm {
    /// Let the EDCCA threshold follow the IGI (rtw88's normal adaptivity mode). Off, it stays at
    /// the maximum set at bring-up, and only real Wi-Fi preambles hold back our transmissions.
    pub edcca: bool,
    /// Track the transmit power by the chip's temperature (the table is rtw88's, meant for the
    /// efuse's per-rate power; on top of a high fixed index it takes the PA out of its linear
    /// range). Either way the thermometer is read and logged, and IQK runs again once it has
    /// drifted.
    pub pwr_track: bool,
    igi_history: [u8; 4],
    fa_history: [u32; 4],
    igi_bitmap: u8,
    damping: bool,
    damping_rssi: u8,
    damping_cnt: u8,
    min_rssi: u8,
    pre_min_rssi: u8,
    started: bool,
    // Power tracking
    trk_triggered: bool,
    trk_init_done: bool,
    thermal_ewma: u32,
    delta_idx: [i8; 2],
    thermal_k: u8,
    default_ofdm: u8,
}

/// What one run saw and did (for the log).
#[derive(Debug, Clone, Copy, Default)]
pub struct DmReport {
    pub false_alarms: u32,
    pub counters: crate::rtl8822b::phy::PhyCounters,
    pub igi: u8,
    pub thermal: Option<u8>,
    pub iqk: bool,
}

impl Rtl8822b {
    /// One run of the watchdog. `min_rssi` is the RSSI (0 to 100) of the weakest peer, if there is
    /// one, and `tx_power` the fixed transmit power index in use.
    pub fn watchdog(&self, dm: &mut Dm, min_rssi: Option<u8>, tx_power: u8) -> io::Result<DmReport> {
        let r = &self.regs;
        if !dm.started {
            dm.started = true;
            dm.igi_history[0] = self.igi()?;
            dm.thermal_k = self.efuse.thermal_meter;
            let swing = r.r32m(0xc1c, 0xffe0_0000)?;
            dm.default_ofdm = TXSCALE.iter().position(|&v| v == swing).unwrap_or(24) as u8;
        }
        let counters = self.counters()?;
        let mut rep = DmReport {
            false_alarms: counters.false_alarms,
            counters,
            ..Default::default()
        };
        // ---- DIG
        let linked = min_rssi.is_some();
        dm.pre_min_rssi = dm.min_rssi;
        dm.min_rssi = min_rssi.unwrap_or(0);
        let fa = rep.false_alarms;
        let mut igi = dm.igi_history[0];
        if !self.dig_damping(dm) {
            let (th, step) = if linked {
                let step = if dm.pre_min_rssi > dm.min_rssi { [6, 4, 2] } else { [4, 3, 2] };
                ([DIG_PERF_FA_TH_EXTRA_HIGH, DIG_PERF_FA_TH_HIGH, DIG_PERF_FA_TH_LOW], step)
            } else {
                ([DIG_CVRG_FA_TH_EXTRA_HIGH, DIG_CVRG_FA_TH_HIGH, DIG_CVRG_FA_TH_LOW], [4, 3, 2])
            };
            let mut cur = igi as i32;
            if let Some(level) = th.iter().position(|&t| fa > t) {
                cur += step[level];
            }
            cur -= 2;
            let (dig_max, dig_mid, dig_min, rssi) = if linked {
                (DIG_PERF_MAX, DIG_PERF_MID, DIG_MIN, dm.min_rssi.max(DIG_MIN))
            } else {
                (DIG_CVRG_MAX, DIG_CVRG_MID, DIG_CVRG_MIN, DIG_CVRG_MIN)
            };
            let dig_max = dig_max.min(rssi.saturating_add(DIG_RSSI_GAIN_OFFSET));
            let lower = rssi.clamp(dig_min, dig_mid);
            let upper = lower.saturating_add(DIG_RSSI_GAIN_OFFSET).clamp(dig_min, dig_max.max(dig_min));
            let cur = cur.clamp(lower as i32, upper as i32) as u8;
            // rtw_phy_dig_recorder
            dm.igi_bitmap = ((dm.igi_bitmap << 1) & 0xfe) | (cur > dm.igi_history[0]) as u8;
            dm.igi_history = [cur, dm.igi_history[0], dm.igi_history[1], dm.igi_history[2]];
            dm.fa_history = [fa, dm.fa_history[0], dm.fa_history[1], dm.fa_history[2]];
            if cur != igi {
                self.set_igi(cur)?;
            }
            igi = cur;
        }
        rep.igi = igi;
        // ---- EDCCA (normal mode): the threshold follows the IGI
        if dm.edcca {
            let l2h = (igi as i32 + EDCCA_IGI_L2H_DIFF).max(EDCCA_TH_L2H_LB);
            let h2l = l2h - EDCCA_L2H_H2L_DIFF_NORMAL;
            r.w32m(0x8a4, 0xff, l2h as u32 & 0xff)?;
            r.w32m(0x8a4, 0xff00, h2l as u32 & 0xff)?;
        }
        // ---- Power tracking: starts the thermometer, for the next run to read
        if self.efuse.thermal_meter != 0xff {
            if !dm.trk_triggered {
                r.rf_write(0, RF_T_METER, (1 << 17) | (1 << 16), 0x03)?;
                dm.trk_triggered = true;
            } else {
                dm.trk_triggered = false;
                let t = r.rf_read(0, RF_T_METER, 0xfc00)? as u8;
                rep.thermal = Some(t);
                rep.iqk = self.pwr_track(dm, t, tx_power)?;
            }
        }
        Ok(rep)
    }

    /// rtw_phy_dig_check_damping: holds the IGI once it starts to swing against false alarms.
    fn dig_damping(&self, dm: &mut Dm) -> bool {
        if dm.damping {
            let diff = dm.min_rssi.abs_diff(dm.damping_rssi);
            dm.damping_cnt += 1;
            if diff > 3 || dm.damping_cnt > 20 {
                dm.damping = false;
                return false;
            }
            return true;
        }
        let (h, f) = (&dm.igi_history, &dm.fa_history);
        let (lo, hi) = (DIG_PERF_FA_TH_LOW, DIG_PERF_FA_TH_HIGH);
        let damping = match dm.igi_bitmap & 0xf {
            5 => h[0] > h[1] && h[2] > h[3] && h[0] - h[1] >= 2 && h[2] - h[3] >= 2 && f[0] > hi && f[1] < lo && f[2] > hi && f[3] < lo,
            9 => h[0] > h[1] && h[3] > h[2] && h[0] - h[1] >= 4 && h[3] - h[2] >= 2 && f[0] > hi && f[1] < lo && f[2] < lo && f[3] > hi,
            _ => false,
        };
        if damping {
            dm.damping = true;
            dm.damping_cnt = 0;
            dm.damping_rssi = dm.min_rssi;
        }
        damping
    }

    /// rtw8822b_phy_pwrtrack: moves each path's transmit AGC and BB swing by the difference in
    /// temperature from the efuse's calibration, and runs IQK again when it is off by more than 8
    /// steps. Returns whether IQK ran.
    fn pwr_track(&self, dm: &mut Dm, thermal: u8, tx_power: u8) -> io::Result<bool> {
        let r = &self.regs;
        // DECLARE_EWMA(thermal, 10, 4)
        let v = (thermal as u32) << 10;
        dm.thermal_ewma = if dm.thermal_ewma == 0 { v } else { (dm.thermal_ewma * 3 + v) / 4 };
        let avg = (dm.thermal_ewma >> 10) as u8;
        if !dm.pwr_track {
            return self.maybe_iqk(dm, avg);
        }
        let changed = avg != thermal;
        if dm.trk_init_done && !changed {
            return self.maybe_iqk(dm, avg);
        }
        dm.trk_init_done = true;
        let base = self.efuse.thermal_meter;
        let delta = (avg.abs_diff(base) as usize).min(29);
        let idx: i8 = if avg > base {
            PWRTRK_5G_P[delta] as i8
        } else {
            -(PWRTRK_5G_N[delta] as i8)
        };
        for path in 0..self.rf_paths.min(2) {
            if dm.delta_idx[path] == idx {
                continue;
            }
            dm.delta_idx[path] = idx;
            // rtw8822b_txagc_swing_offset: up to 15 steps by transmit AGC, the rest by BB swing.
            let offset = 0x3fu8.saturating_sub(tx_power.min(0x3f)).min(0xf) as i8;
            let def = dm.default_ofdm as i32;
            let (agc, swing) = if idx >= 0 {
                if idx <= offset {
                    (idx, def)
                } else {
                    (offset, (def + (idx - offset) as i32).min(def + 10))
                }
            } else {
                (0, (def + idx as i32).max(0))
            };
            let swing = (swing as usize).min(TXSCALE.len() - 1);
            let (r1, r2) = if path == 0 { (0xc94, 0xc1c) } else { (0xe94, 0xe1c) };
            r.w32m(r1, 0x3e00_0000, agc as u32 & 0x1f)?;
            r.w32m(r2, 0xffe0_0000, TXSCALE[swing])?;
            tracing::debug!("power tracking: thermal {avg} (efuse {base}), path {path} AGC +{agc}, swing {swing}");
        }
        self.maybe_iqk(dm, avg)
    }

    fn maybe_iqk(&self, dm: &mut Dm, avg: u8) -> io::Result<bool> {
        if avg.abs_diff(dm.thermal_k) >= IQK_THRESHOLD {
            dm.thermal_k = avg;
            self.iqk()?;
            return Ok(true);
        }
        Ok(false)
    }
}
