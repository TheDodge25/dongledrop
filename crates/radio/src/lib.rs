//! wirdrop-radio: drives Realtek USB Wi-Fi adapters from user mode, over usbfs. The RTL8822BU /
//! RTL8812BU (such as the TP-Link Archer T3U Nano) and the RTL8912AU (such as the ipTIME BE6500UA).
//! It sends and receives AWDL frames with the adapter's hardware ACK and Block Ack responders
//! working for our address.
//!
//! Bringing it up (power sequence, firmware download, MAC/BB/RF setup, channel changes,
//! descriptors) is ported from Linux's rtw88 and rtw89 under the BSD-3-Clause licence (see
//! NOTICE.md). The firmware is Realtek's rtw8822b_fw.bin and rtw8922a_fw-4.bin from linux-firmware,
//! which may be redistributed unmodified (firmware/LICENCE.rtlwifi_firmware.txt).
#![cfg(any(target_os = "linux", target_os = "android"))]

pub mod chip;
pub mod dm;
// Tables generated from rtw88: not edited by hand or formatted (tools/gen_rtw88.py makes them
// again).
#[rustfmt::skip]
mod generated;
pub mod radio;
pub mod rtl8822b;
pub mod rtl8922a;
pub mod usb;

pub use radio::{Config, PhyStatus, Radio, RxFrame, TxFrame, TxRate};
pub use usb::{Usb, UsbId};
