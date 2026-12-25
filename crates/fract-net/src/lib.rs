//! The peer-to-peer layer: libp2p over TCP and QUIC, a Kademlia DHT to find
//! hosts, gossip to spread their advertisements, direct request/response to
//! negotiate, and relays plus hole punching for hosts behind NAT.
//!
//! No node is special. A bootstrap node is any node whose address you were given,
//! and peers seen before are remembered so later runs need none.

pub mod files;
mod ratelimit;

use anyhow::{anyhow, bail, Context, Result};
use fract_core::proto::{Request, Response, SignedAd, ADS_TOPIC, PROVIDER_KEY, RPC_PROTOCOL};
use fract_core::{now_unix, Keypair, PeerId};
use futures::StreamExt;
use libp2p::multiaddr::Protocol;
use libp2p::swarm::{behaviour::toggle::Toggle, NetworkBehaviour, SwarmEvent};
use libp2p::{
    connection_limits, dcutr, gossipsub, identify, kad, mdns, noise, ping, relay, request_response, tcp, yamux,
    StreamProtocol, SwarmBuilder,
};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};

pub use libp2p::Multiaddr;
pub use libp2p_stream::{Control, IncomingStreams};
pub use ratelimit::{Bucket, PeerLimiter};

const KAD_PROTOCOL: &str = "/fract/kad/1.0.0";
const IDENTIFY_PROTOCOL: &str = "/fract/id/1";
const MAX_CACHED_ADS: usize = 4096;
const MAX_AD_BYTES: usize = 32 * 1024;
/// Longest an advertisement may claim to be valid.
pub const MAX_AD_TTL_SECS: u64 = 3600;

#[derive(Debug, Clone, Default)]
pub struct NetConfig {
    pub listen: Vec<Multiaddr>,
    /// Entry points, `/…/p2p/<peer id>`. Any FRACT node will do.
    pub bootstrap: Vec<Multiaddr>,
    /// Addresses to advertise that the node cannot detect itself.
    pub external: Vec<Multiaddr>,
    /// Relays to hold a reservation on, so peers can reach a NATed node.
    pub relays: Vec<Multiaddr>,
    /// Offer relaying to others.
    pub relay_server: bool,
    /// Find peers on the local network.
    pub mdns: bool,
    /// Where to remember peers between runs.
    pub peers_file: Option<PathBuf>,
}

/// A request from a peer whose identity the transport has authenticated.
pub struct Inbound {
    pub peer: PeerId,
    pub request: Request,
    pub reply: oneshot::Sender<Response>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct PeerSummary {
    pub peer: String,
    pub addrs: Vec<String>,
    pub agent: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct NetStatus {
    pub peer_id: String,
    pub listening: Vec<String>,
    pub connected: usize,
    pub dht_peers: usize,
    pub known_ads: usize,
}

#[derive(NetworkBehaviour)]
struct Behaviour {
    limits: connection_limits::Behaviour,
    relay_client: relay::client::Behaviour,
    relay_server: Toggle<relay::Behaviour>,
    dcutr: dcutr::Behaviour,
    identify: identify::Behaviour,
    ping: ping::Behaviour,
    kad: kad::Behaviour<kad::store::MemoryStore>,
    gossip: gossipsub::Behaviour,
    mdns: Toggle<mdns::tokio::Behaviour>,
    rpc: request_response::json::Behaviour<Request, Response>,
    stream: libp2p_stream::Behaviour,
}

enum Command {
    Dial(Multiaddr, oneshot::Sender<Result<()>>),
    Request(PeerId, Request, oneshot::Sender<Result<Response>>),
    AddAddresses(PeerId, Vec<Multiaddr>),
    Advertise(Box<SignedAd>),
    Withdraw,
    FindProviders(oneshot::Sender<HashSet<PeerId>>),
    CachedAds(oneshot::Sender<Vec<SignedAd>>),
    Store(Box<SignedAd>),
    Peers(oneshot::Sender<Vec<PeerSummary>>),
    Status(oneshot::Sender<NetStatus>),
    Shutdown(oneshot::Sender<()>),
}

#[derive(Clone)]
pub struct Node {
    peer_id: PeerId,
    tx: mpsc::Sender<Command>,
    control: libp2p_stream::Control,
    listening: Arc<Mutex<Vec<Multiaddr>>>,
}

/// Is this advertisement authentic, about its signer, current and sanely sized?
pub fn check_ad(ad: &SignedAd) -> Result<(PeerId, fract_core::proto::Advertisement)> {
    if ad.body.len() > MAX_AD_BYTES {
        bail!("advertisement is too large");
    }
    let (a, signer) = ad.verify()?;
    if a.peer != signer.to_string() {
        bail!("advertisement is not signed by the host it describes");
    }
    let now = now_unix();
    // Small allowance for clock differences between machines.
    if a.expires <= now || a.issued > now + 120 || a.expires.saturating_sub(a.issued) > MAX_AD_TTL_SECS {
        bail!("advertisement is expired or has an implausible lifetime");
    }
    Ok((signer, a))
}

/// Split `/…/p2p/<id>` into the address and the peer it names.
pub fn peer_of(addr: &Multiaddr) -> Option<PeerId> {
    addr.iter().filter_map(|p| if let Protocol::P2p(id) = p { Some(id) } else { None }).last()
}

impl Node {
    pub async fn start(key: Keypair, cfg: NetConfig) -> Result<(Node, mpsc::Receiver<Inbound>)> {
        let relay_server = cfg.relay_server;
        let use_mdns = cfg.mdns;
        let mut swarm = SwarmBuilder::with_existing_identity(key)
            .with_tokio()
            .with_tcp(tcp::Config::default().nodelay(true), noise::Config::new, yamux::Config::default)?
            .with_quic()
            .with_dns()?
            .with_relay_client(noise::Config::new, yamux::Config::default)?
            .with_behaviour(|key, relay_client| {
                let id = key.public().to_peer_id();
                let mut kcfg = kad::Config::new(StreamProtocol::new(KAD_PROTOCOL));
                kcfg.set_query_timeout(Duration::from_secs(15));
                kcfg.set_record_ttl(Some(Duration::from_secs(MAX_AD_TTL_SECS)));
                kcfg.set_provider_record_ttl(Some(Duration::from_secs(MAX_AD_TTL_SECS)));
                let gcfg = gossipsub::ConfigBuilder::default()
                    .max_transmit_size(2 * MAX_AD_BYTES)
                    .validate_messages()
                    // Small networks still need to form a mesh.
                    .mesh_outbound_min(1)
                    .mesh_n_low(2)
                    .mesh_n(5)
                    .mesh_n_high(12)
                    .build()?;
                let limits = connection_limits::ConnectionLimits::default()
                    .with_max_pending_incoming(Some(64))
                    .with_max_established_incoming(Some(256))
                    .with_max_established_per_peer(Some(8));
                Ok(Behaviour {
                    limits: connection_limits::Behaviour::new(limits),
                    relay_client,
                    relay_server: relay_server.then(|| relay::Behaviour::new(id, relay::Config::default())).into(),
                    dcutr: dcutr::Behaviour::new(id),
                    identify: identify::Behaviour::new(
                        identify::Config::new(IDENTIFY_PROTOCOL.into(), key.public())
                            .with_agent_version(format!("fract/{}", env!("CARGO_PKG_VERSION"))),
                    ),
                    ping: ping::Behaviour::default(),
                    kad: kad::Behaviour::with_config(id, kad::store::MemoryStore::new(id), kcfg),
                    gossip: gossipsub::Behaviour::new(gossipsub::MessageAuthenticity::Signed(key.clone()), gcfg)?,
                    mdns: use_mdns
                        .then(|| mdns::tokio::Behaviour::new(mdns::Config::default(), id))
                        .transpose()?
                        .into(),
                    rpc: request_response::json::Behaviour::new(
                        [(StreamProtocol::new(RPC_PROTOCOL), request_response::ProtocolSupport::Full)],
                        request_response::Config::default().with_request_timeout(Duration::from_secs(60)),
                    ),
                    stream: libp2p_stream::Behaviour::new(),
                })
            })?
            .with_swarm_config(|c| c.with_idle_connection_timeout(Duration::from_secs(60)))
            .build();

        let peer_id = *swarm.local_peer_id();
        swarm.behaviour_mut().gossip.subscribe(&gossipsub::IdentTopic::new(ADS_TOPIC))?;
        // Every listening node serves the DHT; one-shot clients only query it.
        let mode = if cfg.listen.is_empty() && cfg.relays.is_empty() { kad::Mode::Client } else { kad::Mode::Server };
        swarm.behaviour_mut().kad.set_mode(Some(mode));
        for a in &cfg.listen {
            swarm.listen_on(a.clone()).with_context(|| format!("cannot listen on {a}"))?;
        }
        for a in &cfg.external {
            swarm.add_external_address(a.clone());
        }

        let mut known = cfg.bootstrap.clone();
        if let Some(f) = &cfg.peers_file {
            if let Ok(bytes) = std::fs::read(f) {
                let saved: Vec<Multiaddr> = serde_json::from_slice(&bytes).unwrap_or_default();
                known.extend(saved);
            }
        }
        let mut dialled = HashSet::new();
        for a in &known {
            let Some(id) = peer_of(a) else {
                tracing::warn!("ignoring {a}: it does not name a peer (/p2p/<id>)");
                continue;
            };
            if id == peer_id || !dialled.insert(a.clone()) {
                continue;
            }
            swarm.behaviour_mut().kad.add_address(&id, a.clone());
            if let Err(e) = swarm.dial(a.clone()) {
                tracing::debug!("cannot dial {a}: {e}");
            }
        }

        let control = swarm.behaviour().stream.new_control();
        let (tx, rx) = mpsc::channel(64);
        let (in_tx, in_rx) = mpsc::channel(64);
        let listening = Arc::new(Mutex::new(Vec::new()));
        let task = Task {
            swarm,
            cfg,
            inbound: in_tx,
            listening: listening.clone(),
            ads: BTreeMap::new(),
            own: None,
            requests: HashMap::new(),
            queries: HashMap::new(),
            infos: HashMap::new(),
            limiter: PeerLimiter::new(50.0, 20.0),
            gossip_limiter: PeerLimiter::new(100.0, 20.0),
            connected_once: false,
        };
        tokio::spawn(task.run(rx));
        let node = Node { peer_id, tx, control, listening };
        Ok((node, in_rx))
    }

    pub fn peer_id(&self) -> PeerId {
        self.peer_id
    }

    /// Stream control for file transfers.
    pub fn streams(&self) -> Control {
        self.control.clone()
    }

    pub fn listen_addrs(&self) -> Vec<Multiaddr> {
        self.listening.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Wait until the node has at least one listen address.
    pub async fn wait_listening(&self) -> Result<Vec<Multiaddr>> {
        for _ in 0..100 {
            let a = self.listen_addrs();
            if !a.is_empty() {
                // Let the other interfaces report too.
                tokio::time::sleep(Duration::from_millis(100)).await;
                return Ok(self.listen_addrs());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        bail!("no listen address after 5s")
    }

    async fn ask<T>(&self, make: impl FnOnce(oneshot::Sender<T>) -> Command) -> Result<T> {
        let (tx, rx) = oneshot::channel();
        self.tx.send(make(tx)).await.map_err(|_| anyhow!("network is shut down"))?;
        rx.await.map_err(|_| anyhow!("network is shut down"))
    }

    pub async fn dial(&self, addr: Multiaddr) -> Result<()> {
        self.ask(|r| Command::Dial(addr, r)).await?
    }

    pub async fn add_addresses(&self, peer: PeerId, addrs: Vec<Multiaddr>) -> Result<()> {
        self.tx.send(Command::AddAddresses(peer, addrs)).await.map_err(|_| anyhow!("network is shut down"))
    }

    pub async fn request(&self, peer: PeerId, request: Request) -> Result<Response> {
        self.ask(|r| Command::Request(peer, request, r)).await?
    }

    /// Publish this node's advertisement: gossip it, announce it in the DHT and
    /// serve it to anyone who asks.
    pub async fn advertise(&self, ad: SignedAd) -> Result<()> {
        check_ad(&ad)?;
        self.tx.send(Command::Advertise(Box::new(ad))).await.map_err(|_| anyhow!("network is shut down"))
    }

    pub async fn withdraw(&self) -> Result<()> {
        self.tx.send(Command::Withdraw).await.map_err(|_| anyhow!("network is shut down"))
    }

    /// Collect current advertisements from the DHT and from gossip.
    pub async fn discover(&self, wait: Duration) -> Result<Vec<SignedAd>> {
        // A node that has just started needs a moment to reach anyone at all.
        let start = std::time::Instant::now();
        while self.status().await?.connected == 0 && start.elapsed() < wait {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        tokio::time::sleep(Duration::from_millis(400)).await;
        let providers = tokio::time::timeout(wait, self.ask(Command::FindProviders))
            .await
            .unwrap_or_else(|_| Ok(HashSet::new()))?;
        let fetches = providers.into_iter().filter(|p| *p != self.peer_id).map(|p| async move {
            match tokio::time::timeout(wait, self.request(p, Request::GetAd)).await {
                Ok(Ok(Response::Ad { ad: Some(ad) })) => match check_ad(&ad) {
                    // A host may only answer for itself.
                    Ok((signer, _)) if signer == p => Some(ad),
                    _ => None,
                },
                _ => None,
            }
        });
        for ad in futures::future::join_all(fetches).await.into_iter().flatten() {
            self.tx.send(Command::Store(Box::new(ad))).await.map_err(|_| anyhow!("network is shut down"))?;
        }
        self.ask(Command::CachedAds).await
    }

    pub async fn peers(&self) -> Result<Vec<PeerSummary>> {
        self.ask(Command::Peers).await
    }

    pub async fn status(&self) -> Result<NetStatus> {
        self.ask(Command::Status).await
    }

    /// Stop the network task, saving the peer cache.
    pub async fn shutdown(&self) {
        let _ = self.ask(Command::Shutdown).await;
    }
}

struct Task {
    swarm: libp2p::Swarm<Behaviour>,
    cfg: NetConfig,
    inbound: mpsc::Sender<Inbound>,
    listening: Arc<Mutex<Vec<Multiaddr>>>,
    ads: BTreeMap<PeerId, (u64, u64, SignedAd)>,
    own: Option<SignedAd>,
    requests: HashMap<request_response::OutboundRequestId, oneshot::Sender<Result<Response>>>,
    queries: HashMap<kad::QueryId, (HashSet<PeerId>, oneshot::Sender<HashSet<PeerId>>)>,
    infos: HashMap<PeerId, (Option<String>, Vec<Multiaddr>)>,
    limiter: PeerLimiter,
    gossip_limiter: PeerLimiter,
    connected_once: bool,
}

type Reply = (request_response::ResponseChannel<Response>, Response);

impl Task {
    async fn run(mut self, mut rx: mpsc::Receiver<Command>) {
        let (reply_tx, mut reply_rx) = mpsc::channel::<Reply>(64);
        let mut tick = tokio::time::interval(Duration::from_secs(30));
        let mut early = tokio::time::interval(Duration::from_secs(2));
        loop {
            tokio::select! {
                event = self.swarm.select_next_some() => self.on_event(event, &reply_tx),
                Some((channel, response)) = reply_rx.recv() => {
                    let _ = self.swarm.behaviour_mut().rpc.send_response(channel, response);
                }
                cmd = rx.recv() => match cmd {
                    Some(Command::Shutdown(done)) => { self.save_peers(); let _ = done.send(()); break }
                    Some(c) => self.on_command(c),
                    None => { self.save_peers(); break }
                },
                _ = tick.tick() => self.maintain(),
                // Republish soon after the first peers appear.
                _ = early.tick(), if self.own.is_some() && !self.connected_once => {
                    if self.swarm.connected_peers().next().is_some() {
                        self.connected_once = true;
                        self.publish_own();
                    }
                }
            }
        }
    }

    fn maintain(&mut self) {
        let now = now_unix();
        self.ads.retain(|_, (_, expires, _)| *expires > now);
        self.limiter.prune();
        self.gossip_limiter.prune();
        let _ = self.swarm.behaviour_mut().kad.bootstrap();
        // A lost bootstrap or relay connection is retried; others keep us going.
        for a in self.cfg.bootstrap.clone() {
            if let Some(id) = peer_of(&a) {
                if !self.swarm.is_connected(&id) {
                    let _ = self.swarm.dial(a);
                }
            }
        }
        if self.own.is_some() {
            self.publish_own();
        }
        self.save_peers();
    }

    fn save_peers(&self) {
        let Some(path) = &self.cfg.peers_file else { return };
        let mut addrs: Vec<Multiaddr> = self
            .infos
            .iter()
            .flat_map(|(id, (_, a))| {
                a.iter().filter(|a| worth_keeping(a)).take(3).map(move |a| {
                    let mut a = a.clone();
                    if peer_of(&a).is_none() {
                        a.push(Protocol::P2p(*id));
                    }
                    a
                })
            })
            .take(200)
            .collect();
        if addrs.is_empty() {
            return;
        }
        // Keep earlier entries so one quiet run does not forget the network.
        if let Ok(old) = std::fs::read(path) {
            for a in serde_json::from_slice::<Vec<Multiaddr>>(&old).unwrap_or_default() {
                if addrs.len() < 200 && !addrs.contains(&a) {
                    addrs.push(a);
                }
            }
        }
        if let Ok(j) = serde_json::to_vec_pretty(&addrs) {
            let _ = fract_core::write_private(path, &j);
        }
    }

    fn publish_own(&mut self) {
        let Some(ad) = &self.own else { return };
        let Ok(data) = serde_json::to_vec(ad) else { return };
        let topic = gossipsub::IdentTopic::new(ADS_TOPIC);
        if let Err(e) = self.swarm.behaviour_mut().gossip.publish(topic, data) {
            tracing::trace!("gossip publish: {e}");
        }
        if let Err(e) = self.swarm.behaviour_mut().kad.start_providing(kad::RecordKey::new(&PROVIDER_KEY)) {
            tracing::warn!("cannot announce in the DHT: {e}");
        }
    }

    fn store(&mut self, ad: SignedAd) -> bool {
        let Ok((peer, a)) = check_ad(&ad) else { return false };
        if let Some((seq, _, _)) = self.ads.get(&peer) {
            if *seq >= a.seq {
                return false;
            }
        } else if self.ads.len() >= MAX_CACHED_ADS {
            return false;
        }
        self.ads.insert(peer, (a.seq, a.expires, ad));
        true
    }

    fn on_command(&mut self, cmd: Command) {
        match cmd {
            Command::Dial(addr, done) => {
                if let Some(id) = peer_of(&addr) {
                    self.swarm.behaviour_mut().kad.add_address(&id, addr.clone());
                }
                let _ = done.send(self.swarm.dial(addr).map_err(|e| anyhow!(e)));
            }
            Command::AddAddresses(peer, addrs) => {
                for a in addrs.into_iter().take(8) {
                    self.swarm.add_peer_address(peer, a);
                }
            }
            Command::Request(peer, request, done) => {
                let id = self.swarm.behaviour_mut().rpc.send_request(&peer, request);
                self.requests.insert(id, done);
            }
            Command::Advertise(ad) => {
                self.own = Some(*ad);
                self.publish_own();
            }
            Command::Withdraw => {
                self.own = None;
                self.swarm.behaviour_mut().kad.stop_providing(&kad::RecordKey::new(&PROVIDER_KEY));
            }
            Command::FindProviders(done) => {
                let id = self.swarm.behaviour_mut().kad.get_providers(kad::RecordKey::new(&PROVIDER_KEY));
                self.queries.insert(id, (HashSet::new(), done));
            }
            Command::Store(ad) => {
                self.store(*ad);
            }
            Command::CachedAds(done) => {
                let now = now_unix();
                let ads = self.ads.values().filter(|(_, e, _)| *e > now).map(|(_, _, a)| a.clone()).collect();
                let _ = done.send(ads);
            }
            Command::Peers(done) => {
                let peers = self
                    .swarm
                    .connected_peers()
                    .map(|p| {
                        let info = self.infos.get(p);
                        PeerSummary {
                            peer: p.to_string(),
                            agent: info.and_then(|i| i.0.clone()),
                            addrs: info.map(|i| i.1.iter().map(ToString::to_string).collect()).unwrap_or_default(),
                        }
                    })
                    .collect();
                let _ = done.send(peers);
            }
            Command::Status(done) => {
                let dht_peers = self.swarm.behaviour_mut().kad.kbuckets().map(|b| b.num_entries()).sum();
                let _ = done.send(NetStatus {
                    peer_id: self.swarm.local_peer_id().to_string(),
                    listening: self.swarm.listeners().map(ToString::to_string).collect(),
                    connected: self.swarm.connected_peers().count(),
                    dht_peers,
                    known_ads: self.ads.len(),
                });
            }
            Command::Shutdown(_) => {}
        }
    }

    fn on_event(&mut self, event: SwarmEvent<BehaviourEvent>, reply_tx: &mpsc::Sender<Reply>) {
        match event {
            SwarmEvent::NewListenAddr { mut address, .. } => {
                if peer_of(&address).is_none() {
                    address.push(Protocol::P2p(*self.swarm.local_peer_id()));
                }
                self.listening.lock().unwrap_or_else(|e| e.into_inner()).push(address);
            }
            SwarmEvent::ConnectionClosed { peer_id, num_established: 0, .. } => {
                self.infos.remove(&peer_id);
            }
            SwarmEvent::Behaviour(BehaviourEvent::Identify(identify::Event::Received { peer_id, info, .. })) => {
                if info.protocols.iter().any(|p| p.as_ref() == KAD_PROTOCOL) {
                    for a in info.listen_addrs.iter().take(8) {
                        self.swarm.behaviour_mut().kad.add_address(&peer_id, a.clone());
                    }
                }
                let relays = self.cfg.relays.clone();
                self.infos.insert(peer_id, (Some(info.agent_version), info.listen_addrs));
                // Reserve a relay slot once we know we can talk to the relay.
                for r in relays {
                    if peer_of(&r) == Some(peer_id) {
                        let circuit = r.with(Protocol::P2pCircuit);
                        let already = self.swarm.listeners().any(|l| l.to_string().starts_with(&circuit.to_string()));
                        if !already {
                            if let Err(e) = self.swarm.listen_on(circuit) {
                                tracing::warn!("relay reservation failed: {e}");
                            }
                        }
                    }
                }
            }
            // A relay must know its own address before it can hand out reservations.
            SwarmEvent::Behaviour(BehaviourEvent::Identify(identify::Event::Sent { .. })) => {}
            SwarmEvent::NewExternalAddrCandidate { address } => {
                if self.cfg.relay_server && worth_keeping(&address) {
                    self.swarm.add_external_address(address);
                }
            }
            SwarmEvent::Behaviour(BehaviourEvent::Mdns(mdns::Event::Discovered(found))) => {
                for (peer, addr) in found {
                    self.swarm.behaviour_mut().kad.add_address(&peer, addr.clone());
                    if !self.swarm.is_connected(&peer) {
                        let _ = self.swarm.dial(addr);
                    }
                }
            }
            SwarmEvent::Behaviour(BehaviourEvent::Gossip(gossipsub::Event::Message {
                propagation_source,
                message_id,
                message,
            })) => {
                let acceptance = if !self.gossip_limiter.allow(&propagation_source) {
                    gossipsub::MessageAcceptance::Ignore
                } else {
                    match serde_json::from_slice::<SignedAd>(&message.data) {
                        Ok(ad) if check_ad(&ad).is_ok() => {
                            self.store(ad);
                            gossipsub::MessageAcceptance::Accept
                        }
                        _ => gossipsub::MessageAcceptance::Reject,
                    }
                };
                self.swarm.behaviour_mut().gossip.report_message_validation_result(
                    &message_id,
                    &propagation_source,
                    acceptance,
                );
            }
            SwarmEvent::Behaviour(BehaviourEvent::Gossip(gossipsub::Event::Subscribed { .. })) => {
                if self.own.is_some() {
                    self.publish_own();
                }
            }
            SwarmEvent::Behaviour(BehaviourEvent::Kad(kad::Event::OutboundQueryProgressed {
                id,
                result: kad::QueryResult::GetProviders(r),
                step,
                ..
            })) => {
                if let Some((found, _)) = self.queries.get_mut(&id) {
                    if let Ok(kad::GetProvidersOk::FoundProviders { providers, .. }) = r {
                        found.extend(providers);
                    }
                }
                if step.last {
                    if let Some((found, done)) = self.queries.remove(&id) {
                        let _ = done.send(found);
                    }
                }
            }
            SwarmEvent::Behaviour(BehaviourEvent::Rpc(request_response::Event::Message { peer, message, .. })) => {
                match message {
                    request_response::Message::Request { request, channel, .. } => {
                        if !self.limiter.allow(&peer) {
                            let r = Response::error("rate_limited", "too many requests; slow down");
                            let _ = self.swarm.behaviour_mut().rpc.send_response(channel, r);
                        } else if matches!(request, Request::GetAd) {
                            let r = Response::Ad { ad: self.own.clone() };
                            let _ = self.swarm.behaviour_mut().rpc.send_response(channel, r);
                        } else {
                            let (tx, rx) = oneshot::channel();
                            let inbound = Inbound { peer, request, reply: tx };
                            if self.inbound.try_send(inbound).is_err() {
                                let r = Response::error("unavailable", "this node is not taking requests");
                                let _ = self.swarm.behaviour_mut().rpc.send_response(channel, r);
                            } else {
                                let reply_tx = reply_tx.clone();
                                tokio::spawn(async move {
                                    let r = rx.await.unwrap_or_else(|_| Response::error("internal", "request dropped"));
                                    let _ = reply_tx.send((channel, r)).await;
                                });
                            }
                        }
                    }
                    request_response::Message::Response { request_id, response } => {
                        if let Some(done) = self.requests.remove(&request_id) {
                            let _ = done.send(Ok(response));
                        }
                    }
                }
            }
            SwarmEvent::Behaviour(BehaviourEvent::Rpc(request_response::Event::OutboundFailure {
                request_id,
                error,
                ..
            })) => {
                if let Some(done) = self.requests.remove(&request_id) {
                    let _ = done.send(Err(anyhow!("request failed: {error}")));
                }
            }
            SwarmEvent::Behaviour(BehaviourEvent::Dcutr(e)) => tracing::debug!("hole punch: {e:?}"),
            SwarmEvent::Behaviour(BehaviourEvent::RelayClient(e)) => tracing::debug!("relay: {e:?}"),
            SwarmEvent::OutgoingConnectionError { peer_id, error, .. } => {
                tracing::debug!("dial {peer_id:?} failed: {error}");
            }
            _ => {}
        }
    }
}

/// Loopback is kept (several nodes on one machine); unspecified addresses are not.
fn worth_keeping(a: &Multiaddr) -> bool {
    !a.iter().any(|p| match p {
        Protocol::Ip4(ip) => ip.is_unspecified() || ip.is_link_local(),
        Protocol::Ip6(ip) => ip.is_unspecified(),
        _ => false,
    })
}
