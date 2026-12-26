//! AirDrop over the link, with owly-airdrop's tokio driver: receiving (a TLS server and an mDNS
//! responder) and sending (finding receivers by mDNS and by knocking, then /Discover, /Ask and
//! /Upload).
//!
//! A device with several Apple IDs has a receiver for each ([receive_as]), with its own mDNS
//! service, port and certificate on the one link. Only one of them answers a given sender, so that
//! phone sees this device once, as one of the account it belongs to. When sending, the account the
//! receiver knows is picked ([Discovery::start_as]).
use std::collections::{HashMap, HashSet};
use std::io;
use std::net::{Ipv6Addr, SocketAddrV6};
use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use owly_airdrop::driver::mdns::{Browse, Mdns, Registration};
use owly_airdrop::driver::receiver::{Canceller, Options, Receiver};
use owly_airdrop::driver::sender::Sender;
use owly_airdrop::proto::mdns::{BrowseEvent, Burst, RECEIVER_FLAGS, Service};
use owly_airdrop::proto::receiver::Config as ReceiverConfig;
use owly_airdrop::proto::sender::Config as SenderConfig;
use owly_awdl::{MacAddr, PeerInfo};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

pub use owly_airdrop::driver::receiver::{ReceiverEvent, Request};
pub use owly_airdrop::driver::sender::{Event as SendEvent, Payload, Progress};
pub use owly_airdrop::driver::staging::free_space;
pub use owly_airdrop::proto::mdns::Found;
pub use owly_airdrop::proto::messages::{AskFile, AskRequest, Offer};
pub use owly_airdrop::proto::sender::Outcome;

use crate::identity::{Account, Identity};
use crate::link::Interface;

/// The receiver's TCP port. Receivers for other Apple IDs use the ports after it.
pub const PORT: u16 = 8771;

/// How long /Ask waits for the user's answer before it is declined. owly's default (15 s) is too
/// short to see a notification and tap it, and an iPhone that sends waits longer than this.
pub const ASK_TIMEOUT: Duration = Duration::from_secs(60);

/// Free space that receiving leaves on the disk: a file that doesn't fit beside it isn't taken, and
/// one that turns out larger than its sender said ends there.
pub const KEEP_FREE: u64 = 256 << 20;

/// How the mDNS announcement repeats while a receiver runs (owly's MDNS-7). Our records aren't in
/// the AWDL action frames, so a phone that misses the announcement doesn't know we are here, and
/// Apple devices often don't ask again (an iPad that missed the two at the start never listed us).
/// owly-awdl sends multicast only in slots 0 and 10, about 16 ms in every 262 ms, once and without
/// resending. Copies 0.3 s apart fall into different slots.
const ANNOUNCE: Burst = Burst {
    count: 3,
    interval: Duration::from_millis(300),
    pause: Duration::from_secs(3),
};

/// How this device presents itself.
#[derive(Debug, Clone)]
pub struct Profile {
    /// The name phones show.
    pub name: String,
    /// The model name in /Discover and /Ask.
    pub model: String,
    /// The mDNS instance name, which is also the SenderID (see
    /// [crate::identity::State::service_id]).
    pub service_id: String,
    /// The media formats this device opens. A sender sends those as they are.
    pub media: Media,
}

impl Profile {
    pub fn new(name: impl Into<String>, service_id: impl Into<String>) -> Self {
        Profile {
            name: name.into(),
            model: "Android".into(),
            service_id: service_id.into(),
            media: Media::default(),
        }
    }
}

/// Formats the receiver takes as they are. /Discover tells the sender (`ReceiverMediaCapabilities`,
/// owly's DISC-3), which converts anything else to a common format before /Ask: HEIC to JPEG, HEVC
/// to H.264. That took an iPhone 7 14 s for a 74 MB video. So a receiver must not announce a format
/// it can't open.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Media {
    /// HEVC video (Main and Main 10, HDR too).
    pub hevc: bool,
    /// HEIF photos: HEIC and HEIF.
    pub heif: bool,
}

impl Media {
    /// The JSON for /Discover: what an iPhone (iOS 26) sends, without what other devices can't open
    /// (ProRes, Dolby Vision, Live Photos and bundles with edits). CodecSupport goes inside Codecs,
    /// as an iPhone puts it: at the top level, an iPhone takes it that we can't receive HEVC and
    /// converts videos to H.264.
    pub fn capabilities(&self) -> Vec<u8> {
        let mut caps = String::from(r#"{"Version":3"#);
        if self.hevc {
            let level = r#"{"VTMaxDecodeLevel":186,"VTIsHardwareAccelerated":true}"#;
            let hvc1 = format!(r#""VTIsHDRAllowedOnDevice":true,"VTSupportedProfiles":[1,2],"VTPerProfileSupport":{{"1":{level},"2":{level}}}"#);
            caps += &format!(
                r#","Codecs":{{"hvc1":{{"Profiles":{{{hvc1}}}}},"CodecSupport":{{"VTIsHDRAllowedOnDevice":true,"VTCodecSupportDict":{{"hvc1":{{{hvc1}}}}}}}}}"#
            );
        }
        if self.heif {
            caps += r#","ContainerFormats":{"public.heif-standard":{"HeifSubtypes":["public.heic","public.heics","public.heif"]}}"#;
        }
        caps.push('}');
        caps.into_bytes()
    }
}

#[cfg(test)]
mod tests {
    use super::Media;

    fn json(media: Media) -> serde_json::Value {
        serde_json::from_slice(&media.capabilities()).expect("valid JSON")
    }

    #[test]
    fn capabilities_say_only_what_we_open() {
        assert_eq!(json(Media::default()), serde_json::json!({"Version": 3}));
        let all = json(Media { hevc: true, heif: true });
        assert_eq!(all["Codecs"]["hvc1"]["Profiles"]["VTSupportedProfiles"], serde_json::json!([1, 2]));
        assert_eq!(all["Codecs"]["hvc1"]["Profiles"]["VTPerProfileSupport"]["2"]["VTMaxDecodeLevel"], 186);
        assert_eq!(
            all["Codecs"]["CodecSupport"]["VTCodecSupportDict"]["hvc1"]["VTIsHDRAllowedOnDevice"],
            true
        );
        assert_eq!(all["ContainerFormats"]["public.heif-standard"]["HeifSubtypes"][0], "public.heic");
        let video = json(Media { hevc: true, heif: false });
        assert!(video.get("ContainerFormats").is_none() && video.get("Codecs").is_some());
    }
}

/// A running receiver. Dropping it stops receiving and withdraws the mDNS records.
pub struct Receiving {
    task: JoinHandle<()>,
    _mdns: Registration,
    addr: SocketAddrV6,
    canceller: Canceller,
}

impl Receiving {
    pub fn addr(&self) -> SocketAddrV6 {
        self.addr
    }

    /// Stops the transfer of request `id` at once, whether it is still asking or already uploading,
    /// and removes what was written. No more events come for it. false if the request isn't this
    /// receiver's or is over already.
    pub fn cancel(&self, id: u64) -> bool {
        self.canceller.cancel(id)
    }

    pub fn stop(self) {}
}

impl Drop for Receiving {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// This receiver's place among the Apple IDs of this device.
#[derive(Debug, Clone)]
pub struct Seat {
    /// Every Apple ID of this device that has a receiver, by priority, this receiver's included.
    /// Empty if there is only one receiver.
    pub household: Vec<Account>,
    /// Answers senders that belong to none of the accounts, by name. One receiver on a device
    /// should do this.
    pub answers_strangers: bool,
    pub port: u16,
    /// Where request IDs come from. All the device's receivers share it, so that no two requests
    /// have the same ID.
    pub ids: Arc<AtomicU64>,
}

impl Default for Seat {
    fn default() -> Self {
        Seat {
            household: Vec::new(),
            answers_strangers: true,
            port: PORT,
            ids: Arc::new(AtomicU64::new(1)),
        }
    }
}

/// Starts receiving into `destination`. Each /Ask comes as a [ReceiverEvent::Request]: answer it
/// with accept or decline (dropping it declines). Read the events promptly: while the channel is
/// full, requests go unanswered and time out.
pub async fn receive(
    interface: Interface,
    identity: &Identity,
    profile: &Profile,
    destination: impl Into<PathBuf>,
) -> io::Result<(Receiving, mpsc::Receiver<ReceiverEvent>)> {
    receive_as(interface, identity, profile, destination, &Seat::default()).await
}

/// [receive], as one of this device's several Apple IDs (`identity` is that account's, and
/// `profile` has its service ID). Answers its own devices and contacts, and strangers too if `seat`
/// says so.
pub async fn receive_as(
    interface: Interface,
    identity: &Identity,
    profile: &Profile,
    destination: impl Into<PathBuf>,
    seat: &Seat,
) -> io::Result<(Receiving, mpsc::Receiver<ReceiverEvent>)> {
    crate::init_tls();
    let destination = destination.into();
    tokio::fs::create_dir_all(&destination).await?;
    let mut options = Options::new(receiver_config(identity, profile, seat), destination);
    options.ids = seat.ids.clone();
    options.keep_free = KEEP_FREE;
    let (receiver, events) = Receiver::bind_on(&interface.net, interface.socket_addr(seat.port), identity.tls(), options).await?;
    let canceller = receiver.canceller();
    let addr = receiver.local_addr()?;
    let service = Service {
        instance: profile.service_id.clone(),
        host: format!("airdrop-{}", profile.service_id),
        port: addr.port(),
        addr: interface.addr,
        flags: RECEIVER_FLAGS,
    };
    let mdns = Mdns::new(interface.index)
        .with_net(interface.net.clone())
        .with_burst(Some(ANNOUNCE))
        .register(service)
        .await?;
    let task = tokio::spawn(receiver.run());
    tracing::info!("receiving as {} on {addr} (service {})", profile.name, profile.service_id);
    Ok((
        Receiving {
            task,
            _mdns: mdns,
            addr,
            canceller,
        },
        events,
    ))
}

/// The receiver's settings, as the app uses them (the loopback test receives with them too).
pub fn receiver_config(identity: &Identity, profile: &Profile, seat: &Seat) -> ReceiverConfig {
    let mut config = ReceiverConfig::new(profile.name.clone());
    config.model_name = profile.model.clone();
    config.media_capabilities = profile.media.capabilities();
    // iOS may keep the connection open after it has sent the whole archive: receiving ends where
    // the archive does.
    config.allow_dvzip_archive_boundary = true;
    config.ask_timeout = ASK_TIMEOUT;
    // The free space is the limit (KEEP_FREE), not owly's 16 GB.
    config.limits.extract.max_total = u64::MAX;
    // Without an Apple ID, an account that knows nobody: everyone just gets our name.
    config.account = identity.account().cloned().unwrap_or_default();
    config.household = if seat.household.is_empty() {
        vec![config.account.clone()]
    } else {
        seat.household.clone()
    };
    config.answers_strangers = seat.answers_strangers;
    config
}

/// The sender's settings, as the app uses them (the loopback test sends with them too).
pub fn sender_config(profile: &Profile, account: Account) -> SenderConfig {
    let mut config = SenderConfig::new(profile.name.clone(), profile.service_id.clone());
    config.model_name = profile.model.clone();
    config.account = account;
    // owly's 20 s is too short for a person to see the prompt and tap Accept (an iPad's user
    // accepted a 2.3 GB file at 16.9 s): the same minute we give them as a receiver.
    config.ask_timeout = ASK_TIMEOUT;
    config
}

/// A receiver that answered /Discover.
#[derive(Debug, Clone)]
pub struct Target {
    /// The name the phone shows.
    pub name: String,
    pub model: Option<String>,
    /// It sent an Apple ID validation record.
    pub verified: bool,
    pub service: Found,
    pub addr: SocketAddrV6,
    /// Which of Discovery's accounts to send as: the one this device knows best.
    pub via: usize,
}

#[derive(Debug, Clone)]
pub enum Discovered {
    Found(Target),
    /// The mDNS instance name of a receiver that left.
    Lost(String),
}

/// Finds receivers and sends to them. It keeps listening for as long as it lives, so keep it until
/// the transfer ends.
pub struct Discovery {
    events: mpsc::Receiver<Discovered>,
    senders: Arc<[Arc<Sender>]>,
    task: JoinHandle<()>,
    /// All accounts, the first one first. For knocking ([Discovery::knock_peers]).
    accounts: Arc<[Account]>,
    interface: Interface,
    found: mpsc::Sender<Discovered>,
    /// The app's Bluetooth wake advert is up: AWDL peers are knocked on only then.
    waking: watch::Sender<bool>,
    seen: Arc<Mutex<Seen>>,
    knock: Option<JoinHandle<()>>,
}

/// How long to keep asking a receiver that breaks the connection or ignores /Discover: a phone that
/// has just woken up refuses the first few connections.
const PROBE_FOR: Duration = Duration::from_secs(30);

/// Where an Apple receiver that hasn't announced itself takes /Discover (owly's DISC-5).
const APPLE_PORT: u16 = 8770;
/// How often to knock again on an AWDL peer that didn't answer, and how long to wait for each
/// knock.
const KNOCK_EVERY: Duration = Duration::from_millis(1500);
const KNOCK_WAIT: Duration = Duration::from_secs(25);
/// How often to check that a receiver found by knocking still takes connections, how long to wait
/// each time, and how many misses in a row are allowed. Turning AirDrop off sends no mDNS goodbye,
/// and AWDL may stay on for something else, so nothing else would take it off the list.
const CHECK_EVERY: Duration = Duration::from_secs(2);
const CHECK_WAIT: Duration = Duration::from_secs(4);
const CHECK_MISSES: u32 = 2;

/// The receivers found so far, and how. One found both ways is still listed once.
#[derive(Default)]
struct Seen {
    /// mDNS instances being checked or listed, and their addresses.
    mdns: HashMap<String, Ipv6Addr>,
    /// Addresses listed by knocking, and their instance names.
    knocked: HashMap<Ipv6Addr, String>,
}

impl Seen {
    fn has(&self, addr: &Ipv6Addr) -> bool {
        self.knocked.contains_key(addr) || self.mdns.values().any(|a| a == addr)
    }
}

fn seen(s: &Mutex<Seen>) -> MutexGuard<'_, Seen> {
    s.lock().unwrap_or_else(|e| e.into_inner())
}

impl Discovery {
    /// Starts looking. With an Apple ID identity, its certificate goes into the TLS handshake, and
    /// a phone in Contacts Only mode checks it against the validation record before it lists us.
    pub async fn start(interface: Interface, identity: &Identity, profile: &Profile) -> io::Result<Discovery> {
        Self::start_as(interface, &[(identity.clone(), profile.clone())]).await
    }

    /// [Discovery::start], with a sender for each of this device's Apple IDs (its identity and
    /// profile, the first account first). Each receiver found is asked as each account in turn
    /// until one turns out to be its own; if none is, the first account whose record it takes (a
    /// contact), and failing that the first whose name it takes. [Target::via] says which, and
    /// sending to it uses that account.
    pub async fn start_as(interface: Interface, accounts: &[(Identity, Profile)]) -> io::Result<Discovery> {
        crate::init_tls();
        if accounts.is_empty() {
            return Err(io::Error::other("no account to send as"));
        }
        let handles: Vec<Account> = accounts.iter().map(|(i, _)| i.account().cloned().unwrap_or_default()).collect();
        let mut senders = Vec::new();
        for ((identity, profile), account) in accounts.iter().zip(&handles) {
            let config = sender_config(profile, account.clone());
            senders.push(Arc::new(
                Sender::with_client_identity(config, identity.is_apple_id().then(|| identity.tls()))?.with_net(interface.net.clone()),
            ));
        }
        let senders: Arc<[Arc<Sender>]> = senders.into();
        let accounts: Arc<[Account]> = handles.into();
        let seen_so_far = Arc::new(Mutex::new(Seen::default()));
        let browse = Mdns::new(interface.index).with_net(interface.net.clone()).browse().await?;
        let (tx, events) = mpsc::channel(32);
        let task = tokio::spawn(browse_loop(
            browse,
            senders.clone(),
            accounts.clone(),
            interface.clone(),
            seen_so_far.clone(),
            tx.clone(),
        ));
        Ok(Discovery {
            events,
            senders,
            task,
            accounts,
            interface,
            found: tx,
            waking: watch::Sender::new(false),
            seen: seen_so_far,
            knock: None,
        })
    }

    /// Finds receivers among the peers mDNS doesn't show, too (owly's DISC-5). While the wake
    /// advert is up, every AWDL peer gets /Discover at its link-local address, again every
    /// [KNOCK_EVERY] until it answers. A phone the advert woke may not put _airdrop._tcp into the
    /// mDNS we hear (Apple devices also carry it in AWDL's own frames), but it takes /Discover.
    /// `peers` are the link's ([crate::link::Link::peers]).
    pub fn knock_peers(&mut self, peers: watch::Receiver<Vec<PeerInfo>>) {
        if let Some(old) = self.knock.take() {
            old.abort();
        }
        let task = knock_loop(
            peers,
            self.waking.subscribe(),
            self.senders.clone(),
            self.accounts.clone(),
            self.interface.clone(),
            self.seen.clone(),
            self.found.clone(),
        );
        self.knock = Some(tokio::spawn(task));
    }

    /// The app is sending the Bluetooth advert that makes nearby Apple devices with their screen on
    /// turn AirDrop on, or has stopped. Receivers already found stay listed until they leave.
    pub fn set_wake(&mut self, on: bool) {
        self.waking.send_replace(on);
    }

    /// The next receiver found or lost. None once the search stops. Safe to cancel, so it can go
    /// into a select! loop.
    pub async fn next(&mut self) -> Option<Discovered> {
        self.events.recv().await
    }

    /// Asks `target` whether it takes `payload`, and uploads it if so. Progress is counted in
    /// compressed bytes.
    pub async fn send(&self, target: &Target, payload: &Payload, progress: Option<mpsc::UnboundedSender<SendEvent>>) -> io::Result<Outcome> {
        self.sender().send(target, payload, progress).await
    }

    /// A handle that sends while this Discovery goes on looking, so that a transfer can run beside
    /// the loop that calls [Discovery::next]. Keep the Discovery until it is done.
    pub fn sender(&self) -> SendHandle {
        SendHandle {
            senders: self.senders.clone(),
        }
    }
}

/// Sends through a [Discovery]. See [Discovery::sender].
#[derive(Clone)]
pub struct SendHandle {
    senders: Arc<[Arc<Sender>]>,
}

impl SendHandle {
    /// [Discovery::send], as the account [Target::via] names.
    pub async fn send(&self, target: &Target, payload: &Payload, progress: Option<mpsc::UnboundedSender<SendEvent>>) -> io::Result<Outcome> {
        let sender = self.senders.get(target.via).unwrap_or(&self.senders[0]);
        sender.send(target.addr, payload, target.service.flags, progress).await
    }
}

impl Drop for Discovery {
    fn drop(&mut self) {
        self.task.abort();
        if let Some(knock) = &self.knock {
            knock.abort();
        }
    }
}

/// Checks every receiver mDNS finds, each in a task of its own, and again when its records change.
async fn browse_loop(
    mut browse: Browse,
    senders: Arc<[Arc<Sender>]>,
    accounts: Arc<[Account]>,
    interface: Interface,
    seen_so_far: Arc<Mutex<Seen>>,
    tx: mpsc::Sender<Discovered>,
) {
    let mut probes = HashMap::<String, tokio::task::AbortHandle>::new();
    while let Some(event) = browse.events.recv().await {
        match event {
            BrowseEvent::Lost(instance) => {
                if let Some(p) = probes.remove(&instance) {
                    p.abort();
                }
                if seen(&seen_so_far).mdns.remove(&instance).is_none() {
                    continue;
                }
                if tx.send(Discovered::Lost(instance)).await.is_err() {
                    break;
                }
            }
            BrowseEvent::Found(found) if found.addr != interface.addr => {
                {
                    let mut s = seen(&seen_so_far);
                    if let Some(listed) = s.knocked.get(&found.addr) {
                        tracing::info!("mDNS: {} at {}, listed already as {listed} by knocking", found.instance, found.addr);
                        continue;
                    }
                    s.mdns.insert(found.instance.clone(), found.addr);
                }
                if let Some(p) = probes.remove(&found.instance) {
                    p.abort();
                }
                let instance = found.instance.clone();
                let task = tokio::spawn(probe(senders.clone(), accounts.clone(), interface.clone(), found, tx.clone()));
                probes.insert(instance, task.abort_handle());
            }
            BrowseEvent::Found(_) => {}
        }
    }
    for p in probes.values() {
        p.abort();
    }
}

/// /Discover as each account in turn (see [Discovery::start_as]), tried again for [PROBE_FOR] with
/// growing pauses.
async fn probe(senders: Arc<[Arc<Sender>]>, accounts: Arc<[Account]>, interface: Interface, found: Found, tx: mpsc::Sender<Discovered>) {
    let addr = SocketAddrV6::new(found.addr, found.port, 0, interface.index);
    tracing::info!("mDNS: {} at {addr}, flags {:#x}", found.instance, found.flags);
    let deadline = tokio::time::Instant::now() + PROBE_FOR;
    let mut attempt = 0u32;
    loop {
        attempt += 1;
        if let Ok((via, r)) = ask(&senders, &accounts, addr, attempt, true).await {
            let target = Target {
                name: r.computer_name,
                model: r.model_name,
                verified: r.record.is_some(),
                service: found,
                addr,
                via,
            };
            let _ = tx.send(Discovered::Found(target)).await;
            return;
        }
        let pause = Duration::from_secs(u64::from(attempt.min(3)));
        if tokio::time::Instant::now() + pause > deadline {
            return;
        }
        tokio::time::sleep(pause).await;
    }
}

/// One /Discover to `addr` as each account in turn, until one turns out to be its own: the account
/// to send as and the answer, or why it failed. Failures are logged only if `loud`.
async fn ask(
    senders: &[Arc<Sender>],
    accounts: &[Account],
    addr: SocketAddrV6,
    attempt: u32,
    loud: bool,
) -> Result<(usize, owly_airdrop::proto::sender::Receiver), String> {
    // The best answer so far: (how well it knows us, the account, the answer).
    let mut best: Option<(u8, usize, owly_airdrop::proto::sender::Receiver)> = None;
    let mut why = String::new();
    for (i, sender) in senders.iter().enumerate() {
        match sender.discover(addr).await {
            Ok(Some(r)) => {
                // The record says whose device it is: if it is one of our accounts, we send as that
                // one.
                let theirs = r.record.as_deref().and_then(owly_airdrop::proto::apple_id::alt_dsid);
                let owner = theirs.and_then(|a| accounts.iter().position(|acc| acc.alt_dsid().as_deref() == Some(a.as_str())));
                let (rank, via) = match owner {
                    Some(k) => (2, k),
                    None if r.record.is_some() => (1, i),
                    None => (0, i),
                };
                if best.as_ref().is_none_or(|(b, _, _)| rank > *b) {
                    best = Some((rank, via, r));
                }
                if rank == 2 {
                    break;
                }
            }
            Ok(None) => {
                why = "/Discover answered without a name: it doesn't take us".into();
                if loud {
                    tracing::info!("/Discover {addr} as account {i}: no name (attempt {attempt})");
                }
            }
            Err(e) => {
                why = e.to_string();
                if loud {
                    tracing::info!("/Discover {addr} as account {i}: {e} (attempt {attempt})");
                }
            }
        }
    }
    let Some((rank, via, r)) = best else { return Err(why) };
    let how = ["by name", "as a contact", "as its own device"][usize::from(rank)];
    tracing::info!(
        "/Discover {addr}: {} knows us {how}, sending as account {via} (attempt {attempt})",
        r.computer_name
    );
    Ok((via, r))
}

/// The result of a knock or a check.
enum Done {
    Knock(MacAddr, Result<Target, String>),
    Check(MacAddr, io::Result<()>),
}

/// A receiver listed by knocking.
struct Knocked {
    instance: String,
    addr: SocketAddrV6,
    checked: Instant,
    misses: u32,
}

/// While the wake advert is up, knocks on AWDL peers that mDNS didn't show (see
/// [Discovery::knock_peers]), and checks the ones it listed until they stop taking connections.
/// Ends when the Discovery goes.
async fn knock_loop(
    mut peers: watch::Receiver<Vec<PeerInfo>>,
    mut waking: watch::Receiver<bool>,
    senders: Arc<[Arc<Sender>]>,
    accounts: Arc<[Account]>,
    interface: Interface,
    seen_so_far: Arc<Mutex<Seen>>,
    tx: mpsc::Sender<Discovered>,
) {
    let mut busy = HashSet::<MacAddr>::new();
    let mut last = HashMap::<MacAddr, (Instant, u32)>::new();
    let mut why = HashMap::<MacAddr, String>::new();
    let mut listed = HashMap::<MacAddr, Knocked>::new();
    let mut work = tokio::task::JoinSet::<Done>::new();
    let mut round = tokio::time::interval(KNOCK_EVERY);
    round.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = round.tick() => {}
            changed = waking.changed() => if changed.is_err() { return },
            changed = peers.changed() => if changed.is_err() { return },
            Some(done) = work.join_next() => {
                let Ok(done) = done else { continue };
                match done {
                    Done::Knock(mac, answer) => {
                        busy.remove(&mac);
                        let target = match answer {
                            Ok(target) => target,
                            Err(reason) => {
                                let tries = last.get(&mac).map_or(0, |(_, n)| *n);
                                // For each new reason, and on every tenth try, so that a long wait
                                // still shows that it is running.
                                if why.get(&mac) != Some(&reason) || tries.is_multiple_of(10) {
                                    tracing::info!("knock {tries} on {mac}: {reason}");
                                }
                                why.insert(mac, reason);
                                continue;
                            }
                        };
                        let fresh = {
                            let mut s = seen(&seen_so_far);
                            let fresh = !s.has(target.addr.ip());
                            if fresh {
                                s.knocked.insert(*target.addr.ip(), target.service.instance.clone());
                            }
                            fresh
                        };
                        if !fresh {
                            continue;
                        }
                        let instance = target.service.instance.clone();
                        listed.insert(mac, Knocked { instance, addr: target.addr, checked: Instant::now(), misses: 0 });
                        if tx.send(Discovered::Found(target)).await.is_err() {
                            return;
                        }
                    }
                    Done::Check(mac, result) => {
                        busy.remove(&mac);
                        let Some(k) = listed.get_mut(&mac) else { continue };
                        let gone = match &result {
                            Ok(()) => {
                                k.misses = 0;
                                None
                            }
                            Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => Some(format!("its AirDrop went off ({e})")),
                            Err(e) => {
                                k.misses += 1;
                                (k.misses >= CHECK_MISSES).then(|| format!("{} checks in a row unanswered ({e})", k.misses))
                            }
                        };
                        let Some(reason) = gone else { continue };
                        let Some(k) = listed.remove(&mac) else { continue };
                        seen(&seen_so_far).knocked.remove(k.addr.ip());
                        last.remove(&mac);
                        why.remove(&mac);
                        tracing::info!("{mac} unlisted: {reason}");
                        if tx.send(Discovered::Lost(k.instance)).await.is_err() {
                            return;
                        }
                    }
                }
                continue;
            }
        }
        let now = Instant::now();
        // The listed ones, whether waking or not: do they still take connections?
        for (mac, k) in &mut listed {
            if busy.contains(mac) || now.duration_since(k.checked) < CHECK_EVERY {
                continue;
            }
            k.checked = now;
            busy.insert(*mac);
            let (mac, addr) = (*mac, k.addr);
            let net = interface.net.clone();
            work.spawn(async move { Done::Check(mac, check(&net, addr).await) });
        }
        if !*waking.borrow() {
            continue;
        }
        let present: Vec<PeerInfo> = peers.borrow_and_update().clone();
        for peer in present {
            let ip = peer.mac.link_local();
            if busy.contains(&peer.mac) || seen(&seen_so_far).has(&ip) {
                continue;
            }
            let (at, tries) = last.entry(peer.mac).or_insert((now - KNOCK_EVERY, 0));
            if now.duration_since(*at) < KNOCK_EVERY {
                continue;
            }
            *at = now;
            *tries += 1;
            if *tries == 1 {
                tracing::info!(
                    "knocking on AWDL peer {} ({}, class {}, RSSI {:?}): /Discover at its link-local address",
                    peer.mac,
                    peer.name,
                    peer.devclass,
                    peer.rssi
                );
            }
            busy.insert(peer.mac);
            let (senders, accounts, mac, attempt, interface) = (senders.clone(), accounts.clone(), peer.mac, *tries, interface.clone());
            work.spawn(async move {
                let (mac, answer) = knock(senders, accounts, interface, mac, attempt).await;
                Done::Knock(mac, answer)
            });
        }
    }
}

/// Whether the receiver at `addr` still takes connections: opens a TCP connection and closes it at
/// once. If it is refused, its AirDrop server is off.
async fn check(net: &owly_airdrop::driver::net::Net, addr: SocketAddrV6) -> io::Result<()> {
    match tokio::time::timeout(CHECK_WAIT, net.tcp_connect(addr)).await {
        Ok(stream) => stream.map(drop),
        Err(_) => Err(io::Error::new(io::ErrorKind::TimedOut, "no TCP answer")),
    }
}

/// One knock on the peer `mac`: the receiver it is, if it answers.
async fn knock(
    senders: Arc<[Arc<Sender>]>,
    accounts: Arc<[Account]>,
    interface: Interface,
    mac: MacAddr,
    attempt: u32,
) -> (MacAddr, Result<Target, String>) {
    let addr = SocketAddrV6::new(mac.link_local(), APPLE_PORT, 0, interface.index);
    // Why it failed goes back to the loop, which logs it only when it changes: refused (no AirDrop
    // server), no answer from TCP or TLS (out of reach), or no name (it doesn't take us).
    let answer = tokio::time::timeout(KNOCK_WAIT, ask(&senders, &accounts, addr, attempt, false))
        .await
        .unwrap_or_else(|_| Err(format!("no answer within {}s", KNOCK_WAIT.as_secs())));
    let target = answer.map(|(via, r)| {
        tracing::info!("AWDL peer {mac} is {}, found by knocking (attempt {attempt})", r.computer_name);
        Target {
            name: r.computer_name,
            model: r.model_name,
            verified: r.record.is_some(),
            service: Found {
                instance: format!("awdl-{}", mac.to_string().replace(':', "")),
                host: String::new(),
                port: APPLE_PORT,
                addr: *addr.ip(),
                // As iPhones' own announcements have it: uploads are compressed with gzip.
                flags: 0,
            },
            addr,
            via,
        }
    });
    (mac, target)
}
