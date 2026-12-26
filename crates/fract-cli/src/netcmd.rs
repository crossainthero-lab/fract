//! `fract network …`, `fract relay start` and `fract node run`.

use crate::{ui, Ctx};
use anyhow::{bail, ensure, Context, Result};
use clap::{Args, Subcommand};
use fract_client::ClientConfig;
use fract_core::proto::{Request, Response};
use fract_host::HostConfig;
use fract_net::{Multiaddr, NetConfig, Node, RelayLimits};
use serde_json::{json, Value};
use std::time::{Duration, Instant};

#[derive(Subcommand)]
pub enum NetworkCmd {
    /// Whether this machine can reach the network.
    Status,
    /// Peers currently connected.
    Peers,
    /// Check reachability, NAT, relays and bootstrap nodes, and say what to fix.
    Diagnostics {
        /// How long to watch before reporting.
        #[arg(long, default_value_t = 12)]
        seconds: u64,
        /// Also connect to this peer and report the path to it (repeatable).
        #[arg(long)]
        peer: Vec<String>,
        /// Leave IP addresses out, for output you will share.
        #[arg(long)]
        redact: bool,
    },
    /// The nodes you join the network through.
    Bootstrap {
        #[command(subcommand)]
        command: BootstrapCmd,
    },
    /// Make a key for a private network. Share it only with its members.
    Key,
}

#[derive(Subcommand)]
pub enum BootstrapCmd {
    /// Join through this node as well (an address ending in /p2p/<id>).
    Add { address: String },
    /// Stop using a node.
    Remove { address: String },
    /// Show the configured nodes.
    List,
}

#[derive(Args, Clone)]
pub struct NodeArgs {
    /// Multiaddresses to listen on.
    #[arg(long, default_values_t = [
        "/ip4/0.0.0.0/tcp/4600".to_string(),
        "/ip4/0.0.0.0/udp/4600/quic-v1".to_string(),
        "/ip6/::/tcp/4600".to_string(),
        "/ip6/::/udp/4600/quic-v1".to_string(),
    ])]
    pub listen: Vec<String>,
    /// Other nodes to join.
    #[arg(long)]
    pub bootstrap: Vec<String>,
    /// Public addresses of this node.
    #[arg(long)]
    pub external: Vec<String>,
    /// The key of a private network (64 hex characters).
    #[arg(long, env = "FRACT_NETWORK_KEY", hide_env_values = true)]
    pub network_key: Option<String>,
}

#[derive(Args, Clone)]
pub struct RelayArgs {
    #[command(flatten)]
    pub node: NodeArgs,
    /// Peers that may be reachable through this relay at once.
    #[arg(long, default_value_t = 64)]
    pub max_reservations: usize,
    /// Connections carried at once.
    #[arg(long, default_value_t = 64)]
    pub max_circuits: usize,
    /// MiB a carried connection may move before it is cut.
    #[arg(long, default_value_t = 64)]
    pub max_circuit_mb: u64,
    /// Connections carried at once for any one peer.
    #[arg(long, default_value_t = 16)]
    pub max_circuits_per_peer: usize,
    /// Seconds a carried connection may last.
    #[arg(long, default_value_t = 3600)]
    pub max_circuit_secs: u64,
}

#[derive(Subcommand)]
pub enum RelayCmd {
    /// Carry traffic for peers that cannot be reached directly. Runs until
    /// interrupted.
    Start(RelayArgs),
}

fn parse(v: &[String]) -> Result<Vec<Multiaddr>> {
    v.iter().map(|a| a.parse().with_context(|| format!("bad multiaddr {a:?}"))).collect()
}

/// A standalone node: DHT, bootstrap, peer exchange and, if asked, relay.
pub async fn node_run(ctx: &Ctx, args: NodeArgs, relay: Option<RelayLimits>) -> Result<()> {
    let relaying = relay.clone();
    let cfg = NetConfig {
        listen: parse(&args.listen)?,
        bootstrap: parse(&args.bootstrap)?,
        external: parse(&args.external)?,
        relay_server: relay,
        mdns: false,
        peers_file: Some(ctx.home.join("node").join("peers.json")),
        private_key: args.network_key.as_deref().map(fract_net::parse_private_key).transpose()?,
        ..Default::default()
    };
    let (node, mut inbound) = Node::start(ctx.key("node")?, cfg).await?;
    for a in node.wait_listening().await? {
        println!("{a}");
    }
    if let Some(l) = relaying {
        eprintln!(
            "Relaying: {} reservations, {} connections at once, each at most {} MB or {} s.",
            l.max_reservations, l.max_circuits, l.max_circuit_mb, l.max_circuit_secs
        );
    }
    let dir = ctx.home.join("node");
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    loop {
        tokio::select! {
            Some(i) = inbound.recv() => {
                // A plain node only keeps and serves ratings.
                let r = match i.request {
                    Request::Rate { attestation } => match fract_host::control::store_attestation(&dir, i.peer, attestation) {
                        Ok(()) => Response::Ok,
                        Err(e) => Response::error("refused", e),
                    },
                    Request::Attestations { subject } => Response::Attestations { items: fract_host::control::attestations(&dir, &subject) },
                    _ => Response::error("unavailable", "this node does not host compute"),
                };
                let _ = i.reply.send(r);
            }
            _ = tokio::signal::ctrl_c() => break,
            _ = term.recv() => break,
        }
    }
    node.shutdown().await;
    Ok(())
}

pub async fn relay(ctx: &Ctx, cmd: RelayCmd) -> Result<()> {
    let RelayCmd::Start(a) = cmd;
    let limits = RelayLimits {
        max_reservations: a.max_reservations,
        max_circuits: a.max_circuits,
        max_circuit_mb: a.max_circuit_mb,
        max_circuit_secs: a.max_circuit_secs,
        max_circuits_per_peer: a.max_circuits_per_peer,
    };
    node_run(ctx, a.node, Some(limits)).await
}

fn client_config(ctx: &Ctx) -> Result<ClientConfig> {
    ClientConfig::load(&ctx.client_config())
}

/// A short-lived node configured like the client.
async fn observer(ctx: &Ctx) -> Result<Node> {
    let dir = ctx.client_dir();
    std::fs::create_dir_all(&dir)?;
    let cfg = client_config(ctx)?.net_config(dir.join("peers.json"))?;
    Ok(Node::start(ctx.key("client")?, cfg).await?.0)
}

/// Replace the address in `/ip4/x` and `/ip6/x` segments.
pub fn redact(address: &str) -> String {
    let mut parts: Vec<&str> = address.split('/').collect();
    for i in 1..parts.len() {
        if matches!(parts[i - 1], "ip4" | "ip6" | "dns4" | "dns6" | "dns") {
            parts[i] = "…";
        }
    }
    parts.join("/")
}

/// The running host's view if there is one, otherwise a fresh node's.
async fn snapshot(ctx: &Ctx, wait: Duration) -> Result<(Value, Value)> {
    let dir = ctx.host_dir();
    if let Ok(s) = fract_host::send_control(&dir, &json!({"cmd": "status"})).await {
        let p = fract_host::send_control(&dir, &json!({"cmd": "peers"})).await?;
        return Ok((s["network"].clone(), p["peers"].clone()));
    }
    let node = observer(ctx).await?;
    tokio::time::sleep(wait).await;
    let status = serde_json::to_value(node.status().await?)?;
    let peers = serde_json::to_value(node.peers().await?)?;
    node.shutdown().await;
    Ok((status, peers))
}

fn strings(v: &Value) -> Vec<String> {
    v.as_array().into_iter().flatten().filter_map(|x| x.as_str().map(str::to_string)).collect()
}

pub async fn run(ctx: &Ctx, cmd: NetworkCmd) -> Result<()> {
    match cmd {
        NetworkCmd::Status => status(ctx).await,
        NetworkCmd::Peers => peers(ctx).await,
        NetworkCmd::Diagnostics { seconds, peer, redact } => diagnostics(ctx, seconds, peer, redact).await,
        NetworkCmd::Bootstrap { command } => bootstrap(ctx, command),
        NetworkCmd::Key => {
            let key: [u8; 32] = rand::random();
            let key: String = key.iter().map(|b| format!("{b:02x}")).collect();
            if ctx.json {
                return ui::print_json(&json!({"private_key": key}));
            }
            println!("{key}");
            eprintln!(
                "\nMembers put it in client.toml as `private_key`, in host.toml under [net] as `private_key`,\n\
                 and give relays and bootstrap nodes `--network-key`. Private networks use TCP only."
            );
            Ok(())
        }
    }
}

async fn status(ctx: &Ctx) -> Result<()> {
    let (status, _) = snapshot(ctx, Duration::from_secs(3)).await?;
    if ctx.json {
        return ui::print_json(&status);
    }
    let n = status["connected"].as_u64().unwrap_or(0);
    ui::fields(&[
        ("Peer id", status["peer_id"].as_str().unwrap_or("").into()),
        ("Connected", format!("{n} peer(s)")),
        ("Reachability", status["nat"].as_str().unwrap_or("unknown").into()),
        ("DHT entries", status["dht_peers"].to_string()),
        ("Addresses remembered", status["known_addresses"].to_string()),
    ]);
    if n == 0 {
        println!("\nNobody found. Add an entry point with `fract network bootstrap add <address>`,\nor run `fract network diagnostics` to see why.");
    }
    Ok(())
}

async fn peers(ctx: &Ctx) -> Result<()> {
    let (_, peers) = snapshot(ctx, Duration::from_secs(3)).await?;
    if ctx.json {
        return ui::print_json(&peers);
    }
    let rows: Vec<Vec<String>> = peers
        .as_array()
        .into_iter()
        .flatten()
        .map(|p| {
            vec![
                p["peer"].as_str().unwrap_or("").into(),
                p["agent"].as_str().unwrap_or("").into(),
                p["path"].as_str().unwrap_or("").into(),
                p["addrs"][0].as_str().unwrap_or("").into(),
            ]
        })
        .collect();
    if rows.is_empty() {
        println!("No peers connected.");
    } else {
        ui::table(&["Peer", "Software", "Path", "Address"], &rows);
    }
    Ok(())
}

async fn diagnostics(ctx: &Ctx, seconds: u64, targets: Vec<String>, hide: bool) -> Result<()> {
    let cfg = client_config(ctx)?;
    let host = HostConfig::load(&ctx.host_config()).ok();
    let mut entries = cfg.bootstrap.clone();
    entries.extend(host.iter().flat_map(|h| h.net.bootstrap.clone()));
    entries.sort();
    entries.dedup();
    let targets = parse(&targets)?;
    let show = |a: &str| if hide { redact(a) } else { a.to_string() };

    let node = observer(ctx).await?;
    for a in entries.iter().filter_map(|a| a.parse::<Multiaddr>().ok()) {
        let _ = node.dial(a).await;
    }
    let started = Instant::now();
    let mut paths = vec![("unreachable".to_string(), None::<u64>); targets.len()];
    let mut round = 0u32;
    while started.elapsed() < Duration::from_secs(seconds) {
        tokio::time::sleep(Duration::from_millis(500)).await;
        round += 1;
        let peers = node.peers().await?;
        for (i, t) in targets.iter().enumerate() {
            let Some(id) = fract_net::peer_of(t) else { continue };
            // A relayed dial fails while the relay is still being reached, so
            // wait a moment and try again until it works.
            if round % 6 == 2 && !peers.iter().any(|p| p.peer == id.to_string()) {
                let _ = node.dial(t.clone()).await;
            }
            if let Some(p) = peers.iter().find(|p| p.peer == id.to_string()) {
                let sent = Instant::now();
                let answered = tokio::time::timeout(Duration::from_secs(5), node.request(id, Request::GetAd)).await;
                let latency = matches!(answered, Ok(Ok(_))).then(|| sent.elapsed().as_millis() as u64);
                paths[i] = (p.path.clone(), latency);
            }
        }
    }
    let status = node.status().await?;
    let connected: Vec<String> = node.peers().await?.into_iter().map(|p| p.peer).collect();
    node.shutdown().await;

    let bootstrap: Vec<Value> = entries
        .iter()
        .map(|a| {
            let ok = a
                .parse::<Multiaddr>()
                .ok()
                .and_then(|a| fract_net::peer_of(&a))
                .is_some_and(|p| connected.contains(&p.to_string()));
            json!({"address": show(a), "reachable": ok})
        })
        .collect();
    let mut advice: Vec<String> = Vec::new();
    if entries.is_empty() && status.known_addresses == 0 {
        advice.push("No entry point is configured, so only your local network can be searched.".into());
    } else if status.connected == 0 {
        advice.push("No peer could be reached. Check the bootstrap addresses and your firewall.".into());
    }
    let relays_configured = host.as_ref().map_or(0, |h| h.net.relays.len());
    if status.nat == "private" && relays_configured == 0 && status.relay_reservations.is_empty() {
        advice.push(
            "Peers cannot dial you directly. To host from here, set a relay: `fract host configure --relay <address>`."
                .into(),
        );
    }
    if status.nat == "unknown" {
        advice.push("Reachability is undetermined: it takes a public peer willing to dial back.".into());
    }
    if status.hole_punch_failures > 0 && status.hole_punch_successes == 0 {
        advice.push("Hole punching failed, which is usual behind a symmetric NAT. Traffic stays on the relay.".into());
    }

    let mut status = serde_json::to_value(status)?;
    if hide {
        for key in ["listening", "external", "observed"] {
            let v: Vec<String> = strings(&status[key]).iter().map(|a| redact(a)).collect();
            status[key] = json!(v);
        }
    }
    let targets: Vec<Value> = targets
        .iter()
        .zip(&paths)
        .map(|(t, (path, ms))| json!({"address": show(&t.to_string()), "path": path, "latency_ms": ms}))
        .collect();
    if ctx.json {
        return ui::print_json(&json!({"network": status, "bootstrap": bootstrap, "peers": targets, "advice": advice}));
    }
    let list = |k: &str| {
        let v = strings(&status[k]);
        if v.is_empty() {
            "none".to_string()
        } else {
            v.join("\n                      ")
        }
    };
    ui::fields(&[
        ("Peer id", status["peer_id"].as_str().unwrap_or("").into()),
        ("Private network", if status["private_network"] == true { "yes".into() } else { "no".into() }),
        ("Reachability", status["nat"].as_str().unwrap_or("unknown").into()),
        ("Listening", list("listening")),
        ("Seen by others as", list("observed")),
        ("Relay reservations", list("relay_reservations")),
        ("Connections", format!("{} direct, {} relayed", status["direct_connections"], status["relayed_connections"])),
        (
            "Hole punches",
            format!("{} succeeded, {} failed", status["hole_punch_successes"], status["hole_punch_failures"]),
        ),
        ("Addresses remembered", status["known_addresses"].to_string()),
    ]);
    for b in &bootstrap {
        let mark = if b["reachable"] == true { "reachable" } else { "NOT reachable" };
        println!("Bootstrap {}: {mark}", b["address"].as_str().unwrap_or(""));
    }
    for t in &targets {
        println!(
            "Peer {}: {}{}",
            t["address"].as_str().unwrap_or(""),
            t["path"].as_str().unwrap_or(""),
            t["latency_ms"].as_u64().map(|m| format!(", {m} ms")).unwrap_or_default()
        );
    }
    for a in &advice {
        println!("\n{a}");
    }
    Ok(())
}

fn bootstrap(ctx: &Ctx, cmd: BootstrapCmd) -> Result<()> {
    let mut client = client_config(ctx)?;
    let mut host = ctx.host_config().exists().then(|| HostConfig::load(&ctx.host_config())).transpose()?;
    match cmd {
        BootstrapCmd::List => {
            if ctx.json {
                let host: Vec<String> = host.map(|h| h.net.bootstrap).unwrap_or_default();
                return ui::print_json(&json!({"client": client.bootstrap, "host": host}));
            }
            let mut all = client.bootstrap.clone();
            all.extend(host.iter().flat_map(|h| h.net.bootstrap.clone()));
            all.sort();
            all.dedup();
            if all.is_empty() {
                println!("No bootstrap nodes. There are none built in: anyone can run one with `fract relay start`.");
            }
            for a in all {
                println!("{}", ui::clean(&a));
            }
            return Ok(());
        }
        BootstrapCmd::Add { address } => {
            let parsed: Multiaddr = address.parse().context("that is not a multiaddress")?;
            ensure!(fract_net::peer_of(&parsed).is_some(), "the address must end in /p2p/<peer id>");
            for list in [Some(&mut client.bootstrap), host.as_mut().map(|h| &mut h.net.bootstrap)].into_iter().flatten()
            {
                if !list.contains(&address) {
                    list.push(address.clone());
                }
            }
        }
        BootstrapCmd::Remove { address } => {
            let had = client.bootstrap.contains(&address)
                || host.as_ref().is_some_and(|h| h.net.bootstrap.contains(&address));
            if !had {
                bail!("that address is not configured");
            }
            for list in [Some(&mut client.bootstrap), host.as_mut().map(|h| &mut h.net.bootstrap)].into_iter().flatten()
            {
                list.retain(|a| a != &address);
            }
        }
    }
    std::fs::create_dir_all(&ctx.home)?;
    client.save(&ctx.client_config())?;
    if let Some(h) = &host {
        h.save(&ctx.host_config())?;
    }
    println!("Saved. A running host picks this up when restarted.");
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn redaction_hides_addresses_only() {
        assert_eq!(super::redact("/ip4/203.0.113.7/udp/4600/quic-v1/p2p/abc"), "/ip4/…/udp/4600/quic-v1/p2p/abc");
    }
}
