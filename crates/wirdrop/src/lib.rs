//! The engine: AirDrop over a USB Wi-Fi adapter.
//!
//! Its parts, from the bottom up:
//!
//! - [usbfwd]: a Realtek USB adapter (the RTL8812BU of a TP-Link Archer T3U Nano), driven by the
//!   child process usbfwd without a kernel driver. The hardware sends ACKs and Block Acks, and
//!   frames travel over loopback UDP ([air]).
//! - [link]: owly-awdl's AWDL node, on its own thread, joins that radio to a TCP/IP stack in this
//!   process ([usernet]), so nothing needs root.
//! - [airdrop]: owly-airdrop's receiver and sender on that stack. [identity] holds our TLS
//!   identity.
//!
//! An app that receives:
//!
//! ~~~no_run
//! # async fn run() -> std::io::Result<()> {
//! use wirdrop::{airdrop, Identity, Link, LinkConfig, Profile, State};
//! let state = State::open("state")?;
//! let identity = Identity::load(None, state.dir())?;
//! let config = LinkConfig::new("My phone", state.awdl_mac()?, "usbfwd");
//! let link = tokio::task::spawn_blocking(move || Link::start(config)).await??;
//! let profile = Profile::new("My phone", state.service_id()?);
//! let (_receiving, mut events) = airdrop::receive(link.interface(), &identity, &profile, "received").await?;
//! while let Some(event) = events.recv().await {
//!     if let airdrop::ReceiverEvent::Request(request) = event {
//!         request.accept();
//!     }
//! }
//! # Ok(()) }
//! ~~~
pub mod air;
pub mod airdrop;
pub mod config;
#[cfg(any(target_os = "linux", target_os = "android"))]
pub mod handoff;
pub mod identity;
pub mod known;
pub mod link;
pub mod usbfwd;
pub mod usernet;

pub use airdrop::{Discovered, Discovery, Profile, Receiving, Seat, SendHandle, Target};
pub use config::{Tuning, VhtMaxMpdu};
pub use identity::{Account, Identity, State};
pub use link::{Interface, Link, LinkConfig};
pub use usbfwd::UsbfwdOptions;

pub use owly_airdrop;
pub use owly_awdl;
pub use owly_awdl::PeerInfo;

/// Installs ring as rustls's crypto provider, unless the app installed one.
pub fn init_tls() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}
