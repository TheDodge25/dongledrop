//! Files an Android app hands us already open, so that it needn't copy what its user picked into
//! its own storage first (2.3 GB took 10 s, with nothing on screen) and we needn't open it by
//! path, which the media store may not allow us.
//!
//! The app listens on a Unix socket in the abstract namespace, under a name it makes up for
//! each run and passes us. We connect and it sends one message: `WDF1`, the number of files
//! (u32, big-endian), and each file's name (a u32 length, then UTF-8), with the files' descriptors
//! attached (SCM_RIGHTS) in the same order. Each end checks that the other runs as its own user.
use std::fs::File;
use std::io;
use std::os::fd::{FromRawFd, RawFd};
use std::os::unix::net::{SocketAddr, UnixStream};
use std::sync::Arc;
use std::time::Duration;

#[cfg(target_os = "android")]
use std::os::android::net::SocketAddrExt;
#[cfg(target_os = "linux")]
use std::os::linux::net::SocketAddrExt;

const MAGIC: &[u8; 4] = b"WDF1";
/// Files in one handoff (one SCM_RIGHTS message holds at most 253 descriptors).
pub const MAX_FILES: usize = 200;
/// How long the app has to send them once we've connected.
const WAIT: Duration = Duration::from_secs(10);

/// Takes the files the app offers on the abstract socket `name`: each one's name, and the file.
pub fn receive_files(name: &str) -> io::Result<Vec<(String, Arc<File>)>> {
    let stream = UnixStream::connect_addr(&SocketAddr::from_abstract_name(name.as_bytes())?)?;
    let uid = peer_uid(&stream)?;
    // SAFETY: getuid can't fail.
    if uid != unsafe { libc::getuid() } {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("the file socket belongs to user {uid}"),
        ));
    }
    stream.set_read_timeout(Some(WAIT))?;
    let (data, fds) = receive(&stream)?;
    // Owned at once, so they're closed whatever happens below.
    // SAFETY: the kernel gave us these descriptors, and nothing else owns them.
    let files: Vec<File> = fds.into_iter().map(|fd| unsafe { File::from_raw_fd(fd) }).collect();
    let names = parse(&data)?;
    if names.len() != files.len() {
        return Err(bad(format!("{} names but {} files", names.len(), files.len())));
    }
    Ok(names.into_iter().zip(files.into_iter().map(Arc::new)).collect())
}

/// Reads until the message is complete or the app closes its end, collecting the descriptors.
fn receive(stream: &UnixStream) -> io::Result<(Vec<u8>, Vec<RawFd>)> {
    use std::os::fd::AsRawFd;
    let mut data = Vec::new();
    let mut fds = Vec::new();
    let mut buf = vec![0u8; 64 << 10];
    let space = unsafe { libc::CMSG_SPACE((MAX_FILES * size_of::<RawFd>()) as u32) } as usize;
    let mut control = vec![0u8; space];
    loop {
        let mut iov = libc::iovec {
            iov_base: buf.as_mut_ptr().cast(),
            iov_len: buf.len(),
        };
        // SAFETY: zeroed is a valid msghdr; the pointers set below outlive the call.
        let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = control.as_mut_ptr().cast();
        msg.msg_controllen = control.len() as _;
        // SAFETY: msg describes buffers we own.
        let n = unsafe { libc::recvmsg(stream.as_raw_fd(), &mut msg, libc::MSG_CMSG_CLOEXEC) };
        if n < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            close_all(&fds);
            return Err(e);
        }
        // SAFETY: walking the control messages recvmsg filled in, as CMSG_* allow.
        unsafe {
            let mut c = libc::CMSG_FIRSTHDR(&msg);
            while !c.is_null() {
                if (*c).cmsg_level == libc::SOL_SOCKET && (*c).cmsg_type == libc::SCM_RIGHTS {
                    let len = (*c).cmsg_len as usize - libc::CMSG_LEN(0) as usize;
                    let p = libc::CMSG_DATA(c).cast::<RawFd>();
                    for k in 0..len / size_of::<RawFd>() {
                        fds.push(p.add(k).read_unaligned());
                    }
                }
                c = libc::CMSG_NXTHDR(&msg, c);
            }
        }
        if msg.msg_flags & libc::MSG_CTRUNC != 0 {
            close_all(&fds);
            return Err(bad(format!("more than {MAX_FILES} files")));
        }
        data.extend_from_slice(&buf[..n as usize]);
        if n == 0 || complete(&data) {
            return Ok((data, fds));
        }
    }
}

fn close_all(fds: &[RawFd]) {
    for &fd in fds {
        // SAFETY: descriptors we received and own.
        unsafe { libc::close(fd) };
    }
}

/// Whether `data` holds the whole message.
fn complete(data: &[u8]) -> bool {
    parse(data).is_ok()
}

/// The names in a whole message.
fn parse(data: &[u8]) -> io::Result<Vec<String>> {
    let mut at = 0;
    let mut take = |n: usize| -> io::Result<&[u8]> {
        let end = at + n;
        let part = data.get(at..end).ok_or_else(|| bad("the message ended early".into()))?;
        at = end;
        Ok(part)
    };
    if take(4)? != MAGIC {
        return Err(bad("not a file handoff".into()));
    }
    let count = u32::from_be_bytes(take(4)?.try_into().unwrap()) as usize;
    if count == 0 || count > MAX_FILES {
        return Err(bad(format!("{count} files")));
    }
    let mut names = Vec::with_capacity(count);
    for _ in 0..count {
        let len = u32::from_be_bytes(take(4)?.try_into().unwrap()) as usize;
        if len > 4096 {
            return Err(bad(format!("a name of {len} bytes")));
        }
        let name = std::str::from_utf8(take(len)?).map_err(|_| bad("a name isn't UTF-8".into()))?;
        names.push(name.to_string());
    }
    Ok(names)
}

/// The user the process at the other end of `stream` runs as.
fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
    use std::os::fd::AsRawFd;
    // SAFETY: zeroed is a valid ucred, and getsockopt writes at most its size.
    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = size_of::<libc::ucred>() as libc::socklen_t;
    let r = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        )
    };
    if r != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(cred.uid)
}

fn bad(msg: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg)
}

/// The app's end, for tests: sends `files` under `names` to whoever connects to `listener`.
#[cfg(test)]
fn offer(listener: &std::os::unix::net::UnixListener, files: &[(&str, &File)]) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    let (stream, _) = listener.accept()?;
    let mut data = MAGIC.to_vec();
    data.extend((files.len() as u32).to_be_bytes());
    for (name, _) in files {
        data.extend((name.len() as u32).to_be_bytes());
        data.extend(name.as_bytes());
    }
    let fds: Vec<RawFd> = files.iter().map(|(_, f)| f.as_raw_fd()).collect();
    let space = unsafe { libc::CMSG_SPACE((fds.len() * size_of::<RawFd>()) as u32) } as usize;
    let mut control = vec![0u8; space];
    let mut iov = libc::iovec {
        iov_base: data.as_mut_ptr().cast(),
        iov_len: data.len(),
    };
    // SAFETY: as in receive, with one control message of our descriptors.
    unsafe {
        let mut msg: libc::msghdr = std::mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = control.as_mut_ptr().cast();
        msg.msg_controllen = control.len() as _;
        let c = libc::CMSG_FIRSTHDR(&msg);
        (*c).cmsg_level = libc::SOL_SOCKET;
        (*c).cmsg_type = libc::SCM_RIGHTS;
        (*c).cmsg_len = libc::CMSG_LEN((fds.len() * size_of::<RawFd>()) as u32) as _;
        std::ptr::copy_nonoverlapping(fds.as_ptr(), libc::CMSG_DATA(c).cast::<RawFd>(), fds.len());
        if libc::sendmsg(stream.as_raw_fd(), &msg, 0) < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Seek, SeekFrom, Write};
    use std::os::unix::net::UnixListener;

    fn temp(content: &[u8]) -> File {
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("wirdrop-test-handoff-{}-{n}", std::process::id()));
        let mut f = File::options().read(true).write(true).create_new(true).open(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        f.write_all(content).unwrap();
        f
    }

    #[test]
    fn the_files_arrive_open_under_their_names() {
        let name = format!("wirdrop-test-handoff-{}", std::process::id());
        let listener = UnixListener::bind_addr(&SocketAddr::from_abstract_name(name.as_bytes()).unwrap()).unwrap();
        let (a, b) = (temp(b"a video"), temp(b"a photo"));
        // The app's handle is wherever its last read left it: we read from the start anyway.
        (&a).seek(SeekFrom::End(0)).unwrap();
        let app = std::thread::spawn(move || offer(&listener, &[("PXL 1.mp4", &a), ("été.jpg", &b)]));
        let got = receive_files(&name).unwrap();
        app.join().unwrap().unwrap();
        let names: Vec<&str> = got.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["PXL 1.mp4", "été.jpg"]);
        // The same open file as the app's, offset and all: the sender reads at offsets.
        let mut buf = [0u8; 16];
        let n = std::os::unix::fs::FileExt::read_at(&*got[1].1, &mut buf, 0).unwrap();
        assert_eq!(&buf[..n], b"a photo");
        assert_eq!(got[0].1.metadata().unwrap().len(), 7);
    }

    #[test]
    fn a_short_or_strange_message_is_refused() {
        assert!(parse(b"WDF1").is_err());
        assert!(parse(b"WDF2\0\0\0\x01\0\0\0\x01a").is_err());
        assert!(parse(b"WDF1\0\0\0\x01\0\0\0\x05ab").is_err());
        assert!(parse(b"WDF1\0\0\0\0").is_err());
        assert_eq!(parse(b"WDF1\0\0\0\x01\0\0\0\x01a").unwrap(), ["a"]);
    }
}
