//! Runs the shared conformance suite against a local `solana-test-validator`.
//!
//! Binary: `FRACT_SOLANA_VALIDATOR` if set, else
//! `~/.cache/fract-devtools/agave-v4.5.2/solana-release/bin/solana-test-validator`.
//! The test skips (with a message) if neither exists. The validator is killed
//! by its own handle when the test ends.

mod common;

use common::{airdrop, fresh_keypair, rpc, RpcChain};
use fract_pay::conformance::{self, Setup};
use fract_pay::{AdapterConfig, Amount, PaymentAdapter};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

fn validator_bin() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("FRACT_SOLANA_VALIDATOR") {
        let p = PathBuf::from(p);
        return p.is_file().then_some(p);
    }
    let home = std::env::var("HOME").ok()?;
    let p = PathBuf::from(home).join(".cache/fract-devtools/agave-v4.5.2/solana-release/bin/solana-test-validator");
    p.is_file().then_some(p)
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

struct Validator {
    child: Child,
    dir: PathBuf,
}

impl Drop for Validator {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[tokio::test]
async fn prepaid_conformance_on_localnet() {
    let Some(bin) = validator_bin() else {
        eprintln!(
            "SKIP localnet: solana-test-validator not found. Set FRACT_SOLANA_VALIDATOR or install Agave v4.5.2 under ~/.cache/fract-devtools/agave-v4.5.2"
        );
        return;
    };
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("solana-localnet-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let rpc_port = free_port();
    let child = Command::new(&bin)
        .arg("--ledger")
        .arg(dir.join("ledger"))
        .args(["--rpc-port", &rpc_port.to_string()])
        .args(["--faucet-port", &free_port().to_string()])
        .args(["--gossip-port", &free_port().to_string()])
        .arg("--reset")
        .arg("--quiet")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(std::fs::File::create(dir.join("validator.log")).unwrap()))
        .spawn()
        .expect("spawn solana-test-validator");
    let _guard = Validator { child, dir: dir.clone() };
    let url = format!("http://127.0.0.1:{rpc_port}");
    let http = reqwest::Client::builder().timeout(Duration::from_secs(30)).build().unwrap();

    // Wait for the validator to report healthy (bounded).
    let start = Instant::now();
    loop {
        if matches!(rpc(&http, &url, "getHealth", serde_json::json!([])).await, Ok(v) if v == "ok") {
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(180), "validator not healthy after 180 s");
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    eprintln!("validator healthy after {:?} at {url}", start.elapsed());

    let (client_secret, client_addr) = fresh_keypair();
    let (_, host) = fresh_keypair();
    let (_, refund) = fresh_keypair();
    let funding = airdrop(&http, &url, &client_addr, 10_000_000_000).await.expect("airdrop to client");
    eprintln!("airdrop {funding}");

    let cfg =
        AdapterConfig { symbol: "SOL".into(), network: "localnet".into(), rpc_url: url.clone(), ..Default::default() };
    let adapter = fract_pay_solana::new(&cfg).unwrap();

    // A devnet label on this endpoint must be refused by the genesis check.
    let mislabelled = fract_pay_solana::new(&AdapterConfig { network: "devnet".into(), ..cfg.clone() }).unwrap();
    assert!(mislabelled.fees().await.is_err(), "localnet endpoint accepted under a devnet label");

    let chain = RpcChain { http: http.clone(), url: url.clone() };
    let report = conformance::run(Setup {
        adapter: &adapter,
        chain: &chain,
        client_secret,
        host_address: host.clone(),
        refund_address: refund,
        host_wallet_secret: None,
        amount: Amount(10_000_000),
    })
    .await
    .expect("conformance run");
    println!("CONFORMANCE_REPORT {}", serde_json::to_string(&report).unwrap());
    assert_eq!(report.passed.len(), 2, "addresses and prepaid groups");
    assert_eq!(adapter.balance(&host).await.unwrap(), Amount(10_000_000));
}
