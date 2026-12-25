//! A pretend chain with real escrow rules: balances, blocks, channel deposits,
//! signed vouchers and timed refunds. It is for tests and demos and holds no
//! value. State lives in a file (`file:/path`) or behind `serve` (`tcp://host:port`).

use crate::conformance::DevChain;
use crate::*;
use anyhow::{anyhow, bail, ensure, Context, Result};
use async_trait::async_trait;
use libp2p_identity::{Keypair, PublicKey};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

#[derive(Debug, Serialize, Deserialize, Clone)]
struct Tx {
    to: String,
    amount: u128,
    data: Option<String>,
    block: u64,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
struct Chan {
    payee: String,
    deposit: u128,
    expiry: u64,
    refund_to: String,
    session: String,
    closed: bool,
    block: u64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct State {
    height: u64,
    time_skew: u64,
    nonce: u64,
    balances: BTreeMap<String, u128>,
    txs: BTreeMap<String, Tx>,
    channels: BTreeMap<String, Chan>,
}

impl State {
    fn now(&self) -> u64 {
        fract_core::now_unix() + self.time_skew
    }
    fn debit(&mut self, who: &str, v: u128) -> Result<()> {
        let b = self.balances.entry(who.to_string()).or_default();
        *b = b.checked_sub(v).ok_or_else(|| anyhow!("insufficient funds"))?;
        Ok(())
    }
    fn credit(&mut self, who: &str, v: u128) {
        let b = self.balances.entry(who.to_string()).or_default();
        *b = b.saturating_add(v);
    }
    fn record(&mut self, to: &str, amount: u128, data: Option<String>) -> String {
        self.nonce += 1;
        let id = fract_core::sha256_hex(format!("tx{}{to}{amount}{}", self.nonce, random_hex(8)).as_bytes());
        self.height += 1;
        self.txs.insert(id.clone(), Tx { to: to.into(), amount, data, block: self.height });
        id
    }
}

fn address_for(secret: &str) -> String {
    format!("mock1{}", &fract_core::sha256_hex(secret.as_bytes())[..32])
}

fn apply(state: &mut State, op: &Value) -> Result<Value> {
    let s = |k: &str| op[k].as_str().map(str::to_string).ok_or_else(|| anyhow!("missing {k}"));
    let n = |k: &str| -> Result<u128> { s(k)?.parse().context("bad number") };
    Ok(match op["op"].as_str().unwrap_or("") {
        "faucet" => {
            let to = s("to")?;
            state.credit(&to, n("amount")?);
            json!({ "txid": state.record(&to, n("amount")?, None) })
        }
        "balance" => json!(state.balances.get(&s("address")?).copied().unwrap_or(0).to_string()),
        "transfer" => {
            let from = address_for(&s("secret")?);
            let (to, v) = (s("to")?, n("amount")?);
            state.debit(&from, v)?;
            state.credit(&to, v);
            json!({ "txid": state.record(&to, v, op["data"].as_str().map(str::to_string)) })
        }
        "open" => {
            let from = address_for(&s("secret")?);
            let v = n("amount")?;
            let p: Value = serde_json::from_str(&s("data")?)?;
            state.debit(&from, v)?;
            let txid = state.record("escrow", v, None);
            let chan = Chan {
                payee: p["payee"].as_str().context("payee")?.into(),
                deposit: v,
                expiry: p["expiry"].as_u64().context("expiry")?,
                refund_to: p["refund_to"].as_str().context("refund_to")?.into(),
                session: p["session"].as_str().context("session")?.into(),
                closed: false,
                block: state.height,
            };
            state.channels.insert(txid.clone(), chan);
            json!({ "txid": txid })
        }
        "tx" => {
            let id = s("txid")?;
            let tx = state.txs.get(&id).context("unknown transaction")?;
            json!({ "to": tx.to, "amount": tx.amount.to_string(), "data": tx.data, "confirmations": state.height - tx.block + 1 })
        }
        "channel" => {
            let c = state.channels.get(&s("id")?).context("unknown channel")?;
            let mut v = serde_json::to_value(c)?;
            v["deposit"] = json!(c.deposit.to_string());
            v["confirmations"] = json!(state.height - c.block + 1);
            v
        }
        "redeem" => {
            let (id, v) = (s("id")?, n("cumulative")?);
            let c = state.channels.get(&id).context("unknown channel")?.clone();
            ensure!(!c.closed, "channel already closed");
            check_signature(&c.session, &id, v, &s("signature")?)?;
            ensure!(v <= c.deposit, "voucher exceeds deposit");
            state.credit(&c.payee, v);
            state.credit(&c.refund_to, c.deposit - v);
            state.channels.get_mut(&id).context("unknown channel")?.closed = true;
            json!({ "txid": state.record(&c.payee, v, None) })
        }
        "refund" => {
            let id = s("id")?;
            let c = state.channels.get(&id).context("unknown channel")?.clone();
            ensure!(!c.closed, "channel already closed");
            ensure!(state.now() >= c.expiry, "channel has not expired");
            state.credit(&c.refund_to, c.deposit);
            state.channels.get_mut(&id).context("unknown channel")?.closed = true;
            json!({ "txid": state.record(&c.refund_to, c.deposit, None) })
        }
        "mine" => {
            state.height += op["blocks"].as_u64().unwrap_or(1);
            json!({})
        }
        "advance_to" => {
            let t = op["unix"].as_u64().context("unix")?;
            state.time_skew = state.time_skew.max(t.saturating_sub(fract_core::now_unix()));
            state.height += 1;
            json!({})
        }
        other => bail!("unknown mock operation {other:?}"),
    })
}

fn voucher_message(id: &str, cumulative: u128) -> Vec<u8> {
    format!("fract-mock-voucher|{id}|{cumulative}").into_bytes()
}

fn check_signature(session_pub: &str, id: &str, cumulative: u128, sig: &str) -> Result<()> {
    let pk = PublicKey::try_decode_protobuf(&hex::decode(session_pub)?)?;
    ensure!(pk.verify(&voucher_message(id, cumulative), &hex::decode(sig)?), "bad voucher signature");
    Ok(())
}

/// Run one operation against a state file, holding an exclusive lock.
fn apply_to_file(path: &Path, op: &Value) -> Result<Value> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let lock = std::fs::File::create(path.with_extension("lock"))?;
    lock.lock()?;
    let mut state: State = match std::fs::read(path) {
        Ok(b) => serde_json::from_slice(&b)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => State::default(),
        Err(e) => return Err(e.into()),
    };
    let out = apply(&mut state, op)?;
    fract_core::write_private(path, &serde_json::to_vec(&state)?)?;
    Ok(out)
}

/// Serve a state file to other machines (development only; unauthenticated).
pub async fn serve(listener: tokio::net::TcpListener, path: PathBuf) -> Result<()> {
    loop {
        let (sock, _) = listener.accept().await?;
        let path = path.clone();
        tokio::spawn(async move {
            let (r, mut w) = sock.into_split();
            let mut lines = BufReader::new(tokio::io::AsyncReadExt::take(r, 64 * 1024)).lines();
            if let Ok(Some(line)) = lines.next_line().await {
                let reply = match serde_json::from_str::<Value>(&line)
                    .map_err(anyhow::Error::from)
                    .and_then(|op| apply_to_file(&path, &op))
                {
                    Ok(v) => json!({ "ok": v }),
                    Err(e) => json!({ "err": format!("{e:#}") }),
                };
                let _ = w.write_all(format!("{reply}\n").as_bytes()).await;
            }
        });
    }
}

pub struct MockAdapter {
    asset: Asset,
    url: String,
    confirmations: u32,
}

impl MockAdapter {
    pub fn new(cfg: &AdapterConfig) -> Result<Self> {
        let url = if cfg.rpc_url.is_empty() {
            format!("file:{}", fract_core::fract_home().join("mockchain.json").display())
        } else {
            cfg.rpc_url.clone()
        };
        ensure!(url.starts_with("file:") || url.starts_with("tcp://"), "mock rpc_url must be file: or tcp://");
        let symbol = if cfg.symbol.is_empty() { "MOCK" } else { &cfg.symbol };
        Ok(Self {
            asset: Asset::new(symbol, "mock", 6),
            url,
            confirmations: cfg.opt("confirmations").and_then(|c| c.parse().ok()).unwrap_or(1),
        })
    }

    async fn call(&self, op: Value) -> Result<Value> {
        if let Some(p) = self.url.strip_prefix("file:") {
            let p = PathBuf::from(p);
            return tokio::task::spawn_blocking(move || apply_to_file(&p, &op)).await?;
        }
        let addr = self.url.trim_start_matches("tcp://");
        let fut = async {
            let sock = tokio::net::TcpStream::connect(addr).await?;
            let (r, mut w) = sock.into_split();
            w.write_all(format!("{op}\n").as_bytes()).await?;
            let line = BufReader::new(r).lines().next_line().await?.context("mock chain closed the connection")?;
            let v: Value = serde_json::from_str(&line)?;
            if let Some(e) = v["err"].as_str() {
                bail!("{e}");
            }
            Ok(v["ok"].clone())
        };
        tokio::time::timeout(std::time::Duration::from_secs(20), fut).await.context("mock chain timed out")?
    }

    /// Create test money.
    pub async fn faucet(&self, to: &str, amount: Amount) -> Result<String> {
        self.validate_address(to)?;
        let v = self.call(json!({"op":"faucet","to":to,"amount":amount.to_string()})).await?;
        Ok(v["txid"].as_str().context("txid")?.into())
    }
}

#[async_trait]
impl DevChain for MockAdapter {
    async fn mine(&self, blocks: u32) -> Result<()> {
        self.call(json!({"op":"mine","blocks":blocks})).await.map(drop)
    }
    async fn advance_to(&self, unix: u64) -> Result<()> {
        self.call(json!({"op":"advance_to","unix":unix})).await.map(drop)
    }
}

fn parse_amount(v: &Value) -> Result<Amount> {
    Ok(Amount(v.as_str().context("amount")?.parse()?))
}

#[async_trait]
impl PaymentAdapter for MockAdapter {
    fn asset(&self) -> &Asset {
        &self.asset
    }
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            adapter: "mock".into(),
            asset: self.asset.clone(),
            modes: vec![SettlementMode::Channel, SettlementMode::Prepaid],
            refunds: RefundSupport::AfterExpiry,
            escrow: "smart contract".into(),
            block_time_secs: 0,
            default_confirmations: self.confirmations,
            finality: "simulated chain: no value, instant".into(),
            min_payment: Amount(1),
        }
    }
    async fn fees(&self) -> Result<FeeEstimate> {
        Ok(FeeEstimate {
            fee_asset: self.asset.clone(),
            open: Amount::ZERO,
            settle: Amount::ZERO,
            refund: Amount::ZERO,
            transfer: Amount::ZERO,
            note: "no fees on the mock chain".into(),
        })
    }
    fn validate_address(&self, a: &str) -> Result<()> {
        ensure!(
            a.len() == 37 && a.starts_with("mock1") && a[5..].bytes().all(|b| b.is_ascii_hexdigit()),
            "not a mock address: {a:?}"
        );
        Ok(())
    }
    fn address_of(&self, secret: &str) -> Result<String> {
        Ok(address_for(secret))
    }
    async fn balance(&self, address: &str) -> Result<Amount> {
        parse_amount(&self.call(json!({"op":"balance","address":address})).await?)
    }
    async fn execute(&self, secret: &str, step: &PayStep) -> Result<String> {
        let op = if step.to == "escrow" { "open" } else { "transfer" };
        let v = self
            .call(json!({"op":op,"secret":secret,"to":step.to,"amount":step.amount.to_string(),"data":step.data}))
            .await?;
        Ok(v["txid"].as_str().context("txid")?.into())
    }
    async fn confirmations(&self, txid: &str) -> Result<u32> {
        let v = self.call(json!({"op":"tx","txid":txid})).await?;
        Ok(v["confirmations"].as_u64().context("confirmations")?.try_into()?)
    }
    fn prepaid_steps(&self, payee: &str, amount: Amount, reference: &str) -> Result<Vec<PayStep>> {
        self.validate_address(payee)?;
        Ok(vec![PayStep {
            description: format!("Send {} to the host", self.asset.fmt_amount(amount)),
            to: payee.into(),
            amount,
            data: Some(reference.into()),
            uri: None,
        }])
    }
    async fn verify_prepaid(&self, proof: &PaymentProof, payee: &str, reference: &str) -> Result<Confirmation> {
        let v = self.call(json!({"op":"tx","txid":proof.txid})).await?;
        ensure!(v["to"].as_str() == Some(payee), "payment is not to the host");
        ensure!(v["data"].as_str() == Some(reference), "payment reference does not match");
        Ok(Confirmation {
            amount: parse_amount(&v["amount"])?,
            confirmations: v["confirmations"].as_u64().context("confirmations")?.try_into()?,
        })
    }
    async fn channel_prepare(&self, p: &ChannelParams) -> Result<ChannelDraft> {
        self.validate_address(&p.payee)?;
        self.validate_address(&p.refund_to)?;
        let session = Keypair::generate_ed25519();
        let public = hex::encode(session.public().encode_protobuf());
        let data = json!({"payee":p.payee,"expiry":p.expiry,"refund_to":p.refund_to,"session":public});
        Ok(ChannelDraft {
            state: json!({"secret": hex::encode(session.to_protobuf_encoding()?)}),
            funding: vec![PayStep {
                description: format!("Deposit {} into escrow", self.asset.fmt_amount(p.deposit)),
                to: "escrow".into(),
                amount: p.deposit,
                data: Some(data.to_string()),
                uri: None,
            }],
        })
    }
    async fn channel_opened(&self, _state: &Value, funding_txid: &str) -> Result<ChannelRef> {
        let c = self.call(json!({"op":"channel","id":funding_txid})).await?;
        Ok(ChannelRef {
            funding_txid: funding_txid.into(),
            data: json!({"session": c["session"], "deposit": c["deposit"]}),
        })
    }
    async fn channel_status(&self, ch: &ChannelRef) -> Result<ChannelStatus> {
        let c = self.call(json!({"op":"channel","id":ch.funding_txid})).await?;
        // The offline voucher check trusts these two, so they must match the chain.
        ensure!(c["session"] == ch.data["session"], "session key does not match the chain");
        ensure!(c["deposit"] == ch.data["deposit"], "deposit does not match the chain");
        Ok(ChannelStatus {
            id: format!("mock:{}", ch.funding_txid),
            payee: c["payee"].as_str().context("payee")?.into(),
            payee_key: None,
            deposit: parse_amount(&c["deposit"])?,
            expiry: c["expiry"].as_u64().context("expiry")?,
            confirmations: c["confirmations"].as_u64().context("confirmations")?.try_into()?,
            closed: c["closed"].as_bool().context("closed")?,
        })
    }
    fn channel_sign(&self, state: &Value, ch: &ChannelRef, cumulative: Amount) -> Result<Voucher> {
        let key = Keypair::from_protobuf_encoding(&hex::decode(state["secret"].as_str().context("secret")?)?)?;
        let sig = key.sign(&voucher_message(&ch.funding_txid, cumulative.0))?;
        Ok(Voucher { cumulative, signature: hex::encode(sig), data: Value::Null })
    }
    fn channel_check(&self, ch: &ChannelRef, v: &Voucher) -> Result<()> {
        let deposit = parse_amount(&ch.data["deposit"])?;
        ensure!(v.cumulative <= deposit, "voucher exceeds deposit");
        check_signature(ch.data["session"].as_str().context("session")?, &ch.funding_txid, v.cumulative.0, &v.signature)
    }
    async fn channel_settle(
        &self,
        ch: &ChannelRef,
        v: &Voucher,
        _k: Option<&str>,
        _w: Option<&str>,
    ) -> Result<Submission> {
        let r = self
            .call(json!({"op":"redeem","id":ch.funding_txid,"cumulative":v.cumulative.to_string(),"signature":v.signature}))
            .await?;
        Ok(Submission::Sent(r["txid"].as_str().context("txid")?.into()))
    }
    async fn channel_refund(&self, _state: &Value, ch: &ChannelRef, _wallet: Option<&str>) -> Result<Submission> {
        let r = self.call(json!({"op":"refund","id":ch.funding_txid})).await?;
        Ok(Submission::Sent(r["txid"].as_str().context("txid")?.into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conformance;

    #[tokio::test]
    async fn mock_passes_conformance_over_file_and_tcp() {
        let dir = std::env::temp_dir().join(format!("fract-mock-{}", random_hex(6)));
        let file = dir.join("chain.json");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let tcp = format!("tcp://{}", listener.local_addr().unwrap());
        tokio::spawn(serve(listener, dir.join("chain2.json")));
        for url in [format!("file:{}", file.display()), tcp] {
            let m = MockAdapter::new(&AdapterConfig { rpc_url: url, ..Default::default() }).unwrap();
            m.faucet(&address_for("client"), Amount(10_000_000)).await.unwrap();
            let report = conformance::run(conformance::Setup {
                adapter: &m,
                chain: &m,
                client_secret: "client".into(),
                host_address: address_for("host"),
                refund_address: address_for("refund"),
                host_wallet_secret: None,
                amount: Amount(1_000_000),
            })
            .await
            .unwrap();
            assert_eq!(report.passed.len(), 4);
        }
        std::fs::remove_dir_all(dir).ok();
    }
}
