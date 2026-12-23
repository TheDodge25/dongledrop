//! An mDNS responder and browser for `_airdrop._tcp` on one interface, for
//! hosts without a system responder (MDNS-1, MDNS-3, MDNS-6), announcing in
//! the bursts the radio asks for (MDNS-7).

use std::io;
use std::net::{Ipv6Addr, SocketAddr, SocketAddrV6};
use std::time::Instant;

use tokio::sync::{mpsc, oneshot};
use tokio::time::sleep;

use super::net::{Net, UdpSocket};
use crate::proto::mdns::{
    self, Announcer, Browser, Burst, MDNS_GROUP, MDNS_PORT, Message, Service,
};

/// How many questions from peers a registration logs.
const QUERIES_LOGGED: usize = 60;

/// DNS-SD on the interface with this scope ID.
#[derive(Debug, Clone)]
pub struct Mdns {
    scope_id: u32,
    burst: Option<Burst>,
    net: Net,
}

/// A registered service, withdrawn when dropped.
pub struct Registration {
    _stop: oneshot::Sender<()>,
}

/// A running browse, which stops when dropped.
pub struct Browse {
    pub events: mpsc::Receiver<mdns::BrowseEvent>,
    _stop: oneshot::Sender<()>,
}

impl Mdns {
    pub fn new(scope_id: u32) -> Self {
        Mdns {
            scope_id,
            burst: None,
            net: Net::Os,
        }
    }

    /// Uses sockets on `net` instead of the host's.
    pub fn with_net(mut self, net: Net) -> Self {
        self.net = net;
        self
    }

    /// Repeats the announcement in bursts for as long as the service is
    /// registered, for a radio that doesn't carry the records itself
    /// (MDNS-7). The radio's link says which, if any.
    pub fn with_burst(mut self, burst: Option<Burst>) -> Self {
        self.burst = burst;
        self
    }

    /// Publishes a receiver's service until the registration is dropped
    /// (MDNS-1).
    pub async fn register(&self, service: Service) -> io::Result<Registration> {
        let socket = self.socket().await?;
        let (stop, stopped) = oneshot::channel::<()>();
        let this = self.clone();
        tokio::spawn(async move { this.respond(socket, service, stopped).await });
        Ok(Registration { _stop: stop })
    }

    /// Browses `_airdrop._tcp` until the browse is dropped (MDNS-6).
    pub async fn browse(&self) -> io::Result<Browse> {
        let socket = self.socket().await?;
        let (events, rx) = mpsc::channel(64);
        let (stop, stopped) = oneshot::channel::<()>();
        let this = self.clone();
        tokio::spawn(async move { this.browse_loop(socket, events, stopped).await });
        Ok(Browse {
            events: rx,
            _stop: stop,
        })
    }

    async fn socket(&self) -> io::Result<UdpSocket> {
        self.net.multicast_socket(MDNS_PORT, MDNS_GROUP, self.scope_id).await
    }

    fn group(&self) -> SocketAddrV6 {
        SocketAddrV6::new(MDNS_GROUP, MDNS_PORT, 0, self.scope_id)
    }

    /// Only packets from this interface count; with several interfaces
    /// joined, others arrive on the same socket.
    fn on_this_link(&self, from: SocketAddr) -> Option<SocketAddrV6> {
        match from {
            SocketAddr::V6(from) if from.scope_id() == self.scope_id || from.scope_id() == 0 => {
                Some(from)
            }
            _ => None,
        }
    }

    async fn respond(
        self,
        socket: UdpSocket,
        service: Service,
        mut stopped: oneshot::Receiver<()>,
    ) {
        let group = self.group();
        let announcement = service.announcement();
        let mut announcer = Announcer::new(self.burst, Instant::now());
        let mut buf = vec![0; mdns::MAX_MESSAGE];
        // Who asked for us lately, to log each asker once a minute: a phone that never gets as
        // far as /Discover shows here whether it found this receiver at all.
        let mut askers: std::collections::HashMap<Ipv6Addr, Instant> = std::collections::HashMap::new();
        let mut logged = 0;
        loop {
            let next = announcer.next_timer();
            let wait = next.map(|at| at.saturating_duration_since(Instant::now()));
            tokio::select! {
                _ = &mut stopped => break,
                () = sleep(wait.unwrap_or_default()), if wait.is_some() => {
                    if announcer.on_timer(Instant::now()) {
                        let _ = socket.send_to(&announcement, group).await;
                    }
                }
                received = socket.recv_from(&mut buf) => {
                    let Ok((n, from)) = received else { continue };
                    let Some(from) = self.on_this_link(from) else { continue };
                    let Ok(query) = Message::decode(&buf[..n]) else { continue };
                    let reply = service.answer(&query, from.port() != MDNS_PORT);
                    // Every question a peer asks, answered or not (the first few): an iPad that
                    // shows "Waiting" and never connects may be asking for something we don't answer.
                    if !query.response && !query.questions.is_empty() && logged < QUERIES_LOGGED {
                        logged += 1;
                        let questions: Vec<String> = query
                            .questions
                            .iter()
                            .map(|q| format!("{} type {}{}", q.name, q.qtype, if q.unicast { " QU" } else { "" }))
                            .collect();
                        tracing::info!(
                            "mDNS: {} asks {} ({} known answers): {}",
                            from.ip(),
                            questions.join(", "),
                            query.answers.len(),
                            if reply.is_some() { "answered" } else { "not ours" }
                        );
                    }
                    let Some(reply) = reply else { continue };
                    let now = Instant::now();
                    if askers.get(from.ip()).is_none_or(|t| now.duration_since(*t).as_secs() >= 60) {
                        askers.insert(*from.ip(), now);
                        tracing::info!("mDNS: answered {} about our service", from.ip());
                    }
                    let to = if reply.unicast { from } else { group };
                    // RFC 6762 §6: a short random delay for shared records
                    // isn't needed with one responder per link.
                    let _ = socket.send_to(&reply.message, to).await;
                }
            }
        }
        // Withdraw the records (RFC 6762 §10.1).
        let _ = socket.send_to(&service.goodbye(), group).await;
    }

    async fn browse_loop(
        self,
        socket: UdpSocket,
        events: mpsc::Sender<mdns::BrowseEvent>,
        mut stopped: oneshot::Receiver<()>,
    ) {
        let group = self.group();
        let mut browser = Browser::new(Instant::now());
        let mut buf = vec![0; mdns::MAX_MESSAGE];
        // Who's heard on mDNS, logged once every half minute per sender and kind: a phone that
        // never shows up as a receiver shows here whether anything of its gets through at all.
        let mut heard: std::collections::HashMap<(Ipv6Addr, bool), Instant> = std::collections::HashMap::new();
        loop {
            let deadline = browser.next_timer();
            let wait = deadline.saturating_duration_since(Instant::now());
            tokio::select! {
                _ = &mut stopped => return,
                () = events.closed() => return,
                () = sleep(wait) => {
                    if let Some(query) = browser.on_timer(Instant::now()) {
                        let _ = socket.send_to(&query, group).await;
                    }
                }
                received = socket.recv_from(&mut buf) => {
                    let Ok((n, from)) = received else { continue };
                    let Some(from) = self.on_this_link(from) else {
                        continue;
                    };
                    if let Ok(message) = Message::decode(&buf[..n]) {
                        let now = Instant::now();
                        let key = (*from.ip(), message.response);
                        if heard.get(&key).is_none_or(|t| now.duration_since(*t).as_secs() >= 30) {
                            heard.insert(key, now);
                            let mut names: Vec<String> = message
                                .questions
                                .iter()
                                .map(|q| q.name.to_string())
                                .chain(message.answers.iter().map(|r| r.name.to_string()))
                                .collect();
                            names.dedup();
                            names.truncate(3);
                            tracing::info!(
                                "mDNS: heard {} {}: {}",
                                from.ip(),
                                if message.response { "answer" } else { "query" },
                                names.join(", ")
                            );
                        }
                        browser.handle(&message, Instant::now());
                    }
                }
            }
            while let Some(event) = browser.poll_event() {
                if events.send(event).await.is_err() {
                    return;
                }
            }
        }
    }
}
