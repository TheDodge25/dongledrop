//! usbfwd: the radio relay WirDrop's engine talks to (see fwd.rs). On Windows over WinUSB; on Linux
//! and Android over usbfs (on Android, give the adapter's fd from the app with --fd).
mod fwd;
mod senders;
mod sys;

fn main() {
    fwd::main();
}
