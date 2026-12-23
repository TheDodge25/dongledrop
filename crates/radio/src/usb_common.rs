//! What the WinUSB (usb.rs) and Linux usbfs (usb_linux.rs) back ends share.
use std::sync::Mutex;
use std::sync::atomic::AtomicU64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UsbId {
    pub vid: u16,
    pub pid: u16,
}

impl UsbId {
    /// TP-Link Archer T3U Nano (RTL8812BU).
    pub const T3U_NANO: UsbId = UsbId { vid: 0x2357, pid: 0x012e };
    /// Realtek RTL8912AU의 기본 ID (ipTIME BE6500UA 등).
    pub const RTL8912AU: UsbId = UsbId { vid: 0x0bda, pid: 0x8912 };
}

/// While `writes` is Some, every register write is recorded as (address, value, length); it is
/// None in normal use. `ops` counts control transfers (reads and writes, quirk writes included).
#[derive(Default)]
pub(crate) struct Trace {
    pub writes: Mutex<Option<Vec<(u16, u32, usize)>>>,
    pub ops: AtomicU64,
}

/// Realtek vendor request for register access.
pub(crate) const REQ: u8 = 0x05;
pub(crate) const READ: u8 = 0xc0;
pub(crate) const WRITE: u8 = 0x40;
