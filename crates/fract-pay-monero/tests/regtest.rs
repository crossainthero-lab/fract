//! Conformance against a real private chain: monerod + monero-wallet-rpc.
//!
//! The chain is `monerod --regtest --offline --fixed-difficulty 1`. The wallet
//! runs with no network flag (regtest uses mainnet-format addresses) and with
//! `--allow-mismatched-daemon-version`, which lets it read the regtest hard-fork
//! schedule. Blocks come from `generateblocks`.
//!
//! Binaries: FRACT_MONEROD / FRACT_MONERO_WALLET_RPC, else PATH, else the newest
//! `~/.cache/fract-devtools/monero-*/` directory. Without them the test skips.
//! Everything runs on 127.0.0.1 with random ports and a temporary data dir.

use fract_pay::conformance::{self, DevChain};
use fract_pay::{AdapterConfig, Amount, PaymentAdapter};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

fn find_binary(env_var: &str, name: &str) -> Option<PathBuf> {
    if let Some(p) = std::env::var_os(env_var) {
        let p = PathBuf::from(p);
        return p.is_file().then_some(p);
    }
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            let p = dir.join(name);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    let home = std::env::var_os("HOME")?;
    let cache = PathBuf::from(home).join(".cache/fract-devtools");
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(cache)
        .ok()?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_dir() && p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("monero-")))
        .collect();
    dirs.sort();
    dirs.into_iter().rev().map(|d| d.join(name)).find(|p| p.is_file())
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

/// Kills and reaps both processes on drop, even when the test panics.
struct Procs {
    children: Vec<Child>,
    dir: PathBuf,
}

impl Drop for Procs {
    fn drop(&mut self) {
        for c in self.children.iter_mut() {
            let _ = c.kill();
            let _ = c.wait();
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn spawn(bin: &Path, args: &[String], log: &Path) -> Child {
    let out = std::fs::File::create(log).unwrap();
    let err = out.try_clone().unwrap();
    Command::new(bin)
        .args(args)
        .stdin(Stdio::null())
        .stdout(out)
        .stderr(err)
        .spawn()
        .unwrap_or_else(|e| panic!("cannot start {}: {e}", bin.display()))
}

async fn rpc(url: &str, method: &str, params: Value) -> anyhow::Result<Value> {
    let client = reqwest::Client::builder().timeout(Duration::from_secs(60)).build()?;
    let body = json!({"jsonrpc":"2.0","id":"0","method":method,"params":params});
    let v: Value = client.post(format!("{url}/json_rpc")).json(&body).send().await?.json().await?;
    if let Some(e) = v.get("error") {
        anyhow::bail!("{method}: {}", e["message"]);
    }
    Ok(v["result"].clone())
}

async fn wait_ready(url: &str, method: &str, child: &mut Child, log: &Path) {
    let start = Instant::now();
    loop {
        if let Ok(Some(status)) = child.try_wait() {
            panic!("process exited early with {status}; log {}", log.display());
        }
        if rpc(url, method, json!({})).await.is_ok() {
            return;
        }
        assert!(start.elapsed() < Duration::from_secs(120), "timed out waiting for {url}; log {}", log.display());
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

async fn height(daemon: &str) -> anyhow::Result<u64> {
    Ok(rpc(daemon, "get_info", json!({})).await?["height"].as_u64().unwrap_or(0))
}

/// Block generation through the local daemon, and refresh through the test wallet.
struct Chain {
    daemon: String,
    wallet: String,
    mining_address: String,
}

#[async_trait::async_trait]
impl DevChain for Chain {
    async fn mine(&self, blocks: u32) -> anyhow::Result<()> {
        let target = height(&self.daemon).await? + blocks as u64;
        rpc(&self.daemon, "generateblocks", json!({"amount_of_blocks": blocks, "wallet_address": self.mining_address}))
            .await?;
        anyhow::ensure!(height(&self.daemon).await? >= target, "generateblocks stopped short of height {target}");
        rpc(&self.wallet, "refresh", json!({})).await?;
        Ok(())
    }
    async fn advance_to(&self, _unix: u64) -> anyhow::Result<()> {
        anyhow::bail!("clock control is not used: the Monero adapter is prepaid only")
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn monero_regtest_conformance() {
    let Some(monerod) = find_binary("FRACT_MONEROD", "monerod") else {
        eprintln!("SKIP monero_regtest_conformance: monerod not found (set FRACT_MONEROD or install into ~/.cache/fract-devtools)");
        return;
    };
    let Some(wallet_bin) = find_binary("FRACT_MONERO_WALLET_RPC", "monero-wallet-rpc") else {
        eprintln!("SKIP monero_regtest_conformance: monero-wallet-rpc not found (set FRACT_MONERO_WALLET_RPC)");
        return;
    };

    let dir = std::env::temp_dir().join(format!("fract-monero-{}", fract_pay::random_hex(6)));
    let data = dir.join("monerod");
    let wdir = dir.join("wallet");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::create_dir_all(&wdir).unwrap();

    let (rpc_port, p2p_port, wallet_port) = (free_port(), free_port(), free_port());
    let daemon = format!("http://127.0.0.1:{rpc_port}");
    let wallet_url = format!("http://127.0.0.1:{wallet_port}");

    let mut procs = Procs { children: Vec::new(), dir: dir.clone() };
    let monerod_log = dir.join("monerod.log");
    let daemon_args: Vec<String> = [
        "--regtest",
        "--offline",
        "--fixed-difficulty",
        "1",
        "--non-interactive",
        "--no-igd",
        "--no-zmq",
        "--disable-dns-checkpoints",
        "--log-level",
        "0",
    ]
    .iter()
    .map(|s| s.to_string())
    .chain([
        format!("--data-dir={}", data.display()),
        "--rpc-bind-ip=127.0.0.1".into(),
        format!("--rpc-bind-port={rpc_port}"),
        "--p2p-bind-ip=127.0.0.1".into(),
        format!("--p2p-bind-port={p2p_port}"),
    ])
    .collect();
    procs.children.push(spawn(&monerod, &daemon_args, &monerod_log));
    wait_ready(&daemon, "get_info", procs.children.last_mut().unwrap(), &monerod_log).await;

    // Fresh wallet on the private regtest daemon. No login: bound to 127.0.0.1 only.
    let wallet_log = dir.join("wallet-rpc.log");
    let wallet_args: Vec<String> = [
        "--allow-mismatched-daemon-version",
        "--disable-rpc-login",
        "--trusted-daemon",
        "--non-interactive",
        "--log-level",
        "0",
    ]
    .iter()
    .map(|s| s.to_string())
    .chain([
        format!("--daemon-address=127.0.0.1:{rpc_port}"),
        format!("--wallet-dir={}", wdir.display()),
        "--rpc-bind-ip=127.0.0.1".into(),
        format!("--rpc-bind-port={wallet_port}"),
    ])
    .collect();
    procs.children.push(spawn(&wallet_bin, &wallet_args, &wallet_log));
    wait_ready(&wallet_url, "get_version", procs.children.last_mut().unwrap(), &wallet_log).await;

    rpc(&wallet_url, "create_wallet", json!({"filename": "fract-test", "password": "", "language": "English"}))
        .await
        .expect("create_wallet");
    let primary = rpc(&wallet_url, "get_address", json!({"account_index": 0})).await.unwrap()["address"]
        .as_str()
        .unwrap()
        .to_string();
    eprintln!("wallet primary address: {primary}");

    // Unlock funds: coinbase outputs need 60 blocks before they are spendable.
    let chain = Chain { daemon: daemon.clone(), wallet: wallet_url.clone(), mining_address: primary.clone() };
    chain.mine(200).await.unwrap();
    let start = Instant::now();
    loop {
        let b = rpc(&wallet_url, "get_balance", json!({"account_index": 0})).await.unwrap();
        if b["unlocked_balance"].as_u64().unwrap_or(0) > 0 {
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(120), "no unlocked funds after mining");
        chain.mine(1).await.unwrap();
    }

    // Host and refund are two fresh subaddresses of the same wallet, so balances are readable.
    let host = rpc(&wallet_url, "create_address", json!({"account_index": 0, "label": "host"})).await.unwrap()
        ["address"]
        .as_str()
        .unwrap()
        .to_string();
    let refund = rpc(&wallet_url, "create_address", json!({"account_index": 0, "label": "refund"})).await.unwrap()
        ["address"]
        .as_str()
        .unwrap()
        .to_string();

    let adapter = fract_pay_monero::MoneroAdapter::new(&AdapterConfig {
        symbol: "XMR".into(),
        network: "regtest".into(),
        rpc_url: wallet_url.clone(),
        options: [("daemon_url".to_string(), daemon.clone())].into_iter().collect(),
        allow_mainnet: false,
    })
    .expect("adapter");

    // Offline checks on addresses the wallet itself generated.
    adapter.validate_address(&primary).expect("primary address passes offline check");
    adapter.validate_address(&host).expect("subaddress passes offline check");
    assert_eq!(adapter.address_of("0").unwrap(), primary);

    let report = conformance::run(conformance::Setup {
        adapter: &adapter,
        chain: &chain,
        client_secret: "0".into(),
        host_address: host.clone(),
        refund_address: refund.clone(),
        host_wallet_secret: None,
        amount: Amount::parse("0.5", 12).unwrap(),
    })
    .await;

    // Print the transactions before asserting, so they are visible on failure.
    match &report {
        Ok(r) => {
            for (label, txid) in &r.transactions {
                eprintln!("TX {label} = {txid}");
            }
            for p in &r.passed {
                eprintln!("PASS {p}");
            }
        }
        Err(e) => {
            eprintln!("FAIL {e:#}");
            // Transactions the test wallet has sent, from the wallet itself.
            let out = rpc(&wallet_url, "get_transfers", json!({"out": true})).await.unwrap_or(Value::Null);
            for t in out["out"].as_array().cloned().unwrap_or_default() {
                eprintln!("TX wallet out {} height={}", t["txid"], t["height"]);
            }
        }
    }
    let report = report.expect("conformance run");
    assert_eq!(report.passed.len(), 2, "addresses/balance/fees and prepaid");

    // Stop both processes by their child handles and remove the data dir.
    drop(procs);
}
