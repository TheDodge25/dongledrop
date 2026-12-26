//! usbfwd: the radio relay the engine talks to (see fwd.rs), over usbfs. On Android, give it the
//! adapter's fd from the app with --fd.
mod fwd;
mod rates;
mod sys;

fn main() {
    fwd::main();
}
