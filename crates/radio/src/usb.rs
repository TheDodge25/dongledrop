//! The adapter over Linux usbfs, on Android and desktop Linux. An Android app gets the device's
//! usbfs file descriptor from UsbManager (UsbDeviceConnection.getFileDescriptor) once the user
//! allows access, and hands it over with [use_fd]. Registers go by vendor control transfers, frames
//! by bulk transfers.
//!
//! Receive keeps several bulk IN URBs in flight (USBDEVFS_SUBMITURB / REAPURB), and
//! [Usb::bulk_write_queued] keeps up to [OUT_URBS] bulk OUT URBs in flight, as rtw88_usb does. usbfs
//! has one reap queue per file, so whichever thread reaps a URB marks it done in its [UrbBox] for its
//! owner ([Usb::reap_all]).
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Acquire, Ordering::Relaxed, Ordering::Release};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UsbId {
    pub vid: u16,
    pub pid: u16,
}

impl UsbId {
    /// TP-Link Archer T3U Nano (RTL8812BU).
    pub const T3U_NANO: UsbId = UsbId { vid: 0x2357, pid: 0x012e };
    /// Realtek's own ID for the RTL8912AU (ipTIME BE6500UA and others).
    pub const RTL8912AU: UsbId = UsbId { vid: 0x0bda, pid: 0x8912 };
}

/// While `writes` is Some, every register write is recorded as (address, value, length); it is
/// None in normal use. `ops` counts control transfers (reads and writes, quirk writes included).
#[derive(Default)]
struct Trace {
    writes: Mutex<Option<Vec<(u16, u32, usize)>>>,
    ops: AtomicU64,
}

/// Realtek vendor request for register access.
const REQ: u8 = 0x05;
const READ: u8 = 0xc0;
const WRITE: u8 = 0x40;

/// A usbfs file descriptor given by the app (Android), used instead of searching /dev/bus/usb.
static GIVEN_FD: Mutex<Option<RawFd>> = Mutex::new(None);

/// Use this already-open usbfs file descriptor for the next [Usb::open] (Android: from
/// UsbDeviceConnection.getFileDescriptor, or the fd termux-usb passes). The Usb takes ownership
/// and closes it when dropped.
pub fn use_fd(fd: RawFd) {
    *GIVEN_FD.lock().unwrap() = Some(fd);
}

const CTRL_TIMEOUT_MS: u32 = 500;
const BULK_TIMEOUT_MS: u32 = 1000;
/// Bulk OUT URBs [Usb::bulk_write_queued] keeps in flight. One blocking transfer at a time took
/// about 0.6 ms on the phone (5,000 frames a second at 3 per transfer, about 7 MB/s; register
/// writes took about 0.5 ms each), against a tenth of that on the wire.
const OUT_URBS: usize = 16;

// linux/usbdevice_fs.h
#[repr(C)]
struct CtrlTransfer {
    request_type: u8,
    request: u8,
    value: u16,
    index: u16,
    length: u16,
    timeout: u32,
    data: *mut libc::c_void,
}

#[repr(C)]
struct BulkTransfer {
    ep: libc::c_uint,
    len: libc::c_uint,
    timeout: libc::c_uint,
    data: *mut libc::c_void,
}

#[repr(C)]
struct Urb {
    kind: u8,
    endpoint: u8,
    status: libc::c_int,
    flags: libc::c_uint,
    buffer: *mut libc::c_void,
    buffer_length: libc::c_int,
    actual_length: libc::c_int,
    start_frame: libc::c_int,
    number_of_packets: libc::c_int,
    error_count: libc::c_int,
    signr: libc::c_uint,
    usercontext: *mut libc::c_void,
}

/// A URB and whether it has been reaped. The URB comes first, so the pointer the kernel hands
/// back from REAPURB is also this box's.
#[repr(C)]
struct UrbBox {
    urb: Urb,
    done: AtomicBool,
}

impl UrbBox {
    fn new() -> Box<UrbBox> {
        Box::new(UrbBox {
            urb: Urb {
                kind: USBDEVFS_URB_TYPE_BULK,
                endpoint: 0,
                status: 0,
                flags: 0,
                buffer: std::ptr::null_mut(),
                buffer_length: 0,
                actual_length: 0,
                start_frame: 0,
                number_of_packets: 0,
                error_count: 0,
                signr: 0,
                usercontext: std::ptr::null_mut(),
            },
            done: AtomicBool::new(false),
        })
    }
}

#[repr(C)]
struct DisconnectClaim {
    interface: libc::c_uint,
    flags: libc::c_uint,
    driver: [libc::c_char; 256],
}

const fn ioc(dir: u32, nr: u32, size: usize) -> u32 {
    (dir << 30) | ((size as u32) << 16) | ((b'U' as u32) << 8) | nr
}
const IOC_W: u32 = 1;
const IOC_R: u32 = 2;
const USBDEVFS_CONTROL: u32 = ioc(IOC_R | IOC_W, 0, size_of::<CtrlTransfer>());
const USBDEVFS_BULK: u32 = ioc(IOC_R | IOC_W, 2, size_of::<BulkTransfer>());
const USBDEVFS_SUBMITURB: u32 = ioc(IOC_R, 10, size_of::<Urb>());
const USBDEVFS_DISCARDURB: u32 = ioc(0, 11, 0);
const USBDEVFS_REAPURBNDELAY: u32 = ioc(IOC_W, 13, size_of::<*mut libc::c_void>());
const USBDEVFS_CLAIMINTERFACE: u32 = ioc(IOC_R, 15, size_of::<libc::c_uint>());
const USBDEVFS_RELEASEINTERFACE: u32 = ioc(IOC_R, 16, size_of::<libc::c_uint>());
const USBDEVFS_DISCONNECT_CLAIM: u32 = ioc(IOC_R, 27, size_of::<DisconnectClaim>());
const USBDEVFS_URB_TYPE_BULK: u8 = 3;
/// Ends a bulk OUT transfer that fills whole packets with a zero-length one (URB_ZERO_PACKET).
const USBDEVFS_URB_ZERO_PACKET: libc::c_uint = 0x40;
const USBDEVFS_DISCONNECT_CLAIM_EXCEPT_DRIVER: u32 = 0x02;

fn ioctl<T>(fd: RawFd, req: u32, arg: *mut T) -> io::Result<libc::c_int> {
    // SAFETY: arg points at the struct this request takes, alive for the call.
    let r = unsafe { libc::ioctl(fd, req as _, arg) };
    if r < 0 { Err(io::Error::last_os_error()) } else { Ok(r) }
}

/// The interface we drive, with its bulk endpoints and their max packet sizes in descriptor order:
/// the first vendor-specific one of the first configuration, as rtw88 does. An adapter with
/// Bluetooth has that on other interfaces.
#[derive(Debug, Default, PartialEq)]
struct Interface {
    number: u8,
    ins: Vec<(u8, u16)>,
    outs: Vec<(u8, u16)>,
}

impl Interface {
    fn find(mut descriptors: &[u8]) -> Interface {
        let (mut found, mut ours, mut configurations) = (Interface::default(), false, 0);
        while let &[len, kind, ..] = descriptors {
            let Some((d, rest)) = descriptors.split_at_checked(len as usize).filter(|(d, _)| d.len() >= 2) else {
                break;
            };
            descriptors = rest;
            match kind {
                2 if configurations == 1 => break,
                2 => configurations += 1,
                4 if ours => break,
                4 if d.len() >= 9 => {
                    ours = d[3] == 0 && d[5..8] == [0xff; 3];
                    found.number = d[2];
                }
                5 if ours && d.len() >= 7 && d[3] & 3 == 2 => {
                    let endpoint = (d[2], u16::from_le_bytes([d[4], d[5]]) & 0x7ff);
                    if d[2] & 0x80 != 0 {
                        found.ins.push(endpoint)
                    } else {
                        found.outs.push(endpoint)
                    }
                }
                _ => {}
            }
        }
        found
    }
}

/// The adapter's usbfs handle.
pub struct Usb {
    file: File,
    /// What the adapter says it is, whichever ID it was opened by.
    pub id: UsbId,
    /// The Wi-Fi interface. An adapter with Bluetooth has that on others.
    interface: u8,
    pub bulk_in: u8,
    /// Bulk IN endpoints in descriptor order (rtw89's in_pipe[]: the first one receives).
    pub bulk_ins: Vec<u8>,
    /// Bulk OUT endpoints in descriptor order (rtw88's out_ep[]).
    pub bulk_out: Vec<u8>,
    pub high_speed: bool,
    /// Bulk IN max packet size: 1024 for USB 3 (SuperSpeed), 512 for USB 2 (High Speed).
    pub max_packet: u16,
    /// Bulk OUT max packet size, to end transfers that fill whole packets with a zero-length one.
    out_packet: u16,
    /// One register access at a time (the 8822B quirk below makes one access two transfers).
    ctrl: Mutex<()>,
    /// Set by [Usb::abort_in]: the reader stops and its in-flight URBs are discarded.
    aborted: AtomicBool,
    /// The reader's in-flight URBs, for [Usb::abort_in] to discard.
    in_flight: Mutex<Vec<usize>>,
    /// Bulk OUT URBs in flight ([Usb::bulk_write_queued]), made the first time it's used.
    out: Mutex<Option<Box<Writer>>>,
    /// How many of those are in flight: while any are, the reader polls in short steps, since the
    /// writer may reap the reader's URBs and poll then has nothing left to wake it for.
    out_busy: AtomicUsize,
    trace: Box<Trace>,
}

impl Usb {
    /// Whether an adapter with this ID is plugged in (or an fd was given).
    /// Whether an adapter with this id is there: the given fd's device (by its device descriptor),
    /// or else one on the USB bus.
    pub fn present(id: UsbId) -> bool {
        if let Some(fd) = *GIVEN_FD.lock().unwrap() {
            let mut d = [0u8; 18];
            // SAFETY: a read into our own buffer from the fd the app gave us, at offset 0, which
            // leaves the fd's position alone.
            let n = unsafe { libc::pread(fd, d.as_mut_ptr().cast(), d.len(), 0) };
            return n == 18 && u16::from_le_bytes([d[8], d[9]]) == id.vid && u16::from_le_bytes([d[10], d[11]]) == id.pid;
        }
        find(id).is_some()
    }

    pub fn open(id: UsbId) -> io::Result<Usb> {
        let file = match GIVEN_FD.lock().unwrap().take() {
            // SAFETY: the caller handed this fd over with use_fd; we own it from here.
            Some(fd) => unsafe { File::from_raw_fd(fd) },
            None => {
                let path = find(id).ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::NotFound,
                        format!("no {:04x}:{:04x} adapter on this USB bus", id.vid, id.pid),
                    )
                })?;
                std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(&path)
                    .map_err(|e| io::Error::new(e.kind(), format!("open {path}: {e}")))?
            }
        };
        let mut usb = Usb {
            file,
            id,
            interface: 0,
            bulk_in: 0,
            bulk_ins: Vec::new(),
            bulk_out: Vec::new(),
            high_speed: true,
            max_packet: 0,
            out_packet: 512,
            ctrl: Mutex::new(()),
            aborted: AtomicBool::new(false),
            in_flight: Mutex::new(Vec::new()),
            out: Mutex::new(None),
            out_busy: AtomicUsize::new(0),
            trace: Box::default(),
        };
        usb.parse_descriptors()?;
        usb.claim(usb.interface.into())?;
        Ok(usb)
    }

    /// Reading a usbfs device file gives the device descriptor, then every configuration's
    /// descriptors.
    fn parse_descriptors(&mut self) -> io::Result<()> {
        let mut raw = Vec::new();
        self.file.seek(SeekFrom::Start(0))?;
        (&self.file).read_to_end(&mut raw)?;
        if raw.len() < 18 {
            return Err(io::Error::other("short USB device descriptor"));
        }
        self.id = UsbId {
            vid: u16::from_le_bytes([raw[8], raw[9]]),
            pid: u16::from_le_bytes([raw[10], raw[11]]),
        };
        let wifi = Interface::find(&raw[18..]);
        let (Some(&(bulk_in, max_packet)), Some(&(_, out_packet))) = (wifi.ins.first(), wifi.outs.last()) else {
            return Err(io::Error::other("the adapter has no bulk endpoints"));
        };
        self.interface = wifi.number;
        self.bulk_in = bulk_in;
        self.max_packet = max_packet;
        self.high_speed = max_packet >= 512;
        self.out_packet = out_packet.max(1);
        self.bulk_ins = wifi.ins.iter().map(|&(ep, _)| ep).collect();
        self.bulk_out = wifi.outs.iter().map(|&(ep, _)| ep).collect();
        Ok(())
    }

    /// Takes the interface from any kernel driver bound to it (rtw88_usb on desktop Linux), then
    /// claims it for us.
    fn claim(&self, interface: u32) -> io::Result<()> {
        let fd = self.file.as_raw_fd();
        let mut dc = DisconnectClaim {
            interface,
            flags: USBDEVFS_DISCONNECT_CLAIM_EXCEPT_DRIVER,
            driver: [0; 256],
        };
        for (d, s) in dc.driver.iter_mut().zip(b"usbfs") {
            *d = *s as libc::c_char;
        }
        if ioctl(fd, USBDEVFS_DISCONNECT_CLAIM, &mut dc).is_ok() {
            return Ok(());
        }
        let mut n: libc::c_uint = interface;
        ioctl(fd, USBDEVFS_CLAIMINTERFACE, &mut n)
            .map(|_| ())
            .map_err(|e| io::Error::new(e.kind(), format!("claim interface {interface}: {e}")))
    }

    /// The address's low 16 bits go in wValue, the next 8 in wIndex (rtw89's vendorreq).
    fn control_at(&self, request_type: u8, addr: u32, buf: &mut [u8]) -> io::Result<()> {
        self.trace.ops.fetch_add(1, Relaxed);
        let mut last = None;
        for _ in 0..3 {
            let mut c = CtrlTransfer {
                request_type,
                request: REQ,
                value: addr as u16,
                index: ((addr >> 16) & 0xff) as u16,
                length: buf.len() as u16,
                timeout: CTRL_TIMEOUT_MS,
                data: buf.as_mut_ptr() as *mut libc::c_void,
            };
            match ioctl(self.file.as_raw_fd(), USBDEVFS_CONTROL, &mut c) {
                Ok(n) if n as usize == buf.len() => return Ok(()),
                Ok(n) => return Err(io::Error::other(format!("register 0x{addr:05x}: short transfer {n}"))),
                Err(e) => last = Some(e),
            }
        }
        Err(io::Error::other(format!("register 0x{addr:05x}: {}", last.unwrap())))
    }

    fn control(&self, request_type: u8, addr: u16, buf: &mut [u8]) -> io::Result<()> {
        self.control_at(request_type, addr as u32, buf)
    }

    /// rtw88's 8822B/8821C/8822C quirk: after touching the always-on areas (0x00-0xff,
    /// 0x1000-0x10ff), write the first data byte to 0x4e0.
    fn reg_sec(&self, addr: u16, data: &mut [u8]) {
        if addr <= 0xff || (0x1000..=0x10ff).contains(&addr) {
            let _ = self.control(WRITE, 0x4e0, &mut data[..1]);
        }
    }

    pub fn read(&self, addr: u16, len: usize) -> io::Result<u32> {
        let _g = self.ctrl.lock().unwrap();
        let mut b = [0u8; 4];
        self.control(READ, addr, &mut b[..len])?;
        self.reg_sec(addr, &mut b);
        Ok(u32::from_le_bytes(b))
    }

    pub fn write(&self, addr: u16, val: u32, len: usize) -> io::Result<()> {
        if let Some(t) = self.trace.writes.lock().unwrap().as_mut() {
            t.push((addr, val, len));
        }
        let _g = self.ctrl.lock().unwrap();
        let mut b = val.to_le_bytes();
        self.control(WRITE, addr, &mut b[..len])?;
        self.reg_sec(addr, &mut b);
        Ok(())
    }

    /// Starts recording register writes ([Usb::write]), dropping any earlier record.
    pub fn trace_start(&self) {
        *self.trace.writes.lock().unwrap() = Some(Vec::new());
    }

    /// Stops recording and returns the writes made since [Usb::trace_start].
    pub fn trace_take(&self) -> Vec<(u16, u32, usize)> {
        self.trace.writes.lock().unwrap().take().unwrap_or_default()
    }

    /// Control transfers made so far.
    pub fn ops(&self) -> u64 {
        self.trace.ops.load(Relaxed)
    }

    /// 24-bit register read (rtw89 chips). No 8822B 0x4e0 quirk.
    pub fn read_wide(&self, addr: u32, len: usize) -> io::Result<u32> {
        let _g = self.ctrl.lock().unwrap();
        let mut b = [0u8; 4];
        self.control_at(READ, addr, &mut b[..len])?;
        Ok(u32::from_le_bytes(b))
    }

    /// 24-bit register write (rtw89 chips).
    pub fn write_wide(&self, addr: u32, val: u32, len: usize) -> io::Result<()> {
        let _g = self.ctrl.lock().unwrap();
        let mut b = val.to_le_bytes();
        self.control_at(WRITE, addr, &mut b[..len])
    }

    /// One bulk OUT transfer (blocking). A transfer that fills whole packets ends with a
    /// zero-length one, as rtw88's URB_ZERO_PACKET does, or the adapter keeps waiting.
    pub fn bulk_write(&self, ep: u8, data: &[u8]) -> io::Result<()> {
        self.bulk_out_once(ep, data)?;
        if !data.is_empty() && data.len().is_multiple_of(self.out_packet as usize) {
            self.bulk_out_once(ep, &[])?;
        }
        Ok(())
    }

    fn bulk_out_once(&self, ep: u8, data: &[u8]) -> io::Result<()> {
        let mut b = BulkTransfer {
            ep: ep as libc::c_uint,
            len: data.len() as libc::c_uint,
            timeout: BULK_TIMEOUT_MS,
            data: data.as_ptr() as *mut libc::c_void,
        };
        let n = ioctl(self.file.as_raw_fd(), USBDEVFS_BULK, &mut b).map_err(|e| io::Error::other(format!("bulk OUT 0x{ep:02x}: {e}")))?;
        if n as usize != data.len() {
            return Err(io::Error::other(format!("bulk OUT 0x{ep:02x}: {n} of {} bytes", data.len())));
        }
        Ok(())
    }

    /// Submits a bulk OUT transfer without waiting for it to finish, keeping up to [OUT_URBS] in
    /// flight (rtw88_usb submits its URBs the same way). Transfers on one endpoint finish in the
    /// order they were submitted. With every URB in flight it waits for the oldest, and returns
    /// that one's error if it failed.
    pub fn bulk_write_queued(&self, ep: u8, data: Vec<u8>) -> io::Result<()> {
        let mut g = self.out.lock().unwrap();
        let w = g.get_or_insert_with(|| {
            Box::new(Writer {
                slots: (0..OUT_URBS)
                    .map(|_| OutSlot {
                        urb: UrbBox::new(),
                        buf: Vec::new(),
                        busy: false,
                    })
                    .collect(),
                next: 0,
            })
        });
        let i = w.next;
        w.next = (i + 1) % w.slots.len();
        let s = &mut w.slots[i];
        let before = if s.busy { self.finish_out(s) } else { Ok(()) };
        s.buf = data;
        let zero = !s.buf.is_empty() && s.buf.len().is_multiple_of(self.out_packet as usize);
        s.urb.done.store(false, Relaxed);
        s.urb.urb = Urb {
            kind: USBDEVFS_URB_TYPE_BULK,
            endpoint: ep,
            status: 0,
            flags: if zero { USBDEVFS_URB_ZERO_PACKET } else { 0 },
            buffer: s.buf.as_mut_ptr() as *mut libc::c_void,
            buffer_length: s.buf.len() as libc::c_int,
            actual_length: 0,
            start_frame: 0,
            number_of_packets: 0,
            error_count: 0,
            signr: 0,
            usercontext: std::ptr::null_mut(),
        };
        let ptr: *mut Urb = &mut s.urb.urb;
        ioctl(self.file.as_raw_fd(), USBDEVFS_SUBMITURB, ptr).map_err(|e| io::Error::other(format!("bulk OUT 0x{ep:02x}: {e}")))?;
        s.busy = true;
        self.out_busy.fetch_add(1, Relaxed);
        before
    }

    /// Waits until every queued bulk OUT transfer has finished.
    pub fn flush_out(&self) -> io::Result<()> {
        let mut g = self.out.lock().unwrap();
        let Some(w) = g.as_mut() else { return Ok(()) };
        let mut first = Ok(());
        for k in 0..w.slots.len() {
            let i = (w.next + k) % w.slots.len();
            if w.slots[i].busy {
                let r = self.finish_out(&mut w.slots[i]);
                if first.is_ok() {
                    first = r;
                }
            }
        }
        first
    }

    /// Waits for one queued bulk OUT transfer; past [BULK_TIMEOUT_MS] it is discarded.
    fn finish_out(&self, s: &mut OutSlot) -> io::Result<()> {
        let end = Instant::now() + Duration::from_millis(BULK_TIMEOUT_MS as u64);
        let mut discarded = false;
        while !s.urb.done.load(Acquire) {
            if self.reap_all()? {
                continue;
            }
            if !discarded && Instant::now() >= end {
                // SAFETY: our URB, still in flight; it comes back through the reap queue.
                let _ = unsafe { libc::ioctl(self.file.as_raw_fd(), USBDEVFS_DISCARDURB as _, &raw mut s.urb.urb) };
                discarded = true;
            }
            self.wait_reapable(1);
        }
        s.busy = false;
        self.out_busy.fetch_sub(1, Relaxed);
        let u = &s.urb.urb;
        let ep = u.endpoint;
        if discarded {
            return Err(io::Error::new(io::ErrorKind::TimedOut, format!("bulk OUT 0x{ep:02x}: timed out")));
        }
        if u.status != 0 {
            let e = io::Error::from_raw_os_error(-u.status);
            return Err(io::Error::other(format!("bulk OUT 0x{ep:02x}: {e}")));
        }
        if u.actual_length as usize != s.buf.len() {
            return Err(io::Error::other(format!(
                "bulk OUT 0x{ep:02x}: {} of {} bytes",
                u.actual_length,
                s.buf.len()
            )));
        }
        Ok(())
    }

    /// Reaps every finished URB, the reader's and the writer's, without waiting, and marks each
    /// done for its owner; returns whether any was reaped.
    fn reap_all(&self) -> io::Result<bool> {
        let mut any = false;
        loop {
            let mut got: *mut Urb = std::ptr::null_mut();
            match ioctl(self.file.as_raw_fd(), USBDEVFS_REAPURBNDELAY, &mut got) {
                Ok(_) => {
                    // SAFETY: the kernel hands back one of our URBs, each the first field of a
                    // boxed UrbBox that stays put until its owner sees it done.
                    unsafe { (*(got as *const UrbBox)).done.store(true, Release) };
                    self.in_flight.lock().unwrap().retain(|&u| u != got as usize);
                    any = true;
                }
                Err(e) if e.raw_os_error() == Some(libc::EAGAIN) => return Ok(any),
                Err(e) => return Err(io::Error::other(format!("USB reap: {e}"))),
            }
        }
    }

    /// Waits up to `ms` for a URB to be reapable (usbfs reports that as writable).
    fn wait_reapable(&self, ms: libc::c_int) {
        let mut p = libc::pollfd {
            fd: self.file.as_raw_fd(),
            events: libc::POLLOUT,
            revents: 0,
        };
        // SAFETY: one pollfd, alive for the call.
        unsafe { libc::poll(&mut p, 1, ms) };
    }

    /// Stops a waiting read (so the reading thread can end).
    pub fn abort_in(&self) {
        self.aborted.store(true, Relaxed);
        for &u in self.in_flight.lock().unwrap().iter() {
            // SAFETY: a URB the reader submitted and still owns; discarding one that already
            // finished just fails.
            let _ = unsafe { libc::ioctl(self.file.as_raw_fd(), USBDEVFS_DISCARDURB as _, u as *mut Urb) };
        }
    }

    /// A reader that keeps `count` bulk IN transfers of `size` bytes in flight.
    pub fn reader(&self, count: usize, size: usize) -> io::Result<Reader<'_>> {
        self.aborted.store(false, Relaxed);
        let mut r = Reader {
            usb: self,
            slots: (0..count)
                .map(|_| Slot {
                    urb: UrbBox::new(),
                    buf: vec![0u8; size],
                    busy: false,
                })
                .collect(),
            next: 0,
        };
        for i in 0..count {
            r.submit(i)?;
        }
        Ok(r)
    }
}

impl Drop for Usb {
    fn drop(&mut self) {
        // Buffers can be freed only once the kernel has handed every URB back.
        let _ = self.flush_out();
        let mut n: libc::c_uint = self.interface.into();
        let _ = ioctl(self.file.as_raw_fd(), USBDEVFS_RELEASEINTERFACE, &mut n);
    }
}

/// /dev/bus/usb/BBB/DDD of the first device with this ID, from sysfs.
fn find(id: UsbId) -> Option<String> {
    let hex = |p: &std::path::Path, f: &str| -> Option<u16> { u16::from_str_radix(std::fs::read_to_string(p.join(f)).ok()?.trim(), 16).ok() };
    let num = |p: &std::path::Path, f: &str| -> Option<u32> { std::fs::read_to_string(p.join(f)).ok()?.trim().parse().ok() };
    for e in std::fs::read_dir("/sys/bus/usb/devices").ok()?.flatten() {
        let p = e.path();
        if hex(&p, "idVendor") == Some(id.vid) && hex(&p, "idProduct") == Some(id.pid) {
            return Some(format!("/dev/bus/usb/{:03}/{:03}", num(&p, "busnum")?, num(&p, "devnum")?));
        }
    }
    None
}

struct Slot {
    /// Boxed so the kernel's pointer to it stays valid while the URB is in flight.
    urb: Box<UrbBox>,
    buf: Vec<u8>,
    busy: bool,
}

/// A bulk OUT transfer of [Usb::bulk_write_queued].
struct OutSlot {
    urb: Box<UrbBox>,
    buf: Vec<u8>,
    busy: bool,
}

struct Writer {
    slots: Vec<OutSlot>,
    next: usize,
}

// SAFETY: the raw pointers in a Writer's URBs point at its own buffers, which it owns; the Writer
// is used only under Usb::out's lock.
unsafe impl Send for Writer {}

/// Bulk IN reads that finish in the order they were submitted.
pub struct Reader<'a> {
    usb: &'a Usb,
    slots: Vec<Slot>,
    next: usize,
}

impl Reader<'_> {
    fn submit(&mut self, i: usize) -> io::Result<()> {
        if self.usb.aborted.load(Relaxed) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "bulk IN: aborted"));
        }
        let s = &mut self.slots[i];
        s.urb.done.store(false, Relaxed);
        s.urb.urb = Urb {
            kind: USBDEVFS_URB_TYPE_BULK,
            endpoint: self.usb.bulk_in,
            status: 0,
            flags: 0,
            buffer: s.buf.as_mut_ptr() as *mut libc::c_void,
            buffer_length: s.buf.len() as libc::c_int,
            actual_length: 0,
            start_frame: 0,
            number_of_packets: 0,
            error_count: 0,
            signr: 0,
            usercontext: i as *mut libc::c_void,
        };
        let ptr: *mut Urb = &mut s.urb.urb;
        // Listed before it can be reaped, so a reap by another thread finds it to take off.
        self.usb.in_flight.lock().unwrap().push(ptr as usize);
        if let Err(e) = ioctl(self.usb.file.as_raw_fd(), USBDEVFS_SUBMITURB, ptr) {
            self.usb.in_flight.lock().unwrap().retain(|&u| u != ptr as usize);
            return Err(io::Error::other(format!("bulk IN: {e}")));
        }
        s.busy = true;
        Ok(())
    }

    /// Whether slot `i`'s transfer has finished (reaped by us or by the writer).
    fn done(&mut self, i: usize) -> bool {
        let s = &mut self.slots[i];
        if s.busy && s.urb.done.load(Acquire) {
            s.busy = false;
        }
        !s.busy
    }

    /// Waits for the next transfer, hands its bytes to `f`, and submits it again.
    pub fn next<R>(&mut self, f: impl FnOnce(&[u8]) -> R) -> io::Result<R> {
        while !self.ready(Duration::from_secs(1))? {}
        self.deliver(f)
    }

    /// As [Reader::next], but None if no transfer finishes within `timeout` (it stays in flight).
    pub fn next_timeout<R>(&mut self, timeout: Duration, f: impl FnOnce(&[u8]) -> R) -> io::Result<Option<R>> {
        if self.ready(timeout)? { self.deliver(f).map(Some) } else { Ok(None) }
    }

    /// Waits up to `timeout` for the next transfer in order to finish.
    fn ready(&mut self, timeout: Duration) -> io::Result<bool> {
        let i = self.next;
        let end = Instant::now() + timeout;
        while !self.done(i) {
            if self.usb.aborted.load(Relaxed) {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "bulk IN: aborted"));
            }
            if self.usb.reap_all()? {
                continue;
            }
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(false);
            }
            // Short polls so abort_in is noticed, and shorter while the writer reaps too.
            let cap = if self.usb.out_busy.load(Relaxed) > 0 { 1 } else { 100 };
            self.usb.wait_reapable(left.as_millis().clamp(1, cap) as libc::c_int);
        }
        Ok(true)
    }

    /// Hands the finished next transfer to `f` and submits it again.
    fn deliver<R>(&mut self, f: impl FnOnce(&[u8]) -> R) -> io::Result<R> {
        let i = self.next;
        let s = &self.slots[i];
        if s.urb.urb.status != 0 {
            let e = io::Error::from_raw_os_error(-s.urb.urb.status);
            return Err(io::Error::other(format!("bulk IN: {e}")));
        }
        let r = f(&s.buf[..s.urb.urb.actual_length.max(0) as usize]);
        self.submit(i)?;
        self.next = (i + 1) % self.slots.len();
        Ok(r)
    }
}

impl Drop for Reader<'_> {
    fn drop(&mut self) {
        let fd = self.usb.file.as_raw_fd();
        for s in &mut self.slots {
            if s.busy && !s.urb.done.load(Acquire) {
                // SAFETY: our URB, still in flight.
                let _ = unsafe { libc::ioctl(fd, USBDEVFS_DISCARDURB as _, &raw mut s.urb.urb) };
            }
        }
        // Buffers can be freed only once the kernel has handed every URB back.
        let end = Instant::now() + Duration::from_secs(1);
        while (0..self.slots.len()).any(|i| !self.done(i)) && Instant::now() < end {
            if !matches!(self.usb.reap_all(), Ok(true)) {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        self.usb.in_flight.lock().unwrap().clear();
    }
}

#[cfg(all(test, target_pointer_width = "64"))]
mod tests {
    use super::*;

    #[test]
    fn finds_the_wifi_interface_next_to_bluetooth() {
        let interface = |number, alt, class: [u8; 3]| [vec![9, 4, number, alt, 2], class.to_vec(), vec![0]].concat();
        let bulk = |ep, size: u16| [vec![7, 5, ep, 2], size.to_le_bytes().to_vec(), vec![0]].concat();
        let interrupt = vec![7, 5, 0x85, 3, 64, 0, 1];
        let configuration = vec![9, 2, 0, 0, 3, 1, 0, 0x80, 250];
        let wifi = [
            interface(2, 0, [0xff; 3]),
            bulk(0x84, 512),
            bulk(0x05, 512),
            interrupt.clone(),
            bulk(0x06, 512),
        ]
        .concat();
        let bluetooth = [
            interface(0, 0, [0xe0, 1, 1]),
            bulk(0x82, 512),
            bulk(0x02, 512),
            interface(1, 1, [0xe0, 1, 1]),
        ]
        .concat();
        let expect = Interface {
            number: 2,
            ins: vec![(0x84, 512)],
            outs: vec![(0x05, 512), (0x06, 512)],
        };
        let alone = [configuration.clone(), wifi.clone()].concat();
        assert_eq!(Interface::find(&alone), expect);
        // Another setting of it, another interface and another configuration change nothing.
        let more = [
            &configuration[..],
            &bluetooth,
            &wifi,
            &interface(2, 1, [0xff; 3]),
            &bulk(0x87, 64),
            &alone,
        ]
        .concat();
        assert_eq!(Interface::find(&more), expect);
        // Cut short or senseless: no endpoints, and an end.
        assert_eq!(Interface::find(&[configuration, vec![0, 5, 0x81]].concat()).ins, []);
        assert_eq!(Interface::find(&more[..more.len() - 3]), expect);
    }

    #[test]
    fn ioctl_numbers_match_linux_headers() {
        // From linux/usbdevice_fs.h on a 64-bit build.
        assert_eq!(USBDEVFS_CONTROL, 0xc018_5500);
        assert_eq!(USBDEVFS_BULK, 0xc018_5502);
        assert_eq!(USBDEVFS_SUBMITURB, 0x8038_550a);
        assert_eq!(USBDEVFS_DISCARDURB, 0x0000_550b);
        assert_eq!(USBDEVFS_REAPURBNDELAY, 0x4008_550d);
        assert_eq!(USBDEVFS_CLAIMINTERFACE, 0x8004_550f);
        assert_eq!(USBDEVFS_RELEASEINTERFACE, 0x8004_5510);
        assert_eq!(USBDEVFS_DISCONNECT_CLAIM, 0x8108_551b);
        assert_eq!((size_of::<Urb>(), size_of::<CtrlTransfer>(), size_of::<BulkTransfer>()), (56, 24, 24));
    }
}
