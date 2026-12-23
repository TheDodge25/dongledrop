//! Where the driver's sockets live: the host's, through tokio, or (feature `usernet`) a TCP/IP
//! stack inside the process, for a host that can't make a network interface, such as an Android
//! app without a VPN. The types here wrap either and offer what the driver uses.

use std::fmt;
use std::io;
use std::net::{SocketAddr, SocketAddrV6};
use std::pin::Pin;
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

/// The network the driver's sockets are made on.
#[derive(Clone, Default)]
pub enum Net {
    /// The host's sockets, on a real interface named by the scope ID.
    #[default]
    Os,
    /// A TCP/IP stack in this process. Its one interface is the link, so scope IDs are ignored.
    #[cfg(feature = "usernet")]
    User(std::sync::Arc<tokio_smoltcp::Net>),
}

impl fmt::Debug for Net {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Net::Os => f.write_str("Net::Os"),
            #[cfg(feature = "usernet")]
            Net::User(_) => f.write_str("Net::User"),
        }
    }
}

/// The address without its scope: the in-process stack has one interface.
#[cfg(feature = "usernet")]
fn unscoped(addr: SocketAddrV6) -> SocketAddr {
    SocketAddr::V6(SocketAddrV6::new(*addr.ip(), addr.port(), addr.flowinfo(), 0))
}

impl Net {
    pub async fn tcp_bind(&self, addr: SocketAddrV6) -> io::Result<TcpListener> {
        match self {
            Net::Os => Ok(TcpListener::Os(tokio::net::TcpListener::bind(addr).await?)),
            #[cfg(feature = "usernet")]
            Net::User(net) => Ok(TcpListener::User(net.tcp_bind(unscoped(addr)).await?)),
        }
    }

    pub async fn tcp_connect(&self, addr: SocketAddrV6) -> io::Result<TcpStream> {
        match self {
            Net::Os => Ok(TcpStream::Os(tokio::net::TcpStream::connect(addr).await?)),
            #[cfg(feature = "usernet")]
            Net::User(net) => Ok(TcpStream::User(net.tcp_connect(unscoped(addr)).await?)),
        }
    }
}

pub enum TcpListener {
    Os(tokio::net::TcpListener),
    #[cfg(feature = "usernet")]
    User(tokio_smoltcp::TcpListener),
}

impl TcpListener {
    pub async fn accept(&mut self) -> io::Result<(TcpStream, SocketAddr)> {
        match self {
            TcpListener::Os(l) => l.accept().await.map(|(s, a)| (TcpStream::Os(s), a)),
            #[cfg(feature = "usernet")]
            TcpListener::User(l) => l.accept().await.map(|(s, a)| (TcpStream::User(s), a)),
        }
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        match self {
            TcpListener::Os(l) => l.local_addr(),
            #[cfg(feature = "usernet")]
            TcpListener::User(l) => l.local_addr(),
        }
    }
}

pub enum TcpStream {
    Os(tokio::net::TcpStream),
    #[cfg(feature = "usernet")]
    User(tokio_smoltcp::TcpStream),
}

impl TcpStream {
    pub fn set_nodelay(&self, nodelay: bool) -> io::Result<()> {
        match self {
            TcpStream::Os(s) => s.set_nodelay(nodelay),
            #[cfg(feature = "usernet")]
            TcpStream::User(s) => s.set_nodelay(nodelay),
        }
    }

    /// Octets written that the peer hasn't acknowledged yet. The host's sockets don't say, and
    /// hold far less than the in-process stack's: 0.
    pub fn unacknowledged(&self) -> u64 {
        match self {
            TcpStream::Os(_) => 0,
            #[cfg(feature = "usernet")]
            TcpStream::User(s) => s.send_queue() as u64,
        }
    }
}

macro_rules! each {
    ($self:ident, $s:ident => $e:expr) => {
        match $self.get_mut() {
            TcpStream::Os($s) => $e,
            #[cfg(feature = "usernet")]
            TcpStream::User($s) => $e,
        }
    };
}

impl AsyncRead for TcpStream {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        each!(self, s => Pin::new(s).poll_read(cx, buf))
    }
}

impl AsyncWrite for TcpStream {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        each!(self, s => Pin::new(s).poll_write(cx, buf))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        each!(self, s => Pin::new(s).poll_flush(cx))
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        each!(self, s => Pin::new(s).poll_shutdown(cx))
    }
}

#[cfg(feature = "mdns")]
pub use udp::UdpSocket;

#[cfg(feature = "mdns")]
mod udp {
    use std::io;
    use std::net::{Ipv6Addr, SocketAddr, SocketAddrV6};

    use socket2::{Domain, Protocol, Socket, Type};

    use super::Net;

    /// An mDNS socket: bound to the mDNS port, in the group, hop limit 255, on one link.
    pub enum UdpSocket {
        Os(tokio::net::UdpSocket),
        #[cfg(feature = "usernet")]
        User(tokio_smoltcp::UdpSocket),
    }

    impl Net {
        /// A UDP socket on `port` of every address, joined to `group` on the interface with
        /// `scope_id`, that sends to it with hop limit 255 and doesn't hear itself.
        pub async fn multicast_socket(&self, port: u16, group: Ipv6Addr, scope_id: u32) -> io::Result<UdpSocket> {
            match self {
                Net::Os => {
                    let socket = Socket::new(Domain::IPV6, Type::DGRAM, Some(Protocol::UDP))?;
                    socket.set_only_v6(true)?;
                    socket.set_reuse_address(true)?;
                    #[cfg(all(unix, not(target_os = "solaris"), not(target_os = "illumos")))]
                    socket.set_reuse_port(true)?;
                    socket.bind(&SocketAddr::from((Ipv6Addr::UNSPECIFIED, port)).into())?;
                    socket.join_multicast_v6(&group, scope_id)?;
                    socket.set_multicast_if_v6(scope_id)?;
                    socket.set_multicast_hops_v6(255)?;
                    socket.set_multicast_loop_v6(false)?;
                    socket.set_nonblocking(true)?;
                    Ok(UdpSocket::Os(tokio::net::UdpSocket::from_std(socket.into())?))
                }
                #[cfg(feature = "usernet")]
                Net::User(net) => {
                    net.join_multicast_group(group.into())?;
                    let socket = net.udp_bind(SocketAddr::from((Ipv6Addr::UNSPECIFIED, port))).await?;
                    socket.set_hop_limit(Some(255));
                    Ok(UdpSocket::User(socket))
                }
            }
        }
    }

    impl UdpSocket {
        pub async fn send_to(&self, buf: &[u8], to: SocketAddrV6) -> io::Result<usize> {
            match self {
                UdpSocket::Os(s) => s.send_to(buf, to).await,
                #[cfg(feature = "usernet")]
                UdpSocket::User(s) => s.send_to(buf, super::unscoped(to)).await,
            }
        }

        pub async fn recv_from(&self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
            match self {
                UdpSocket::Os(s) => s.recv_from(buf).await,
                #[cfg(feature = "usernet")]
                UdpSocket::User(s) => s.recv_from(buf).await,
            }
        }
    }
}
