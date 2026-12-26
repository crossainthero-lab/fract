//! The peer-to-peer layer: libp2p over TCP and QUIC, a Kademlia DHT to find
//! hosts, gossip to spread their advertisements, direct request/response to
//! negotiate, and relays plus hole punching for hosts behind NAT.
//!
//! No node is special. A bootstrap node is any node whose address you were
//! given, a relay is any node willing to forward, and peers seen before are
//! remembered so later runs need neither.

pub mod book;
pub mod files;
mod ratelimit;

use anyhow::{anyhow, bail, ensure, Context, Result};
use book::{worth_keeping, AddressBook};
use fract_core::proto::{Request, Response, SignedAd, ADS_TOPIC, PROVIDER_KEY, RPC_PROTOCOL};
use fract_core::{now_unix, Keypair, PeerId};
use futures::StreamExt;
use libp2p::core::{transport::Transport as _, upgrade, ConnectedPoint};
use libp2p::multiaddr::Protocol;
use libp2p::swarm::dial_opts::{DialOpts, PeerCondition};
use libp2p::swarm::{behaviour::toggle::Toggle, ConnectionId, NetworkBehaviour, SwarmEvent};
use libp2p::{
    autonat, connection_limits, dcutr, gossipsub, identify, kad, mdns, noise, ping, pnet, relay, request_response, tcp,
    yamux, StreamProtocol, SwarmBuilder,
};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::num::NonZeroU32;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot};

pub use libp2p::Multiaddr;
pub use libp2p_stream::{Control, IncomingStreams};
pub use ratelimit::{Bucket, PeerLimiter};

const KAD_PROTOCOL: &str = "/fract/kad/1.0.0";
const IDENTIFY_PROTOCOL: &str = "/fract/id/1";
const HOP_PROTOCOL: &str = "/libp2p/circuit/relay/0.2.0/hop";
const AD_RECORD_PREFIX: &[u8] = b"/fract/ad/";
const MAX_CACHED_ADS: usize = 4096;
const MAX_AD_BYTES: usize = 32 * 1024;
/// Longest an advertisement may claim to be valid.
pub const MAX_AD_TTL_SECS: u64 = 3600;
/// Most hosts asked for their advertisement in one search.
const MAX_PROVIDERS: usize = 200;
/// Relays a node behind NAT holds reservations on.
const WANTED_RELAYS: usize = 2;
const PEX_LIMIT: usize = 32;

/// What a relay is willing to carry for others.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RelayLimits {
    /// Peers that may be reachable through this node at once.
    pub max_reservations: usize,
    /// Connections carried at once, in total and per peer.
    pub max_circuits: usize,
    pub max_circuits_per_peer: usize,
    /// A carried connection is cut after this long or this much.
    pub max_circuit_secs: u64,
    pub max_circuit_mb: u64,
}

impl Default for RelayLimits {
    fn default() -> Self {
        Self {
            max_reservations: 64,
            max_circuits: 64,
            max_circuits_per_peer: 16,
            max_circuit_secs: 3600,
            max_circuit_mb: 64,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct NetConfig {
    pub listen: Vec<Multiaddr>,
    /// Entry points, `/…/p2p/<peer id>`. Any FRACT node will do.
    pub bootstrap: Vec<Multiaddr>,
    /// Addresses to advertise that the node cannot detect itself.
    pub external: Vec<Multiaddr>,
    /// Relays to hold a reservation on, so peers can reach a NATed node.
    pub relays: Vec<Multiaddr>,
    /// Offer relaying to others, within these limits.
    pub relay_server: Option<RelayLimits>,
    /// Behind a NAT, find relays among connected peers without being told.
    pub auto_relay: bool,
    /// Only query the DHT; never hold records for others.
    pub client_only: bool,
    /// Find peers on the local network.
    pub mdns: bool,
    /// Where to remember peers between runs.
    pub peers_file: Option<PathBuf>,
    /// Join a private network: only holders of this key can connect. TCP only.
    pub private_key: Option<[u8; 32]>,
}

/// Parse a private network key: 64 hexadecimal characters.
pub fn parse_private_key(text: &str) -> Result<[u8; 32]> {
    let bytes = hex::decode(text.trim()).context("the network key must be 64 hexadecimal characters")?;
    bytes.try_into().map_err(|_| anyhow!("the network key must be 64 hexadecimal characters"))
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
    /// `direct` or `relayed`.
    pub path: String,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct NetStatus {
    pub peer_id: String,
    pub listening: Vec<String>,
    pub connected: usize,
    pub dht_peers: usize,
    pub known_ads: usize,
    pub known_addresses: usize,
    /// `public`, `private` or `unknown`.
    pub nat: String,
    /// Addresses others have confirmed or that you declared.
    pub external: Vec<String>,
    /// How others say they see us.
    pub observed: Vec<String>,
    /// Relays currently holding a reservation for us.
    pub relay_reservations: Vec<String>,
    pub direct_connections: usize,
    pub relayed_connections: usize,
    pub hole_punch_successes: u64,
    pub hole_punch_failures: u64,
    pub relayed_circuits_served: u64,
    pub private_network: bool,
}

#[derive(NetworkBehaviour)]
struct Behaviour {
    limits: connection_limits::Behaviour,
    relay_client: relay::client::Behaviour,
    relay_server: Toggle<relay::Behaviour>,
    dcutr: dcutr::Behaviour,
    autonat: autonat::Behaviour,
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
    FindProviders(mpsc::UnboundedSender<PeerId>),
    FindAd(PeerId, oneshot::Sender<Option<SignedAd>>),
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
    ensure!(a.addrs.len() <= 32 && a.gpus.len() <= 64, "advertisement claims implausible hardware");
    ensure!(
        a.gpus.iter().all(|g| g.vram_mb <= 4 << 20 && g.model.len() <= 128) && a.cpu_cores <= 4096,
        "advertisement claims implausible hardware"
    );
    Ok((signer, a))
}

/// Split `/…/p2p/<id>` into the address and the peer it names.
pub fn peer_of(addr: &Multiaddr) -> Option<PeerId> {
    addr.iter().filter_map(|p| if let Protocol::P2p(id) = p { Some(id) } else { None }).last()
}

pub fn is_relayed(addr: &Multiaddr) -> bool {
    addr.iter().any(|p| p == Protocol::P2pCircuit)
}

fn ad_key(peer: &PeerId) -> kad::RecordKey {
    let mut k = AD_RECORD_PREFIX.to_vec();
    k.extend(peer.to_bytes());
    kad::RecordKey::new(&k)
}

/// A DHT record is kept only if it is a current advertisement, signed by the
/// peer its key names.
fn valid_record(record: &kad::Record) -> Option<SignedAd> {
    if record.value.len() > 2 * MAX_AD_BYTES {
        return None;
    }
    let ad: SignedAd = serde_json::from_slice(&record.value).ok()?;
    let (peer, _) = check_ad(&ad).ok()?;
    (record.key == ad_key(&peer)).then_some(ad)
}

fn behaviour(
    key: &Keypair,
    relay_client: relay::client::Behaviour,
    relay_limits: Option<&RelayLimits>,
    use_mdns: bool,
) -> std::result::Result<Behaviour, Box<dyn std::error::Error + Send + Sync>> {
    let id = key.public().to_peer_id();
    let mut kcfg = kad::Config::new(StreamProtocol::new(KAD_PROTOCOL));
    kcfg.set_query_timeout(Duration::from_secs(15));
    kcfg.set_record_ttl(Some(Duration::from_secs(MAX_AD_TTL_SECS)));
    kcfg.set_provider_record_ttl(Some(Duration::from_secs(MAX_AD_TTL_SECS)));
    kcfg.set_record_filtering(kad::StoreInserts::FilterBoth);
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
    let relay_server = relay_limits.map(|l| {
        let mut cfg = relay::Config {
            max_reservations: l.max_reservations,
            max_circuits: l.max_circuits,
            max_circuits_per_peer: l.max_circuits_per_peer,
            max_circuit_duration: Duration::from_secs(l.max_circuit_secs),
            max_circuit_bytes: l.max_circuit_mb.saturating_mul(1024 * 1024),
            ..Default::default()
        };
        // Every command a client runs opens new circuits. libp2p's default of 30
        // and then one every two minutes locks an ordinary user out; how many
        // are open at once is limited above.
        cfg.circuit_src_rate_limiters.clear();
        let cfg = cfg
            .circuit_src_per_peer(NonZeroU32::new(120).expect("not zero"), Duration::from_secs(2))
            .circuit_src_per_ip(NonZeroU32::new(240).expect("not zero"), Duration::from_secs(1));
        relay::Behaviour::new(id, cfg)
    });
    Ok(Behaviour {
        limits: connection_limits::Behaviour::new(limits),
        relay_client,
        relay_server: relay_server.into(),
        dcutr: dcutr::Behaviour::new(id),
        autonat: autonat::Behaviour::new(
            id,
            autonat::Config {
                boot_delay: Duration::from_secs(3),
                retry_interval: Duration::from_secs(30),
                ..Default::default()
            },
        ),
        identify: identify::Behaviour::new(
            identify::Config::new(IDENTIFY_PROTOCOL.into(), key.public())
                .with_agent_version(format!("fract/{}", env!("CARGO_PKG_VERSION"))),
        ),
        ping: ping::Behaviour::default(),
        kad: kad::Behaviour::with_config(id, kad::store::MemoryStore::new(id), kcfg),
        gossip: gossipsub::Behaviour::new(gossipsub::MessageAuthenticity::Signed(key.clone()), gcfg)?,
        mdns: use_mdns.then(|| mdns::tokio::Behaviour::new(mdns::Config::default(), id)).transpose()?.into(),
        rpc: request_response::json::Behaviour::new(
            [(StreamProtocol::new(RPC_PROTOCOL), request_response::ProtocolSupport::Full)],
            request_response::Config::default().with_request_timeout(Duration::from_secs(60)),
        ),
        stream: libp2p_stream::Behaviour::new(),
    })
}

fn build_swarm(key: Keypair, cfg: &NetConfig) -> Result<libp2p::Swarm<Behaviour>> {
    let limits = cfg.relay_server.clone();
    let use_mdns = cfg.mdns;
    let make = move |key: &Keypair, relay_client| behaviour(key, relay_client, limits.as_ref(), use_mdns);
    // Idle connections are kept a while so relayed peers can be hole punched.
    let idle = |c: libp2p::swarm::Config| c.with_idle_connection_timeout(Duration::from_secs(60));
    let tcp = || tcp::Config::default().nodelay(true);
    let builder = SwarmBuilder::with_existing_identity(key).with_tokio();
    Ok(match cfg.private_key {
        None => builder
            .with_tcp(tcp(), noise::Config::new, yamux::Config::default)?
            .with_quic()
            .with_dns()
            .context("cannot read this machine's DNS settings (/etc/resolv.conf)")?
            .with_relay_client(noise::Config::new, yamux::Config::default)?
            .with_behaviour(make)?
            .with_swarm_config(idle)
            .build(),
        // Every connection is first encrypted with the shared key, so nothing
        // can be learned or said without it.
        Some(psk) => builder
            .with_other_transport(|key| {
                let psk = pnet::PreSharedKey::new(psk);
                Ok::<_, Box<dyn std::error::Error + Send + Sync>>(
                    tcp::tokio::Transport::new(tcp())
                        .and_then(move |socket, _| pnet::PnetConfig::new(psk).handshake(socket))
                        .upgrade(upgrade::Version::V1Lazy)
                        .authenticate(noise::Config::new(key)?)
                        .multiplex(yamux::Config::default()),
                )
            })?
            .with_dns()?
            .with_relay_client(noise::Config::new, yamux::Config::default)?
            .with_behaviour(make)?
            .with_swarm_config(idle)
            .build(),
    })
}

/// Connect to every peer named in `addrs` that we are not already connected or
/// connecting to, trying all of its addresses in one attempt.
fn dial_each_peer(swarm: &mut libp2p::Swarm<Behaviour>, addrs: Vec<Multiaddr>) {
    let me = *swarm.local_peer_id();
    let mut by_peer: BTreeMap<PeerId, Vec<Multiaddr>> = BTreeMap::new();
    for a in addrs {
        if let Some(id) = peer_of(&a).filter(|id| *id != me) {
            let list = by_peer.entry(id).or_default();
            if !list.contains(&a) {
                list.push(a);
            }
        }
    }
    for (id, list) in by_peer {
        let opts = DialOpts::peer_id(id).addresses(list).condition(PeerCondition::DisconnectedAndNotDialing).build();
        if let Err(e) = swarm.dial(opts) {
            tracing::trace!("not dialling {id}: {e}");
        }
    }
}

impl Node {
    pub async fn start(key: Keypair, cfg: NetConfig) -> Result<(Node, mpsc::Receiver<Inbound>)> {
        let mut swarm = build_swarm(key, &cfg)?;
        let peer_id = *swarm.local_peer_id();
        swarm.behaviour_mut().gossip.subscribe(&gossipsub::IdentTopic::new(ADS_TOPIC))?;
        // Every listening node serves the DHT; one-shot clients only query it.
        let client_only = cfg.client_only || (cfg.listen.is_empty() && cfg.relays.is_empty());
        let mode = if client_only { kad::Mode::Client } else { kad::Mode::Server };
        swarm.behaviour_mut().kad.set_mode(Some(mode));
        for a in &cfg.listen {
            // A private network has no QUIC, and a machine may lack IPv6.
            if cfg.private_key.is_some() && a.iter().any(|p| matches!(p, Protocol::Udp(_))) {
                continue;
            }
            if let Err(e) = swarm.listen_on(a.clone()) {
                if a.iter().any(|p| matches!(p, Protocol::Ip6(_))) {
                    tracing::debug!("no IPv6 listener on {a}: {e}");
                    continue;
                }
                return Err(e).with_context(|| format!("cannot listen on {a}"));
            }
        }
        for a in &cfg.external {
            swarm.add_external_address(a.clone());
        }

        let mut book = AddressBook::load(cfg.peers_file.clone());
        for a in &cfg.bootstrap {
            match peer_of(a) {
                Some(id) if id != peer_id => {
                    book.heard(a);
                }
                Some(_) => {}
                None => tracing::warn!("ignoring {a}: it does not name a peer (/p2p/<id>)"),
            }
        }
        let first: Vec<Multiaddr> = cfg.bootstrap.iter().cloned().chain(book.due(16)).collect();
        dial_each_peer(&mut swarm, first);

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
            record_queries: HashMap::new(),
            pex: HashSet::new(),
            infos: HashMap::new(),
            servers: HashSet::new(),
            hops: HashSet::new(),
            connections: HashMap::new(),
            relays: HashMap::new(),
            observed: Vec::new(),
            book,
            limiter: PeerLimiter::new(50.0, 20.0),
            gossip_limiter: PeerLimiter::new(100.0, 20.0),
            connected_once: false,
            hole_punches: (0, 0),
            circuits_served: 0,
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

    /// One provider's advertisement: asked directly if it can be reached, and
    /// otherwise read from the DHT, which also says where to reach it.
    async fn advertisement_of(&self, p: PeerId, wait: Duration) -> Option<SignedAd> {
        let direct = async {
            match tokio::time::timeout(wait, self.request(p, Request::GetAd)).await {
                Ok(Ok(Response::Ad { ad: Some(ad) })) => Some(ad),
                _ => None,
            }
        };
        // A host may only answer for itself.
        let valid = |ad: &SignedAd| check_ad(ad).is_ok_and(|(signer, _)| signer == p);
        if let Some(ad) = direct.await.filter(valid) {
            return Some(ad);
        }
        let record = tokio::time::timeout(wait, self.ask(|r| Command::FindAd(p, r))).await.ok()?.ok()?;
        tracing::debug!("discovery: {p} did not answer; record in the DHT: {}", record.is_some());
        let record = record?;
        if !valid(&record) {
            return None;
        }
        let (_, a) = check_ad(&record).ok()?;
        let addrs: Vec<Multiaddr> = a.addrs.iter().filter_map(|s| s.parse().ok()).take(12).collect();
        self.add_addresses(p, addrs).await.ok()?;
        Some(record)
    }

    /// Collect current advertisements from the DHT and from gossip.
    pub async fn discover(&self, wait: Duration) -> Result<Vec<SignedAd>> {
        // A node that has just started needs a moment to reach anyone at all.
        let start = std::time::Instant::now();
        while self.status().await?.connected == 0 && start.elapsed() < wait {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        tokio::time::sleep(Duration::from_millis(400)).await;
        let mut providers = HashSet::new();
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            let (found, mut providers_found) = mpsc::unbounded_channel();
            self.tx.send(Command::FindProviders(found)).await.map_err(|_| anyhow!("network is shut down"))?;
            while let Ok(Some(p)) = tokio::time::timeout_at(deadline, providers_found.recv()).await {
                providers.insert(p);
            }
            providers.remove(&self.peer_id);
            // The first peer to connect may know nothing: a plain libp2p node
            // used for relaying, say. Ask again while there is time.
            let pause = Duration::from_millis(500);
            if !providers.is_empty() || tokio::time::Instant::now() + pause >= deadline {
                break;
            }
            tokio::time::sleep(pause).await;
        }
        tracing::debug!("discovery: {} provider(s)", providers.len());
        let fetches: Vec<_> =
            providers.into_iter().take(MAX_PROVIDERS).map(|p| self.advertisement_of(p, wait)).collect();
        let found: Vec<Option<SignedAd>> = futures::stream::iter(fetches).buffer_unordered(32).collect().await;
        for ad in found.into_iter().flatten() {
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
    queries: HashMap<kad::QueryId, mpsc::UnboundedSender<PeerId>>,
    record_queries: HashMap<kad::QueryId, (Option<SignedAd>, oneshot::Sender<Option<SignedAd>>)>,
    pex: HashSet<request_response::OutboundRequestId>,
    infos: HashMap<PeerId, (Option<String>, Vec<Multiaddr>)>,
    /// Connected peers that serve the DHT.
    servers: HashSet<PeerId>,
    /// Connected peers that offer relaying.
    hops: HashSet<PeerId>,
    /// Every live connection and whether it goes through a relay.
    connections: HashMap<ConnectionId, (PeerId, bool)>,
    /// Relays we hold, or are asking for, a reservation on.
    relays: HashMap<libp2p::core::transport::ListenerId, (PeerId, bool)>,
    observed: Vec<Multiaddr>,
    book: AddressBook,
    limiter: PeerLimiter,
    gossip_limiter: PeerLimiter,
    connected_once: bool,
    hole_punches: (u64, u64),
    circuits_served: u64,
}

type Reply = (request_response::ResponseChannel<Response>, Response);

impl Task {
    async fn run(mut self, mut rx: mpsc::Receiver<Command>) {
        let (reply_tx, mut reply_rx) = mpsc::channel::<Reply>(64);
        let mut tick = tokio::time::interval(Duration::from_secs(30));
        let mut quick = tokio::time::interval(Duration::from_secs(5));
        let mut early = tokio::time::interval(Duration::from_secs(2));
        loop {
            tokio::select! {
                event = self.swarm.select_next_some() => self.on_event(event, &reply_tx),
                Some((channel, response)) = reply_rx.recv() => {
                    let _ = self.swarm.behaviour_mut().rpc.send_response(channel, response);
                }
                cmd = rx.recv() => match cmd {
                    Some(Command::Shutdown(done)) => { self.book.save(); let _ = done.send(()); break }
                    Some(c) => self.on_command(c),
                    None => { self.book.save(); break }
                },
                _ = tick.tick() => self.maintain(),
                _ = quick.tick() => self.reconnect(),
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
        // A lost bootstrap connection is retried; others keep us going.
        let wanted: Vec<Multiaddr> = self.cfg.bootstrap.iter().chain(&self.cfg.relays).cloned().collect();
        dial_each_peer(&mut self.swarm, wanted);
        if self.own.is_some() {
            self.publish_own();
        }
        self.find_relays();
        self.book.save();
    }

    /// Cut off from everyone (a partition, a sleeping laptop, a dead bootstrap
    /// node): try whatever addresses are remembered.
    fn reconnect(&mut self) {
        if self.swarm.connected_peers().count() >= 2 {
            return;
        }
        let due = self.book.due(8);
        dial_each_peer(&mut self.swarm, due);
    }

    fn reserve(&mut self, relay: Multiaddr) {
        let Some(peer) = peer_of(&relay) else { return };
        if self.relays.values().any(|(p, _)| *p == peer) {
            return;
        }
        match self.swarm.listen_on(relay.with(Protocol::P2pCircuit)) {
            Ok(id) => {
                self.relays.insert(id, (peer, false));
            }
            Err(e) => tracing::warn!("relay reservation failed: {e}"),
        }
    }

    /// Behind a NAT with too few relays, borrow one from among connected peers.
    fn find_relays(&mut self) {
        let private = matches!(self.swarm.behaviour().autonat.nat_status(), autonat::NatStatus::Private);
        if !self.cfg.auto_relay || !private || !self.cfg.relays.is_empty() || self.relays.len() >= WANTED_RELAYS {
            return;
        }
        let taken: HashSet<PeerId> = self.relays.values().map(|r| r.0).collect();
        let candidates: Vec<Multiaddr> = self
            .book
            .good(64)
            .into_iter()
            .filter(|a| !is_relayed(a))
            .filter(|a| peer_of(a).is_some_and(|p| !taken.contains(&p) && self.hops.contains(&p)))
            .collect();
        let mut chosen = taken.len();
        let mut seen = HashSet::new();
        for a in candidates {
            if chosen >= WANTED_RELAYS {
                break;
            }
            if peer_of(&a).is_some_and(|p| seen.insert(p)) {
                self.reserve(a);
                chosen += 1;
            }
        }
    }

    fn publish_own(&mut self) {
        let Some(ad) = &self.own else { return };
        let Ok(data) = serde_json::to_vec(ad) else { return };
        let topic = gossipsub::IdentTopic::new(ADS_TOPIC);
        if let Err(e) = self.swarm.behaviour_mut().gossip.publish(topic, data.clone()) {
            tracing::trace!("gossip publish: {e}");
        }
        let me = *self.swarm.local_peer_id();
        let kad = &mut self.swarm.behaviour_mut().kad;
        if let Err(e) = kad.start_providing(kad::RecordKey::new(&PROVIDER_KEY)) {
            tracing::warn!("cannot announce in the DHT: {e}");
        }
        let lifetime = ad.verify().map(|(a, _)| a.expires.saturating_sub(now_unix())).unwrap_or(0);
        let record = kad::Record {
            key: ad_key(&me),
            value: data,
            publisher: Some(me),
            expires: Some(Instant::now() + Duration::from_secs(lifetime.min(MAX_AD_TTL_SECS))),
        };
        if let Err(e) = kad.put_record(record, kad::Quorum::One) {
            tracing::debug!("cannot store the advertisement in the DHT: {e}");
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

    fn path_to(&self, peer: &PeerId) -> &'static str {
        if self.connections.values().any(|(p, relayed)| p == peer && !relayed) {
            "direct"
        } else {
            "relayed"
        }
    }

    fn status(&mut self) -> NetStatus {
        let dht_peers = self.swarm.behaviour_mut().kad.kbuckets().map(|b| b.num_entries()).sum();
        let nat = match self.swarm.behaviour().autonat.nat_status() {
            autonat::NatStatus::Public(_) => "public",
            autonat::NatStatus::Private => "private",
            autonat::NatStatus::Unknown => "unknown",
        };
        let relayed = self.connections.values().filter(|c| c.1).count();
        NetStatus {
            peer_id: self.swarm.local_peer_id().to_string(),
            listening: self.swarm.listeners().map(ToString::to_string).collect(),
            connected: self.swarm.connected_peers().count(),
            dht_peers,
            known_ads: self.ads.len(),
            known_addresses: self.book.len(),
            nat: nat.into(),
            external: self.swarm.external_addresses().map(ToString::to_string).collect(),
            observed: self.observed.iter().map(ToString::to_string).collect(),
            relay_reservations: self.relays.values().filter(|r| r.1).map(|r| r.0.to_string()).collect(),
            direct_connections: self.connections.len() - relayed,
            relayed_connections: relayed,
            hole_punch_successes: self.hole_punches.0,
            hole_punch_failures: self.hole_punches.1,
            relayed_circuits_served: self.circuits_served,
            private_network: self.cfg.private_key.is_some(),
        }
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
                for a in addrs.into_iter().take(12) {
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
                let me = *self.swarm.local_peer_id();
                let kad = &mut self.swarm.behaviour_mut().kad;
                kad.stop_providing(&kad::RecordKey::new(&PROVIDER_KEY));
                kad.remove_record(&ad_key(&me));
            }
            Command::FindProviders(done) => {
                let id = self.swarm.behaviour_mut().kad.get_providers(kad::RecordKey::new(&PROVIDER_KEY));
                self.queries.insert(id, done);
            }
            Command::FindAd(peer, done) => {
                let id = self.swarm.behaviour_mut().kad.get_record(ad_key(&peer));
                self.record_queries.insert(id, (None, done));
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
                            path: self.path_to(p).into(),
                        }
                    })
                    .collect();
                let _ = done.send(peers);
            }
            Command::Status(done) => {
                let status = self.status();
                let _ = done.send(status);
            }
            Command::Shutdown(_) => {}
        }
    }

    fn on_event(&mut self, event: SwarmEvent<BehaviourEvent>, reply_tx: &mpsc::Sender<Reply>) {
        match event {
            SwarmEvent::NewListenAddr { listener_id, mut address } => {
                if peer_of(&address).is_none() {
                    address.push(Protocol::P2p(*self.swarm.local_peer_id()));
                }
                if let Some(r) = self.relays.get_mut(&listener_id) {
                    r.1 = true;
                }
                let mut listening = self.listening.lock().unwrap_or_else(|e| e.into_inner());
                if !listening.contains(&address) {
                    listening.push(address);
                }
                drop(listening);
                if self.own.is_some() {
                    self.publish_own();
                }
            }
            SwarmEvent::ExpiredListenAddr { address, .. } => {
                let me = *self.swarm.local_peer_id();
                self.listening
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .retain(|a| a != &address && a != &address.clone().with(Protocol::P2p(me)));
            }
            SwarmEvent::ListenerClosed { listener_id, addresses, .. } => {
                let me = *self.swarm.local_peer_id();
                self.listening
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .retain(|a| !addresses.iter().any(|x| a == x || *a == x.clone().with(Protocol::P2p(me))));
                // The relay refused or went away. The next maintenance round
                // tries again, so a refusal cannot turn into a busy loop.
                self.relays.remove(&listener_id);
            }
            SwarmEvent::ConnectionEstablished { peer_id, connection_id, endpoint, .. } => {
                let relayed = endpoint.is_relayed();
                self.connections.insert(connection_id, (peer_id, relayed));
                if let ConnectedPoint::Dialer { address, .. } = &endpoint {
                    if !relayed {
                        self.book.worked(peer_id, address);
                    }
                }
            }
            SwarmEvent::ConnectionClosed { peer_id, connection_id, num_established, .. } => {
                self.connections.remove(&connection_id);
                if num_established == 0 {
                    self.infos.remove(&peer_id);
                    self.servers.remove(&peer_id);
                    self.hops.remove(&peer_id);
                }
            }
            SwarmEvent::Behaviour(BehaviourEvent::Identify(identify::Event::Received { peer_id, info, .. })) => {
                if info.protocols.iter().any(|p| p.as_ref() == KAD_PROTOCOL) {
                    self.servers.insert(peer_id);
                    for a in info.listen_addrs.iter().take(8) {
                        self.swarm.behaviour_mut().kad.add_address(&peer_id, a.clone());
                    }
                    if !self.infos.contains_key(&peer_id) && self.book.len() < 200 {
                        let id = self.swarm.behaviour_mut().rpc.send_request(&peer_id, Request::Peers);
                        self.pex.insert(id);
                    }
                }
                // AutoNAT needs to know who else can dial back.
                if let Some(a) = info.listen_addrs.first() {
                    self.swarm.behaviour_mut().autonat.add_server(peer_id, Some(a.clone()));
                }
                if !self.observed.contains(&info.observed_addr) {
                    if self.observed.len() >= 8 {
                        self.observed.remove(0);
                    }
                    self.observed.push(info.observed_addr.clone());
                }
                let hop = info.protocols.iter().any(|p| p.as_ref() == HOP_PROTOCOL);
                if hop {
                    self.hops.insert(peer_id);
                }
                let relays = self.cfg.relays.clone();
                self.infos.insert(peer_id, (Some(info.agent_version), info.listen_addrs));
                // Reserve a relay slot once we know we can talk to the relay.
                for r in relays {
                    if peer_of(&r) == Some(peer_id) {
                        self.reserve(r);
                    }
                }
                if hop {
                    self.find_relays();
                }
            }
            // A peer whose address changed leaves a dead connection behind, and a
            // relay would go on sending clients down it.
            SwarmEvent::Behaviour(BehaviourEvent::Ping(ping::Event { connection, result: Err(e), .. }))
                if !matches!(e, ping::Failure::Unsupported) =>
            {
                tracing::debug!("closing a connection that stopped answering: {e}");
                self.swarm.close_connection(connection);
            }
            SwarmEvent::Behaviour(BehaviourEvent::Autonat(autonat::Event::StatusChanged { new, .. })) => {
                tracing::debug!("reachability: {new:?}");
                if matches!(new, autonat::NatStatus::Private) {
                    // Nobody can dial us, so do not hold other people's records.
                    if !self.cfg.client_only && self.cfg.relay_server.is_none() && self.cfg.external.is_empty() {
                        self.swarm.behaviour_mut().kad.set_mode(Some(kad::Mode::Client));
                    }
                    self.find_relays();
                }
            }
            // A relay must know its own address before it can hand out reservations.
            SwarmEvent::NewExternalAddrCandidate { address } => {
                if self.cfg.relay_server.is_some()
                    && self.cfg.external.is_empty()
                    && worth_keeping(&address)
                    && self.swarm.external_addresses().count() < 8
                {
                    self.swarm.add_external_address(address);
                }
            }
            SwarmEvent::Behaviour(BehaviourEvent::RelayServer(relay::Event::CircuitReqAccepted { .. })) => {
                self.circuits_served += 1;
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
                            self.learn_addresses(&ad);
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
            SwarmEvent::Behaviour(BehaviourEvent::Kad(kad::Event::InboundRequest { request })) => match request {
                kad::InboundRequest::PutRecord { source, record: Some(record), .. } => {
                    if self.gossip_limiter.allow(&source) && valid_record(&record).is_some() {
                        use kad::store::RecordStore;
                        let _ = self.swarm.behaviour_mut().kad.store_mut().put(record);
                    }
                }
                kad::InboundRequest::AddProvider { record: Some(record) } => {
                    use kad::store::RecordStore;
                    if record.key == kad::RecordKey::new(&PROVIDER_KEY) {
                        let _ = self.swarm.behaviour_mut().kad.store_mut().add_provider(record);
                    }
                }
                _ => {}
            },
            SwarmEvent::Behaviour(BehaviourEvent::Kad(kad::Event::OutboundQueryProgressed {
                id,
                result,
                step,
                ..
            })) => match result {
                kad::QueryResult::GetProviders(r) => {
                    if let Some(found) = self.queries.get(&id) {
                        if let Ok(kad::GetProvidersOk::FoundProviders { providers, .. }) = r {
                            for p in providers {
                                let _ = found.send(p);
                            }
                        }
                    }
                    if step.last {
                        self.queries.remove(&id);
                    }
                }
                kad::QueryResult::GetRecord(r) => {
                    if let Some((best, _)) = self.record_queries.get_mut(&id) {
                        if let Ok(kad::GetRecordOk::FoundRecord(found)) = r {
                            // Keep the newest of the copies that check out.
                            let newer = |a: &SignedAd| a.verify().map(|(a, _)| a.seq).unwrap_or(0);
                            if let Some(ad) = valid_record(&found.record) {
                                if best.as_ref().is_none_or(|b| newer(&ad) > newer(b)) {
                                    *best = Some(ad);
                                }
                            }
                        }
                    }
                    if step.last {
                        if let Some((best, done)) = self.record_queries.remove(&id) {
                            let _ = done.send(best);
                        }
                    }
                }
                _ => {}
            },
            SwarmEvent::Behaviour(BehaviourEvent::Rpc(request_response::Event::Message { peer, message, .. })) => {
                match message {
                    request_response::Message::Request { request, channel, .. } => {
                        let answer = if !self.limiter.allow(&peer) {
                            Some(Response::error("rate_limited", "too many requests; slow down"))
                        } else if matches!(request, Request::GetAd) {
                            Some(Response::Ad { ad: self.own.clone() })
                        } else if matches!(request, Request::Peers) {
                            Some(Response::Peers { addrs: self.exchangeable(&peer) })
                        } else {
                            None
                        };
                        if let Some(r) = answer {
                            let _ = self.swarm.behaviour_mut().rpc.send_response(channel, r);
                            return;
                        }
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
                    request_response::Message::Response { request_id, response } => {
                        if self.pex.remove(&request_id) {
                            if let Response::Peers { addrs } = response {
                                for a in addrs.iter().take(PEX_LIMIT).filter_map(|a| a.parse().ok()) {
                                    self.book.heard(&a);
                                }
                            }
                        } else if let Some(done) = self.requests.remove(&request_id) {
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
                self.pex.remove(&request_id);
                if let Some(done) = self.requests.remove(&request_id) {
                    let _ = done.send(Err(anyhow!("request failed: {error}")));
                }
            }
            SwarmEvent::Behaviour(BehaviourEvent::Dcutr(e)) => {
                tracing::debug!("hole punch: {e:?}");
                match e.result {
                    Ok(_) => self.hole_punches.0 += 1,
                    Err(_) => self.hole_punches.1 += 1,
                }
            }
            SwarmEvent::Behaviour(BehaviourEvent::RelayClient(e)) => tracing::debug!("relay: {e:?}"),
            SwarmEvent::OutgoingConnectionError { peer_id, error, .. } => {
                tracing::debug!("dial {peer_id:?} failed: {error}");
                if let libp2p::swarm::DialError::Transport(tried) = &error {
                    for (a, _) in tried {
                        self.book.failed(a);
                    }
                }
            }
            _ => {}
        }
    }

    /// Addresses to tell `asker` about: nodes that serve the network, never
    /// one-shot clients.
    fn exchangeable(&self, asker: &PeerId) -> Vec<String> {
        let mut out: Vec<Multiaddr> = Vec::new();
        for (peer, (_, addrs)) in &self.infos {
            if peer != asker && self.servers.contains(peer) {
                out.extend(
                    addrs.iter().filter(|a| worth_keeping(a)).take(3).filter_map(|a| a.clone().with_p2p(*peer).ok()),
                );
            }
        }
        out.extend(self.book.good(PEX_LIMIT));
        out.retain(|a| peer_of(a) != Some(*asker));
        let mut seen = HashSet::new();
        out.into_iter().filter(|a| seen.insert(a.clone())).take(PEX_LIMIT).map(|a| a.to_string()).collect()
    }

    /// Where an advertisement says its host can be dialled.
    fn learn_addresses(&mut self, ad: &SignedAd) {
        let Ok((peer, a)) = check_ad(ad) else { return };
        if peer == *self.swarm.local_peer_id() {
            return;
        }
        for addr in a.addrs.iter().take(12).filter_map(|s| s.parse::<Multiaddr>().ok()) {
            self.swarm.add_peer_address(peer, addr);
        }
    }
}
