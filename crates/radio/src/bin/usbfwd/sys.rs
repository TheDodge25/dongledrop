//! What usbfwd needs from the OS: an event with a µs wait, UDP socket tuning and polling, thread
//! priority.
use std::net::UdpSocket;
use std::os::fd::AsRawFd;

/// An auto-reset event shared between threads, and a wait for it or a deadline in µs, whichever
/// comes first.
pub mod wait {
    use std::sync::{Condvar, Mutex};
    use std::time::Duration;

    pub struct Event {
        set: Mutex<bool>,
        cv: Condvar,
    }

    impl Event {
        pub fn new() -> Event {
            Event {
                set: Mutex::new(false),
                cv: Condvar::new(),
            }
        }

        pub fn set(&self) {
            *self.set.lock().unwrap_or_else(|e| e.into_inner()) = true;
            self.cv.notify_one();
        }
    }

    pub struct Timer;

    impl Timer {
        pub fn new() -> Timer {
            Timer
        }

        /// Sleeps until ev is set (which resets it) or us pass.
        pub fn wait(&self, ev: &Event, us: i64) {
            let g = ev.set.lock().unwrap_or_else(|e| e.into_inner());
            let (mut g, _) = ev
                .cv
                .wait_timeout_while(g, Duration::from_micros(us.max(1) as u64), |set| !*set)
                .unwrap_or_else(|e| e.into_inner());
            *g = false;
        }
    }
}

fn setsockopt_int(fd: i32, opt: i32, v: i32) {
    // SAFETY: a plain socket option on our own socket, from a local int.
    unsafe {
        libc::setsockopt(fd, libc::SOL_SOCKET, opt, (&v as *const i32).cast(), size_of::<i32>() as libc::socklen_t);
    }
}

/// 8 MB socket buffers (the kernel may cap them at net.core.rmem_max / wmem_max).
pub fn sock_tune(sock: &UdpSocket) {
    let fd = sock.as_raw_fd();
    setsockopt_int(fd, libc::SO_RCVBUF, 8 << 20);
    setsockopt_int(fd, libc::SO_SNDBUF, 8 << 20);
}

/// Whether a datagram is waiting.
pub fn pending(sock: &UdpSocket) -> bool {
    let mut n: libc::c_int = 0;
    // SAFETY: FIONREAD on our own socket into a local int.
    unsafe { libc::ioctl(sock.as_raw_fd(), libc::FIONREAD, &mut n) == 0 && n > 0 }
}

/// Waits up to `ms` milliseconds for a datagram to read.
pub fn readable(sock: &UdpSocket, ms: i32) -> bool {
    let mut fd = libc::pollfd {
        fd: sock.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one pollfd of our own.
    match unsafe { libc::poll(&mut fd, 1, ms) } {
        0 => false,
        n if n > 0 => true,
        _ => {
            std::thread::sleep(std::time::Duration::from_millis(ms.max(1) as u64));
            false
        }
    }
}

/// Puts the calling thread ahead of ordinary work, if allowed (nice -10; ignored if refused).
pub fn raise_thread() {
    // SAFETY: plain calls on our own thread.
    unsafe {
        let tid = libc::gettid();
        let _ = libc::setpriority(libc::PRIO_PROCESS, tid as libc::id_t, -10);
    }
}

/// Exits when the process that started us goes, however it goes (Android kills app processes
/// with SIGKILL), so that the adapter is free for the next run. Polls the parent pid rather than
/// using PR_SET_PDEATHSIG, which fires when the parent *thread* that spawned us exits.
pub fn exit_with_parent() {
    // SAFETY: a plain call.
    let parent = unsafe { libc::getppid() };
    let watch = move || {
        loop {
            // SAFETY: a plain call.
            let now = unsafe { libc::getppid() };
            if now != parent || now == 1 {
                eprintln!("usbfwd: parent process {parent} is gone; exiting");
                std::process::exit(3);
            }
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
    };
    if let Err(e) = std::thread::Builder::new().name("parent-watch".into()).spawn(watch) {
        eprintln!("usbfwd: cannot watch the parent process ({e}); may outlive it");
    }
}
