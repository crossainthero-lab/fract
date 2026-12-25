//! Runs the shared conformance suite against a local anvil chain, once for ETH
//! and once for the development ERC-20.
//!
//! anvil is taken from $FRACT_ANVIL, else ~/.cache/fract-devtools/foundry/anvil.
//! If it is not there the test prints a skip notice and passes.
//! The anvil child process is stopped through its handle when the test ends.

use async_trait::async_trait;
use fract_pay::conformance::{self, DevChain, Setup};
use fract_pay::{AdapterConfig, Amount, PaymentAdapter};
use fract_pay_evm::rpc::Rpc;
use serde_json::json;
use std::collections::BTreeMap;
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

/// anvil's first default account. Public test key; never holds value outside a local chain.
const DEV_KEY: &str = "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80";

struct Anvil {
    child: Child,
    url: String,
}

impl Anvil {
    /// None if the binary is not installed.
    fn start() -> Option<Anvil> {
        let bin = match std::env::var("FRACT_ANVIL") {
            Ok(p) => PathBuf::from(p),
            Err(_) => {
                let home = std::env::var("HOME").unwrap_or_default();
                PathBuf::from(home).join(".cache/fract-devtools/foundry/anvil")
            }
        };
        if !bin.is_file() {
            eprintln!("SKIP: anvil not found at {} (set FRACT_ANVIL or install foundry under ~/.cache/fract-devtools/foundry)", bin.display());
            return None;
        }
        let port = TcpListener::bind("127.0.0.1:0").ok()?.local_addr().ok()?.port();
        let child = Command::new(&bin)
            .args(["--port", &port.to_string(), "--chain-id", "31337", "--silent"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn anvil");
        Some(Anvil { child, url: format!("http://127.0.0.1:{port}") })
    }

    async fn wait_ready(&self) {
        let rpc = Rpc::new(&self.url).unwrap();
        for _ in 0..100 {
            if rpc.call("eth_chainId", json!([])).await.is_ok() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("anvil did not answer on {}", self.url);
    }
}

impl Drop for Anvil {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Ctl {
    rpc: Rpc,
}

#[async_trait]
impl DevChain for Ctl {
    async fn mine(&self, blocks: u32) -> anyhow::Result<()> {
        for _ in 0..blocks {
            self.rpc.call("evm_mine", json!([])).await?;
        }
        Ok(())
    }
    async fn advance_to(&self, unix: u64) -> anyhow::Result<()> {
        self.rpc.call("evm_setNextBlockTimestamp", json!([unix])).await?;
        self.rpc.call("evm_mine", json!([])).await?;
        Ok(())
    }
}

fn fresh_address() -> String {
    // A random key gives an unfunded address; the address is derived locally.
    let bytes = hex::decode(fract_pay::random_hex(32)).unwrap();
    let signer = alloy_signer_local::PrivateKeySigner::from_slice(&bytes).unwrap();
    alloy_signer::Signer::address(&signer).to_string()
}

async fn run_suite(symbol: &str, token: Option<String>, anvil: &Anvil) -> conformance::Report {
    let rpc = Rpc::new(&anvil.url).unwrap();
    let contract = fract_pay_evm::deploy_contract(&anvil.url, DEV_KEY).await.expect("deploy FractChannel");
    let mut options = BTreeMap::new();
    options.insert("contract".to_string(), contract.clone());
    let amount = if let Some(t) = &token {
        options.insert("token".to_string(), t.clone());
        options.insert("decimals".to_string(), "6".to_string());
        Amount(1_000_000) // 1 FTT
    } else {
        Amount(1_000_000_000_000_000) // 0.001 ETH
    };
    let cfg = AdapterConfig {
        symbol: symbol.into(),
        network: "anvil".into(),
        rpc_url: anvil.url.clone(),
        options,
        allow_mainnet: false,
    };
    let adapter = fract_pay_evm::new(&cfg).expect("adapter");
    let chain = Ctl { rpc };
    let report = conformance::run(Setup {
        adapter: &adapter as &dyn PaymentAdapter,
        chain: &chain,
        client_secret: DEV_KEY.into(),
        host_address: fresh_address(),
        refund_address: fresh_address(),
        host_wallet_secret: Some(DEV_KEY.into()),
        amount,
    })
    .await
    .expect("conformance run");
    for (label, txid) in &report.transactions {
        println!("CONFORMANCE-TX {symbol} | {label} | {txid}");
    }
    for line in &report.passed {
        println!("CONFORMANCE-PASS {symbol} | {line}");
    }
    println!("CONFORMANCE-CONTRACT {symbol} | FractChannel {contract}");
    report
}

#[tokio::test]
async fn eth_conformance() {
    let Some(anvil) = Anvil::start() else { return };
    anvil.wait_ready().await;
    let report = run_suite("ETH", None, &anvil).await;
    assert!(report.passed.len() >= 3, "expected the prepaid and channel checks to run");
}

#[tokio::test]
async fn erc20_conformance() {
    let Some(anvil) = Anvil::start() else { return };
    anvil.wait_ready().await;
    let supply: u128 = 1_000_000_000_000; // 1,000,000 FTT at 6 decimals
    let token = fract_pay_evm::deploy_test_token(&anvil.url, DEV_KEY, supply).await.expect("deploy token");
    println!("CONFORMANCE-CONTRACT FTT | TestToken {token}");
    let report = run_suite("FTT", Some(token), &anvil).await;
    assert!(report.passed.len() >= 3, "expected the prepaid and channel checks to run");
}
