//! Real nodes over real sockets on loopback.

use fract_core::proto::{Advertisement, Request, Response, SignedAd};
use fract_core::signed::Signed;
use fract_core::{now_unix, Keypair};
use fract_net::{Multiaddr, NetConfig, Node};
use libp2p::multiaddr::Protocol;
use std::time::Duration;

fn listen() -> Vec<Multiaddr> {
    vec!["/ip4/127.0.0.1/tcp/0".parse().unwrap(), "/ip4/127.0.0.1/udp/0/quic-v1".parse().unwrap()]
}

fn ad(key: &Keypair, name: &str, seq: u64) -> SignedAd {
    let now = now_unix();
    Signed::new(
        &Advertisement {
            version: 1,
            peer: key.public().to_peer_id().to_string(),
            seq,
            issued: now,
            expires: now + 600,
            name: name.into(),
            region: None,
            addrs: vec![],
            gpus: vec![],
            cpu_cores: 4,
            ram_mb: 1024,
            disk_mb: 1024,
            cpu_rate: None,
            cpu_assets: vec![],
            workloads: vec![],
            images: vec![],
            models: vec![],
            max_job_secs: 60,
            upload_mbps: None,
            open_slots: 1,
            security: None,
        },
        key,
    )
    .unwrap()
}

async fn node(cfg: NetConfig) -> (Node, Keypair) {
    let key = Keypair::generate_ed25519();
    let (n, mut inbound) = Node::start(key.clone(), cfg).await.unwrap();
    tokio::spawn(async move {
        while let Some(i) = inbound.recv().await {
            let _ = i.reply.send(Response::Ok);
        }
    });
    (n, key)
}

async fn names(n: &Node) -> Vec<String> {
    let mut v: Vec<String> =
        n.discover(Duration::from_secs(8)).await.unwrap().iter().map(|a| a.verify().unwrap().0.name).collect();
    v.sort();
    v
}

#[tokio::test(flavor = "multi_thread")]
async fn hosts_are_discovered_and_survive_losing_bootstrap_nodes() {
    let (boot1, _) = node(NetConfig { listen: listen(), ..Default::default() }).await;
    let b1 = boot1.wait_listening().await.unwrap()[0].clone();
    let (boot2, _) = node(NetConfig { listen: listen(), bootstrap: vec![b1.clone()], ..Default::default() }).await;
    let b2 = boot2.wait_listening().await.unwrap()[0].clone();
    let both = vec![b1.clone(), b2.clone()];

    let (h1, k1) = node(NetConfig { listen: listen(), bootstrap: both.clone(), ..Default::default() }).await;
    let (h2, k2) = node(NetConfig { listen: listen(), bootstrap: both.clone(), ..Default::default() }).await;
    h1.wait_listening().await.unwrap();
    h2.wait_listening().await.unwrap();
    h1.advertise(ad(&k1, "one", 1)).await.unwrap();
    h2.advertise(ad(&k2, "two", 1)).await.unwrap();
    tokio::time::sleep(Duration::from_secs(3)).await;

    let dir = std::env::temp_dir().join(format!("fract-peers-{}", std::process::id()));
    let peers_file = dir.join("peers.json");
    let (client, _) =
        node(NetConfig { bootstrap: both.clone(), peers_file: Some(peers_file.clone()), ..Default::default() }).await;
    assert_eq!(names(&client).await, ["one", "two"]);
    assert!(matches!(client.request(h1.peer_id(), Request::Status { job: "x".into() }).await.unwrap(), Response::Ok));
    client.shutdown().await;

    // One bootstrap node goes away: the other still leads to everyone.
    boot1.shutdown().await;
    let (c2, _) = node(NetConfig { bootstrap: both.clone(), ..Default::default() }).await;
    assert_eq!(names(&c2).await, ["one", "two"]);
    c2.shutdown().await;

    // Both go away: a client that has been on the network needs neither.
    boot2.shutdown().await;
    let (c3, _) = node(NetConfig { peers_file: Some(peers_file), ..Default::default() }).await;
    assert_eq!(names(&c3).await, ["one", "two"]);
    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_host_behind_a_relay_is_reachable() {
    let (relay, _) =
        node(NetConfig { listen: listen(), relay_server: Some(Default::default()), ..Default::default() }).await;
    let r = relay.wait_listening().await.unwrap().into_iter().find(|a| a.to_string().contains("/tcp/")).unwrap();

    // The host opens no listening socket of its own.
    let (host, key) =
        node(NetConfig { bootstrap: vec![r.clone()], relays: vec![r.clone()], ..Default::default() }).await;
    let mut circuit = None;
    for _ in 0..100 {
        circuit = host.listen_addrs().into_iter().find(|a| a.iter().any(|p| p == Protocol::P2pCircuit));
        if circuit.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let circuit = circuit.expect("no relay reservation");
    host.advertise(ad(&key, "behind-nat", 1)).await.unwrap();

    let (client, _) = node(NetConfig::default()).await;
    client.dial(circuit).await.unwrap();
    let mut got = None;
    for _ in 0..50 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        if let Ok(Response::Ad { ad: Some(a) }) = client.request(host.peer_id(), Request::GetAd).await {
            got = Some(a.verify().unwrap().0.name);
            break;
        }
    }
    assert_eq!(got.as_deref(), Some("behind-nat"));
}

async fn reaches(from: &Node, to: &Node) -> bool {
    matches!(
        tokio::time::timeout(Duration::from_secs(5), from.request(to.peer_id(), Request::Status { job: "x".into() }))
            .await,
        Ok(Ok(Response::Ok))
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn a_private_network_admits_only_key_holders() {
    let tcp = vec![listen()[0].clone()];
    let net = |key: Option<[u8; 32]>| NetConfig { listen: tcp.clone(), private_key: key, ..Default::default() };
    let (server, _) = node(net(Some([7; 32]))).await;
    let addr = server.wait_listening().await.unwrap()[0].clone();
    for (key, admitted) in [(Some([7; 32]), true), (Some([8; 32]), false), (None, false)] {
        let (other, _) = node(net(key)).await;
        other.dial(addr.clone()).await.unwrap();
        assert_eq!(reaches(&other, &server).await, admitted, "key {:?}", key.map(|k| k[0]));
        other.shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn peers_learnt_from_a_bootstrap_node_outlive_it() {
    let (boot, _) = node(NetConfig { listen: listen(), ..Default::default() }).await;
    let b = boot.wait_listening().await.unwrap()[0].clone();
    let (host, key) = node(NetConfig { listen: listen(), bootstrap: vec![b.clone()], ..Default::default() }).await;
    host.wait_listening().await.unwrap();
    host.advertise(ad(&key, "host", 1)).await.unwrap();
    tokio::time::sleep(Duration::from_secs(1)).await;

    let dir = std::env::temp_dir().join(format!("fract-pex-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("peers.json");
    let (first, _) = node(NetConfig { bootstrap: vec![b], peers_file: Some(file.clone()), ..Default::default() }).await;
    // Peer exchange alone, without searching for the host.
    tokio::time::sleep(Duration::from_secs(3)).await;
    first.shutdown().await;
    let saved = std::fs::read_to_string(&file).unwrap();
    assert!(saved.contains(&host.peer_id().to_string()), "not learnt: {saved}");

    boot.shutdown().await;
    let (later, _) = node(NetConfig { peers_file: Some(file), ..Default::default() }).await;
    assert_eq!(names(&later).await, ["host"]);
    std::fs::remove_dir_all(dir).ok();
}

/// A relay cuts a connection that moves more than its limit.
#[tokio::test(flavor = "multi_thread")]
async fn a_relay_enforces_its_byte_limit() {
    use futures::{AsyncReadExt, AsyncWriteExt, StreamExt};
    let limits = fract_net::RelayLimits { max_circuit_mb: 2, ..Default::default() };
    let (relay, _) = node(NetConfig { listen: listen(), relay_server: Some(limits), ..Default::default() }).await;
    let r = relay.wait_listening().await.unwrap().into_iter().find(|a| a.to_string().contains("/tcp/")).unwrap();
    let (host, _) = node(NetConfig { bootstrap: vec![r.clone()], relays: vec![r], ..Default::default() }).await;
    let mut circuit = None;
    for _ in 0..100 {
        circuit = host.listen_addrs().into_iter().find(|a| a.iter().any(|p| p == Protocol::P2pCircuit));
        if circuit.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let protocol = libp2p::StreamProtocol::new("/test/count/1");
    let mut incoming = host.streams().accept(protocol.clone()).unwrap();
    let counter = tokio::spawn(async move {
        let (_, mut s) = incoming.next().await.unwrap();
        let (mut got, mut buf) = (0u64, vec![0u8; 65536]);
        while let Ok(n) = s.read(&mut buf).await {
            if n == 0 {
                break;
            }
            got += n as u64;
        }
        got
    });
    let (client, _) = node(NetConfig::default()).await;
    client.dial(circuit.expect("no relay reservation")).await.unwrap();
    assert!(reaches(&client, &host).await);
    let mut s = client.streams().open_stream(host.peer_id(), protocol).await.unwrap();
    let chunk = vec![1u8; 65536];
    let send = async {
        for _ in 0..128 {
            if s.write_all(&chunk).await.is_err() {
                break;
            }
        }
        let _ = s.close().await;
    };
    let _ = tokio::time::timeout(Duration::from_secs(20), send).await;
    let got = tokio::time::timeout(Duration::from_secs(20), counter).await.unwrap().unwrap();
    assert!(got > 512 * 1024, "the relay carried almost nothing: {got}");
    assert!(got < 3 * 1024 * 1024, "the limit was not applied: {got}");
}

/// Every command a client runs opens new circuits, so a relay has to take many
/// from one peer in a short while.
#[tokio::test(flavor = "multi_thread")]
async fn a_relay_serves_one_client_over_and_over() {
    let limits = fract_net::RelayLimits::default();
    let (relay, _) = node(NetConfig { listen: listen(), relay_server: Some(limits), ..Default::default() }).await;
    let r = relay.wait_listening().await.unwrap().into_iter().find(|a| a.to_string().contains("/tcp/")).unwrap();
    let (host, _) = node(NetConfig { bootstrap: vec![r.clone()], relays: vec![r], ..Default::default() }).await;
    let mut circuit = None;
    for _ in 0..100 {
        circuit = host.listen_addrs().into_iter().find(|a| a.iter().any(|p| p == Protocol::P2pCircuit));
        if circuit.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let circuit = circuit.expect("no relay reservation");
    // The same key each time, as a client's repeated commands have.
    let key = Keypair::generate_ed25519();
    for attempt in 0..40 {
        let (client, _inbound) = Node::start(key.clone(), NetConfig::default()).await.unwrap();
        client.dial(circuit.clone()).await.unwrap();
        assert!(reaches(&client, &host).await, "refused on attempt {attempt}");
        client.shutdown().await;
    }
}

#[tokio::test]
async fn forged_and_stale_advertisements_are_rejected() {
    let real = Keypair::generate_ed25519();
    let forger = Keypair::generate_ed25519();
    let (mut a, _) = ad(&real, "x", 1).verify().unwrap();
    // Signed by someone else but claiming to be `real`.
    assert!(fract_net::check_ad(&Signed::new(&a, &forger).unwrap()).is_err());
    a.issued = now_unix() - 1000;
    a.expires = now_unix() - 1;
    assert!(fract_net::check_ad(&Signed::new(&a, &real).unwrap()).is_err());
    a.expires = now_unix() + 10 * fract_net::MAX_AD_TTL_SECS;
    assert!(fract_net::check_ad(&Signed::new(&a, &real).unwrap()).is_err());
}
