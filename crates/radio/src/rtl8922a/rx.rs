//! Splits what comes in over USB bulk IN into packets (rtw89_usb_rx_handler,
//! rtw89_core_query_rxdesc_v2). One read has several packets, aligned to 16 bytes, each after a
//! descriptor of 24 bytes (short) or 40 bytes (long).

/// Packet types (rtw89_core_rx_type).
pub const RX_TYPE_WIFI: u8 = 0;
pub const RX_TYPE_PPDU_STAT: u8 = 1;
pub const RX_TYPE_C2H: u8 = 10;

const AGG_ALIGN: usize = 16;
const RXD_SHORT: usize = 24;
const RXD_LONG: usize = 40;

fn le32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}

fn bits(v: u32, hi: u32, lo: u32) -> u32 {
    (v >> lo) & ((1u32 << (hi - lo + 1)) - 1)
}

/// The values used from the RX descriptor.
#[derive(Debug, Clone, Copy, Default)]
pub struct RxDesc {
    pub kind: u8,
    pub crc_err: bool,
    pub icv_err: bool,
    pub a1_match: bool,
    pub ampdu: bool,
    /// The 802.11 frame type (0 management, 1 control, 2 data).
    pub frame_type: u8,
    /// 0 = 20 MHz, 1 = 40, 2 = 80, 3 = 160, 4 = 320.
    pub bw: u8,
    /// rtw89's rate code (BE_RXD_RX_DATARATE: the upper bits are the mode, the lower MCS and NSS).
    pub rate: u16,
    pub gi_ltf: u8,
    pub ppdu_type: u8,
    pub ppdu_cnt: u8,
    pub bb_sel: bool,
    pub free_run: u32,
}

/// Passes the packets of one read to `f` (descriptor, content), one after the other. Drops a
/// cut-off end.
pub fn packets<'a>(buf: &'a [u8], mut f: impl FnMut(&RxDesc, &'a [u8])) {
    let mut at = 0;
    while at + RXD_SHORT <= buf.len() {
        let d = &buf[at..];
        let w0 = le32(d, 0);
        let w2 = le32(d, 8);
        let w3 = le32(d, 12);
        let w4 = le32(d, 16);
        let len = bits(w0, 13, 0) as usize;
        let shift = bits(w0, 15, 14) as usize * 2;
        let drv_info = bits(w0, 19, 18) as usize * 8;
        let hdr_cnv = bits(w0, 21, 20) as usize * 16;
        let phy_rpt = bits(w0, 23, 22) as usize * 8;
        let rxd = if w0 >> 31 != 0 { RXD_LONG } else { RXD_SHORT };
        let start = rxd + shift + drv_info + phy_rpt + hdr_cnv;
        if start + len > d.len() {
            return;
        }
        let desc = RxDesc {
            kind: bits(w0, 29, 24) as u8,
            bb_sel: w0 & (1 << 30) != 0,
            frame_type: bits(w2, 11, 10) as u8,
            crc_err: w3 & (1 << 6) != 0,
            icv_err: w3 & (1 << 5) != 0,
            a1_match: w3 & (1 << 10) != 0,
            ampdu: w3 & (1 << 11) != 0,
            ppdu_type: bits(w4, 7, 0) as u8,
            ppdu_cnt: bits(w4, 10, 8) as u8,
            bw: bits(w4, 14, 12) as u8,
            gi_ltf: bits(w4, 18, 16) as u8,
            rate: bits(w4, 31, 20) as u16,
            free_run: le32(d, 20),
        };
        f(&desc, &d[start..start + len]);
        at += (start + len).next_multiple_of(AGG_ALIGN);
    }
}

/// A firmware message (C2H) header: category, class, function, content.
#[derive(Debug)]
pub struct C2h<'a> {
    pub cat: u8,
    pub class: u8,
    pub func: u8,
    pub payload: &'a [u8],
}

pub fn c2h(data: &[u8]) -> Option<C2h<'_>> {
    if data.len() < 8 {
        return None;
    }
    let w0 = le32(data, 0);
    let len = (bits(le32(data, 4), 13, 0) as usize).clamp(8, data.len());
    Some(C2h {
        cat: bits(w0, 1, 0) as u8,
        class: bits(w0, 7, 2) as u8,
        func: bits(w0, 15, 8) as u8,
        payload: &data[8..len],
    })
}

/// The strength on paths A and B (dBm) in a PPDU's status (rtw89_core_rx_process_mac_ppdu,
/// rtw89_core_update_phy_ppdu).
pub fn ppdu_power(data: &[u8]) -> Option<[i8; 2]> {
    let w0 = le32(data.get(..4)?, 0);
    if w0 & (1 << 27) != 0 {
        return None;
    }
    let users = (w0 & 0x1f) as usize;
    let plcp = (((w0 >> 16) & 0xff) << 3) as usize;
    let rx_cnt = if w0 & (1 << 29) != 0 { 128 } else { 0 };
    let off = 8 + users * 4 + (users & 1) * 4 + rx_cnt + plcp;
    let h = data.get(off..off + 8)?;
    if h[0] & (1 << 7) == 0 {
        return None;
    }
    let dbm = |v: u8| ((v >> 1) as i16 - 110) as i8;
    Some([dbm(h[4]), dbm(h[5])])
}
