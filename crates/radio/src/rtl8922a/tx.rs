//! Sending: the role that has the hardware send ACKs and Block Acks for frames to our address
//! (rtw89_mac_vif_init: port, MACID release, role, join info, address CAM, default CMAC and DMAC
//! tables), and the transmit descriptor v2 (rtw89_core_fill_txdesc_v2, rtw89_usb_ops_tx_write).
//! AWDL is much like an ad hoc network with a fixed BSSID, so this uses rtw89's ad hoc role
//! (NL80211_IFTYPE_ADHOC).
use std::io;

use super::generated::regs::*;
use super::{Rtl8922a, put};

/// The transmit descriptor: body (rtw89_txwd_body_v2) + info (rtw89_txwd_info_v2).
pub const TX_DESC_SIZE: usize = 64;
const WD_BODY_SIZE: usize = 32;
/// The DMA channels' places among the bulk OUTs (rtw8922a_usb_info.bulkout_id).
const BULKOUT_ACH0: usize = 3;
const BULKOUT_B0MG: usize = 0;
/// DMA channels (rtw89_txch) and queues (rtw89_tx_qsel). USB has rtw89_core_get_ch_dma_v2: BE and
/// VO go to ACH0.
const TXCH_ACH0: u32 = 0;
const TXCH_B0MG: u32 = 8;
const QSEL_BE_0: u32 = 0x00;
const QSEL_VO_0: u32 = 0x03;
const QSEL_B0_MGMT: u32 = 0x12;
/// Our role's MACID and port.
const MACID_SELF: u32 = 0;
/// rtw89's enum values.
const NET_TYPE_AD_HOC: u32 = 1;
const WIFI_ROLE_ADHOC: u32 = 4;
const SELF_ROLE_CLIENT: u32 = 0;
const ROLE_CREATE: u32 = 0;
const FW_AX_STA: u32 = 1;
const ADDR_CAM_SEC_NORMAL: u32 = 2;
const H2C_FUNC_MAC_MACID_PAUSE_SLEEP: u32 = 0x28;
const H2C_FUNC_USR_EDCA: u32 = 0xf;
/// The Block Ack CAM (fw.h): class and function, and how many dynamic entries the chip has
/// (rtw8922a's bacam_num is 24, of which 8 are dynamic).
const H2C_CL_BA_CAM: u32 = 0xc;
const H2C_FUNC_MAC_BA_CAM_V1: u32 = 0x1;
const BACAM_DYNAMIC_NUM: u8 = 8;
/// How many static Block Ack CAM entries there are.
pub const BACAM_STATIC_NUM: u8 = 16;
/// ac_to_fw_idx[IEEE80211_AC_VO]
const FW_AC_VO: u32 = 3;
/// IEEE80211_EML_CAP_EMLSR_PADDING_DELAY_256US, _TRANSITION_DELAY_256US
const EMLSR_PADDING_256US: u32 = 4;
const EMLSR_TRANSITION_256US: u32 = 5;

/// A rate to send at (rtw89's hardware rate code v1: mode in 10..8, NSS-1 in 7..5, MCS in 4..0).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HwRate {
    pub code: u16,
    /// 0 = 20 MHz, 1 = 40, 2 = 80, 3 = 160.
    pub bw: u8,
    /// RTW89_GILTF_*: for HE, 0 = 4x 3.2 us, 1 = 4x 0.8, 2 = 2x 1.6, 3 = 2x 0.8, 4 = 1x 1.6, 5 = 1x
    /// 0.8. For HT and VHT, 1 is short GI.
    pub gi_ltf: u8,
    pub ldpc: bool,
    pub stbc: bool,
}

impl HwRate {
    /// 20 MHz legacy: 0-3 CCK, 4-11 OFDM 6-54 Mb/s.
    pub const fn legacy(idx: u8) -> HwRate {
        HwRate {
            code: idx as u16,
            bw: 0,
            gi_ltf: 0,
            ldpc: false,
            stbc: false,
        }
    }
    pub const OFDM6: HwRate = HwRate::legacy(4);
    pub const OFDM24: HwRate = HwRate::legacy(8);

    pub const fn ht(mcs: u8, bw: u8, sgi: bool) -> HwRate {
        HwRate {
            code: 0x100 | (mcs & 0x1f) as u16,
            bw,
            gi_ltf: sgi as u8,
            ldpc: false,
            stbc: false,
        }
    }
    pub const fn vht(nss: u8, mcs: u8, bw: u8, sgi: bool, ldpc: bool) -> HwRate {
        HwRate {
            code: Self::v1(2, nss, mcs),
            bw,
            gi_ltf: sgi as u8,
            ldpc,
            stbc: false,
        }
    }
    pub const fn he(nss: u8, mcs: u8, bw: u8, gi_ltf: u8, ldpc: bool) -> HwRate {
        HwRate {
            code: Self::v1(3, nss, mcs),
            bw,
            gi_ltf,
            ldpc,
            stbc: false,
        }
    }
    const fn v1(mode: u16, nss: u8, mcs: u8) -> u16 {
        let nss = if nss == 0 { 0 } else { nss - 1 };
        (mode << 8) | (((nss & 7) as u16) << 5) | (mcs & 0x1f) as u16
    }
}

/// How much goes into one USB transfer ([Rtl8922a::send_many]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TxAgg {
    /// Frames (the descriptor's field goes up to 127).
    pub frames: usize,
    /// Bytes, descriptors included.
    pub bytes: usize,
}

impl TxAgg {
    /// One frame in each transfer (as rtw89).
    pub const OFF: TxAgg = TxAgg {
        frames: 1,
        bytes: usize::MAX,
    };

    pub fn new(frames: usize, bytes: usize) -> TxAgg {
        TxAgg {
            frames: frames.clamp(1, 127),
            bytes: bytes.max(TX_DESC_SIZE + 2304),
        }
    }
}

/// A frame to send (from its 802.11 header on, without the FCS).
#[derive(Debug, Clone, Copy)]
pub struct TxFrame<'a> {
    pub data: &'a [u8],
    pub rate: HwRate,
    /// It may go into an A-MPDU (a Block Ack agreement with the receiver is open).
    pub ampdu: bool,
    /// The most MPDUs in one A-MPDU.
    pub ampdu_max: u8,
    /// The smallest MPDU spacing in an A-MPDU (802.11 code).
    pub ampdu_density: u8,
    /// No ACK is expected.
    pub no_ack: bool,
    /// Asks for a transmit report with this number (4 bits).
    pub report: Option<u8>,
    /// Through the voice queue instead of best effort.
    pub voice: bool,
    /// How often the hardware resends it (None: the chip's default).
    pub retry: Option<u8>,
}

impl<'a> TxFrame<'a> {
    pub fn new(data: &'a [u8], rate: HwRate) -> TxFrame<'a> {
        TxFrame {
            data,
            rate,
            ampdu: false,
            ampdu_max: 32,
            ampdu_density: 6,
            no_ack: false,
            report: None,
            voice: false,
            retry: None,
        }
    }
}

fn put_le(buf: &mut [u8], words: &[u32]) {
    for (i, w) in words.iter().enumerate() {
        buf[4 * i..4 * i + 4].copy_from_slice(&w.to_le_bytes());
    }
}

fn le_bytes(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}

/// rtw89_cam_addr_hash
fn addr_hash(a: &[u8; 6]) -> u32 {
    a.iter().fold(0u8, |h, b| h ^ b) as u32
}

impl Rtl8922a {
    /// Makes one ad hoc role (rtw89_mac_vif_init): the hardware sends ACKs and Block Acks for
    /// frames to the address `mac`, and takes frames with this `bssid` as our network's. After
    /// [Rtl8922a::set_channel].
    pub fn vif_init(&self, mac: [u8; 6], bssid: [u8; 6]) -> io::Result<()> {
        self.port_init()?;
        // rtw89_fw_h2c_macid_pause (in the MACID_PAUSE_SLEEP format): releases MACID 0 from pause
        // and sleep.
        let mut w = [0u32; 64];
        w[4] = 1 << MACID_SELF; // n[0].pause_mask_grp[0]
        w[12] = 1 << MACID_SELF; // n[0].sleep_mask_grp[0]
        self.h2c(
            H2C_CAT_MAC,
            H2C_CL_MAC_FW_OFLD,
            H2C_FUNC_MAC_MACID_PAUSE_SLEEP,
            true,
            false,
            &le_bytes(&w),
        )?;
        // rtw89_fw_h2c_role_maintain
        let role = put(0, RTW89_H2C_ROLE_MAINTAIN_W0_MACID, MACID_SELF)
            | put(0, RTW89_H2C_ROLE_MAINTAIN_W0_SELF_ROLE, SELF_ROLE_CLIENT)
            | put(0, RTW89_H2C_ROLE_MAINTAIN_W0_UPD_MODE, ROLE_CREATE)
            | put(0, RTW89_H2C_ROLE_MAINTAIN_W0_WIFI_ROLE, WIFI_ROLE_ADHOC);
        self.h2c(
            H2C_CAT_MAC,
            H2C_CL_MAC_MEDIA_RPT,
            H2C_FUNC_MAC_FWROLE_MAINTAIN,
            false,
            true,
            &role.to_le_bytes(),
        )?;
        self.join_info(false)?;
        self.addr_cam(&mac, &bssid)?;
        self.default_cmac_tbl(MACID_SELF as u8)?;
        self.default_dmac_tbl(MACID_SELF as u8)
    }

    /// The port 0 part of rtw89_mac_port_update (ad hoc): network type, beacon protection, BSSID
    /// matching, TSF. No beacons are sent (AWDL announces itself in action frames).
    fn port_init(&self) -> io::Result<()> {
        let p = R_BE_PORT_CFG_P0;
        self.clr32(p, B_AX_PORT_FUNC_EN)?;
        self.w32_mask(p, B_AX_NET_TYPE_MASK, NET_TYPE_AD_HOC)?;
        self.set32(p, B_AX_TBTT_PROHIB_EN | B_AX_BRK_SETUP | B_AX_RX_BSSID_FIT_EN)?;
        self.clr32(p, B_AX_TSF_UDT_EN | B_AX_BCNTX_EN)?;
        self.set32(p, B_AX_PORT_FUNC_EN)
    }

    /// rtw89_fw_h2c_join_info (in BE's v1 format). With connected = false, leaves it
    /// "disconnected".
    fn join_info(&self, connected: bool) -> io::Result<()> {
        let w0 = put(0, RTW89_H2C_JOININFO_W0_MACID, MACID_SELF)
            | put(0, RTW89_H2C_JOININFO_W0_OP, !connected as u32)
            | put(0, RTW89_H2C_JOININFO_W0_NET_TYPE, NET_TYPE_AD_HOC)
            | put(0, RTW89_H2C_JOININFO_W0_WIFI_ROLE, WIFI_ROLE_ADHOC)
            | put(0, RTW89_H2C_JOININFO_W0_SELF_ROLE, SELF_ROLE_CLIENT);
        let w1 = put(0, RTW89_H2C_JOININFO_W1_STA_TYPE, FW_AX_STA)
            | put(0, RTW89_H2C_JOININFO_W1_MAIN_MACID, MACID_SELF)
            | put(0, RTW89_H2C_JOININFO_W1_MLO_MODE, RTW89_H2C_JOININFO_MLO_MODE_MLSR)
            | put(0, RTW89_H2C_JOININFO_W1_EMLSR_PADDING, EMLSR_PADDING_256US)
            | put(0, RTW89_H2C_JOININFO_W1_EMLSR_TRANS_DELAY, EMLSR_TRANSITION_256US);
        self.h2c(
            H2C_CAT_MAC,
            H2C_CL_MAC_MEDIA_RPT,
            H2C_FUNC_MAC_JOININFO,
            false,
            true,
            &le_bytes(&[w0, w1, 0]),
        )
    }

    /// rtw89_fw_h2c_cam (in the ADDR_CAM_V0 format): our address (SMA) and the BSSID (TMA) into
    /// address CAM 0, and BSSID CAM 0.
    fn addr_cam(&self, sma: &[u8; 6], bssid: &[u8; 6]) -> io::Result<()> {
        self.addr_cam_entry(0, MACID_SELF as u8, sma, bssid, bssid, true)
    }

    /// Gives a peer that sends to us the MACID `macid` (from 1 up), as rtw89 in AP mode does for
    /// every station: writes its address as the sender (TMA) into the same place of the address
    /// CAM, and clears its DMAC table. This chip answers nothing to the A-MPDUs of a peer that
    /// isn't in the address CAM. Once it is, the hardware sends Block Acks for them (it makes the
    /// entry by itself, and [Rtl8922a::ba_cam] fixes it to the agreement).
    ///
    /// The peer's CMAC table gets its defaults before the address CAM is written
    /// ([Rtl8922a::peer_cmac_tbl]). We send to peers as MACID 0: for an A-MPDU sent as MACID 0, the
    /// hardware also matches the peer's Block Ack correctly.
    pub fn add_peer(&self, macid: u8, peer: &[u8; 6], ours: &[u8; 6], bssid: &[u8; 6]) -> io::Result<()> {
        self.peer_cmac_tbl(macid)?;
        self.addr_cam_entry(macid, macid, ours, peer, bssid, true)?;
        self.default_dmac_tbl(macid)
    }

    /// Removes a peer that [Rtl8922a::add_peer] put there.
    pub fn remove_peer(&self, macid: u8, peer: &[u8; 6], ours: &[u8; 6], bssid: &[u8; 6]) -> io::Result<()> {
        self.addr_cam_entry(macid, macid, ours, peer, bssid, false)
    }

    /// rtw89_fw_h2c_ba_cam_v1: the agreement to receive TID `tid` from MACID `macid` with Block
    /// Acks (from `ssn` on, with a window of `buf_size`). `entry` is the static entry's number
    /// (0..[BACAM_STATIC_NUM]). With valid = false, removes it.
    pub fn ba_cam(&self, entry: u8, macid: u8, tid: u8, ssn: u16, buf_size: u16, valid: bool) -> io::Result<()> {
        let bmap_size = match buf_size {
            513.. => 10,
            257.. => 8,
            65.. => 4,
            _ => 0,
        };
        let w0 = valid as u32
            | 1 << 1 // INIT_REQ
            | put(0, 0xf0, tid as u32)
            | put(0, 0xff00, macid as u32)
            | put(0, 0xf_0000, bmap_size)
            | put(0, 0xfff0_0000, ssn as u32);
        // Static entries come after the dynamic ones; band 0.
        let w1 = put(0, 0xff00_0000, (entry + BACAM_DYNAMIC_NUM) as u32) | 1 << 8; // STD_ENTRY_EN
        self.h2c(H2C_CAT_MAC, H2C_CL_BA_CAM, H2C_FUNC_MAC_BA_CAM_V1, false, true, &le_bytes(&[w0, w1]))
    }

    fn addr_cam_entry(&self, idx: u8, macid: u8, sma: &[u8; 6], tma: &[u8; 6], bssid: &[u8; 6], valid: bool) -> io::Result<()> {
        let mut w = [0u32; 15];
        w[1] = put(0, ADDR_CAM_W1_IDX, idx as u32) | put(0, ADDR_CAM_W1_OFFSET, 0) | put(0, ADDR_CAM_W1_LEN, ADDR_CAM_ENT_SHORT_SIZE);
        w[2] = if valid { ADDR_CAM_W2_VALID } else { 0 }
            | put(0, ADDR_CAM_W2_NET_TYPE, NET_TYPE_AD_HOC)
            | put(0, ADDR_CAM_W2_SMA_HASH, addr_hash(sma))
            | put(0, ADDR_CAM_W2_TMA_HASH, addr_hash(tma));
        w[3] = put(0, ADDR_CAM_W3_BSSID_CAM_IDX, 0);
        w[4] = u32::from_le_bytes([sma[0], sma[1], sma[2], sma[3]]);
        w[5] = u32::from_le_bytes([sma[4], sma[5], tma[0], tma[1]]);
        w[6] = u32::from_le_bytes([tma[2], tma[3], tma[4], tma[5]]);
        w[8] = put(0, ADDR_CAM_W8_MACID, macid as u32);
        w[9] = put(0, ADDR_CAM_W9_SEC_ENT_MODE, ADDR_CAM_SEC_NORMAL);
        w[12] = put(0, ADDR_CAM_W12_BSSID_IDX, 0) | put(0, ADDR_CAM_W12_BSSID_OFFSET, 0) | put(0, ADDR_CAM_W12_BSSID_LEN, BSSID_CAM_ENT_SIZE);
        w[13] = ADDR_CAM_W13_BSSID_VALID
            | put(0, ADDR_CAM_W13_BSSID_MASK, RTW89_BSSID_MATCH_ALL)
            | put(0, ADDR_CAM_W13_BSSID_BSSID0, bssid[0] as u32)
            | put(0, ADDR_CAM_W13_BSSID_BSSID1, bssid[1] as u32);
        w[14] = u32::from_le_bytes([bssid[2], bssid[3], bssid[4], bssid[5]]);
        self.h2c(
            H2C_CAT_MAC,
            H2C_CL_MAC_ADDR_CAM_UPDATE,
            H2C_FUNC_MAC_ADDR_CAM_UPD,
            false,
            true,
            &le_bytes(&w),
        )
    }

    /// rtw89_fw_h2c_default_cmac_tbl_g7: a MACID's transmit defaults (base rate OFDM 6, RTS at 24
    /// Mb/s and so on).
    fn default_cmac_tbl(&self, macid: u8) -> io::Result<()> {
        self.cmac_tbl(macid, false)
    }

    /// Writes the defaults into the CMAC table of a peer's MACID. The table is in the chip's SRAM,
    /// so without this it has random values after each bring-up. If ALL_ACK_SUPPORT in W8 is 1
    /// there, the chip answers an A-MPDU it received whole with HE's Multi-STA Block Ack (All Ack).
    /// An iPhone that sends with VHT doesn't take that for a Block Ack, and goes on resending the
    /// same data (the cause of the long "waiting" and low speed when receiving, which came and went
    /// from one bring-up to the next). ADDR_CAM_INDEX in W5, which the firmware fills in when it
    /// writes the address CAM, is left alone: with 0 there, the chip sends that peer neither ACKs
    /// nor Block Acks.
    fn peer_cmac_tbl(&self, macid: u8) -> io::Result<()> {
        self.cmac_tbl(macid, true)
    }

    /// Writes the default CMAC table. With keep_addr_cam_idx, leaves ADDR_CAM_INDEX in W5 as it is.
    fn cmac_tbl(&self, macid: u8, keep_addr_cam_idx: bool) -> io::Result<()> {
        let mut w = [0u32; 33];
        w[0] = put(0, CCTLINFO_G7_C0_MACID, macid as u32) | CCTLINFO_G7_C0_OP;
        let (v, m) = w.split_at_mut(17);
        let v = &mut v[1..];
        v[0] = put(0, CCTLINFO_G7_W0_DATARATE, 4) | CCTLINFO_G7_W0_MGQ_RPT_EN;
        v[1] = put(0, CCTLINFO_G7_W1_DATA_RTY_LOWEST_RATE, 4) | put(0, CCTLINFO_G7_W1_RTSRATE, 0xa) | put(0, CCTLINFO_G7_W1_RTS_RTY_LOWEST_RATE, 4);
        v[4] = put(0, CCTLINFO_G7_W4_ACT_SUBCH_CBW, 0xffff);
        v[5] = put(0, CCTLINFO_G7_W5_NOMINAL_PKT_PADDING0, 2)
            | put(0, CCTLINFO_G7_W5_NOMINAL_PKT_PADDING1, 2)
            | put(0, CCTLINFO_G7_W5_NOMINAL_PKT_PADDING2, 2)
            | put(0, CCTLINFO_G7_W5_NOMINAL_PKT_PADDING3, 2)
            | put(0, CCTLINFO_G7_W5_NOMINAL_PKT_PADDING4, 2);
        v[6] = put(0, CCTLINFO_G7_W6_RESP_REF_RATE, 0xb);
        v[7] = put(0, CCTLINFO_G7_W7_NC, 1)
            | put(0, CCTLINFO_G7_W7_NR, 1)
            | put(0, CCTLINFO_G7_W7_CB, 1)
            | put(0, CCTLINFO_G7_W7_CSI_PARA_EN, 1)
            | put(0, CCTLINFO_G7_W7_CSI_FIX_RATE, 0xb);
        let all = [
            CCTLINFO_G7_W0_ALL,
            CCTLINFO_G7_W1_ALL,
            CCTLINFO_G7_W2_ALL,
            CCTLINFO_G7_W3_ALL,
            CCTLINFO_G7_W4_ALL,
            CCTLINFO_G7_W5_ALL,
            CCTLINFO_G7_W6_ALL,
            CCTLINFO_G7_W7_ALL,
            CCTLINFO_G7_W8_ALL,
            0,
            0,
            0,
            0,
            0,
            CCTLINFO_G7_W14_ALL,
            CCTLINFO_G7_W15_ALL,
        ];
        m.copy_from_slice(&all);
        if keep_addr_cam_idx {
            m[5] &= !CCTLINFO_G7_W5_ADDR_CAM_INDEX;
        }
        self.h2c(H2C_CAT_MAC, H2C_CL_MAC_FR_EXCHG, H2C_FUNC_MAC_CCTLINFO_UD_G7, false, true, &le_bytes(&w))
    }

    /// rtw89_fw_h2c_default_dmac_tbl_v2: sets a MACID's DMAC table to 0.
    fn default_dmac_tbl(&self, macid: u8) -> io::Result<()> {
        let mut w = [0u32; 33];
        w[0] = put(0, DCTLINFO_V2_C0_MACID, macid as u32) | DCTLINFO_V2_C0_OP;
        let all = [
            DCTLINFO_V2_W0_ALL,
            DCTLINFO_V2_W1_ALL,
            DCTLINFO_V2_W2_ALL,
            DCTLINFO_V2_W3_ALL,
            DCTLINFO_V2_W4_ALL,
            DCTLINFO_V2_W5_ALL,
            DCTLINFO_V2_W6_ALL,
            DCTLINFO_V2_W7_ALL,
            DCTLINFO_V2_W8_ALL,
            DCTLINFO_V2_W9_ALL,
            DCTLINFO_V2_W10_ALL,
            DCTLINFO_V2_W11_ALL,
            DCTLINFO_V2_W12_ALL,
        ];
        w[17..17 + all.len()].copy_from_slice(&all);
        self.h2c(H2C_CAT_MAC, H2C_CL_MAC_FR_EXCHG, H2C_FUNC_MAC_DCTLINFO_UD_V2, false, false, &le_bytes(&w))
    }

    /// One descriptor (rtw89_core_fill_txdesc_v2 and rtw89_core_tx_update_mgmt_info/_data_info).
    pub fn fill_desc(&self, d: &mut [u8], f: &TxFrame) {
        let fc0 = f.data[0];
        let data = fc0 & 0x0c == 0x08;
        let group = f.data.len() > 4 && f.data[4] & 1 != 0;
        let seq = if f.data.len() >= 24 {
            (u16::from_le_bytes([f.data[22], f.data[23]]) >> 4) as u32
        } else {
            0
        };
        // The TID of QoS data (after the 24-byte header, if there is no address 4).
        let tid = if data && fc0 & 0x80 != 0 && f.data.len() >= 26 {
            f.data[24] & 7
        } else {
            0
        };
        let (ch, qsel) = if !data {
            (TXCH_B0MG, QSEL_B0_MGMT)
        } else if f.voice || tid >= 6 {
            (TXCH_ACH0, QSEL_VO_0)
        } else {
            (TXCH_ACH0, QSEL_BE_0)
        };
        // rtw89_core_get_tid_indicate: the second TID of the same access category.
        let tid_ind = matches!(tid, 3 | 4 | 5 | 7) as u32;
        let r = &f.rate;
        let mut w = [0u32; 16];
        w[0] = BE_TXD_BODY0_WDINFO_EN | put(0, BE_TXD_BODY0_CH_DMA, ch) | BE_TXD_BODY0_WD_PAGE | BE_TXD_BODY0_STF_MODE;
        w[2] = put(0, BE_TXD_BODY2_TXPKTSIZE, f.data.len() as u32)
            | put(0, BE_TXD_BODY2_QSEL, qsel)
            | put(0, BE_TXD_BODY2_MACID, MACID_SELF)
            | if data { put(0, BE_TXD_BODY2_TID_IND, tid_ind) } else { 0 }
            | if f.ampdu && data { BE_TXD_BODY2_AGG_EN } else { 0 };
        w[3] = put(0, BE_TXD_BODY3_WIFI_SEQ, seq) | if data { 0 } else { BE_TXD_BODY3_IS_MLD_SW_EN };
        w[6] = if f.no_ack && !group { BE_TXD_BODY6_NO_ACK } else { 0 } | if group { BE_TXD_BODY6_BMC } else { 0 };
        w[7] = BE_TXD_BODY7_USERATE_SEL
            | put(0, BE_TXD_BODY7_DATA_BW, r.bw as u32)
            | put(0, BE_TXD_BODY7_GI_LTF, r.gi_ltf as u32)
            | put(0, BE_TXD_BODY7_DATARATE, r.code as u32);
        // Info 0..7
        w[8] = BE_TXD_INFO0_DISDATAFB
            | if r.stbc { BE_TXD_INFO0_DATA_STBC } else { 0 }
            | if r.ldpc { BE_TXD_INFO0_DATA_LDPC } else { 0 }
            | match f.retry {
                Some(n) => BE_TXD_INFO0_DATA_TXCNT_LMT_SEL | put(0, BE_TXD_INFO0_DATA_TXCNT_LMT, n as u32),
                None => 0,
            };
        w[9] = put(0, BE_TXD_INFO1_DATA_RTY_LOWEST_RATE, r.code as u32)
            | put(0, BE_TXD_INFO1_SW_DEFINE, f.report.unwrap_or(0) as u32)
            | if f.ampdu {
                put(0, BE_TXD_INFO1_MAX_AGG_NUM, f.ampdu_max.saturating_sub(1) as u32)
            } else {
                0
            };
        w[10] = put(0, BE_TXD_INFO2_AMPDU_DENSITY, f.ampdu_density as u32 & 7) | if f.report.is_some() { BE_TXD_INFO2_SPE_RPT_V1 } else { 0 };
        put_le(d, &w);
    }

    /// Sends one frame (one in each USB transfer, as rtw89_usb_ops_tx_write). Doesn't wait for the
    /// transfer to end (`Usb::bulk_write_queued`).
    pub fn send(&self, f: &TxFrame) -> io::Result<()> {
        self.send_many(std::slice::from_ref(f), &TxAgg::OFF).map(drop)
    }

    /// Sends frames, putting neighbours for the same bulk pipe into one USB transfer. The chip
    /// takes a fixed time for each USB transfer (about 57 us), so with a transfer for each frame,
    /// about 17,600 frames a second (24 MB/s) was the limit for sending, even with 16 transfers in
    /// flight. As Realtek's own driver does, appends descriptor + frame at 8-byte boundaries and
    /// writes how many there are into the first descriptor (BE_TXD_BODY1_DMA_TXAGG_NUM). Skips
    /// frames that are too short. Returns how many went out.
    pub fn send_many(&self, frames: &[TxFrame], agg: &TxAgg) -> io::Result<usize> {
        let mut sent = 0;
        let mut buf: Vec<u8> = Vec::new();
        let (mut ep, mut n) = (0u8, 0usize);
        for f in frames.iter().filter(|f| f.data.len() >= 10) {
            let data = f.data[0] & 0x0c == 0x08;
            let fep = self.usb.bulk_out[if data { BULKOUT_ACH0 } else { BULKOUT_B0MG }];
            let at = buf.len().next_multiple_of(8);
            if n > 0 && (fep != ep || n >= agg.frames || at + TX_DESC_SIZE + f.data.len() > agg.bytes) {
                sent += self.flush_agg(ep, &mut buf, n)?;
                n = 0;
            }
            let at = buf.len().next_multiple_of(8);
            buf.resize(at + TX_DESC_SIZE, 0);
            self.fill_desc(&mut buf[at..at + TX_DESC_SIZE], f);
            buf.extend_from_slice(f.data);
            ep = fep;
            n += 1;
        }
        if n > 0 {
            sent += self.flush_agg(ep, &mut buf, n)?;
        }
        Ok(sent)
    }

    /// Sends the `n` gathered frames as one USB transfer.
    fn flush_agg(&self, ep: u8, buf: &mut Vec<u8>, n: usize) -> io::Result<usize> {
        if n > 1 {
            let w1 = u32::from_le_bytes(buf[4..8].try_into().unwrap());
            let w1 = (w1 & !BE_TXD_BODY1_DMA_TXAGG_NUM) | put(0, BE_TXD_BODY1_DMA_TXAGG_NUM, n as u32);
            buf[4..8].copy_from_slice(&w1.to_le_bytes());
        }
        self.usb.bulk_write_queued(ep, std::mem::take(buf))?;
        Ok(n)
    }

    /// The voice queue's channel access (rtw89_fw_h2c_set_edca): once the medium has been idle for
    /// aifs_us, a backoff window of 2^ecw_min - 1 slots, up to 2^ecw_max - 1 after failures.
    pub fn set_edca_vo(&self, aifs_us: u8, ecw_min: u8, ecw_max: u8) -> io::Result<()> {
        let w0 = FW_AC_VO << 5;
        let w1 = put(0, FW_EDCA_PARAM_CWMAX_MSK, ecw_max as u32)
            | put(0, FW_EDCA_PARAM_CWMIN_MSK, ecw_min as u32)
            | put(0, FW_EDCA_PARAM_AIFS_MSK, aifs_us as u32);
        self.h2c(H2C_CAT_MAC, H2C_CL_MAC_FW_OFLD, H2C_FUNC_USR_EDCA, false, true, &le_bytes(&[w0, w1, 0]))
    }

    /// Lets go of the chip: stops receiving and powers everything off, the analog part included
    /// (the next [Rtl8922a::start] starts from a chip that is off).
    pub fn power_off(&self) {
        self.usb.abort_in();
        if let Err(e) = self.pwr_off() {
            tracing::debug!("power off: {e}");
        }
    }
}

const _: () = assert!(WD_BODY_SIZE * 2 == TX_DESC_SIZE);
