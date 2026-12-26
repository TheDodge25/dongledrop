//! The dynamic packet detection threshold (the part of the DIG in rtw89's phy.c that the RTL8922A
//! uses).
//!
//! In this chip the hardware AGC sets the gain code (rtw89's support_igi is false), so all the
//! driver moves is the lower threshold for detecting OFDM packets: signals far weaker than the
//! weakest peer aren't taken for packets, so that frames of distant neighbours don't tie up the
//! receiver. AWDL has to hear a device that newly shows up far away even when all its peers are
//! near, so the threshold never goes above [MAX_FLOOR_DBM] (rtw89 only has one access point to
//! hear).
//!
//! Once associated, rtw89 also turns on spatial reuse detection in the same register. Here it is
//! always off: with it, the chip takes the ACKs of an AWDL peer (an iPhone, which isn't in our BSS)
//! for another BSS's signal and doesn't detect them as packets, so it resends up to its limit
//! though the peer acknowledges every frame. (With rtw89 and the vendor's driver, on an access
//! point, the peer is in the same BSS.)
use std::io;

use super::Rtl8922a;
use super::generated::regs::*;

/// Constants from rtw89's phy.h.
const PD_TH_MAX_RSSI: u8 = 70;
const PD_TH_MIN_RSSI: u8 = 8;
/// pd_low_th_offset in rtw89_phy_dig_para_reset.
const PD_LOW_TH_OFFSET: u8 = 16;
/// The strength when no peer is connected (rtw89's rssi_nolink, dBm + 110).
const RSSI_NOLINK: u8 = 22;
/// The threshold's upper limit: stronger signals are always detected as packets (the strength at
/// which AWDL only just gets through at MCS0).
const MAX_FLOOR_DBM: i16 = -80;

/// The result of one watchdog run.
#[derive(Debug, Clone, Copy)]
pub struct DigReport {
    /// The register value of the lower packet detection threshold (0 = most sensitive).
    pub pd: u8,
    /// The strength that this threshold filters out (about, in dBm; 0 if it filters nothing).
    pub floor_dbm: i16,
}

/// The threshold for the weakest peer's strength (dBm + 110) and the channel width, and the
/// strength it means (rtw89_phy_dig_dyn_pd_th).
fn pd_lower_bound(rssi: u8, bw_mhz: u16) -> (u8, i16) {
    let bw_cmp = match bw_mhz {
        160 => 9,
        80 => 6,
        40 => 3,
        _ => 0,
    };
    let under = PD_LOW_TH_OFFSET + bw_cmp;
    let cap = (under as i16 + 110 + MAX_FLOOR_DBM) as u8;
    let cca_th = rssi.min(cap).clamp(PD_TH_MIN_RSSI + under, PD_TH_MAX_RSSI + under);
    let pd = (cca_th - under - PD_TH_MIN_RSSI) >> 1;
    let floor = if pd == 0 { 0 } else { cca_th as i16 - under as i16 - 110 };
    (pd, floor)
}

impl Rtl8922a {
    /// Called every 2 s. `weakest` is the strength of the weakest peer heard recently (on rtw88's
    /// scale: dBm + 100).
    pub fn watchdog(&self, bw_mhz: u16, weakest: Option<u8>) -> io::Result<DigReport> {
        // rtw89's igi_rssi is dBm + 110.
        let rssi = weakest.map(|r| r.saturating_add(10)).unwrap_or(RSSI_NOLINK);
        let (pd, floor_dbm) = pd_lower_bound(rssi, bw_mhz);
        self.pw32_mask(R_SEG0R_PD_V2, B_SEG0R_PD_LOWER_BOUND_MSK, pd as u32)?;
        self.pw32_mask(R_SEG0R_PD_V2, B_SEG0R_PD_SPATIAL_REUSE_EN_MSK_V1, 0)?;
        Ok(DigReport { pd, floor_dbm })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn floor_follows_weakest_peer() {
        // A peer at -70 dBm, 80 MHz: 5, the same as rtw89, which filters from 22 dB below the peer.
        assert_eq!(pd_lower_bound(40, 80), (5, -92));
        // A peer at -50 dBm: rtw89 would go up to -72 dBm, but this stops at -80 dBm.
        assert_eq!(pd_lower_bound(60, 80), (11, -80));
        // Without a peer, no filtering.
        assert_eq!(pd_lower_bound(RSSI_NOLINK, 160).0, 0);
    }
}
