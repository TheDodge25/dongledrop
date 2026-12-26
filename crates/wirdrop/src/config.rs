//! The AWDL node's settings: an owly-awdl [Config] for a radio whose hardware sends, ACKs and Block
//! Acks. The values are those that measured fastest with a real iPhone.
use std::io;

use owly_awdl::tlv::HtCapabilities;
use owly_awdl::{Channel, Config, MacAddr, Presence, RadioConstraints, TxRate};

/// The body of the VHT Capabilities element we announce on 5 GHz: 80 MHz, short GI, two spatial
/// streams at MCS 0 to 9 both ways. Without it an iPhone exchanges no data with us on a 5 GHz
/// channel. [VhtMaxMpdu] sets the maximum MPDU length (bits 0 and 1 of the first byte).
const VHT_CAPS: [u8; 12] = [0x30, 0x00, 0x80, 0x03, 0xfa, 0xff, 0x00, 0x00, 0xfa, 0xff, 0x00, 0x00];

/// The largest MPDU we say a peer may send us. The larger, the more A-MSDU subframes fit into each
/// MPDU of an A-MPDU.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VhtMaxMpdu {
    B3895 = 0,
    B7991 = 1,
    B11454 = 2,
}

/// Throughput settings. With the defaults of [Tuning::usb_adapter], a 79.75 MB test video came from
/// an iPhone in 8.7 s (22 s without them).
#[derive(Debug, Clone)]
pub struct Tuning {
    /// Accept a peer's Block Ack session (ADDBA). Only for a radio whose hardware sends the Block
    /// Acks for our address, such as the RTL8812BU.
    pub accept_addba: bool,
    /// Allow A-MSDUs in a Block Ack session, so that a peer puts several packets into each MPDU of
    /// an A-MPDU.
    pub addba_amsdu: bool,
    /// The largest Block Ack window we allow (1 to 64).
    pub addba_window: u16,
    /// Join our packets to one peer into A-MSDUs, in frames of up to this many bytes.
    pub amsdu_max_frame: Option<usize>,
    pub vht_max_mpdu: VhtMaxMpdu,
    /// Announce the AWDL channel as our infrastructure channel. Off, as it measured slower.
    pub infra_channel: bool,
    /// Ignore peers heard more weakly than this (dBm). None: ignore none.
    pub rssi_threshold: Option<i8>,
    /// The country code in the Data Path State TLV.
    pub country: [u8; 2],
    /// Ask peers for a Block Ack session and send A-MPDUs: many frames each time we win the
    /// channel, instead of one. Needs a radio that sends them and takes the Block Acks in hardware
    /// (usbfwd). Sending the test video took 4.9 s with it and 14.1 s without. Receiving is the
    /// same.
    pub tx_ampdu: bool,
    /// Announce STBC reception (one stream) in our VHT capabilities, so that a peer with two
    /// antennas sends one stream over both, for a sturdier signal.
    pub rx_stbc: bool,
    /// Announce SU beamforming reception (two space-time streams) in our VHT capabilities, and have
    /// the radio's hardware answer the peer's channel soundings (USBFWD_BFEE), so that a peer with
    /// two antennas beamforms towards us.
    pub beamformee: bool,
    /// Extended flags of the Data Path State TLV (owly_awdl::tlv::ext_flag). With HE, an iPhone
    /// sends to us with Wi-Fi 6: only for a radio that receives it (RTL8912AU).
    pub awdl_ext_flags: u16,
    /// In the slots a transferring peer spends on another channel of our 80 MHz because of its
    /// Wi-Fi network (for 149: 153, 157 or 161), move the radio to that primary channel too
    /// (owly_awdl::Config::follow). 80 MHz only.
    pub follow_channels: bool,
    /// Moves our own channel to the 80 MHz where the peer sending to us spends the most slots
    /// (owly_awdl::Config::roam), among [ROAM_BLOCKS], and back once it's quiet. 80 MHz only.
    /// An iPad on a Wi-Fi network on 44 sent 50 MB at 1.6 MB/s to us on 149 and 12.9 MB/s on 44.
    pub roam: bool,
    /// With [Tuning::follow_channels] and [Tuning::roam]: follows the peer into the other of
    /// [ROAM_BLOCKS] too, hopping there in a few ms (usbfwd's fast hops), and unicast waits
    /// [FAR_HOP_US] into each slot it hopped to (owly_awdl::Config::far_hop_us).
    pub follow_far: bool,
    /// With [Tuning::roam]: while no transfer runs, spends one slot in 16 on the other of 44 and
    /// 149 ([VISIT_SLOTS], owly_awdl::Config::visit), for devices that use only that one.
    pub visit: bool,
    /// With [Tuning::visit]: spends another on channel 6 ([VISIT_SLOT_6]), and moves our own channel
    /// there for a device that uses nothing else. It's the only channel AWDL has on 2.4 GHz, and
    /// carries a sixth of what 80 MHz do. Off: no device logged so far was without 44, which says
    /// little, as from 44 and 149 one that only uses 6 isn't heard.
    pub channel_6: bool,
}

/// The AWDL channel to start on. Every Apple device logged so far spends slots on 44, when idle
/// too, and not every one does on 149: an iPhone 16 Pro Max never did, and from 149 it wasn't found.
pub const DEFAULT_CHANNEL: u8 = 44;

/// The slots where Apple devices that use both 44 and 149 are on each, whatever Wi-Fi network they
/// are on, so the ones to visit the other in ([Tuning::visit]).
pub const VISIT_SLOTS: [(usize, Channel); 2] = [(2, Channel(149)), (10, Channel(44))];

/// The slot where Apple devices are on channel 6, whatever Wi-Fi network they are on.
pub const VISIT_SLOT_6: (usize, Channel) = (8, Channel(6));

/// How long unicast waits into a slot the radio hopped to from the other 80 MHz: AWDL's 3 TU
/// guard at a slot's edge, for the peer's own channel change. The hop itself needs no wait:
/// usbfwd hops in its send loop before it takes any frame sent after the move, so frames sent
/// meanwhile wait in its socket (up to UdpAir's limit) and go out once it lands. With 16 ms, on
/// top of hops that took 18.8 ms on average, 28 to 29 thousand frames went out every 10 s, against
/// 37 to 51 thousand without following the peer.
pub const FAR_HOP_US: u64 = 3 * 1024;

impl Tuning {
    /// A Realtek USB adapter driven by usbfwd (TP-Link Archer T3U Nano, ipTIME BE6500UA).
    pub fn usb_adapter() -> Self {
        Tuning {
            accept_addba: true,
            addba_amsdu: true,
            addba_window: 64,
            amsdu_max_frame: Some(3895),
            vht_max_mpdu: VhtMaxMpdu::B7991,
            infra_channel: false,
            // owly's -65 dBm left out a phone or iPad in the next room (heard at -65 to -75 dBm)
            // and dropped what it sent, so the two never found each other.
            rssi_threshold: Some(-80),
            country: *b"KR",
            tx_ampdu: true,
            rx_stbc: false,
            beamformee: false,
            awdl_ext_flags: 0,
            follow_channels: true,
            roam: true,
            // The same 270 MB video took 55.6 s without it, and 68.1 and 64.9 s with it, with hops of
            // 18.8 and 5.0 ms.
            follow_far: false,
            visit: true,
            channel_6: false,
        }
    }
}

impl Default for Tuning {
    fn default() -> Self {
        Self::usb_adapter()
    }
}

/// owly-awdl's settings for our AWDL address, name and channel.
pub fn awdl_config(mac: [u8; 6], name: &str, channel: u8, tuning: &Tuning) -> io::Result<Config> {
    if mac == [0; 6] || mac[0] & 1 != 0 {
        return Err(invalid("the AWDL address must be a unicast MAC"));
    }
    if name.is_empty() || name.len() > 63 || name.chars().any(char::is_control) {
        return Err(invalid("the AWDL name must be 1-63 UTF-8 bytes without control characters"));
    }
    if !matches!(channel, 1..=14 | 36..=165) {
        return Err(invalid("unsupported AWDL channel"));
    }
    let radio = RadioConstraints {
        channel: Channel(channel),
        presence: Presence::Fixed,
    };
    let mut c = Config::new(MacAddr(mac), name, radio);
    // The adapter resends unicast in hardware until the peer's ACK arrives.
    c.no_ack = false;
    c.max_frame = 2304;
    c.rate = if channel > 14 { TxRate::Legacy(108) } else { TxRate::BASIC };
    if channel > 14 {
        let mut vht = VHT_CAPS;
        vht[0] |= tuning.vht_max_mpdu as u8;
        if tuning.rx_stbc {
            vht[1] |= 0x01; // RX STBC: one spatial stream (bits 8 to 10)
        }
        if tuning.beamformee {
            vht[1] |= 0x30; // SU beamformee (bit 12), beamformee STS 2 (bits 13 to 15 = 1)
        }
        c.vht_caps = Some(vht);
    }
    c.ht = HtCapabilities::TWO_STREAMS; // as in VHT_CAPS
    c.accept_addba = tuning.accept_addba;
    c.addba_amsdu = tuning.accept_addba && tuning.addba_amsdu;
    c.addba_window = tuning.addba_window.clamp(1, 64);
    if let Some(n) = tuning.amsdu_max_frame.filter(|&n| n > 1600) {
        c.amsdu = true;
        c.max_frame = n.min(7935);
    }
    c.infra_channel = tuning.infra_channel.then_some(channel);
    c.rssi_threshold = tuning.rssi_threshold;
    c.country = tuning.country;
    c.tx_addba = tuning.tx_ampdu;
    c.ext_flags = tuning.awdl_ext_flags;
    Ok(c)
}

/// The 80 MHz channels our own channel may move to ([Tuning::roam]), as their primary channels:
/// UNII-1 and UNII-3, which need no radar detection (DFS), unlike everything between.
pub const ROAM_BLOCKS: [[u8; 4]; 2] = [[36, 40, 44, 48], [149, 153, 157, 161]];

/// [Tuning::roam] for a radio starting on `channel`: [ROAM_BLOCKS], if `channel` is in one, and
/// channel 6 with [Tuning::channel_6].
pub fn roam_blocks(channel: u8, channel_6: bool) -> Vec<Vec<Channel>> {
    if !ROAM_BLOCKS.iter().any(|b| b.contains(&channel)) {
        return Vec::new();
    }
    let six = channel_6.then(|| vec![Channel(6)]);
    ROAM_BLOCKS.iter().map(|b| b.map(Channel).to_vec()).chain(six).collect()
}

/// The other primary channels of the 80 MHz that a 5 GHz `channel` is in (for 149: 153, 157 and
/// 161). Blocks of 16 start at 36 and 149. Empty for a channel in none (such as 165) and on 2.4 GHz.
pub fn same_80mhz(channel: u8) -> Vec<Channel> {
    let start = match channel {
        36..=64 | 100..=144 => 36 + (channel - 36) / 16 * 16,
        149..=161 => 149,
        _ => return Vec::new(),
    };
    (0..4).map(|i| start + 4 * i).filter(|&c| c != channel).map(Channel).collect()
}

fn invalid(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn starts_on_44_and_visits_a_channel_in_each_block() {
        assert_eq!(DEFAULT_CHANNEL, 44);
        assert!(Tuning::usb_adapter().visit);
        for (block, (_, c)) in ROAM_BLOCKS.iter().rev().zip(VISIT_SLOTS) {
            assert!(block.contains(&c.0));
        }
    }

    #[test]
    fn roaming_stays_off_dfs_channels() {
        let blocks = roam_blocks(149, false);
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0], [36, 40, 44, 48].map(Channel));
        assert_eq!(roam_blocks(44, false), blocks);
        // Starting on a DFS or 2.4 GHz channel: no roaming at all.
        assert!(roam_blocks(52, true).is_empty());
        assert!(roam_blocks(6, true).is_empty());
        assert!(Tuning::usb_adapter().roam);
    }

    #[test]
    fn channel_6_is_one_more_place_to_go() {
        assert!(!Tuning::usb_adapter().channel_6);
        let blocks = roam_blocks(44, true);
        assert_eq!(blocks[..2], roam_blocks(44, false));
        assert_eq!(blocks[2..], [vec![VISIT_SLOT_6.1]]);
        assert!(VISIT_SLOTS.iter().all(|(slot, _)| *slot != VISIT_SLOT_6.0));
    }

    #[test]
    fn usb_tuning_matches_the_measured_bridge() {
        let c = awdl_config([2, 1, 2, 3, 4, 5], "PC", 149, &Tuning::usb_adapter()).unwrap();
        assert!(c.accept_addba && c.addba_amsdu && c.amsdu && !c.no_ack);
        assert_eq!(c.max_frame, 3895);
        assert_eq!(c.vht_caps.unwrap()[0], 0x31);
        assert_eq!(c.ht.rx_mcs, 0xffff);
        assert_eq!(c.country, *b"KR");
        assert!(awdl_config([3, 0, 0, 0, 0, 1], "PC", 149, &Tuning::default()).is_err());
    }

    #[test]
    fn the_80mhz_blocks() {
        let chans = |c| same_80mhz(c).iter().map(|c| c.0).collect::<Vec<_>>();
        assert_eq!(chans(149), [153, 157, 161]);
        assert_eq!(chans(157), [149, 153, 161]);
        assert_eq!(chans(44), [36, 40, 48]);
        assert_eq!(chans(112), [100, 104, 108]);
        assert!(chans(165).is_empty() && chans(6).is_empty());
    }
}
