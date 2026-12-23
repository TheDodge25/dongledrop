//! Where WirDrop can't advertise over BLE itself (Android: the app would, through its own
//! Bluetooth API). Sending then finds only phones whose AirDrop is already awake.
use std::io;

use crate::identity::Account;

pub struct BleWake;

impl BleWake {
    pub fn start() -> io::Result<BleWake> {
        Self::start_for(&[Account::global()])
    }

    pub fn start_for(_accounts: &[Account]) -> io::Result<BleWake> {
        Err(io::Error::new(io::ErrorKind::Unsupported, "no BLE advertising on this platform"))
    }
}
