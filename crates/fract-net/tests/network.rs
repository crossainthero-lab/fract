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
    let (relay, _) = node(NetConfig { listen: listen(), relay_server: true, ..Default::default() }).await;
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
