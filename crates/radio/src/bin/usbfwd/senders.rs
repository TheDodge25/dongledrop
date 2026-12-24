//! Who is on the air, for finding out why a device isn't found (USBFWD_SENDERS): every AirDrop
//! (AWDL) and Wi-Fi Aware sender with its signal at each antenna and how many of its frames arrived
//! damaged, before any signal limit. Everything else is one line, without addresses.
use std::collections::HashMap;

use wirdrop_radio::RxFrame;
use wirdrop_radio::radio::{AWDL_BSSID, mac_str};

/// Wi-Fi Aware's cluster IDs, which its frames carry as the BSSID, start like this.
const AWARE_BSSID: [u8; 4] = [0x50, 0x6f, 0x9a, 0x01];
/// Senders kept between two reports, and lines printed in one.
const MAX_KEPT: usize = 512;
const MAX_LINES: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Net {
    AirDrop,
    Aware,
}

#[derive(Debug, Default)]
struct Heard {
    intact: u32,
    damaged: u32,
    /// Each antenna's signal (dBm) in the strongest frame.
    strongest: Option<[i8; 2]>,
}

impl Heard {
    fn add(&mut self, damaged: bool, signal: Option<[i8; 2]>) {
        if damaged {
            self.damaged += 1;
        } else {
            self.intact += 1;
        }
        if signal.map(peak) > self.strongest.map(peak) {
            self.strongest = signal;
        }
    }

    fn summary(&self) -> String {
        let signal = match self.strongest {
            Some([a, b]) => format!("strongest {a} and {b} dBm at the two antennas"),
            None => "signal unknown".into(),
        };
        format!("{} intact, {} damaged, {signal}", self.intact, self.damaged)
    }
}

fn peak(signal: [i8; 2]) -> i8 {
    signal[0].max(signal[1])
}

/// What was heard since the last report.
#[derive(Debug, Default)]
pub struct Senders {
    by_address: HashMap<(Net, [u8; 6]), Heard>,
    other: Heard,
}

impl Senders {
    pub fn add(&mut self, p: &RxFrame) {
        self.record(p.data, p.crc_err || p.icv_err, p.phy.map(|phy| phy.power));
    }

    fn record(&mut self, f: &[u8], damaged: bool, signal: Option<[i8; 2]>) {
        // Control frames carry no BSSID.
        let control = f.first().is_some_and(|b| (b >> 2) & 3 == 1);
        let net = match f.get(16..22) {
            Some(b) if !control && b == AWDL_BSSID => Some(Net::AirDrop),
            Some(b) if !control && b.starts_with(&AWARE_BSSID) => Some(Net::Aware),
            _ => None,
        };
        let heard = match net {
            Some(net) => {
                let mut from = [0u8; 6];
                from.copy_from_slice(&f[10..16]);
                if self.by_address.len() >= MAX_KEPT && !self.by_address.contains_key(&(net, from)) {
                    &mut self.other
                } else {
                    self.by_address.entry((net, from)).or_default()
                }
            }
            None => &mut self.other,
        };
        heard.add(damaged, signal);
    }

    /// The report, strongest sender first. An address in a single damaged frame may be damaged
    /// itself, so those are only counted.
    pub fn lines(self) -> Vec<String> {
        let (mut sure, unsure): (Vec<_>, Vec<_>) = self.by_address.into_iter().partition(|(_, h)| h.intact > 0 || h.damaged > 1);
        sure.sort_by_key(|((_, from), h)| (std::cmp::Reverse(h.strongest.map(peak)), *from));
        let mut lines: Vec<String> = sure
            .iter()
            .take(MAX_LINES)
            .map(|((net, from), h)| {
                let net = match net {
                    Net::AirDrop => "AirDrop",
                    Net::Aware => "Wi-Fi Aware",
                };
                format!("heard {net} {}: {}", mac_str(from), h.summary())
            })
            .collect();
        if sure.len() > MAX_LINES {
            lines.push(format!("heard {} more senders, all weaker", sure.len() - MAX_LINES));
        }
        if let Some(best) = unsure.iter().map(|(_, h)| h.strongest.map(peak)).max() {
            let best = best.map_or("unknown".into(), |s| format!("{s} dBm"));
            lines.push(format!(
                "heard {} single damaged frames with an unsure sender, strongest {best}",
                unsure.len()
            ));
        }
        lines.push(format!("heard other Wi-Fi: {}", self.other.summary()));
        lines
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: [u8; 6] = [2, 0, 0, 0, 0, 0xa];
    const B: [u8; 6] = [2, 0, 0, 0, 0, 0xb];

    fn frame(first: u8, from: [u8; 6], bssid: [u8; 6]) -> Vec<u8> {
        let mut f = vec![first, 0, 0, 0];
        f.extend([0xff; 6]);
        f.extend(from);
        f.extend(bssid);
        f.extend([0; 8]);
        f
    }

    #[test]
    fn reports_each_sender_with_its_strongest_frame_first() {
        let mut s = Senders::default();
        s.record(&frame(0xd0, A, AWDL_BSSID), false, Some([-85, -88]));
        s.record(&frame(0xd0, A, AWDL_BSSID), true, Some([-90, -79]));
        s.record(&frame(0xd0, A, AWDL_BSSID), false, None);
        s.record(&frame(0xd0, B, [0x50, 0x6f, 0x9a, 0x01, 7, 7]), false, Some([-40, -45]));
        s.record(&frame(0x80, B, [9; 6]), false, Some([-60, -61]));
        assert_eq!(
            s.lines(),
            [
                "heard Wi-Fi Aware 02:00:00:00:00:0b: 1 intact, 0 damaged, strongest -40 and -45 dBm at the two antennas",
                "heard AirDrop 02:00:00:00:00:0a: 2 intact, 1 damaged, strongest -90 and -79 dBm at the two antennas",
                "heard other Wi-Fi: 1 intact, 0 damaged, strongest -60 and -61 dBm at the two antennas",
            ]
        );
    }

    #[test]
    fn a_single_damaged_frame_does_not_name_its_sender() {
        let mut s = Senders::default();
        s.record(&frame(0xd0, A, AWDL_BSSID), true, Some([-30, -33]));
        s.record(&frame(0xd0, B, AWDL_BSSID), true, Some([-50, -50]));
        s.record(&frame(0xd0, B, AWDL_BSSID), true, Some([-52, -50]));
        let lines = s.lines();
        assert!(lines[0].starts_with("heard AirDrop 02:00:00:00:00:0b: 0 intact, 2 damaged"), "{lines:?}");
        assert_eq!(lines[1], "heard 1 single damaged frames with an unsure sender, strongest -30 dBm");
    }

    #[test]
    fn short_and_control_frames_are_other_wifi() {
        let mut s = Senders::default();
        s.record(&[], true, None);
        s.record(&[0xd4, 0, 0, 0, 1, 2, 3, 4, 5, 6], false, None);
        s.record(&frame(0xb4, A, AWDL_BSSID), false, Some([-70, -70]));
        assert_eq!(
            s.lines(),
            ["heard other Wi-Fi: 2 intact, 1 damaged, strongest -70 and -70 dBm at the two antennas"]
        );
    }

    #[test]
    fn a_flood_of_addresses_is_capped() {
        let mut s = Senders::default();
        for i in 0..2000u16 {
            let [h, l] = i.to_be_bytes();
            s.record(&frame(0xd0, [2, 0, 0, 0, h, l], AWDL_BSSID), false, Some([-70, -70]));
        }
        assert_eq!(s.by_address.len(), MAX_KEPT);
        assert_eq!(s.lines().len(), MAX_LINES + 2);
    }
}
