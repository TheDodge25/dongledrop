//! The radio that the relay uses: bringing it up, receiving frames and sending them. There are two
//! kinds of adapter: the RTL8812BU/RTL8822BU (TP-Link Archer T3U Nano, ported from rtw88) and the
//! RTL8912AU (ipTIME BE6500UA, ported from rtw89).
use std::collections::HashMap;
use std::io;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Instant;

use crate::chip::err;
use crate::generated::regs::*;
use crate::rtl8822b::hop::{self, ChannelWrites};
use crate::rtl8822b::phy::{Bw, Channel};
use crate::rtl8822b::{RX_DESC_SIZE, Rtl8822b, TX_DESC_SIZE, checksum, power};
use crate::rtl8922a::{self, HwRate, Rtl8922a, rx as rx89};
use crate::usb::{Reader, Usb, UsbId};

/// Realtek's firmware for the RTL8822B (rtw88/rtw8822b_fw.bin in linux-firmware, which may be
/// redistributed unmodified).
pub static FIRMWARE: &[u8] = include_bytes!("../firmware/rtw8822b_fw.bin");

/// The AWDL BSSID: address 3 of AWDL frames.
pub const AWDL_BSSID: [u8; 6] = [0x00, 0x25, 0x00, 0xff, 0x94, 0x73];

/// The number of rate codes: 0-3 CCK, 4-11 OFDM, 12-43 HT MCS0-31, 44-83 VHT with 1 to 4 streams at
/// MCS0-9, 84-107 HE with 1 or 2 streams at MCS0-11 ([rate_name]).
pub const RATE_CODES: usize = 108;
const HT_BASE: u8 = 12;
const VHT_BASE: u8 = 44;
const HE_BASE: u8 = 84;

/// The name of a rate code.
pub fn rate_name(code: u8) -> String {
    const LEGACY: [&str; 12] = ["1M", "2M", "5.5M", "11M", "6M", "9M", "12M", "18M", "24M", "36M", "48M", "54M"];
    match code {
        0..=11 => LEGACY[code as usize].to_string(),
        HT_BASE..=43 => format!("HT_MCS{}", code - HT_BASE),
        VHT_BASE..=83 => format!("VHT{}SS_MCS{}", (code - VHT_BASE) / 10 + 1, (code - VHT_BASE) % 10),
        HE_BASE..=107 => format!("HE{}SS_MCS{}", (code - HE_BASE) / 12 + 1, (code - HE_BASE) % 12),
        _ => format!("code{code}"),
    }
}

/// The spatial streams of a rate code (HT, VHT and HE only).
pub fn rate_streams(code: u8) -> Option<u8> {
    match code {
        HT_BASE..=43 => Some((code - HT_BASE) / 8 + 1),
        VHT_BASE..=83 => Some((code - VHT_BASE) / 10 + 1),
        HE_BASE..=107 => Some((code - HE_BASE) / 12 + 1),
        _ => None,
    }
}

/// A rate in the RTL8922A's receive descriptor (rtw89 v1: mode in 10..8, NSS-1 in 7..5, MCS in
/// 4..0) → rate code.
fn rate_from_v1(v: u16) -> u8 {
    let (mode, nss, mcs) = ((v >> 8) & 7, ((v >> 5) & 7) as u8, (v & 0x1f) as u8);
    match mode {
        0 => (v & 0xf).min(11) as u8,
        1 => HT_BASE + (v & 0x1f) as u8,
        2 => VHT_BASE + 10 * nss.min(3) + mcs.min(9),
        // HE and EHT (whose MCS table starts the same), up to 2 streams.
        _ => HE_BASE + 12 * nss.min(1) + mcs.min(11),
    }
}

#[derive(Debug, Clone)]
pub struct Config {
    pub usb: UsbId,
    pub channel: u8,
    pub bw_mhz: u16,
    /// Our address: the hardware sends ACKs and Block Acks for frames that come to it.
    pub mac: [u8; 6],
    pub bssid: [u8; 6],
    /// RTL8822B: one power index (0-63) for every rate, for the T3U Nano only. None, and with any
    /// other adapter: from its own calibration ([power]).
    pub tx_power: Option<u8>,
    /// How often the hardware resends a unicast frame.
    pub retry_limit: u8,
    pub igi: Option<u8>,
    /// The most MPDUs in one A-MPDU (the RTL8822B's descriptor counts them in pairs, up to 62).
    /// With 16, an A-MPDU of 3.9 KB A-MSDUs fits into the 64 KB an HT receiver takes.
    pub ampdu_max: u8,
    /// The smallest spacing between the starts of MPDUs in the A-MPDUs we send (the 802.11 code: 6
    /// = 8 us, which Apple devices announce).
    pub ampdu_density: u8,
    /// RTL8912AU: the country whose transmit power limits apply (two letters, ISO 3166). None: the
    /// worldwide limits.
    pub country: Option<[u8; 2]>,
    /// RTL8912AU: how many frames go into one USB transfer ([rtl8922a::Rtl8922a::send_many]).
    pub usb_tx_agg: rtl8922a::TxAgg,
    /// RTL8822B: [Radio::tune] to another 80 MHz it has been on before writes only the registers
    /// that differ ([hop::plan_lean]), about 5 ms on the phone (hopbench, 80 MHz, 44 <-> 149: p50
    /// 5.1 ms, p95 11.2 ms) against 90 ms for a channel switch and IQK, more than an AWDL slot.
    pub fast_hops: bool,
}

impl Default for Config {
    fn default() -> Config {
        Config {
            usb: UsbId::T3U_NANO,
            channel: 149,
            bw_mhz: 80,
            mac: [0x02, 0, 0, 0, 0, 1],
            bssid: AWDL_BSSID,
            tx_power: None,
            retry_limit: 8,
            igi: None,
            ampdu_max: 16,
            ampdu_density: 6,
            country: None,
            usb_tx_agg: rtl8922a::TxAgg::new(16, 20 << 10),
            fast_hops: true,
        }
    }
}

/// How to send one frame.
#[derive(Debug, Clone, Copy, Default)]
pub struct TxRate {
    /// The rate code ([rate_name]).
    pub rate: u8,
    /// 0 = 20 MHz, 1 = 40, 2 = 80.
    pub bw: u8,
    /// Short guard interval (for HE 0.8 us instead of 1.6 us, both with 2x HE-LTF).
    pub sgi: bool,
    pub ldpc: bool,
}

impl TxRate {
    pub const OFDM6: TxRate = TxRate {
        rate: 4,
        bw: 0,
        sgi: false,
        ldpc: false,
    };

    /// From units of 500 kb/s (2 = 1 Mb/s ... 108 = 54 Mb/s), or from 0x80 | HT MCS.
    pub fn legacy(code: u8) -> TxRate {
        let rate = if code & 0x80 != 0 {
            HT_BASE + (code & 0x1f)
        } else {
            match code {
                2 => 0,
                4 => 1,
                11 => 2,
                22 => 3,
                12 => 4,
                18 => 5,
                24 => 6,
                36 => 7,
                48 => 8,
                72 => 9,
                96 => 10,
                108 => 11,
                _ => 4,
            }
        };
        TxRate { rate, ..TxRate::OFDM6 }
    }

    /// HT at 20 MHz, for 2.4 GHz. Its fastest is MCS 7 of each stream.
    pub fn ht(nss: u8, mcs: u8, sgi: bool, ldpc: bool) -> TxRate {
        TxRate {
            rate: HT_BASE + 8 * (nss.clamp(1, 2) - 1) + mcs.min(7),
            bw: 0,
            sgi,
            ldpc,
        }
    }

    pub fn vht(nss: u8, mcs: u8, bw: u8, sgi: bool, ldpc: bool) -> TxRate {
        TxRate {
            rate: VHT_BASE + 10 * (nss.clamp(1, 2) - 1) + mcs.min(9),
            bw,
            sgi,
            ldpc,
        }
    }

    /// HE SU (RTL8912AU only).
    pub fn he(nss: u8, mcs: u8, bw: u8, sgi: bool, ldpc: bool) -> TxRate {
        TxRate {
            rate: HE_BASE + 12 * (nss.clamp(1, 2) - 1) + mcs.min(11),
            bw,
            sgi,
            ldpc,
        }
    }

    /// The rate for the RTL8822B's descriptor: HE becomes VHT with as many streams.
    fn rtw88_code(&self) -> u8 {
        match self.rate {
            HE_BASE..=107 => {
                let (nss, mcs) = ((self.rate - HE_BASE) / 12, (self.rate - HE_BASE) % 12);
                VHT_BASE + 10 * nss + mcs.min(9)
            }
            r => r,
        }
    }

    fn rate_id(&self) -> u32 {
        match self.rtw88_code() {
            0..=3 => 8,        // B
            4..=11 => 7,       // G
            0x0c..=0x13 => 5,  // N 1SS
            0x14..=0x2b => 4,  // N 2SS
            0x2c..=0x35 => 10, // AC 1SS
            _ => 9,            // AC 2SS
        }
    }

    /// The RTL8922A's hardware rate. HE needs LDPC above 20 MHz and from MCS10 up.
    fn hw_rate(&self) -> HwRate {
        let c = self.rate;
        match c {
            0..=11 => HwRate::legacy(c),
            HT_BASE..=43 => HwRate::ht(c - HT_BASE, self.bw, self.sgi),
            VHT_BASE..=83 => HwRate::vht((c - VHT_BASE) / 10 + 1, (c - VHT_BASE) % 10, self.bw, self.sgi, self.ldpc),
            _ => {
                let (nss, mcs) = ((c - HE_BASE) / 12 + 1, (c - HE_BASE) % 12);
                let ldpc = self.ldpc || self.bw > 0 || mcs >= 10;
                // RTW89_GILTF_2XHE08 / _2XHE16
                HwRate::he(nss, mcs, self.bw, if self.sgi { 3 } else { 2 }, ldpc)
            }
        }
    }
}

/// A frame to send (from its 802.11 header on, without the FCS).
pub struct TxFrame<'a> {
    pub data: &'a [u8],
    pub rate: TxRate,
    /// It may go into an A-MPDU (a Block Ack agreement with the receiver is open).
    pub ampdu: bool,
    /// No ACK is expected (sent as a group frame is).
    pub no_ack: bool,
    /// Asks the firmware for a transmit report with this 6-bit number (see
    /// [Radio::parse_with_c2h]).
    pub report: Option<u8>,
    /// Contends for the channel in the voice queue instead of best effort (see
    /// [Radio::set_voice_access]).
    pub voice: bool,
}

/// A received frame.
#[derive(Debug)]
pub struct RxFrame<'a> {
    /// The MPDU without its FCS.
    pub data: &'a [u8],
    pub crc_err: bool,
    pub icv_err: bool,
    /// The rate code ([rate_name]).
    pub rate: u8,
    /// The PPDU counter: the same for all MPDUs of one A-MPDU.
    pub ppdu_cnt: u8,
    /// The PPDU's last MPDU: the RTL8922A sends a PPDU's status report once it has received all of
    /// it, and this marks that. If the PPDU's MPDUs were in an earlier USB transfer, a marker with
    /// empty data comes alone (always false with the RTL8822B).
    pub ampdu_end: bool,
    /// PHY status (of the PPDU's first MPDU): each path's power (dBm), SNR and EVM (in half dB).
    pub phy: Option<PhyStatus>,
    pub tsf_low: u32,
}

#[derive(Debug, Clone, Copy)]
pub struct PhyStatus {
    pub power: [i8; 2],
    pub snr: [i8; 2],
    pub evm: [i8; 2],
    /// 0 = 20 MHz, 1 = 40, 2 = 80, 3 = 160.
    pub bw: u8,
}

enum Chip {
    Rtw88(Rtl8822b),
    Rtw89(Box<Rtl8922a>),
}

pub struct Radio {
    chip: Chip,
    pub cfg: Config,
    /// RTL8922A: the MACIDs of the peers that send to us, and the Block Ack agreements we receive
    /// under.
    peers: Mutex<Peers>,
    /// The channel whose 80 MHz the radio is on: cfg.channel, or where [Radio::tune] moved it.
    home: AtomicU8,
    /// RTL8822B: the register writes of each channel switch [Radio::tune] made, by centre channel,
    /// for [Config::fast_hops].
    hops: Mutex<HashMap<u8, ChannelWrites>>,
}

/// What [Radio::tune] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tuned {
    /// Moved the primary channel within the 80 MHz the radio was on.
    Primary,
    /// Switched to another 80 MHz with a new IQK.
    Switched,
    /// Hopped to another 80 MHz it had been on before ([Config::fast_hops]): no IQK.
    Hopped,
}

/// How many peers the RTL8922A gives a MACID (MACID 1..=PEER_SLOTS).
const PEER_SLOTS: usize = 16;

/// The peers in the RTL8922A's address CAM ([Rtl8922a::add_peer]).
#[derive(Default, Clone)]
pub struct Peers {
    /// For MACID i + 1: the peer's address, and when it was last heard.
    slots: [Option<([u8; 6], Instant)>; PEER_SLOTS],
    /// For each static Block Ack CAM entry: (MACID, TID, starting sequence number, window).
    ba: [Option<(u8, u8, u16, u16)>; rtl8922a::BACAM_STATIC_NUM as usize],
}

impl Radio {
    /// Opens the adapter, brings it up on cfg's channel and gets it ready to send and receive. If
    /// cfg.usb is an RTL8912AU, uses the driver from rtw89.
    pub fn open(cfg: Config) -> io::Result<Radio> {
        if rtl8922a::USB_IDS.contains(&cfg.usb) {
            return Self::open_rtw89(cfg);
        }
        let t = Instant::now();
        // An adapter just plugged in may not be there yet.
        let usb = loop {
            match Usb::open(cfg.usb) {
                Err(e) if e.kind() == io::ErrorKind::NotFound && t.elapsed() < std::time::Duration::from_secs(3) => {
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
                r => break r?,
            }
        };
        if t.elapsed().as_millis() >= 100 {
            tracing::info!("adapter there after {} ms", t.elapsed().as_millis());
        }
        let mut cfg = cfg;
        if usb.id != UsbId::T3U_NANO {
            tracing::info!("an adapter this wasn't tested with: its own transmit power instead of {:?}", cfg.tx_power);
            cfg.tx_power = None;
        }
        let mut chip = Rtl8822b::new(usb)?;
        chip.power_on()?;
        chip.read_efuse()?;
        tracing::info!(
            "efuse: RFE type {}, crystal 0x{:02x}, thermal {}, MAC {}",
            chip.efuse.rfe_option,
            chip.efuse.crystal_cap,
            chip.efuse.thermal_meter,
            mac_str(&chip.efuse.mac)
        );
        for channel in [44, 6] {
            match power::calibrated(&chip.efuse, 0, channel) {
                Ok(p) if channel == 6 => tracing::info!("the same on channel 6: 6 Mbit/s {}, HT MCS5 {}, MCS13 {}", p[4], p[17], p[25]),
                Ok(p) => tracing::info!(
                    "calibrated tx power index, path A: 6 Mbit/s {}, VHT 1SS MCS5 {}, 2SS MCS5 {}",
                    p[4],
                    p[49],
                    p[59]
                ),
                Err(e) if cfg.tx_power.is_none() && (channel == 6) == (cfg.channel <= 14) => return Err(e),
                Err(e) => tracing::info!("channel {channel}: {e}"),
            }
        }
        if !matches!(chip.efuse.rfe_option, 2 | 3 | 5) {
            return Err(err(format!("RFE type {} is not supported", chip.efuse.rfe_option)));
        }
        chip.download_firmware(FIRMWARE)?;
        tracing::info!("firmware up at {} ms", t.elapsed().as_millis());
        chip.mac_init()?;
        chip.phy_set_param()?;
        chip.rx_agg(true)?;
        chip.send_fw_info()?;
        chip.coex_wifi_only()?;
        let radio = Radio {
            chip: Chip::Rtw88(chip),
            home: AtomicU8::new(cfg.channel),
            cfg,
            peers: Mutex::default(),
            hops: Mutex::default(),
        };
        radio.configure_rtw88()?;
        tracing::info!("radio up at {} ms", t.elapsed().as_millis());
        Ok(radio)
    }

    fn open_rtw89(cfg: Config) -> io::Result<Radio> {
        let t = Instant::now();
        let chan = rtl8922a::Chan::around(cfg.channel, rtw89_bw(cfg.bw_mhz));
        let (chip, rfk) = Rtl8922a::start_with(cfg.usb, &chan, cfg.country)?;
        let ok = rfk.iter().filter(|r| r.ok()).count();
        tracing::debug!(
            "RF calibration: {}",
            rfk.iter()
                .map(|r| format!("{} {:?} {} ms", r.name, r.state, r.ms))
                .collect::<Vec<_>>()
                .join(", ")
        );
        tracing::info!(
            "RTL8912AU {} cv {} RFE {}: firmware, MAC, BB/RF up, RF calibration {ok}/{} at {} ms",
            if chip.usb3 { "USB 3" } else { "USB 2" },
            chip.cv,
            chip.rfe,
            rfk.len(),
            t.elapsed().as_millis()
        );
        if let Some(s) = chip.txpwr_summary(&chan) {
            tracing::info!("tx power {s}");
        }
        chip.vif_init(cfg.mac, cfg.bssid)?;
        // Receives everything on the channel (the relay filters).
        chip.set_promisc(false)?;
        tracing::info!(
            "on channel {} ({} MHz, center {}) at {} ms",
            chan.primary,
            cfg.bw_mhz,
            chan.center,
            t.elapsed().as_millis()
        );
        Ok(Radio {
            chip: Chip::Rtw89(Box::new(chip)),
            home: AtomicU8::new(cfg.channel),
            cfg,
            peers: Mutex::default(),
            hops: Mutex::default(),
        })
    }

    fn configure_rtw88(&self) -> io::Result<()> {
        let Chip::Rtw88(c) = &self.chip else { return Ok(()) };
        let r = &c.regs;
        let cfg = &self.cfg;
        // Port 0: our address, the BSSID, ad hoc (AWDL is much like an IBSS), TSF running.
        for i in 0..6 {
            r.w8(0x0610 + i, cfg.mac[i as usize])?;
            r.w8(0x0618 + i, cfg.bssid[i as usize])?;
        }
        r.w32m(REG_CR, 0x30000, 1)?; // port 0's network type: ad hoc
        r.w8(REG_BCN_CTRL, (BIT_EN_BCN_FUNCTION | BIT_DIS_TSF_UDT) as u8)?;
        // Receives everything on the channel, with the FCS and PHY status (the relay filters).
        let rcr = BIT_APP_FCS | BIT_APP_MIC | BIT_APP_ICV | BIT_APP_PHYSTS | BIT_VHT_DACK | BIT_HTC_LOC_CTRL | BIT_AAP | BIT_APM | BIT_AM | BIT_AB;
        r.w32(REG_RCR, rcr)?;
        r.w16(REG_RXFLTMAP0, 0xffff)?;
        r.w16(REG_RXFLTMAP1, 0xffff)?;
        r.w16(REG_RXFLTMAP2, 0xffff)?;
        r.w16(REG_RETRY_LIMIT, ((cfg.retry_limit as u16 & 0x3f) << 8) | (cfg.retry_limit as u16 & 0x3f))?;
        let ch = Channel::new(cfg.channel, cfg.bw_mhz);
        c.set_channel(ch)?;
        c.set_tx_power(cfg.tx_power, ch)?;
        c.iqk()?;
        if let Some(igi) = cfg.igi {
            c.set_igi(igi)?;
        }
        tracing::info!(
            "on channel {} ({} MHz, center {}), IGI 0x{:02x}",
            ch.primary,
            ch.bw.mhz(),
            ch.center,
            c.igi()?
        );
        Ok(())
    }

    /// The RTL8822B's driver (for what only that chip has, such as dynamic gain and counters).
    pub fn rtw88(&self) -> Option<&Rtl8822b> {
        match &self.chip {
            Chip::Rtw88(c) => Some(c),
            Chip::Rtw89(_) => None,
        }
    }

    /// The RTL8922A's driver.
    pub fn rtw89(&self) -> Option<&Rtl8922a> {
        match &self.chip {
            Chip::Rtw89(c) => Some(c),
            Chip::Rtw88(_) => None,
        }
    }

    /// The adapter's name (for the log).
    pub fn name(&self) -> &'static str {
        match &self.chip {
            Chip::Rtw88(_) => "RTL8822BU",
            Chip::Rtw89(_) => "RTL8912AU",
        }
    }

    /// The adapter's USB ID.
    pub fn usb_id(&self) -> UsbId {
        self.usb().id
    }

    /// The firmware answers [TxFrame::report].
    pub fn has_tx_reports(&self) -> bool {
        matches!(self.chip, Chip::Rtw88(_))
    }

    fn usb(&self) -> &Usb {
        match &self.chip {
            Chip::Rtw88(c) => &c.regs.usb,
            Chip::Rtw89(c) => &c.usb,
        }
    }

    /// Stops the receives in flight (so that the receiving thread can end).
    pub fn abort_rx(&self) {
        self.usb().abort_in();
    }

    pub fn bw(&self) -> Bw {
        Channel::new(self.cfg.channel, self.cfg.bw_mhz).bw
    }

    /// Moves to the primary channel `primary` in the same block (centre and width) as the first
    /// channel: only a few registers change (for following an AWDL peer's slots). Refuses channels
    /// outside the block.
    pub fn set_primary(&self, primary: u8) -> io::Result<()> {
        let outside = || err(format!("channel {primary} is outside channel {}'s {} MHz", self.home(), self.cfg.bw_mhz));
        match &self.chip {
            Chip::Rtw88(c) => {
                let (home, to) = (Channel::new(self.home(), self.cfg.bw_mhz), Channel::new(primary, self.cfg.bw_mhz));
                if to.center != home.center || to.bw != home.bw {
                    return Err(outside());
                }
                c.set_primary(to)
            }
            Chip::Rtw89(c) => {
                let bw = rtw89_bw(self.cfg.bw_mhz);
                let (home, to) = (rtl8922a::Chan::around(self.home(), bw), rtl8922a::Chan::around(primary, bw));
                if to.center != home.center || to.bw != home.bw || to.band != home.band {
                    return Err(outside());
                }
                c.set_primary(&to)
            }
        }
    }

    /// The channel whose 80 MHz (or whatever cfg.bw_mhz is) the radio is on now.
    pub fn home(&self) -> u8 {
        self.home.load(Ordering::Relaxed)
    }

    /// Moves the radio to `channel`: within the 80 MHz it's on, only the primary channel
    /// ([Radio::set_primary], about a millisecond); elsewhere a full channel switch with the
    /// same settings as at start and a new IQK (about a tenth of a second), or, between two 80 MHz
    /// it switched to before, a hop ([Config::fast_hops]). `channel` is then the radio's home.
    pub fn tune(&self, channel: u8) -> io::Result<Tuned> {
        let Chip::Rtw88(c) = &self.chip else {
            return self.set_primary(channel).map(|()| Tuned::Primary);
        };
        let (home, to) = (Channel::new(self.home(), self.cfg.bw_mhz), Channel::new(channel, self.cfg.bw_mhz));
        if to.center == home.center && to.bw == home.bw {
            return self.set_primary(channel).map(|()| Tuned::Primary);
        }
        let mut hops = self.hops.lock().unwrap();
        if self.cfg.fast_hops
            && let (Some(from), Some(rec)) = (hops.get(&home.center), hops.get(&to.center))
        {
            c.apply_hop(&hop::plan_lean(from, rec))?;
            self.home.store(channel, Ordering::Relaxed);
            // Recorded on whichever primary channel took it there, and the one we left may have
            // moved since ([Radio::set_primary]): neither is in the plan.
            c.set_primary(to)?;
            // The plan has the transmit power only between 2.4 and 5 GHz. All of it is 42 USB
            // writes: with them, hops between two 80 MHz took 8.7 to 13.6 ms at first and 18.8 ms on
            // average under load, against 5.1 ms for hopbench's lean hop.
            if let Some(igi) = self.cfg.igi {
                c.set_igi(igi)?;
            }
            return Ok(Tuned::Hopped);
        }
        // Recorded for the hops back. The 80 MHz it started on is recorded the first time it
        // switches back there (the switch at start isn't).
        let rec = c.record_channel(to, self.cfg.tx_power)?;
        hops.insert(to.center, rec);
        drop(hops);
        // From here on the radio is on the new channel, whatever IQK says.
        self.home.store(channel, Ordering::Relaxed);
        let fail = c.iqk()?;
        if fail != 0 {
            tracing::warn!("IQK on channel {channel}: fail mask 0x{fail:02x}");
        }
        if let Some(igi) = self.cfg.igi {
            c.set_igi(igi)?;
        }
        Ok(Tuned::Switched)
    }

    fn fill_desc(&self, d: &mut [u8], f: &TxFrame) {
        let (bmc, qsel, mgmt) = {
            let fc0 = f.data[0];
            let group = f.data.len() > 4 && f.data[4] & 1 != 0;
            let mgmt = fc0 & 0x0c == 0x00 || fc0 & 0x0c == 0x04;
            // Data goes as TID 0 (best effort), management and control through the management
            // queue.
            (group || f.no_ack, self.qsel(f), mgmt)
        };
        let mut w = [0u32; 10];
        w[0] = (f.data.len() as u32 & 0xffff) | ((TX_DESC_SIZE as u32) << 16) | ((bmc as u32) << 24) | (1 << 26);
        if mgmt {
            w[0] |= 1 << 31; // DISQSELSEQ
        }
        w[1] = ((qsel as u32) << 8) | (f.rate.rate_id() << 16);
        if f.ampdu {
            w[2] = (1 << 12) | ((self.cfg.ampdu_density as u32 & 7) << 20); // AGG_EN, AMPDU_DEN
            w[3] |= ((self.cfg.ampdu_max as u32 / 2).clamp(1, 0x1f)) << 17; // MAX_AGG_NUM, in pairs
        }
        if let Some(sn) = f.report {
            w[2] |= 1 << 19; // SPE_RPT
            w[6] = ((sn as u32) << 2) & 0xfc; // SW_DEFINE[7:2]: the report's number
        }
        w[3] |= (1 << 8) | (1 << 10); // USE_RATE, DISDATAFB
        w[4] = f.rate.rtw88_code() as u32 & 0x7f;
        w[5] = ((f.rate.sgi as u32) << 4) | ((f.rate.bw as u32 & 3) << 5) | ((f.rate.ldpc as u32) << 7);
        let seq = if f.data.len() >= 24 {
            (u16::from_le_bytes([f.data[22], f.data[23]]) >> 4) as u32
        } else {
            0
        };
        w[9] = seq << 12;
        for (i, v) in w.iter().enumerate() {
            d[4 * i..4 * i + 4].copy_from_slice(&v.to_le_bytes());
        }
        checksum(d);
    }

    /// Sends frames. The RTL8822B takes up to three of the same queue in one USB transfer (the
    /// chip's transmit aggregation). Returns how many went out.
    pub fn send(&self, frames: &[TxFrame]) -> io::Result<usize> {
        if let Chip::Rtw89(c) = &self.chip {
            return self.send_rtw89(c, frames);
        }
        let Chip::Rtw88(chip) = &self.chip else { unreachable!() };
        let mut sent = 0;
        let mut buf: Vec<u8> = Vec::with_capacity(20 * 1024);
        let mut i = 0;
        while i < frames.len() {
            buf.clear();
            let ep = self.ep_for(chip, &frames[i]);
            let mut n = 0;
            while i < frames.len() && n < 3 && self.ep_for(chip, &frames[i]) == ep {
                let f = &frames[i];
                if f.data.len() < 10 || f.data.len() > 11000 {
                    i += 1;
                    continue;
                }
                if buf.len() + TX_DESC_SIZE + f.data.len() > 20 * 1024 {
                    break;
                }
                while !buf.len().is_multiple_of(8) {
                    buf.push(0);
                }
                let at = buf.len();
                buf.resize(at + TX_DESC_SIZE, 0);
                self.fill_desc(&mut buf[at..at + TX_DESC_SIZE], f);
                buf.extend_from_slice(f.data);
                n += 1;
                i += 1;
            }
            if n == 0 {
                continue;
            }
            if n > 1 {
                let mut w7 = u32::from_le_bytes(buf[28..32].try_into().unwrap());
                w7 = (w7 & 0x00ff_ffff) | ((n as u32) << 24);
                buf[28..32].copy_from_slice(&w7.to_le_bytes());
                checksum(&mut buf[..TX_DESC_SIZE]);
            }
            // Up to 16 transfers in flight, as rtw88_usb submits them; one
            // blocking transfer at a time capped sending at about 5,000 frames a second.
            chip.regs
                .usb
                .bulk_write_queued(ep, std::mem::replace(&mut buf, Vec::with_capacity(20 * 1024)))?;
            sent += n;
        }
        Ok(sent)
    }

    fn send_rtw89(&self, c: &Rtl8922a, frames: &[TxFrame]) -> io::Result<usize> {
        let hw: Vec<rtl8922a::TxFrame> = frames
            .iter()
            .filter(|f| (10..=11454).contains(&f.data.len()))
            .map(|f| {
                let mut t = rtl8922a::TxFrame::new(f.data, f.rate.hw_rate());
                t.ampdu = f.ampdu;
                t.ampdu_max = self.cfg.ampdu_max;
                t.ampdu_density = self.cfg.ampdu_density;
                t.no_ack = f.no_ack;
                t.voice = f.voice;
                t.retry = Some(self.cfg.retry_limit);
                t
            })
            .collect();
        c.send_many(&hw, &self.cfg.usb_tx_agg)
    }

    fn ep_for(&self, chip: &Rtl8822b, f: &TxFrame) -> u8 {
        chip.ep_for_qsel(self.qsel(f))
    }

    /// The hardware queue: management, voice (6) or best effort (0).
    fn qsel(&self, f: &TxFrame) -> u8 {
        let fc0 = f.data.first().copied().unwrap_or(0);
        if fc0 & 0x0c != 0x08 {
            super::rtl8822b::QSEL_MGMT
        } else if f.voice {
            6
        } else {
            0
        }
    }

    /// A receiver that keeps `count` bulk reads in flight.
    pub fn receiver(&self, count: usize) -> io::Result<Reader<'_>> {
        match &self.chip {
            Chip::Rtw88(c) => c.regs.usb.reader(count, 32 * 1024),
            Chip::Rtw89(c) => c.usb.reader(count, 64 * 1024),
        }
    }

    /// Splits one USB receive transfer into its frames.
    pub fn parse<'a>(&self, buf: &'a [u8], f: impl FnMut(RxFrame<'a>)) {
        self.parse_with_c2h(buf, f, |_| {})
    }

    /// Splits one USB receive transfer into frames and firmware messages (C2H).
    pub fn parse_with_c2h<'a>(&self, buf: &'a [u8], mut f: impl FnMut(RxFrame<'a>), on_c2h: impl FnMut(C2h<'a>)) {
        match &self.chip {
            Chip::Rtw88(_) => parse_rtw88(buf, f, on_c2h),
            Chip::Rtw89(c) => parse_rtw89(buf, |r| {
                if !r.crc_err {
                    self.track_peer(c, r.data);
                }
                f(r)
            }),
        }
    }

    /// RTL8922A: puts the sender of a frame to our address into the address CAM (only then does the
    /// chip send Block Acks for that peer's A-MPDUs, and CTS for its RTS), and keeps the receiving
    /// Block Ack entries up to date with the peer's ADDBA requests and DELBAs. It takes the senders
    /// of management, data and control frames (RTS, BAR) to us, and of AWDL's broadcast frames: a
    /// peer that starts with RTS sends no data before it gets a CTS, so going by data alone, each
    /// would wait for the other. The receiving thread calls this for every frame, but the firmware
    /// is written to only for a new peer or a changed agreement.
    fn track_peer(&self, c: &Rtl8922a, d: &[u8]) {
        if d.len() < 16 || d[10] & 1 != 0 {
            return;
        }
        let control = d[0] & 0x0c == 0x04;
        let to_us = d[4..10] == self.cfg.mac;
        // Control frames that have a sender (address 2): RTS, BAR, Block Ack, PS-Poll.
        let control_with_ta = control && matches!(d[0], 0xb4 | 0x84 | 0x94 | 0xa4);
        let awdl_broadcast = !control && d.len() >= 24 && d[4] & 1 != 0 && d[16..22] == self.cfg.bssid;
        if !(to_us && (!control && d.len() >= 24 || control_with_ta) || awdl_broadcast) {
            return;
        }
        let ta: [u8; 6] = d[10..16].try_into().unwrap();
        let now = Instant::now();
        let mut p = self.peers.lock().unwrap();
        let macid = match p.slots.iter().position(|s| s.is_some_and(|(m, _)| m == ta)) {
            Some(i) => {
                p.slots[i] = Some((ta, now));
                i as u8 + 1
            }
            None => {
                // A free slot, else that of the peer not heard for the longest.
                let i = p
                    .slots
                    .iter()
                    .position(Option::is_none)
                    .unwrap_or_else(|| (0..PEER_SLOTS).min_by_key(|&i| p.slots[i].map(|(_, t)| t)).unwrap_or(0));
                let macid = i as u8 + 1;
                for e in 0..p.ba.len() {
                    if let Some((m, tid, _, _)) = p.ba[e].filter(|b| b.0 == macid) {
                        let _ = c.ba_cam(e as u8, m, tid, 0, 64, false);
                        p.ba[e] = None;
                    }
                }
                if let Err(e) = c.add_peer(macid, &ta, &self.cfg.mac, &self.cfg.bssid) {
                    tracing::warn!("can't give {} a MACID: {e}", mac_str(&ta));
                    return;
                }
                tracing::info!("{} gets MACID {macid}", mac_str(&ta));
                p.slots[i] = Some((ta, now));
                macid
            }
        };
        // ADDBA requests (0) and DELBAs (2) of the Block Ack category (3).
        if !to_us || d[0] != 0xd0 || d.len() < 28 || d[24] != 3 {
            return;
        }
        match d[25] {
            0 if d.len() >= 33 => {
                let param = u16::from_le_bytes([d[27], d[28]]);
                let (tid, size) = (((param >> 2) & 0xf) as u8, param >> 6);
                let ssn = u16::from_le_bytes([d[31], d[32]]) >> 4;
                let free =
                    p.ba.iter()
                        .position(|b| b.is_some_and(|b| (b.0, b.1) == (macid, tid)))
                        .or_else(|| p.ba.iter().position(Option::is_none));
                let Some(e) = free else {
                    tracing::info!("Block Ack from {} TID {tid}: no static entry left, the chip makes one", mac_str(&ta));
                    return;
                };
                match c.ba_cam(e as u8, macid, tid, ssn, size, true) {
                    Ok(()) => {
                        p.ba[e] = Some((macid, tid, ssn, size));
                        tracing::info!("Block Ack from {} TID {tid}: window {size} from {ssn}", mac_str(&ta));
                    }
                    Err(err) => tracing::warn!("Block Ack entry for {}: {err}", mac_str(&ta)),
                }
            }
            // Only agreements ended by their originator (the peer): one where we are the originator
            // has no receiving entry.
            2 if u16::from_le_bytes([d[26], d[27]]) & (1 << 11) != 0 => {
                let tid = (u16::from_le_bytes([d[26], d[27]]) >> 12) as u8;
                if let Some(e) = p.ba.iter().position(|b| b.is_some_and(|b| (b.0, b.1) == (macid, tid))) {
                    let _ = c.ba_cam(e as u8, macid, tid, 0, 64, false);
                    p.ba[e] = None;
                }
            }
            _ => {}
        }
    }

    /// RTL8922A: the peers now in the address CAM and the Block Ack CAM (for
    /// [Radio::restore_peers], when the adapter is brought up again).
    pub fn peers(&self) -> Peers {
        self.peers.lock().unwrap().clone()
    }

    /// Writes the earlier peers and receiving Block Ack agreements into a chip brought up again:
    /// the peers take the agreements to be still open, and go straight on with A-MPDUs or RTS.
    pub fn restore_peers(&self, old: Peers) {
        let Chip::Rtw89(c) = &self.chip else { return };
        let mut p = self.peers.lock().unwrap();
        for (i, slot) in old.slots.iter().enumerate() {
            if let Some((ta, _)) = slot
                && let Err(e) = c.add_peer(i as u8 + 1, ta, &self.cfg.mac, &self.cfg.bssid)
            {
                tracing::warn!("can't give {} its MACID back: {e}", mac_str(ta));
            }
        }
        for (e, b) in old.ba.iter().enumerate() {
            if let Some((macid, tid, ssn, size)) = *b
                && let Err(err) = c.ba_cam(e as u8, macid, tid, ssn, size, true)
            {
                tracing::warn!("Block Ack entry {e} back: {err}");
            }
        }
        *p = old;
    }

    /// Answers `bfer`'s channel soundings in hardware (SU beamformee). Does nothing yet on the
    /// RTL8912AU.
    pub fn arm_beamformee(&self, bfer: [u8; 6]) -> io::Result<()> {
        match &self.chip {
            Chip::Rtw88(c) => c.bfee_su(bfer, 1),
            Chip::Rtw89(_) => Ok(()),
        }
    }

    /// How the voice queue gets the channel: once the medium has been idle for aifs_us (SIFS
    /// included), a backoff window of 2^ecw_min - 1 slots, doubled after each failure up to
    /// 2^ecw_max - 1.
    pub fn set_voice_access(&self, aifs_us: u8, ecw_min: u8, ecw_max: u8) -> io::Result<()> {
        match &self.chip {
            Chip::Rtw88(c) => {
                let v = aifs_us as u16 | (ecw_min as u16 & 0xf) << 8 | (ecw_max as u16 & 0xf) << 12;
                c.regs.w16(crate::generated::regs::REG_EDCA_VO_PARAM, v)
            }
            Chip::Rtw89(c) => c.set_edca_vo(aifs_us, ecw_min, ecw_max),
        }
    }

    /// Powers the chip down (the adapter can be opened again).
    pub fn close(self) {
        match self.chip {
            Chip::Rtw88(c) => {
                let _ = c.power_off();
            }
            Chip::Rtw89(c) => c.power_off(),
        }
    }
}

/// MHz as the RTL8922A's channel width.
fn rtw89_bw(mhz: u16) -> rtl8922a::Bw {
    match mhz {
        160 => rtl8922a::Bw::B160,
        80 => rtl8922a::Bw::B80,
        40 => rtl8922a::Bw::B40,
        _ => rtl8922a::Bw::B20,
    }
}

/// One RTL8822B receive transfer.
fn parse_rtw88<'a>(buf: &'a [u8], mut f: impl FnMut(RxFrame<'a>), mut on_c2h: impl FnMut(C2h<'a>)) {
    let mut at = 0usize;
    while at + RX_DESC_SIZE <= buf.len() {
        let d = &buf[at..];
        let w = |i: usize| u32::from_le_bytes(d[4 * i..4 * i + 4].try_into().unwrap());
        let (w0, w2, w3, w5) = (w(0), w(2), w(3), w(5));
        let pkt_len = (w0 & 0x3fff) as usize;
        let drv_info = (((w0 >> 16) & 0xf) * 8) as usize;
        let shift = ((w0 >> 24) & 3) as usize;
        let physt = w0 & (1 << 26) != 0;
        let is_c2h = w2 & (1 << 28) != 0;
        let off = RX_DESC_SIZE + drv_info + shift;
        let total = off + pkt_len;
        if pkt_len == 0 || at + total > buf.len() {
            break;
        }
        if is_c2h && pkt_len >= 2 {
            let m = &d[off..off + pkt_len];
            on_c2h(C2h::parse(m));
        }
        if !is_c2h && pkt_len > 4 {
            let phy = if physt && drv_info >= 32 {
                let p = &d[RX_DESC_SIZE + shift..];
                let page = p[0] & 0xf;
                if page == 1 {
                    let pw = |b: u8| (b as i16 - 110).clamp(-128, 127) as i8;
                    let rxsc = if (4..12).contains(&(w3 & 0x7f)) { p[5] & 0xf } else { p[5] >> 4 };
                    let bw = match rxsc {
                        1..=8 => 0,
                        9..=12 => 1,
                        13.. => 2,
                        _ => (p[15] >> 4) & 3,
                    };
                    Some(PhyStatus {
                        power: [pw(p[1]), pw(p[2])],
                        snr: [p[24] as i8, p[25] as i8],
                        evm: [p[16] as i8, p[17] as i8],
                        bw,
                    })
                } else {
                    Some(PhyStatus {
                        power: [(p[1] as i16 - 110) as i8, -128],
                        snr: [0; 2],
                        evm: [0; 2],
                        bw: 0,
                    })
                }
            } else {
                None
            };
            f(RxFrame {
                data: &d[off..off + pkt_len - 4],
                crc_err: w0 & (1 << 14) != 0,
                icv_err: w0 & (1 << 15) != 0,
                rate: (w3 & 0x7f) as u8,
                ppdu_cnt: ((w2 >> 29) & 3) as u8,
                ampdu_end: false,
                phy,
                tsf_low: w5,
            });
        }
        at += total.div_ceil(8) * 8;
    }
}

/// One RTL8922A receive transfer. An MPDU's PHY status (the strength on each path) comes apart from
/// it, in its PPDU's status report, so the two are matched within the transfer by the PPDU counter
/// (and, as with the RTL8822B, given only to an A-MPDU's first MPDU). Those without a match go
/// without. All are passed on in the order they came.
fn parse_rtw89<'a>(buf: &'a [u8], mut f: impl FnMut(RxFrame<'a>)) {
    let mut held: Vec<RxFrame<'a>> = Vec::new();
    // Where the MPDUs still waiting for their PPDU's status start.
    let mut open = 0;
    rx89::packets(buf, |d, data| {
        if d.kind == rx89::RX_TYPE_PPDU_STAT {
            if let Some(r) = held[open..].iter_mut().rev().find(|r| r.ppdu_cnt == d.ppdu_cnt) {
                r.ampdu_end = true;
            } else {
                held.push(RxFrame {
                    data: &[],
                    crc_err: false,
                    icv_err: false,
                    rate: 0,
                    ppdu_cnt: d.ppdu_cnt,
                    ampdu_end: true,
                    phy: None,
                    tsf_low: d.free_run,
                });
            }
            let Some(phy) = rx89::ppdu_power(data) else { return };
            let phy = PhyStatus {
                power: phy,
                snr: [0; 2],
                evm: [0; 2],
                bw: d.bw.min(3),
            };
            if let Some(r) = held[open..].iter_mut().find(|r| r.ppdu_cnt == d.ppdu_cnt) {
                r.phy = Some(phy);
            }
            open = held.len();
            return;
        }
        // Descriptor type 63: a frame with a broken CRC (rtw89 has no such value, but this chip
        // sends it).
        let crc_err = d.crc_err || d.kind == 63;
        // Passed on without the 4 bytes of FCS at the end (as with the RTL8822B).
        if (d.kind != rx89::RX_TYPE_WIFI && d.kind != 63) || data.len() < 10 + 4 {
            return;
        }
        let data = &data[..data.len() - 4];
        held.push(RxFrame {
            data,
            crc_err,
            icv_err: d.icv_err,
            rate: rate_from_v1(d.rate),
            ppdu_cnt: d.ppdu_cnt,
            ampdu_end: false,
            phy: None,
            tsf_low: d.free_run,
        });
    });
    // Keeps the order they came in, those left over included, so that a PPDU's go out in the order
    // they found their match.
    for r in held {
        f(r);
    }
}

pub fn mac_str(m: &[u8]) -> String {
    m.iter().map(|b| format!("{b:02x}")).collect::<Vec<_>>().join(":")
}

/// A message from the firmware.
#[derive(Debug)]
pub enum C2h<'a> {
    /// What became of a frame sent with [TxFrame::report]: acknowledged or not.
    TxReport {
        sn: u8,
        ok: bool,
        raw: &'a [u8],
    },
    Other {
        id: u8,
        payload: &'a [u8],
    },
}

impl<'a> C2h<'a> {
    fn parse(m: &'a [u8]) -> C2h<'a> {
        let (id, p) = (m[0], &m[2..]);
        match id {
            // C2H_CCX_TX_RPT (v0): the status is bits 7:6 of payload[0], the number bits 7:2 of
            // payload[6]
            0x03 if p.len() >= 7 => C2h::TxReport {
                sn: p[6] >> 2,
                ok: p[0] & 0xc0 == 0,
                raw: p,
            },
            // C2H_HALMAC / C2H_CCX_RPT (v1)
            0xff if p.len() >= 10 && p[0] == 0x0f => C2h::TxReport {
                sn: p[8] >> 2,
                ok: p[9] & 0xc0 == 0,
                raw: p,
            },
            _ => C2h::Other { id, payload: p },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the adapter hands over holds frames that anyone in range may have made up, and may be
    /// cut short: no length in it may lead outside it.
    #[test]
    fn made_up_transfers_are_read_without_harm() {
        let mut x = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        let mut frames = 0;
        for _ in 0..200_000 {
            let mut b: Vec<u8> = (0..next() % 600).map(|_| next() as u8).collect();
            if b.len() >= RX_DESC_SIZE {
                // Mostly lengths that fit, so that it gets past the first check.
                let w0 = (next() % 200) as u32 | (next() as u32 & 0x0703_c000);
                b[..4].copy_from_slice(&w0.to_le_bytes());
            }
            parse_rtw88(&b, |f| frames += f.data.len().min(1), |_| ());
            parse_rtw89(&b, |f| frames += f.data.len().min(1));
        }
        assert!(frames > 10_000, "only {frames} frames got through");
    }

    #[test]
    fn rate_codes() {
        assert_eq!(rate_name(TxRate::he(2, 11, 2, true, true).rate), "HE2SS_MCS11");
        assert_eq!(rate_name(TxRate::vht(2, 7, 2, true, true).rate), "VHT2SS_MCS7");
        assert_eq!(rate_from_v1(0x309), HE_BASE + 9);
        assert_eq!(rate_from_v1(0x32b), HE_BASE + 12 + 11);
        assert_eq!(rate_from_v1(0x228), VHT_BASE + 10 + 8);
        assert_eq!(rate_from_v1(8), 8);
        assert_eq!(rate_streams(HE_BASE + 12 + 3), Some(2));
        let hw = TxRate::he(2, 9, 2, true, false).hw_rate();
        assert_eq!((hw.code, hw.bw, hw.gi_ltf, hw.ldpc), (0x329, 2, 3, true));
        assert_eq!(TxRate::he(1, 7, 2, false, false).rtw88_code(), VHT_BASE + 7);
    }
}
