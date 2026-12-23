//! The driver over a TCP/IP stack inside the process (driver::net::Net::User): two stacks joined
//! by channels, as an Android app joins its stack to the AWDL node. mDNS finds the receiver, and
//! a file goes across.
#![cfg(all(feature = "usernet", feature = "mdns"))]

use std::io;
use std::net::{Ipv6Addr, SocketAddrV6};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use futures::{Sink, Stream};
use owly_airdrop::driver::mdns::Mdns;
use owly_airdrop::driver::net::Net;
use owly_airdrop::driver::receiver::{Options, Receiver, ReceiverEvent};
use owly_airdrop::driver::sender::{Payload, Sender};
use owly_airdrop::driver::tls;
use owly_airdrop::proto::mdns::{BrowseEvent, RECEIVER_FLAGS, Service};
use owly_airdrop::proto::receiver::Config;
use owly_airdrop::proto::sender as sender_proto;
use tokio::sync::mpsc;
use tokio_smoltcp::smoltcp::iface::Config as IfaceConfig;
use tokio_smoltcp::smoltcp::phy::{DeviceCapabilities, Medium};
use tokio_smoltcp::smoltcp::wire::{HardwareAddress, IpCidr};
use tokio_smoltcp::{BufferSize, NetConfig};

/// One end of a wire: packets in from the other end, packets out to it.
struct End {
    rx: mpsc::Receiver<Vec<u8>>,
    tx: mpsc::Sender<Vec<u8>>,
    caps: DeviceCapabilities,
    /// Drops one packet in this many it sends (0: none), as the air loses frames.
    lose_every: u32,
    sent: u32,
}

impl Stream for End {
    type Item = io::Result<Vec<u8>>;
    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.rx.poll_recv(cx).map(|p| p.map(Ok))
    }
}

impl Sink<Vec<u8>> for End {
    type Error = io::Error;
    fn poll_ready(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
    fn start_send(mut self: Pin<&mut Self>, p: Vec<u8>) -> io::Result<()> {
        self.sent = self.sent.wrapping_add(1);
        if self.lose_every != 0 && self.sent % self.lose_every == 0 {
            return Ok(());
        }
        // A full wire drops, as the air does.
        let _ = self.tx.try_send(p);
        Ok(())
    }
    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
    fn poll_close(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

impl tokio_smoltcp::device::AsyncDevice for End {
    fn capabilities(&self) -> &DeviceCapabilities {
        &self.caps
    }
}

fn stack(end: End, addr: Ipv6Addr) -> Net {
    let mut cfg = NetConfig::new(IfaceConfig::new(HardwareAddress::Ip), IpCidr::new(addr.into(), 64), vec![]);
    cfg.buffer_size = BufferSize {
        tcp_rx_size: 1 << 20,
        tcp_tx_size: 1 << 20,
        udp_rx_size: 64 << 10,
        udp_tx_size: 64 << 10,
        ..BufferSize::default()
    };
    Net::User(Arc::new(tokio_smoltcp::Net::new(end, cfg)))
}

fn wire(lose_every: u32) -> (End, End) {
    let mut caps = DeviceCapabilities::default();
    caps.medium = Medium::Ip;
    caps.max_transmission_unit = 1450;
    let (a_tx, b_rx) = mpsc::channel(4096);
    let (b_tx, a_rx) = mpsc::channel(4096);
    (
        End { rx: a_rx, tx: a_tx, caps: caps.clone(), lose_every, sent: 0 },
        End { rx: b_rx, tx: b_tx, caps, lose_every, sent: 0 },
    )
}

const A: Ipv6Addr = Ipv6Addr::new(0xfe80, 0, 0, 0, 0x0011, 0x22ff, 0xfe33, 0x4455);
const B: Ipv6Addr = Ipv6Addr::new(0xfe80, 0, 0, 0, 0x0066, 0x77ff, 0xfe88, 0x99aa);
const PORT: u16 = 8770;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mdns_finds_the_receiver_and_a_file_goes_across() {
    across(0).await;
}

/// One packet in 50 lost each way: TCP's retransmission carries the file through.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_file_goes_across_a_lossy_link() {
    across(50).await;
}

async fn across(lose_every: u32) {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let (a, b) = wire(lose_every);
    let (net_a, net_b) = (stack(a, A), stack(b, B));

    // mDNS: B registers, A browses and finds it at B's address.
    let service = Service {
        instance: "0123456789ab".into(),
        host: "owly-b".into(),
        port: PORT,
        addr: B,
        flags: RECEIVER_FLAGS,
    };
    let _registration = Mdns::new(0).with_net(net_b.clone()).register(service).await.unwrap();
    let mut browse = Mdns::new(0).with_net(net_a.clone()).browse().await.unwrap();
    let event = tokio::time::timeout(Duration::from_secs(10), browse.events.recv()).await.unwrap().unwrap();
    let BrowseEvent::Found(found) = event else { panic!("{event:?}") };
    assert_eq!((found.addr, found.port), (B, PORT));

    // AirDrop: B receives, A sends a 20 MB file.
    let dir = tempfile::tempdir().unwrap();
    let identity = tls::Identity::generate().unwrap();
    let (receiver, mut events) = Receiver::bind_on(
        &net_b,
        SocketAddrV6::new(B, PORT, 0, 0),
        &identity,
        Options::new(Config::new("B"), dir.path().join("in")),
    )
    .await
    .unwrap();
    tokio::spawn(receiver.run());
    let data: Vec<u8> = (0..20_000_000u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8).collect();
    let src = dir.path().join("photo.bin");
    std::fs::write(&src, &data).unwrap();
    let sender = Sender::new(sender_proto::Config::new("A", "486ac2a94ac6")).unwrap().with_net(net_a.clone());
    let start = Instant::now();
    let send = tokio::spawn(async move {
        sender
            .send(SocketAddrV6::new(B, PORT, 0, 0), &Payload::Files(vec![src]), RECEIVER_FLAGS, None)
            .await
    });
    let saved = tokio::time::timeout(Duration::from_secs(60), async {
        while let Some(event) = events.recv().await {
            match event {
                ReceiverEvent::Request(request) => request.accept(),
                ReceiverEvent::Received { paths, .. } => return paths,
                _ => {}
            }
        }
        panic!("receiver stopped");
    })
    .await
    .unwrap();
    let outcome = send.await.unwrap().unwrap();
    let secs = start.elapsed().as_secs_f64();
    eprintln!("lose 1/{lose_every}: 20 MB in {secs:.2} s ({:.1} MB/s): {outcome:?}", 20.0 / secs);
    assert_eq!(saved.len(), 1);
    assert_eq!(std::fs::read(&saved[0]).unwrap(), data);
}
