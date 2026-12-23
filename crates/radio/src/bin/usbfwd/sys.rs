//! What usbfwd needs from the OS: an event with a µs wait, UDP socket tuning and polling, thread
//! priority. Windows (Win32) and Linux/Android (libc) versions of the same functions.
#[cfg(windows)]
mod imp {
    use std::net::UdpSocket;
    use std::os::windows::io::AsRawSocket;
    use std::time::Duration;

    macro_rules! log {
        ($($t:tt)*) => {{
            eprintln!("usbfwd: {}", format!($($t)*));
        }};
    }

    /// 스레드 사이에 나누는 Win32 자동 리셋 이벤트와, 그것이나 µs 단위 시한 가운데 먼저 오는 것을 기다리는
    /// 고해상도 타이머. Windows 타이머는 0.5 ms 단위로 올림하므로 시한은 늦을 수만 있습니다.
    pub mod wait {
        use std::ffi::c_void;

        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn CreateEventW(attr: *const c_void, manual: i32, initial: i32, name: *const u16) -> isize;
            fn SetEvent(h: isize) -> i32;
            fn CreateWaitableTimerExW(attr: *const c_void, name: *const u16, flags: u32, access: u32) -> isize;
            fn SetWaitableTimer(h: isize, due: *const i64, period: i32, f: *const c_void, arg: *const c_void, resume: i32) -> i32;
            fn WaitForMultipleObjects(n: u32, h: *const isize, all: i32, ms: u32) -> u32;
        }

        pub struct Event(isize);

        impl Event {
            pub fn new() -> Event {
                // SAFETY: 이름 없는 자동 리셋 이벤트. 프로세스와 함께 닫힙니다.
                Event(unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) })
            }

            pub fn set(&self) {
                // SAFETY: 우리 이벤트.
                unsafe { SetEvent(self.0) };
            }
        }

        /// 이 스레드의 고해상도 타이머.
        pub struct Timer(isize);

        impl Timer {
            pub fn new() -> Timer {
                const HIGH_RESOLUTION: u32 = 2;
                const ALL_ACCESS: u32 = 0x1f_0003;
                // SAFETY: 이름 없는 타이머. 프로세스와 함께 닫힙니다.
                Timer(unsafe { CreateWaitableTimerExW(std::ptr::null(), std::ptr::null(), HIGH_RESOLUTION, ALL_ACCESS) })
            }

            /// ev가 켜지거나 us가 지날 때까지 잠듭니다.
            pub fn wait(&self, ev: &Event, us: i64) {
                let due = -(us.max(1) * 10);
                // SAFETY: 우리 타이머와 이벤트 핸들.
                unsafe {
                    if self.0 == 0 || SetWaitableTimer(self.0, &due, 0, std::ptr::null(), std::ptr::null(), 0) == 0 {
                        std::thread::sleep(std::time::Duration::from_micros(us.max(1) as u64));
                        return;
                    }
                    let h = [ev.0, self.0];
                    WaitForMultipleObjects(2, h.as_ptr(), 0, 1000);
                }
            }
        }
    }

    pub fn sock_tune(sock: &UdpSocket) {
        use windows::Win32::Networking::WinSock::{SO_RCVBUF, SO_SNDBUF, SOCKET, SOL_SOCKET, WSAIoctl, setsockopt};
        let s = SOCKET(sock.as_raw_socket() as usize);
        let size = (8i32 << 20).to_ne_bytes();
        // SAFETY: 우리 소켓에 대한 평범한 소켓 옵션.
        unsafe {
            let _ = setsockopt(s, SOL_SOCKET, SO_RCVBUF, Some(&size));
            let _ = setsockopt(s, SOL_SOCKET, SO_SNDBUF, Some(&size));
            // ICMP 포트 도달 불가 (호스트가 아직 안 들음)가 다음 읽기를 망치면 안 됩니다.
            const SIO_UDP_CONNRESET: u32 = 0x9800_000c;
            let off = 0u32;
            let mut got = 0u32;
            let _ = WSAIoctl(
                s,
                SIO_UDP_CONNRESET,
                Some(&off as *const u32 as *const _),
                4,
                None,
                0,
                &mut got,
                None,
                None,
            );
        }
    }

    pub fn pending(sock: &UdpSocket) -> bool {
        use windows::Win32::Networking::WinSock::{FIONREAD, SOCKET, ioctlsocket};
        let mut n = 0u32;
        // SAFETY: 우리 소켓에 대한 FIONREAD.
        unsafe { ioctlsocket(SOCKET(sock.as_raw_socket() as usize), FIONREAD, &mut n) == 0 && n > 0 }
    }

    /// 받을 데이터그램이 생길 때까지 최대 `ms` 밀리초 기다립니다. 소켓에 받기 시간 제한(SO_RCVTIMEO)을 걸고
    /// 기다리면 Windows는 시간이 다 되는 바로 그때 도착한 데이터그램을 가끔 삼킵니다: 1 ms 제한으로 20만 개 중
    /// 7~159개. 엔진이 보낸 TCP 세그먼트가 그렇게 사라지면 Windows TCP가 재전송하며 혼잡 창을 줄여, PC→iPhone이
    /// 75 MB/s에서 20 MB/s대로 떨어진 채 회복하지 못했습니다 (실험 23).
    pub fn readable(sock: &UdpSocket, ms: i32) -> bool {
        use windows::Win32::Networking::WinSock::{POLLRDNORM, SOCKET, WSAPOLLFD, WSAPoll};
        let mut fd = WSAPOLLFD {
            fd: SOCKET(sock.as_raw_socket() as usize),
            events: POLLRDNORM,
            revents: Default::default(),
        };
        // SAFETY: 우리 소켓 하나를 기다립니다.
        match unsafe { WSAPoll(&mut fd, 1, ms) } {
            0 => false,
            n if n > 0 => true,
            _ => {
                std::thread::sleep(Duration::from_millis(ms.max(1) as u64));
                false
            }
        }
    }

    /// 부르는 스레드를 평범한 일보다 앞에: 무선의 프레임과 거기 실리는 TCP ACK가 1 ms씩 이것을
    /// 기다립니다.
    pub fn raise_thread() {
        use windows::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST};
        // SAFETY: 우리 스레드 자신의 우선순위.
        let _ = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST) };
    }

    /// 이 프로세스를 Windows의 전력 조절(EcoQoS)에서 뺍니다: 창 없이 도는 우리를 Windows는 뒤쪽 일로 보고
    /// 효율 코어와 낮은 클럭에 둘 수 있는데, 프레임마다 깨어나는 이 스레드들은 그만큼 늦어집니다.
    pub fn full_speed() {
        use windows::Win32::System::Threading::{
            GetCurrentProcess, PROCESS_POWER_THROTTLING_CURRENT_VERSION, PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
            PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION, PROCESS_POWER_THROTTLING_STATE, ProcessPowerThrottling, SetProcessInformation,
        };
        let state = PROCESS_POWER_THROTTLING_STATE {
            Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED | PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
            StateMask: 0,
        };
        // SAFETY: 우리 프로세스의 의사 핸들과 그 크기의 구조체.
        if let Err(e) = unsafe {
            SetProcessInformation(
                GetCurrentProcess(),
                ProcessPowerThrottling,
                &state as *const PROCESS_POWER_THROTTLING_STATE as *const _,
                size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
            )
        } {
            log!("power throttling: {e}");
        }
    }

    /// Windows sleeps in timer ticks (15.6 ms by default); bring-up and the ACK pacer both wait in µs.
    /// High priority class, and out of EcoQoS unless `highqos` is false.
    pub fn process_setup(highqos: bool) {
        // SAFETY: a plain call.
        unsafe { windows::Win32::Media::timeBeginPeriod(1) };
        if highqos {
            full_speed();
        }
        use windows::Win32::System::Threading::{GetCurrentProcess, HIGH_PRIORITY_CLASS, SetPriorityClass};
        // SAFETY: our own process's priority class.
        let _ = unsafe { SetPriorityClass(GetCurrentProcess(), HIGH_PRIORITY_CLASS) };
    }
}

#[cfg(not(windows))]
mod imp {
    use std::net::UdpSocket;
    use std::os::fd::AsRawFd;

    /// An auto-reset event shared between threads, and a wait for it or a deadline in µs, whichever
    /// comes first (the Windows build uses a Win32 event and a high-resolution waitable timer).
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

    /// 8 MB socket buffers (the kernel may cap them at net.core.rmem_max / wmem_max). Linux has no
    /// equivalent of Windows' SIO_UDP_CONNRESET problem on an unconnected socket.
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

    /// Waits up to `ms` milliseconds for a datagram to read (poll, as the Windows build: a receive
    /// timeout there could swallow a datagram arriving just as it ran out).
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

    /// Nothing to do on Linux and Android: sleeps already have µs resolution.
    /// Exits when the process that started us goes, however it goes (Android kills app processes
    /// with SIGKILL), so that the adapter is free for the next run. Polls the parent pid rather than
    /// using PR_SET_PDEATHSIG, which fires when the parent *thread* that spawned us exits.
    pub fn process_setup(_highqos: bool) {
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
}

pub use imp::*;
