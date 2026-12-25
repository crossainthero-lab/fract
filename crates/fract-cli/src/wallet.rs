//! `fract wallet` and `fract dev`. FRACT stores receiving addresses and RPC
//! endpoints; a signing key only if you choose, encrypted.

use crate::{ui, Ctx};
use anyhow::{bail, ensure, Context, Result};
use clap::Subcommand;
use fract_core::money::Amount;
use fract_pay::keystore::Keystore;
use fract_pay::{AdapterConfig, PaymentAdapter};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::IsTerminal;
use std::sync::Arc;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WalletEntry {
    #[serde(flatten)]
    pub adapter: AdapterConfig,
    /// Receiving address: where hosting income and refunds go.
    pub address: Option<String>,
    /// Name of a signing key in the keystore.
    pub key: Option<String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Wallets {
    #[serde(default, rename = "wallet")]
    pub entries: Vec<WalletEntry>,
}

pub fn load(ctx: &Ctx) -> Result<Wallets> {
    match std::fs::read_to_string(ctx.home.join("wallets.toml")) {
        Ok(t) => toml::from_str(&t).context("invalid wallets.toml"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Wallets::default()),
        Err(e) => Err(e.into()),
    }
}

fn save(ctx: &Ctx, w: &Wallets) -> Result<()> {
    fract_core::write_private(&ctx.home.join("wallets.toml"), toml::to_string_pretty(w)?.as_bytes())
}

fn default_rpc(symbol: &str, network: &str) -> &'static str {
    match (symbol, network) {
        ("BTC", "regtest") => "http://127.0.0.1:18443",
        ("LTC", "regtest") => "http://127.0.0.1:19443",
        ("BTC", "signet") => "http://127.0.0.1:38332",
        ("ETH" | "USDC", "anvil") => "http://127.0.0.1:8545",
        ("SOL", "localnet") => "http://127.0.0.1:8899",
        ("SOL", "devnet") => "https://api.devnet.solana.com",
        ("XMR", _) => "http://127.0.0.1:18083",
        _ => "",
    }
}

/// The adapter for a configured currency.
pub fn build(cfg: &AdapterConfig) -> Result<Arc<dyn PaymentAdapter>> {
    let symbol = cfg.symbol.to_ascii_uppercase();
    if cfg.network == "mock" {
        return Ok(Arc::new(fract_pay::mock::MockAdapter::new(cfg)?));
    }
    Ok(match symbol.as_str() {
        "ETH" => Arc::new(fract_pay_evm::new(cfg)?),
        "BTC" | "LTC" => Arc::new(fract_pay_utxo::new(cfg)?),
        "SOL" => Arc::new(fract_pay_solana::new(cfg)?),
        "XMR" => Arc::new(fract_pay_monero::MoneroAdapter::new(cfg)?),
        // Any other symbol is an ERC-20 on an EVM chain.
        _ if cfg.opt("token").is_some() => Arc::new(fract_pay_evm::new(cfg)?),
        other => {
            bail!("no adapter for {other}; use BTC, ETH, SOL, LTC, XMR, MOCK, or an ERC-20 with --option token=0x…")
        }
    })
}

/// Unlock a stored signing key.
pub fn secret(ctx: &Ctx, name: &str) -> Result<String> {
    let store = Keystore::load(&ctx.home.join("keystore.json"))?;
    let pass = match std::env::var("FRACT_PASSPHRASE") {
        Ok(p) => p,
        Err(_) => {
            ensure!(ui::interactive(), "set FRACT_PASSPHRASE to unlock the signing key {name}");
            rpassword::prompt_password(format!("Passphrase for the {name} key: "))?
        }
    };
    store.get(name, &pass)
}

#[derive(Subcommand)]
pub enum WalletCmd {
    /// Add or update a currency.
    Connect {
        /// BTC, ETH, SOL, LTC, XMR, USDC, MOCK, ...
        currency: String,
        /// mock, regtest, signet, testnet, anvil, sepolia, localnet, devnet, stagenet
        #[arg(long, default_value = "mock")]
        network: String,
        /// Your receiving address (hosting income and refunds).
        #[arg(long)]
        address: Option<String>,
        /// Node or RPC endpoint.
        #[arg(long)]
        rpc: Option<String>,
        /// Adapter setting, `key=value` (contract, token, decimals, rpc_user, ...).
        #[arg(long = "option")]
        options: Vec<String>,
        /// Read a signing key from stdin and keep it encrypted. Optional: without
        /// one you pay from your own wallet.
        #[arg(long)]
        import_key: bool,
        /// Permit a real-money network.
        #[arg(long)]
        allow_mainnet: bool,
    },
    /// Remove a currency.
    Remove {
        /// e.g. BTC, or BTC@regtest
        currency: String,
    },
    /// Balances of your addresses.
    Balance,
    /// Connected currencies and what each can do.
    Currencies,
    /// Payments made and received through FRACT on this machine.
    History,
}

#[derive(Subcommand)]
pub enum DevCmd {
    /// Serve the mock chain to other machines on a network you trust.
    Mockchain {
        #[arg(long, default_value = "127.0.0.1:4700")]
        listen: String,
    },
    /// Create mock money for an address (mock network only).
    Faucet {
        /// Mock address to credit
        address: String,
        /// Amount of mock money
        amount: String,
    },
    /// Make a mock wallet with a fresh key and some mock money.
    MockWallet {
        #[arg(long, default_value = "MOCK")]
        currency: String,
        /// Mock chain address, e.g. tcp://127.0.0.1:4700
        #[arg(long)]
        rpc: Option<String>,
        /// Mock money to start with
        #[arg(long, default_value = "100")]
        fund: String,
    },
    /// Deploy the channel contract to a local EVM chain.
    DeployEvm {
        #[arg(long, default_value = "http://127.0.0.1:8545")]
        rpc: String,
        /// File holding the deployer's private key.
        #[arg(long)]
        key_file: std::path::PathBuf,
        /// Deploy a throwaway ERC-20 (6 decimals) instead, held by the deployer.
        #[arg(long)]
        test_token: bool,
    },
}

fn upsert(wallets: &mut Wallets, entry: WalletEntry) {
    let same = |e: &WalletEntry| e.adapter.symbol == entry.adapter.symbol && e.adapter.network == entry.adapter.network;
    match wallets.entries.iter_mut().find(|e| same(e)) {
        Some(e) => *e = entry,
        None => wallets.entries.push(entry),
    }
}

fn store_key(ctx: &Ctx, name: &str, key: &str) -> Result<()> {
    let path = ctx.home.join("keystore.json");
    let mut store = Keystore::load(&path)?;
    let pass = match std::env::var("FRACT_PASSPHRASE") {
        Ok(p) => p,
        Err(_) => {
            ensure!(std::io::stderr().is_terminal(), "set FRACT_PASSPHRASE to encrypt the key");
            rpassword::prompt_password("Choose a passphrase for the key (8+ characters): ")?
        }
    };
    store.put(name, key, &pass)?;
    store.save(&path)
}

pub async fn run(ctx: &Ctx, cmd: WalletCmd) -> Result<()> {
    let mut wallets = load(ctx)?;
    match cmd {
        WalletCmd::Connect { currency, network, address, rpc, options, import_key, allow_mainnet } => {
            let symbol = currency.to_ascii_uppercase();
            let network = network.to_ascii_lowercase();
            let previous =
                wallets.entries.iter().find(|e| e.adapter.symbol == symbol && e.adapter.network == network).cloned();
            let mut opts: BTreeMap<String, String> =
                previous.as_ref().map(|p| p.adapter.options.clone()).unwrap_or_default();
            for o in options {
                let (k, v) = o.split_once('=').with_context(|| format!("--option {o:?} is not key=value"))?;
                opts.insert(k.into(), v.into());
            }
            let cfg = AdapterConfig {
                rpc_url: rpc
                    .or_else(|| previous.as_ref().map(|p| p.adapter.rpc_url.clone()))
                    .unwrap_or_else(|| default_rpc(&symbol, &network).to_string()),
                symbol: symbol.clone(),
                network: network.clone(),
                options: opts,
                allow_mainnet,
            };
            let adapter = build(&cfg)?;
            let mut key_name = previous.as_ref().and_then(|p| p.key.clone());
            let mut address = address.or_else(|| previous.as_ref().and_then(|p| p.address.clone()));
            if import_key {
                let secret = if std::io::stdin().is_terminal() {
                    rpassword::prompt_password("Signing key (input hidden): ")?
                } else {
                    let mut s = String::new();
                    std::io::stdin().read_line(&mut s)?;
                    s
                };
                let secret = secret.trim();
                ensure!(!secret.is_empty(), "no key given");
                if address.is_none() {
                    address = adapter.address_of(secret).ok();
                }
                let name = format!("{symbol}-{network}").to_ascii_lowercase();
                store_key(ctx, &name, secret)?;
                key_name = Some(name);
            }
            if let Some(a) = &address {
                adapter.validate_address(a)?;
            }
            upsert(&mut wallets, WalletEntry { adapter: cfg, address: address.clone(), key: key_name.clone() });
            save(ctx, &wallets)?;
            if ctx.json {
                ui::print_json(
                    &serde_json::json!({"asset": adapter.asset().id(), "address": address, "local_signing": key_name.is_some()}),
                )?;
            } else {
                println!("Connected {}", ui::accent(&adapter.asset().id()));
                ui::fields(&[
                    ("Address", address.unwrap_or_else(|| "none yet (add with --address)".into())),
                    (
                        "Signing",
                        if key_name.is_some() { "local key, encrypted".into() } else { "your own wallet".into() },
                    ),
                ]);
            }
        }
        WalletCmd::Remove { currency } => {
            let before = wallets.entries.len();
            let store_path = ctx.home.join("keystore.json");
            let mut store = Keystore::load(&store_path)?;
            wallets.entries.retain(|e| {
                let id = format!("{}@{}", e.adapter.symbol, e.adapter.network);
                let hit = e.adapter.symbol.eq_ignore_ascii_case(&currency) || id.eq_ignore_ascii_case(&currency);
                if hit {
                    if let Some(k) = &e.key {
                        store.remove(k);
                    }
                }
                !hit
            });
            ensure!(wallets.entries.len() < before, "no wallet for {currency}");
            store.save(&store_path)?;
            save(ctx, &wallets)?;
            println!("Removed {currency}");
        }
        WalletCmd::Balance => {
            let mut rows = Vec::new();
            let mut out = Vec::new();
            for e in &wallets.entries {
                let id = format!("{}@{}", e.adapter.symbol, e.adapter.network);
                let result = async {
                    let a = build(&e.adapter)?;
                    let address = e.address.clone().context("no address")?;
                    Ok::<_, anyhow::Error>((a.asset().clone(), a.balance(&address).await?, address))
                }
                .await;
                match result {
                    Ok((asset, bal, address)) => {
                        out.push(serde_json::json!({"asset": id, "address": address, "balance": bal, "decimals": asset.decimals}));
                        rows.push(vec![id, asset.fmt_amount(bal), address]);
                    }
                    Err(err) => {
                        out.push(serde_json::json!({"asset": id, "error": format!("{err:#}")}));
                        rows.push(vec![id, "unavailable".into(), format!("{err:#}")]);
                    }
                }
            }
            if ctx.json {
                ui::print_json(&out)?;
            } else if rows.is_empty() {
                println!("No wallets yet. Add one with `fract wallet connect`.");
            } else {
                ui::table(&["Currency", "Balance", "Address"], &rows);
            }
        }
        WalletCmd::Currencies => {
            let mut rows = Vec::new();
            let mut out = Vec::new();
            for e in &wallets.entries {
                match build(&e.adapter) {
                    Ok(a) => {
                        let c = a.capabilities();
                        let modes = c
                            .modes
                            .iter()
                            .map(|m| format!("{m:?}").to_ascii_lowercase())
                            .collect::<Vec<_>>()
                            .join(", ");
                        out.push(serde_json::to_value(&c)?);
                        rows.push(vec![
                            a.asset().id(),
                            modes,
                            c.escrow,
                            format!("{:?}", c.refunds),
                            c.default_confirmations.to_string(),
                            c.finality,
                        ]);
                    }
                    Err(err) => rows.push(vec![
                        format!("{}@{}", e.adapter.symbol, e.adapter.network),
                        format!("unavailable: {err:#}"),
                        "".into(),
                        "".into(),
                        "".into(),
                        "".into(),
                    ]),
                }
            }
            if ctx.json {
                ui::print_json(&out)?;
            } else {
                ui::table(&["Currency", "Settlement", "Escrow", "Refunds", "Confirmations", "Finality"], &rows);
            }
        }
        WalletCmd::History => {
            let mut rows = Vec::new();
            for r in fract_client::store::Store::new(&ctx.client_dir()).all() {
                if let Ok((q, _)) = r.quote.verify() {
                    for p in &r.payments {
                        rows.push(vec![
                            "sent".into(),
                            q.asset.id(),
                            q.asset.fmt_amount(r.committed),
                            r.job.clone(),
                            p.clone(),
                        ]);
                    }
                }
            }
            for j in fract_host::job::JobDirs::load_all(&ctx.host_dir().join("jobs")) {
                if let Some(fract_host::Settlement::Submitted { txid, amount }) = &j.settlement {
                    if amount.0 > 0 {
                        rows.push(vec![
                            "received".into(),
                            j.quote.asset.id(),
                            j.quote.asset.fmt_amount(*amount),
                            j.id.clone(),
                            txid.clone(),
                        ]);
                    }
                }
                if let fract_host::Funds::Prepaid { txids, total } = &j.funds {
                    for t in txids {
                        rows.push(vec![
                            "received".into(),
                            j.quote.asset.id(),
                            j.quote.asset.fmt_amount(*total),
                            j.id.clone(),
                            t.clone(),
                        ]);
                    }
                }
            }
            if ctx.json {
                ui::print_json(&rows.iter().map(|r| serde_json::json!({"direction": r[0], "asset": r[1], "amount": r[2], "job": r[3], "txid": r[4]})).collect::<Vec<_>>())?;
            } else if rows.is_empty() {
                println!("No payments yet.");
            } else {
                ui::table(&["Direction", "Currency", "Job total", "Job", "Transaction"], &rows);
            }
        }
    }
    Ok(())
}

pub async fn dev(ctx: &Ctx, cmd: DevCmd) -> Result<()> {
    let mock = |rpc: Option<String>, currency: &str| {
        fract_pay::mock::MockAdapter::new(&AdapterConfig {
            symbol: currency.into(),
            network: "mock".into(),
            rpc_url: rpc.unwrap_or_default(),
            ..Default::default()
        })
    };
    let existing_rpc =
        load(ctx)?.entries.iter().find(|e| e.adapter.network == "mock").map(|e| e.adapter.rpc_url.clone());
    match cmd {
        DevCmd::Mockchain { listen } => {
            let l = tokio::net::TcpListener::bind(&listen).await?;
            eprintln!("Mock chain on tcp://{} (no value, no authentication). Ctrl-C to stop.", l.local_addr()?);
            tokio::select! {
                r = fract_pay::mock::serve(l, ctx.home.join("mockchain.json")) => r,
                _ = tokio::signal::ctrl_c() => Ok(()),
            }
        }
        DevCmd::Faucet { address, amount } => {
            let a = mock(existing_rpc, "MOCK")?;
            let txid = a.faucet(&address, Amount::parse(&amount, 6)?).await?;
            println!("{txid}");
            Ok(())
        }
        DevCmd::MockWallet { currency, rpc, fund } => {
            let symbol = currency.to_ascii_uppercase();
            let rpc = rpc.or(existing_rpc).unwrap_or_default();
            let a = mock(Some(rpc.clone()), &symbol)?;
            let secret = fract_pay::random_hex(32);
            let address = a.address_of(&secret)?;
            a.faucet(&address, Amount::parse(&fund, 6)?).await?;
            let name = format!("{symbol}-mock").to_ascii_lowercase();
            store_key(ctx, &name, &secret)?;
            let mut wallets = load(ctx)?;
            let adapter =
                AdapterConfig { symbol: symbol.clone(), network: "mock".into(), rpc_url: rpc, ..Default::default() };
            upsert(&mut wallets, WalletEntry { adapter, address: Some(address.clone()), key: Some(name) });
            save(ctx, &wallets)?;
            if ctx.json {
                ui::print_json(
                    &serde_json::json!({"asset": format!("{symbol}@mock"), "address": address, "funded": fund}),
                )?;
            } else {
                println!("Mock {symbol} wallet {address} funded with {fund}");
            }
            Ok(())
        }
        DevCmd::DeployEvm { rpc, key_file, test_token } => {
            let key = std::fs::read_to_string(&key_file)?;
            let address = if test_token {
                fract_pay_evm::deploy_test_token(&rpc, key.trim(), 1_000_000_000_000).await?
            } else {
                fract_pay_evm::deploy_contract(&rpc, key.trim()).await?
            };
            println!("{address}");
            Ok(())
        }
    }
}
