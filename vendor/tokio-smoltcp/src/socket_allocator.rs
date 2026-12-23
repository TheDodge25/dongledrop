use parking_lot::Mutex;
use smoltcp::{
    iface::{SocketHandle as InnerSocketHandle, SocketSet},
    socket::{raw, tcp, udp},
    wire::{IpProtocol, IpVersion},
};
use std::{
    ops::{Deref, DerefMut},
    sync::Arc,
    time::{Duration, Instant},
};

/// TCP sockets dropped while still open: closed, and kept until their data and FIN are through,
/// as an OS keeps a closed socket's unsent data going (WirDrop).
type Lingering = Arc<Mutex<Vec<(InnerSocketHandle, Instant)>>>;

/// How long a dropped socket may linger before it's aborted.
const LINGER: Duration = Duration::from_secs(30);

/// `BufferSize` is used to configure the size of the socket buffer.
#[derive(Debug, Clone, Copy)]
pub struct BufferSize {
    pub tcp_rx_size: usize,
    pub tcp_tx_size: usize,
    pub udp_rx_size: usize,
    pub udp_tx_size: usize,
    pub udp_rx_meta_size: usize,
    pub udp_tx_meta_size: usize,
    pub raw_rx_size: usize,
    pub raw_tx_size: usize,
    pub raw_rx_meta_size: usize,
    pub raw_tx_meta_size: usize,
}

impl Default for BufferSize {
    fn default() -> Self {
        BufferSize {
            tcp_rx_size: 8192,
            tcp_tx_size: 8192,
            udp_rx_size: 8192,
            udp_tx_size: 8192,
            udp_rx_meta_size: 32,
            udp_tx_meta_size: 32,
            raw_rx_size: 8192,
            raw_tx_size: 8192,
            raw_rx_meta_size: 32,
            raw_tx_meta_size: 32,
        }
    }
}

type SharedSocketSet = Arc<Mutex<SocketSet<'static>>>;

#[derive(Clone)]
pub struct SocketAlloctor {
    sockets: SharedSocketSet,
    buffer_size: BufferSize,
    tcp_resends_overtake: bool,
    lingering: Lingering,
}

impl SocketAlloctor {
    pub(crate) fn new(buffer_size: BufferSize, tcp_resends_overtake: bool) -> SocketAlloctor {
        let sockets = Arc::new(Mutex::new(SocketSet::new(Vec::new())));
        SocketAlloctor {
            sockets,
            buffer_size,
            tcp_resends_overtake,
            lingering: Arc::default(),
        }
    }
    /// Removes lingering sockets that are done (closed, or both FINs through), or have lingered
    /// too long. The reactor calls this after each poll, holding the socket set.
    pub(crate) fn reap(&self, set: &mut SocketSet<'static>) {
        let mut lingering = self.lingering.lock();
        if lingering.is_empty() {
            return;
        }
        let now = Instant::now();
        lingering.retain(|&(handle, since)| {
            let tcp = set.get_mut::<tcp::Socket>(handle);
            let done = matches!(tcp.state(), tcp::State::Closed | tcp::State::TimeWait);
            if done || now.duration_since(since) > LINGER {
                tcp.abort();
                set.remove(handle);
                false
            } else {
                true
            }
        });
    }
    pub(crate) fn sockets(&self) -> &SharedSocketSet {
        &self.sockets
    }
    pub fn new_tcp_socket(&self) -> SocketHandle {
        let mut set = self.sockets.lock();
        let handle = set.add(self.alloc_tcp_socket());
        SocketHandle::new(handle, self.sockets.clone(), Some(self.lingering.clone()))
    }
    pub fn new_udp_socket(&self) -> SocketHandle {
        let mut set = self.sockets.lock();
        let handle = set.add(self.alloc_udp_socket());
        SocketHandle::new(handle, self.sockets.clone(), None)
    }
    pub fn new_raw_socket(&self, ip_version: IpVersion, ip_protocol: IpProtocol) -> SocketHandle {
        let mut set = self.sockets.lock();
        let handle = set.add(self.alloc_raw_socket(ip_version, ip_protocol));
        SocketHandle::new(handle, self.sockets.clone(), None)
    }
    fn alloc_tcp_socket(&self) -> tcp::Socket<'static> {
        let rx_buffer = tcp::SocketBuffer::new(vec![0; self.buffer_size.tcp_rx_size]);
        let tx_buffer = tcp::SocketBuffer::new(vec![0; self.buffer_size.tcp_tx_size]);
        let mut socket = tcp::Socket::new(rx_buffer, tx_buffer);
        socket.set_resends_overtake(self.tcp_resends_overtake);
        socket
    }
    fn alloc_udp_socket(&self) -> udp::Socket<'static> {
        let rx_buffer = udp::PacketBuffer::new(
            vec![udp::PacketMetadata::EMPTY; self.buffer_size.udp_rx_meta_size],
            vec![0; self.buffer_size.udp_rx_size],
        );
        let tx_buffer = udp::PacketBuffer::new(
            vec![udp::PacketMetadata::EMPTY; self.buffer_size.udp_tx_meta_size],
            vec![0; self.buffer_size.udp_tx_size],
        );
        udp::Socket::new(rx_buffer, tx_buffer)
    }
    fn alloc_raw_socket(
        &self,
        ip_version: IpVersion,
        ip_protocol: IpProtocol,
    ) -> raw::Socket<'static> {
        let rx_buffer = raw::PacketBuffer::new(
            vec![raw::PacketMetadata::EMPTY; self.buffer_size.raw_rx_meta_size],
            vec![0; self.buffer_size.raw_rx_size],
        );
        let tx_buffer = raw::PacketBuffer::new(
            vec![raw::PacketMetadata::EMPTY; self.buffer_size.raw_tx_meta_size],
            vec![0; self.buffer_size.raw_tx_size],
        );
        raw::Socket::new(Some(ip_version), Some(ip_protocol), rx_buffer, tx_buffer)
    }
}

/// A socket in the set; the third field, for TCP, is where a dropped open socket lingers.
pub struct SocketHandle(InnerSocketHandle, SharedSocketSet, Option<Lingering>);

impl SocketHandle {
    fn new(inner: InnerSocketHandle, set: SharedSocketSet, lingering: Option<Lingering>) -> SocketHandle {
        SocketHandle(inner, set, lingering)
    }
}

impl Drop for SocketHandle {
    fn drop(&mut self) {
        let mut set = self.1.lock();
        if let Some(lingering) = &self.2 {
            let tcp = set.get_mut::<tcp::Socket>(self.0);
            if !matches!(tcp.state(), tcp::State::Closed | tcp::State::Listen | tcp::State::TimeWait) {
                // Send what's queued, then FIN; the reactor removes it when that's through.
                tcp.close();
                lingering.lock().push((self.0, Instant::now()));
                return;
            }
        }
        set.remove(self.0);
    }
}

impl Deref for SocketHandle {
    type Target = InnerSocketHandle;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for SocketHandle {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}
