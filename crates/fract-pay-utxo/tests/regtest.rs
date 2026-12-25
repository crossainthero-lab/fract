//! Conformance against real `bitcoind -regtest` and `litecoind -regtest`.
//!
//! Binaries: `FRACT_BITCOIND` / `FRACT_LITECOIND`, else
//! `~/.cache/fract-devtools/{bitcoin-32.1,litecoin-0.21.5.8}/bin/`. A missing binary
//! skips that test with a message. Each node gets its own datadir under
//! `CARGO_TARGET_TMPDIR` and a free RPC port, listens on nothing, and is stopped by RPC.
//!
//! Run: `cargo test -p fract-pay-utxo --test regtest -- --nocapture`

use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use bitcoin::secp256k1::SecretKey;
use fract_pay::conformance::{self, DevChain, Setup};
use fract_pay::{AdapterConfig, Amount, PaymentAdapter};
use fract_pay_utxo::rpc::{Auth, Rpc};
use fract_pay_utxo::UtxoAdapter;
use rand::RngCore;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const WALLET: &str = "fract-test";
const TEST_AMOUNT: u128 = 1_000_000; // 0.01 coin

struct Node {
    child: Option<Child>,
    rpc: Rpc,
    datadir: PathBuf,
    cookie: PathBuf,
    url: String,
}

fn free_port() -> Result<u16> {
    Ok(std::net::TcpListener::bind("127.0.0.1:0")?.local_addr()?.port())
}

fn binary(env: &str, default_rel: &str) -> Option<PathBuf> {
    if let Ok(p) = std::env::var(env) {
        return Some(PathBuf::from(p));
    }
    let home = std::env::var("HOME").ok()?;
    let p = Path::new(&home).join(".cache/fract-devtools").join(default_rel);
    p.exists().then_some(p)
}

impl Node {
    async fn start(bin: &Path, tag: &str) -> Result<Node> {
        let mut nonce = [0u8; 8];
        rand::rngs::OsRng.fill_bytes(&mut nonce);
        let datadir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("{tag}-{}", hex::encode(nonce)));
        std::fs::create_dir_all(&datadir)?;
        let port = free_port()?;
        let log = std::fs::File::create(datadir.join("node.log"))?;
        let child = Command::new(bin)
            .arg("-regtest")
            .arg(format!("-datadir={}", datadir.display()))
            .arg("-txindex=1")
            .arg("-listen=0")
            .arg("-server=1")
            .arg(format!("-rpcport={port}"))
            .arg("-rpcbind=127.0.0.1")
            .arg("-rpcallowip=127.0.0.1")
            .arg("-fallbackfee=0.0002")
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log)
            .spawn()
            .with_context(|| format!("starting {}", bin.display()))?;
        let cookie = datadir.join("regtest").join(".cookie");
        let url = format!("http://127.0.0.1:{port}/");
        let rpc = Rpc::new(&url, Auth::Cookie(cookie.clone()))?;
        let mut node = Node { child: Some(child), rpc, datadir, cookie, url };

        // Wait for RPC, bounded.
        let deadline = Instant::now() + Duration::from_secs(90);
        loop {
            if node.rpc.call("getblockchaininfo", json!([])).await.is_ok() {
                return Ok(node);
            }
            if let Some(c) = node.child.as_mut() {
                if let Some(status) = c.try_wait()? {
                    bail!("{tag} exited during startup: {status}");
                }
            }
            if Instant::now() > deadline {
                bail!("{tag} did not answer RPC within 90 s");
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    /// Stops by RPC, waits for the process to exit, and kills it only if it does not.
    async fn stop(&mut self) -> Result<()> {
        let Some(mut child) = self.child.take() else { return Ok(()) };
        let _ = self.rpc.call("stop", json!([])).await;
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            if child.try_wait()?.is_some() {
                return Ok(());
            }
            if Instant::now() > deadline {
                child.kill()?;
                child.wait()?;
                bail!("node did not stop within 60 s and was killed");
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }
}

impl Drop for Node {
    fn drop(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        if !std::thread::panicking() {
            let _ = std::fs::remove_dir_all(&self.datadir);
        }
    }
}

struct NodeChain<'a> {
    rpc: &'a Rpc,
    mine_to: String,
}

#[async_trait]
impl DevChain for NodeChain<'_> {
    async fn mine(&self, blocks: u32) -> Result<()> {
        self.rpc.call("generatetoaddress", json!([blocks, self.mine_to])).await?;
        Ok(())
    }

    /// Set the node clock, then mine past it so median-time-past passes the lock time.
    async fn advance_to(&self, unix: u64) -> Result<()> {
        self.rpc.call("setmocktime", json!([unix])).await?;
        self.mine(12).await
    }
}

fn random_wif() -> Result<String> {
    let sk = loop {
        let mut b = [0u8; 32];
        rand::rngs::OsRng.fill_bytes(&mut b);
        if let Ok(sk) = SecretKey::from_slice(&b) {
            break sk;
        }
    };
    Ok(bitcoin::PrivateKey::new(sk, bitcoin::NetworkKind::Test).to_wif())
}

async fn run_conformance(symbol: &str, bin: PathBuf) -> Result<()> {
    let tag = symbol.to_ascii_lowercase();
    let mut node = Node::start(&bin, &tag).await?;
    let outcome = async {
        let rpc = &node.rpc;
        let info = rpc.call("getblockchaininfo", json!([])).await?;
        println!("{symbol}: node {} chain={}", bin.display(), info["chain"]);

        rpc.call("createwallet", json!([WALLET])).await?;
        let wallet = rpc.wallet_url(Some(WALLET))?;
        let mine_to = rpc
            .call_at(&wallet, "getnewaddress", json!(["", "bech32"]))
            .await?
            .as_str()
            .context("getnewaddress")?
            .to_string();
        rpc.call_at(&wallet, "generatetoaddress", json!([101, mine_to])).await?;

        let adapter = UtxoAdapter::new(&AdapterConfig {
            symbol: symbol.into(),
            network: "regtest".into(),
            rpc_url: node.url.clone(),
            options: [("cookie_file".to_string(), node.cookie.display().to_string())].into_iter().collect(),
            allow_mainnet: false,
        })?;

        let client_wif = random_wif()?;
        let client_addr = adapter.address_of(&client_wif)?;
        let fund = rpc.call_at(&wallet, "sendtoaddress", json!([client_addr, 1])).await?;
        println!("{symbol}: funded client {client_addr} in {}", fund.as_str().unwrap_or("?"));
        rpc.call_at(&wallet, "generatetoaddress", json!([1, mine_to])).await?;

        let host = rpc
            .call_at(&wallet, "getnewaddress", json!(["", "bech32"]))
            .await?
            .as_str()
            .unwrap_or_default()
            .to_string();
        let refund = rpc
            .call_at(&wallet, "getnewaddress", json!(["", "bech32"]))
            .await?
            .as_str()
            .unwrap_or_default()
            .to_string();

        let chain = NodeChain { rpc: &node.rpc, mine_to: mine_to.clone() };
        let report = conformance::run(Setup {
            adapter: &adapter,
            chain: &chain,
            client_secret: client_wif,
            host_address: host.clone(),
            refund_address: refund,
            host_wallet_secret: None,
            amount: Amount(TEST_AMOUNT),
        })
        .await?;
        println!("{symbol} CONFORMANCE REPORT {}", serde_json::to_string_pretty(&report)?);
        anyhow::ensure!(report.passed.len() == 4, "expected 4 passing groups, got {:?}", report.passed);

        // The node-wallet path: the node funds, signs and broadcasts a prepaid payment with OP_RETURN.
        let reference = fract_pay::random_hex(16);
        let steps = adapter.prepaid_steps(&host, Amount(TEST_AMOUNT), &reference)?;
        let txid = adapter.execute("node-wallet", &steps[0]).await?;
        println!("{symbol} NODE-WALLET PREPAID {txid}");
        chain.mine(1).await?;
        fract_pay::wait_confirmations(&adapter, &txid, 1, Duration::from_secs(60)).await?;
        let proof = adapter.prove_payment(&txid, &host, &reference).await?;
        let c = adapter.verify_prepaid(&proof, &host, &reference).await?;
        anyhow::ensure!(c.amount >= Amount(TEST_AMOUNT), "node-wallet payment under-credited: {c:?}");
        Ok::<(), anyhow::Error>(())
    }
    .await;
    let stopped = node.stop().await;
    outcome?;
    stopped
}

#[tokio::test(flavor = "multi_thread")]
async fn bitcoin_regtest_conformance() {
    let Some(bin) = binary("FRACT_BITCOIND", "bitcoin-32.1/bin/bitcoind") else {
        eprintln!("SKIP bitcoin_regtest_conformance: bitcoind not found (set FRACT_BITCOIND or install into ~/.cache/fract-devtools)");
        return;
    };
    run_conformance("BTC", bin).await.expect("BTC regtest conformance");
}

#[tokio::test(flavor = "multi_thread")]
async fn litecoin_regtest_conformance() {
    let Some(bin) = binary("FRACT_LITECOIND", "litecoin-0.21.5.8/bin/litecoind") else {
        eprintln!("SKIP litecoin_regtest_conformance: litecoind not found (set FRACT_LITECOIND or install into ~/.cache/fract-devtools)");
        return;
    };
    run_conformance("LTC", bin).await.expect("LTC regtest conformance");
}
