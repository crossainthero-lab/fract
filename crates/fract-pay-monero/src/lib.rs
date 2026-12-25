//! Monero (XMR) payment adapter, prepaid only.
//!
//! FRACT never sees the user's keys: this adapter talks to the user's own
//! `monero-wallet-rpc` (`rpc_url`) and to a `monerod` (`options.daemon_url`).
//! Monero balances and payments are private, so the only balance this adapter
//! can read is one that belongs to the configured wallet.
//!
//! Prepaid flow: the client calls `transfer` to the host's address with the job
//! reference as the proof message; the host checks the transaction with
//! `check_tx_proof` (the client supplies `get_tx_proof` output as the proof).
//! Refunds are at the host's discretion; there is no escrow.
//!
//! Limitations: HTTP digest auth to `monero-wallet-rpc` is not implemented, so
//! run it with `--disable-rpc-login` bound to 127.0.0.1. Integrated addresses
//! are refused. The wallet's `refresh` is driven by the wallet itself, so
//! confirmations can lag its scan interval.

use anyhow::{anyhow, bail, ensure, Context, Result};
use async_trait::async_trait;
use fract_pay::{
    AdapterConfig, Amount, Asset, Capabilities, Confirmation, FeeEstimate, PayStep, PaymentAdapter, PaymentProof,
    RefundSupport, SettlementMode,
};
use serde_json::{json, Value};
use sha3::{Digest, Keccak256};
use std::future::Future;
use std::time::Duration;

/// The XMR asset has 12 decimal places (piconero).
pub const DECIMALS: u8 = 12;

/// Rough size of a two-input, two-output transaction, used for the fee estimate.
const TX_SIZE_ESTIMATE: u128 = 2500;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Net {
    Mainnet,
    Stagenet,
    Testnet,
    Regtest,
}

impl Net {
    fn parse(s: &str) -> Result<Net> {
        Ok(match s.to_ascii_lowercase().as_str() {
            "mainnet" => Net::Mainnet,
            "stagenet" => Net::Stagenet,
            "testnet" => Net::Testnet,
            "regtest" => Net::Regtest,
            other => bail!("monero: unknown network {other:?} (use stagenet, testnet or regtest)"),
        })
    }

    /// (standard, subaddress, integrated) address network bytes.
    fn prefixes(self) -> (u8, u8, u8) {
        match self {
            // Regtest (monerod "fakechain") uses the mainnet prefixes.
            Net::Mainnet | Net::Regtest => (18, 42, 19),
            Net::Stagenet => (24, 36, 25),
            Net::Testnet => (53, 63, 54),
        }
    }

    /// The `nettype` string monerod reports for this network.
    fn daemon_nettypes(self) -> &'static [&'static str] {
        match self {
            Net::Mainnet => &["mainnet"],
            Net::Stagenet => &["stagenet"],
            Net::Testnet => &["testnet"],
            Net::Regtest => &["fakechain"],
        }
    }
}

/// Monero base58: data is split into 8-byte blocks, each encoded as 11 characters.
const ALPHABET: &[u8] = b"123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";
const FULL_ENC: usize = 11;
/// Encoded length of a final partial block, indexed by its byte count.
const ENC_SIZES: [usize; 9] = [0, 2, 3, 5, 6, 7, 9, 10, 11];

fn decode_block(block: &[u8], bytes: usize) -> Result<Vec<u8>> {
    let mut v: u128 = 0;
    for &c in block {
        let d = ALPHABET.iter().position(|&a| a == c).context("monero: invalid base58 character")?;
        v = v * 58 + d as u128;
    }
    ensure!(v < 1u128 << (8 * bytes), "monero: invalid base58 block");
    Ok((0..bytes).rev().map(|i| ((v >> (8 * i)) & 0xff) as u8).collect())
}

fn base58_decode(s: &str) -> Result<Vec<u8>> {
    let b = s.as_bytes();
    let full = b.len() / FULL_ENC;
    let rem = b.len() % FULL_ENC;
    let rem_bytes = if rem == 0 {
        0
    } else {
        ENC_SIZES.iter().position(|&n| n == rem).context("monero: invalid address length")?
    };
    let mut out = Vec::with_capacity(full * 8 + rem_bytes);
    for i in 0..full {
        out.extend(decode_block(&b[i * FULL_ENC..(i + 1) * FULL_ENC], 8)?);
    }
    if rem > 0 {
        out.extend(decode_block(&b[full * FULL_ENC..], rem_bytes)?);
    }
    Ok(out)
}

/// Result of the offline address check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddressKind {
    Standard,
    Subaddress,
}

/// Offline check of a Monero address: base58, Keccak-256 checksum, length and
/// network byte. It does not check that the spend and view keys are curve points.
pub fn parse_address(address: &str, net: &str) -> Result<AddressKind> {
    let net = Net::parse(net)?;
    let raw = base58_decode(address)?;
    ensure!(raw.len() == 69 || raw.len() == 77, "monero: address has the wrong length");
    let (body, sum) = raw.split_at(raw.len() - 4);
    let digest = Keccak256::digest(body);
    ensure!(digest[..4] == *sum, "monero: address checksum mismatch");
    let (standard, subaddress, integrated) = net.prefixes();
    match body[0] {
        p if p == standard && body.len() == 65 => Ok(AddressKind::Standard),
        p if p == subaddress && body.len() == 65 => Ok(AddressKind::Subaddress),
        p if p == integrated => bail!("monero: integrated addresses are not supported; give a subaddress"),
        p => bail!("monero: address network byte {p} does not belong to {net:?}"),
    }
}

/// Run an async block to completion from synchronous code, even inside a
/// Tokio runtime, by using a helper thread with its own runtime.
fn block_on<T: Send>(fut: impl Future<Output = Result<T>> + Send) -> Result<T> {
    std::thread::scope(|s| {
        let h = s.spawn(move || -> Result<T> {
            tokio::runtime::Builder::new_current_thread().enable_all().build()?.block_on(fut)
        });
        h.join().map_err(|_| anyhow!("monero: rpc thread panicked"))?
    })
}

/// One JSON-RPC 2.0 call to a monero-wallet-rpc or monerod `/json_rpc` endpoint.
async fn rpc(url: &str, method: &str, params: Value) -> Result<Value> {
    let client = reqwest::Client::builder().timeout(Duration::from_secs(120)).build()?;
    let endpoint = format!("{}/json_rpc", url.trim_end_matches('/'));
    let body = json!({"jsonrpc": "2.0", "id": "0", "method": method, "params": params});
    let resp = client
        .post(&endpoint)
        .json(&body)
        .send()
        .await
        .with_context(|| format!("monero: {method}: cannot reach {endpoint}"))?;
    let v: Value = resp.json().await.with_context(|| format!("monero: {method}: bad response"))?;
    if let Some(e) = v.get("error") {
        bail!("monero: {method}: {}", e["message"].as_str().unwrap_or("unknown error"));
    }
    v.get("result").cloned().with_context(|| format!("monero: {method}: no result"))
}

/// The account index in `secret`. Monero keys stay in the wallet, so the secret
/// is only ever an account index: empty or a decimal number.
fn account_of(secret: &str) -> Result<u32> {
    let s = secret.trim();
    if s.is_empty() {
        return Ok(0);
    }
    s.parse::<u32>()
        .context("monero: the secret must be empty or a wallet account index; wallet keys stay in monero-wallet-rpc")
}

pub struct MoneroAdapter {
    asset: Asset,
    net: Net,
    wallet_url: String,
    daemon_url: String,
    checked: tokio::sync::OnceCell<()>,
}

impl MoneroAdapter {
    /// `cfg.rpc_url` is the user's own monero-wallet-rpc. `options.daemon_url`
    /// is the monerod it uses. `cfg.network` is `stagenet`, `testnet` or `regtest`.
    pub fn new(cfg: &AdapterConfig) -> Result<Self> {
        cfg.guard_mainnet()?;
        let net = Net::parse(&cfg.network)?;
        ensure!(
            cfg.symbol.is_empty() || cfg.symbol.eq_ignore_ascii_case("XMR"),
            "monero adapter serves XMR, not {}",
            cfg.symbol
        );
        ensure!(!cfg.rpc_url.is_empty(), "monero: rpc_url must be the URL of your monero-wallet-rpc");
        ensure!(
            cfg.opt("rpc_user").is_none() && cfg.opt("rpc_password").is_none(),
            "monero: HTTP digest auth to monero-wallet-rpc is not supported; run it with --disable-rpc-login bound to 127.0.0.1"
        );
        let daemon_url = cfg.opt("daemon_url").context("monero: options.daemon_url is required")?.to_string();
        Ok(Self {
            asset: Asset::new("XMR", &cfg.network, DECIMALS),
            net,
            wallet_url: cfg.rpc_url.clone(),
            daemon_url,
            checked: tokio::sync::OnceCell::new(),
        })
    }

    async fn wallet(&self, method: &str, params: Value) -> Result<Value> {
        rpc(&self.wallet_url, method, params).await
    }

    /// Once per adapter: the daemon must be on the network the config names.
    async fn ensure_network(&self) -> Result<()> {
        self.checked
            .get_or_try_init(|| async {
                let info = rpc(&self.daemon_url, "get_info", json!({})).await?;
                let nt = info["nettype"].as_str().context("monero: daemon get_info has no nettype")?;
                ensure!(
                    self.net.daemon_nettypes().contains(&nt),
                    "monero: daemon reports nettype {nt:?} but the config network is {:?}; refusing to continue",
                    self.net
                );
                Ok::<(), anyhow::Error>(())
            })
            .await?;
        Ok(())
    }

    /// Find a transfer by txid across the wallet's accounts.
    async fn find_transfer(&self, txid: &str) -> Result<Value> {
        let accounts = self.wallet("get_accounts", json!({})).await?;
        for acc in accounts["subaddress_accounts"].as_array().cloned().unwrap_or_default() {
            let idx = acc["account_index"].as_u64().unwrap_or(0);
            if let Ok(r) = self.wallet("get_transfer_by_txid", json!({"txid": txid, "account_index": idx})).await {
                return Ok(r["transfer"].clone());
            }
        }
        bail!("monero: transaction {txid} is not in the configured wallet")
    }
}

#[async_trait]
impl PaymentAdapter for MoneroAdapter {
    fn asset(&self) -> &Asset {
        &self.asset
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            adapter: "monero".into(),
            asset: self.asset.clone(),
            modes: vec![SettlementMode::Prepaid],
            refunds: RefundSupport::HostDiscretion,
            escrow: "none".into(),
            block_time_secs: 120,
            default_confirmations: 10,
            finality: "Monero transactions are final after 10 confirmations (about 20 minutes)".into(),
            min_payment: Amount(1),
        }
    }

    async fn fees(&self) -> Result<FeeEstimate> {
        self.ensure_network().await?;
        let r = rpc(&self.daemon_url, "get_fee_estimate", json!({})).await?;
        let per_byte = r["fee"].as_u64().context("monero: get_fee_estimate has no fee")? as u128;
        let transfer = Amount(per_byte * TX_SIZE_ESTIMATE);
        Ok(FeeEstimate {
            fee_asset: self.asset.clone(),
            open: Amount::ZERO,
            settle: Amount::ZERO,
            refund: Amount::ZERO,
            transfer,
            note: format!("estimate for a {TX_SIZE_ESTIMATE}-byte transaction; no channels on Monero"),
        })
    }

    fn validate_address(&self, address: &str) -> Result<()> {
        parse_address(address, &self.asset.network).map(drop)
    }

    fn address_of(&self, secret: &str) -> Result<String> {
        let account = account_of(secret)?;
        block_on(async {
            self.ensure_network().await?;
            let r = self.wallet("get_address", json!({"account_index": account})).await?;
            Ok(r["address"].as_str().context("monero: get_address has no address")?.to_string())
        })
    }

    async fn balance(&self, address: &str) -> Result<Amount> {
        self.validate_address(address)?;
        self.ensure_network().await?;
        let idx = self.wallet("get_address_index", json!({"address": address})).await.with_context(|| {
            format!(
                "monero: {address} is not an address of the configured wallet; Monero balances are private, \
                     so only the wallet's own addresses can be read"
            )
        })?;
        let major = idx["index"]["major"].as_u64().context("monero: no account index")?;
        let minor = idx["index"]["minor"].as_u64().context("monero: no address index")?;
        let b = self.wallet("get_balance", json!({"account_index": major, "address_indices": [minor]})).await?;
        // The top-level balance is the whole account; take this subaddress's entry.
        let entry = b["per_subaddress"]
            .as_array()
            .and_then(|list| list.iter().find(|e| e["address_index"].as_u64() == Some(minor)))
            .context("monero: get_balance has no entry for this subaddress")?;
        Ok(Amount(entry["balance"].as_u64().context("monero: subaddress has no balance")? as u128))
    }

    async fn execute(&self, secret: &str, step: &PayStep) -> Result<String> {
        let account = account_of(secret)?;
        self.validate_address(&step.to)?;
        ensure!(step.amount.0 > 0, "monero: transfer amount must be above zero");
        let amount = u64::try_from(step.amount.0).context("monero: amount exceeds 2^64 piconero")?;
        self.ensure_network().await?;
        let r = self
            .wallet(
                "transfer",
                json!({
                    "destinations": [{"amount": amount, "address": step.to}],
                    "account_index": account,
                    "priority": 0,
                    "get_tx_key": false
                }),
            )
            .await?;
        Ok(r["tx_hash"].as_str().context("monero: transfer returned no tx_hash")?.to_string())
    }

    async fn confirmations(&self, txid: &str) -> Result<u32> {
        self.ensure_network().await?;
        let t = self.find_transfer(txid).await?;
        let n = t["confirmations"].as_u64().unwrap_or(0);
        Ok(u32::try_from(n)?)
    }

    fn prepaid_steps(&self, payee: &str, amount: Amount, reference: &str) -> Result<Vec<PayStep>> {
        self.validate_address(payee)?;
        ensure!(amount.0 > 0, "monero: prepaid amount must be above zero");
        Ok(vec![PayStep {
            description: format!("Send {} to the host", self.asset.fmt_amount(amount)),
            to: payee.into(),
            amount,
            data: Some(reference.into()),
            uri: Some(format!("monero:{payee}?tx_amount={}", amount.display(DECIMALS))),
        }])
    }

    async fn prove_payment(&self, txid: &str, payee: &str, reference: &str) -> Result<PaymentProof> {
        self.validate_address(payee)?;
        self.ensure_network().await?;
        let r = self.wallet("get_tx_proof", json!({"txid": txid, "address": payee, "message": reference})).await?;
        let sig = r["signature"].as_str().context("monero: get_tx_proof returned no signature")?;
        Ok(PaymentProof { txid: txid.into(), data: json!({ "signature": sig }) })
    }

    async fn verify_prepaid(&self, proof: &PaymentProof, payee: &str, reference: &str) -> Result<Confirmation> {
        self.validate_address(payee)?;
        let sig = proof.data["signature"].as_str().context("monero: proof has no signature")?;
        self.ensure_network().await?;
        let r = self
            .wallet(
                "check_tx_proof",
                json!({"txid": proof.txid, "address": payee, "message": reference, "signature": sig}),
            )
            .await?;
        ensure!(
            r["good"].as_bool() == Some(true),
            "monero: payment proof does not verify for this payee and reference"
        );
        let received = r["received"].as_u64().context("monero: check_tx_proof has no received")?;
        ensure!(received > 0, "monero: proof shows no payment to the payee");
        let confirmations = u32::try_from(r["confirmations"].as_u64().unwrap_or(0))?;
        Ok(Confirmation { amount: Amount(received as u128), confirmations })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base58_round_trip_block_sizes() {
        // 8 bytes of 0xff encode to 11 characters "jpXCZedGfVQ" and decode back.
        let enc = "jpXCZedGfVQ";
        assert_eq!(base58_decode(enc).unwrap(), vec![0xff; 8]);
        assert!(base58_decode("1").is_err());
        assert!(base58_decode("0OIl").is_err());
    }

    #[test]
    fn rejects_junk_and_bad_checksum() {
        assert!(parse_address("not-an-address", "stagenet").is_err());
        // A 95-character string of the right alphabet but a wrong checksum.
        let bad = "5".repeat(95);
        assert!(parse_address(&bad, "stagenet").is_err());
    }

    #[test]
    fn mainnet_style_guard() {
        let cfg = AdapterConfig { symbol: "XMR".into(), network: "mainnet".into(), ..Default::default() };
        assert!(MoneroAdapter::new(&cfg).is_err());
    }
}
