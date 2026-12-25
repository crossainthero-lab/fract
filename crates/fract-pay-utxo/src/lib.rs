//! Bitcoin and Litecoin payment adapter. Talks JSON-RPC to Bitcoin Core or
//! Litecoin Core; keeps no wallet of its own.
//!
//! Networks: BTC regtest, testnet, signet; LTC regtest, testnet. Both use 8 decimals.
//! Addresses are segwit v0 (P2WPKH, P2WSH) only.
//!
//! Channel (Spillman-style, unidirectional, P2WSH). Witness script:
//!
//! ```text
//! OP_IF <host_pk> OP_CHECKSIGVERIFY <client_pk> OP_CHECKSIG
//! OP_ELSE <expiry> OP_CHECKLOCKTIMEVERIFY OP_DROP <client_pk> OP_CHECKSIG OP_ENDIF
//! ```
//!
//! * Funding is one ordinary payment of `deposit + fee_reserve` to the P2WSH address.
//! * A voucher is the client's SIGHASH_ALL signature over the settlement transaction:
//!   payee gets `cumulative`, refund_to gets `value - cumulative - fee`.
//! * Settlement is signed by the host and broadcast; refund is signed by the client,
//!   with nLockTime = expiry and sequence 0xfffffffe, and only after chain time passes expiry.
//! * `fee` is fixed by the host's `fee_reserve` (satoshi). A channel carrying another fee is refused.
//!
//! Limitations: channel state (open channels, vouchers) is not stored by the adapter; the
//! caller persists it. Spent-channel and confirmation checks need `txindex=1` on the node.
//! The chain identity is checked once per adapter, on first use of an async method; the
//! synchronous voucher methods require that check to have run first.

pub mod rpc;

use anyhow::{anyhow, bail, ensure, Context, Result};
use async_trait::async_trait;
use bitcoin::hashes::{hash160, Hash};
use bitcoin::opcodes::all::{OP_CHECKSIG, OP_CHECKSIGVERIFY, OP_CLTV, OP_DROP, OP_ELSE, OP_ENDIF, OP_IF};
use bitcoin::script::{Builder, PushBytes};
use bitcoin::secp256k1::{self, Message, Secp256k1, SecretKey};
use bitcoin::sighash::{EcdsaSighashType, SighashCache};
use bitcoin::{
    absolute::LockTime, transaction::Version, Amount as BtcAmount, OutPoint, PrivateKey, PublicKey, ScriptBuf,
    Sequence, Transaction, TxIn, TxOut, Txid, WPubkeyHash, WScriptHash, Witness,
};
use fract_pay::{
    AdapterConfig, Amount, Asset, Capabilities, ChannelDraft, ChannelKey, ChannelParams, ChannelRef, ChannelStatus,
    Confirmation, FeeEstimate, PayStep, PaymentAdapter, PaymentProof, RefundSupport, SettlementMode, Submission,
    Voucher,
};
use rand::RngCore;
use rpc::{Auth, Rpc};
use serde_json::{json, Value};
use std::path::PathBuf;

/// Smallest output that relays (P2WSH/P2WPKH dust limit, rounded up).
const DUST: u64 = 546;
/// Fee rate for transactions this adapter funds itself, in sat/vB.
const FEE_RATE: u64 = 2;
/// Largest OP_RETURN payload that is standard.
const MAX_OP_RETURN: usize = 80;

#[derive(Clone, Debug)]
struct Net {
    /// Bech32 human-readable part of this network's addresses.
    hrp: &'static str,
    /// Value of `getblockchaininfo.chain` on this network.
    chain: &'static str,
    /// BIP-21 style URI scheme.
    scheme: &'static str,
    block_secs: u64,
}

fn net_for(symbol: &str, network: &str) -> Result<Net> {
    let n = network.to_ascii_lowercase();
    Ok(match (symbol.to_ascii_uppercase().as_str(), n.as_str()) {
        ("BTC", "regtest") => Net { hrp: "bcrt", chain: "regtest", scheme: "bitcoin", block_secs: 600 },
        ("BTC", "testnet") => Net { hrp: "tb", chain: "test", scheme: "bitcoin", block_secs: 600 },
        ("BTC", "signet") => Net { hrp: "tb", chain: "signet", scheme: "bitcoin", block_secs: 600 },
        ("LTC", "regtest") => Net { hrp: "rltc", chain: "regtest", scheme: "litecoin", block_secs: 150 },
        ("LTC", "testnet") => Net { hrp: "tltc", chain: "test", scheme: "litecoin", block_secs: 150 },
        (s, n) => bail!("{s} on {n} is not supported (BTC: regtest, testnet, signet; LTC: regtest, testnet)"),
    })
}

pub struct UtxoAdapter {
    asset: Asset,
    net: Net,
    rpc: Rpc,
    fee_reserve: u64,
    /// Set once the node's chain name has matched `net`.
    verified: tokio::sync::OnceCell<()>,
}

/// Constructor for the crate root; same as `UtxoAdapter::new`.
pub fn new(cfg: &AdapterConfig) -> Result<UtxoAdapter> {
    UtxoAdapter::new(cfg)
}

impl UtxoAdapter {
    /// Options: `rpc_user` + `rpc_password`, or `cookie_file`; `fee_reserve` (satoshi,
    /// default 1000, at least 500) is the fixed fee every channel settlement and refund pays.
    pub fn new(cfg: &AdapterConfig) -> Result<Self> {
        cfg.guard_mainnet()?;
        let net = net_for(&cfg.symbol, &cfg.network)?;
        ensure!(!cfg.rpc_url.is_empty(), "{} needs rpc_url", cfg.symbol);
        let auth = match (cfg.opt("rpc_user"), cfg.opt("rpc_password"), cfg.opt("cookie_file")) {
            (Some(u), Some(p), None) => Auth::UserPass { user: u.to_string(), password: p.to_string() },
            (None, None, Some(c)) => Auth::Cookie(PathBuf::from(c)),
            _ => bail!("set either rpc_user and rpc_password, or cookie_file"),
        };
        let fee_reserve = match cfg.opt("fee_reserve") {
            Some(s) => s.parse::<u64>().context("fee_reserve must be a whole number of satoshi")?,
            None => 1_000,
        };
        ensure!(
            fee_reserve >= 500,
            "fee_reserve must be at least 500 satoshi to relay a settlement at {FEE_RATE} sat/vB"
        );
        Ok(Self {
            asset: Asset::new(&cfg.symbol, &cfg.network, 8),
            net,
            rpc: Rpc::new(&cfg.rpc_url, auth)?,
            fee_reserve,
            verified: tokio::sync::OnceCell::new(),
        })
    }

    /// Fails unless the node's chain matches the configured network. Runs once.
    async fn check_chain(&self) -> Result<()> {
        self.verified
            .get_or_try_init(|| async {
                let info = self.rpc.call("getblockchaininfo", json!([])).await?;
                let chain = info["chain"].as_str().unwrap_or("");
                ensure!(
                    chain == self.net.chain,
                    "the node runs '{chain}' but this adapter is {} on {}",
                    self.asset.symbol,
                    self.asset.network
                );
                Ok::<(), anyhow::Error>(())
            })
            .await?;
        Ok(())
    }

    fn ensure_verified(&self) -> Result<()> {
        ensure!(
            self.verified.initialized(),
            "chain not verified yet: call an async method (channel_opened or channel_status) first"
        );
        Ok(())
    }

    fn encode(&self, program: &[u8]) -> Result<String> {
        let hrp = bech32::Hrp::parse(self.net.hrp).map_err(|e| anyhow!("{e}"))?;
        bech32::segwit::encode_v0(hrp, program).map_err(|e| anyhow!("{e}"))
    }

    /// Witness program of a segwit v0 address on this network.
    fn program_of(&self, address: &str) -> Result<Vec<u8>> {
        let (hrp, version, program) = bech32::segwit::decode(address).map_err(|e| anyhow!("{e}"))?;
        ensure!(
            hrp.to_string() == self.net.hrp,
            "{address} is not a {} {} address",
            self.asset.symbol,
            self.asset.network
        );
        ensure!(version.to_u8() == 0, "only segwit v0 addresses are supported");
        ensure!(program.len() == 20 || program.len() == 32, "bad witness program length");
        Ok(program)
    }

    fn spk_for(&self, address: &str) -> Result<ScriptBuf> {
        let p = self.program_of(address)?;
        script_for_program(&p)
    }

    fn bip21(&self, address: &str, sats: u64) -> String {
        format!("{}:{}?amount={}", self.net.scheme, address, Amount(sats as u128).display(8))
    }

    fn payout_tx(&self, c: &Chan, cumulative: u64) -> Result<Transaction> {
        check_amount(c, cumulative)?;
        let mut outputs = Vec::new();
        if cumulative >= DUST {
            outputs.push(TxOut { value: BtcAmount::from_sat(cumulative), script_pubkey: self.spk_for(&c.payee)? });
        }
        let change = c.deposit()? - cumulative;
        if change >= DUST {
            outputs.push(TxOut { value: BtcAmount::from_sat(change), script_pubkey: self.spk_for(&c.refund_to)? });
        }
        ensure!(!outputs.is_empty(), "settlement of {cumulative} would pay no output");
        Ok(Transaction {
            version: Version::TWO,
            lock_time: LockTime::ZERO,
            input: vec![c.input(Sequence::MAX)],
            output: outputs,
        })
    }

    fn refund_tx(&self, c: &Chan) -> Result<Transaction> {
        let out = c.deposit()?;
        ensure!(out >= DUST, "refund would be below dust");
        let expiry = u32::try_from(c.expiry).context("expiry does not fit a 32-bit lock time")?;
        Ok(Transaction {
            version: Version::TWO,
            lock_time: LockTime::from_consensus(expiry),
            input: vec![c.input(Sequence(0xffff_fffe))],
            output: vec![TxOut { value: BtcAmount::from_sat(out), script_pubkey: self.spk_for(&c.refund_to)? }],
        })
    }

    fn parse_chan(&self, r: &ChannelRef) -> Result<Chan> {
        let d = &r.data;
        let s = |k: &str| d[k].as_str().ok_or_else(|| anyhow!("channel data is missing {k}"));
        let u = |k: &str| d[k].as_u64().ok_or_else(|| anyhow!("channel data is missing {k}"));
        let fee = u("fee")?;
        ensure!(
            fee == self.fee_reserve,
            "channel fee {fee} differs from this host's fee_reserve {}; refusing it",
            self.fee_reserve
        );
        Ok(Chan {
            txid: r.funding_txid.parse().context("funding_txid")?,
            vout: u32::try_from(u("vout")?).context("vout")?,
            value: u("value")?,
            host: s("host_pk")?.parse().context("host_pk")?,
            client: s("client_pk")?.parse().context("client_pk")?,
            expiry: u("expiry")?,
            payee: s("payee")?.to_string(),
            refund_to: s("refund_to")?.to_string(),
            fee,
        })
    }

    fn chan_ref(c: &Chan) -> ChannelRef {
        ChannelRef {
            funding_txid: c.txid.to_string(),
            data: json!({
                "vout": c.vout,
                "value": c.value,
                "host_pk": hex::encode(c.host.to_bytes()),
                "client_pk": hex::encode(c.client.to_bytes()),
                "expiry": c.expiry,
                "payee": c.payee,
                "refund_to": c.refund_to,
                "fee": c.fee,
            }),
        }
    }

    async fn broadcast(&self, tx: &Transaction) -> Result<String> {
        let hex = bitcoin::consensus::encode::serialize_hex(tx);
        let txid = self.rpc.call("sendrawtransaction", json!([hex])).await?;
        let txid = txid.as_str().ok_or_else(|| anyhow!("sendrawtransaction returned no txid"))?.to_string();
        ensure!(txid == tx.compute_txid().to_string(), "node reported a different txid than the one we signed");
        Ok(txid)
    }

    /// Pays `outputs` from the WIF key's P2WPKH coins, with change back to the key.
    async fn send_with_key(&self, wif: &str, mut outputs: Vec<TxOut>) -> Result<String> {
        let sk = parse_wif(wif)?;
        let pk = PublicKey::new(secp256k1::PublicKey::from_secret_key(&Secp256k1::new(), &sk));
        let own = ScriptBuf::new_p2wpkh(&wpkh(&pk));
        let own_addr = self.encode(&wpkh(&pk).to_byte_array())?;
        let scan = self.rpc.call("scantxoutset", json!(["start", [format!("addr({own_addr})")]])).await?;
        let own_hex = hex::encode(own.as_bytes());
        let mut coins: Vec<(OutPoint, u64)> = Vec::new();
        for u in scan["unspents"].as_array().cloned().unwrap_or_default() {
            if u["scriptPubKey"].as_str() != Some(own_hex.as_str()) {
                continue;
            }
            let txid: Txid = u["txid"].as_str().unwrap_or("").parse().context("unspent txid")?;
            let vout = u["vout"].as_u64().context("unspent vout")? as u32;
            coins.push((OutPoint { txid, vout }, btc_to_sat(&u["amount"])?));
        }
        coins.sort_by_key(|c| std::cmp::Reverse(c.1));

        let target: u64 = outputs.iter().map(|o| o.value.to_sat()).sum();
        let base_out: u64 = outputs.iter().map(out_bytes).sum();
        let mut chosen: Vec<(OutPoint, u64)> = Vec::new();
        let mut total = 0u64;
        let mut fee_plain = u64::MAX;
        for coin in coins {
            chosen.push(coin);
            total += coin.1;
            fee_plain = vsize(chosen.len(), base_out) * FEE_RATE;
            if total >= target + fee_plain {
                break;
            }
        }
        ensure!(
            total >= target.saturating_add(fee_plain),
            "insufficient funds: need {} plus fees, the key holds {total}",
            target
        );
        let fee_change = vsize(chosen.len(), base_out + 31) * FEE_RATE;
        // Change goes back to the key when it is above dust; otherwise it is paid as fee.
        if total >= target + fee_change + DUST {
            outputs.push(TxOut { value: BtcAmount::from_sat(total - target - fee_change), script_pubkey: own.clone() });
        }

        let mut tx = Transaction {
            version: Version::TWO,
            lock_time: LockTime::ZERO,
            input: chosen
                .iter()
                .map(|(op, _)| TxIn {
                    previous_output: *op,
                    script_sig: ScriptBuf::new(),
                    sequence: Sequence::MAX,
                    witness: Witness::new(),
                })
                .collect(),
            output: outputs,
        };
        let mut digests = Vec::new();
        for (i, (_, value)) in chosen.iter().enumerate() {
            let h = SighashCache::new(&tx)
                .p2wpkh_signature_hash(i, &own, BtcAmount::from_sat(*value), EcdsaSighashType::All)
                .map_err(|e| anyhow!("sighash: {e}"))?;
            digests.push(h.to_byte_array());
        }
        let secp = Secp256k1::signing_only();
        for (i, d) in digests.into_iter().enumerate() {
            let sig = secp.sign_ecdsa(&Message::from_digest(d), &sk).serialize_der().to_vec();
            let mut sig_all = sig;
            sig_all.push(1);
            tx.input[i].witness = Witness::from_slice(&[sig_all, pk.to_bytes()]);
        }
        self.broadcast(&tx).await
    }

    /// Pays through the node's own wallet (`node-wallet` or `node-wallet:<name>`).
    async fn send_with_node(&self, wallet: Option<&str>, outs: Vec<Value>) -> Result<String> {
        let url = self.rpc.wallet_url(wallet)?;
        let raw = self.rpc.call_at(&url, "createrawtransaction", json!([[], outs])).await?;
        let funded = self.rpc.call_at(&url, "fundrawtransaction", json!([raw, {"fee_rate": FEE_RATE}])).await?;
        let signed = self.rpc.call_at(&url, "signrawtransactionwithwallet", json!([funded["hex"]])).await?;
        ensure!(signed["complete"].as_bool() == Some(true), "the node wallet could not sign the transaction");
        let txid = self.rpc.call("sendrawtransaction", json!([signed["hex"]])).await?;
        Ok(txid.as_str().unwrap_or_default().to_string())
    }
}

/// Parsed channel: everything a settlement or refund needs.
struct Chan {
    txid: Txid,
    vout: u32,
    value: u64,
    host: PublicKey,
    client: PublicKey,
    expiry: u64,
    payee: String,
    refund_to: String,
    fee: u64,
}

impl Chan {
    fn deposit(&self) -> Result<u64> {
        self.value.checked_sub(self.fee).ok_or_else(|| anyhow!("channel value {} is below its fee", self.value))
    }
    fn outpoint(&self) -> OutPoint {
        OutPoint { txid: self.txid, vout: self.vout }
    }
    fn input(&self, sequence: Sequence) -> TxIn {
        TxIn { previous_output: self.outpoint(), script_sig: ScriptBuf::new(), sequence, witness: Witness::new() }
    }
    fn script(&self) -> ScriptBuf {
        channel_script(&self.host, &self.client, self.expiry)
    }
    fn funding_spk(&self) -> ScriptBuf {
        ScriptBuf::new_p2wsh(&self.script().wscript_hash())
    }
}

fn check_amount(c: &Chan, cumulative: u64) -> Result<()> {
    ensure!(cumulative <= c.deposit()?, "voucher {cumulative} exceeds the channel deposit {}", c.deposit()?);
    ensure!(cumulative == 0 || cumulative >= DUST, "voucher {cumulative} is below the minimum payment {DUST}");
    Ok(())
}

pub fn channel_script(host: &PublicKey, client: &PublicKey, expiry: u64) -> ScriptBuf {
    Builder::new()
        .push_opcode(OP_IF)
        .push_key(host)
        .push_opcode(OP_CHECKSIGVERIFY)
        .push_key(client)
        .push_opcode(OP_CHECKSIG)
        .push_opcode(OP_ELSE)
        .push_int(expiry as i64)
        .push_opcode(OP_CLTV)
        .push_opcode(OP_DROP)
        .push_key(client)
        .push_opcode(OP_CHECKSIG)
        .push_opcode(OP_ENDIF)
        .into_script()
}

fn script_for_program(p: &[u8]) -> Result<ScriptBuf> {
    match p.len() {
        20 => Ok(ScriptBuf::new_p2wpkh(&WPubkeyHash::from_slice(p)?)),
        32 => Ok(ScriptBuf::new_p2wsh(&WScriptHash::from_slice(p)?)),
        n => bail!("witness program of {n} bytes is not supported"),
    }
}

fn wpkh(pk: &PublicKey) -> WPubkeyHash {
    WPubkeyHash::from_byte_array(hash160::Hash::hash(&pk.to_bytes()).to_byte_array())
}

fn parse_wif(wif: &str) -> Result<SecretKey> {
    Ok(PrivateKey::from_wif(wif).context("not a WIF private key")?.inner)
}

fn random_secret() -> SecretKey {
    loop {
        let mut b = [0u8; 32];
        rand::rngs::OsRng.fill_bytes(&mut b);
        if let Ok(sk) = SecretKey::from_slice(&b) {
            return sk;
        }
    }
}

fn sats(a: Amount) -> Result<u64> {
    u64::try_from(a.0).map_err(|_| anyhow!("amount {a} is too large"))
}

fn btc_to_sat(v: &Value) -> Result<u64> {
    let f = v.as_f64().ok_or_else(|| anyhow!("expected a BTC amount, got {v}"))?;
    ensure!(f.is_finite() && f >= 0.0, "bad amount {f}");
    Ok((f * 1e8).round() as u64)
}

fn btc_json(sats: u64) -> Value {
    json!(sats as f64 / 1e8)
}

fn op_return(payload: &[u8]) -> Result<ScriptBuf> {
    let pb: &PushBytes = payload.try_into().map_err(|e| anyhow!("OP_RETURN payload: {e:?}"))?;
    Ok(ScriptBuf::new_op_return(pb))
}

fn out_bytes(o: &TxOut) -> u64 {
    9 + o.script_pubkey.len() as u64
}

/// Conservative vsize: 11 bytes of overhead, 68 per P2WPKH input, plus the outputs.
fn vsize(inputs: usize, out_bytes: u64) -> u64 {
    11 + 68 * inputs as u64 + out_bytes
}

/// Sighash of input 0 of a P2WSH spend.
fn sighash_wsh(tx: &Transaction, script: &ScriptBuf, value: u64) -> Result<[u8; 32]> {
    let h = SighashCache::new(tx)
        .p2wsh_signature_hash(0, script, BtcAmount::from_sat(value), EcdsaSighashType::All)
        .map_err(|e| anyhow!("sighash: {e}"))?;
    Ok(h.to_byte_array())
}

/// DER signature plus the SIGHASH_ALL byte.
fn sign(sk: &SecretKey, digest: [u8; 32]) -> Vec<u8> {
    let sig = Secp256k1::signing_only().sign_ecdsa(&Message::from_digest(digest), sk);
    let mut v = sig.serialize_der().to_vec();
    v.push(1);
    v
}

fn verify(pk: &PublicKey, digest: [u8; 32], sig: &[u8]) -> Result<()> {
    let (last, der) = sig.split_last().ok_or_else(|| anyhow!("empty signature"))?;
    ensure!(*last == 1, "signature is not SIGHASH_ALL");
    let s = secp256k1::ecdsa::Signature::from_der(der).context("signature is not DER")?;
    Secp256k1::verification_only()
        .verify_ecdsa(&Message::from_digest(digest), &s, &pk.inner)
        .context("voucher signature does not verify")?;
    Ok(())
}

fn find_output(tx: &Value, vout: u32, spk_hex: &str, value: u64) -> Result<()> {
    let o = tx["vout"]
        .as_array()
        .and_then(|a| a.iter().find(|o| o["n"].as_u64() == Some(vout as u64)))
        .ok_or_else(|| anyhow!("transaction has no output {vout}"))?;
    ensure!(o["scriptPubKey"]["hex"].as_str() == Some(spk_hex), "output {vout} does not pay the channel script");
    ensure!(btc_to_sat(&o["value"])? == value, "output {vout} carries a different value than the channel records");
    Ok(())
}

#[async_trait]
impl PaymentAdapter for UtxoAdapter {
    fn asset(&self) -> &Asset {
        &self.asset
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            adapter: format!("utxo-{}", self.asset.symbol.to_ascii_lowercase()),
            asset: self.asset.clone(),
            modes: vec![SettlementMode::Channel, SettlementMode::Prepaid],
            refunds: RefundSupport::AfterExpiry,
            escrow: "script".into(),
            block_time_secs: self.net.block_secs,
            default_confirmations: 6,
            finality: format!(
                "Final after the confirmations you ask for; a {} block is about {} s. Reorgs can undo recent blocks.",
                self.asset.symbol, self.net.block_secs
            ),
            min_payment: Amount(DUST as u128),
        }
    }

    async fn fees(&self) -> Result<FeeEstimate> {
        Ok(FeeEstimate {
            fee_asset: self.asset.clone(),
            open: Amount((vsize(1, 200) * FEE_RATE) as u128),
            settle: Amount(self.fee_reserve as u128),
            refund: Amount(self.fee_reserve as u128),
            transfer: Amount((vsize(1, 62) * FEE_RATE) as u128),
            note: format!("estimates at {FEE_RATE} sat/vB; settlement and refund pay the fee_reserve"),
        })
    }

    fn validate_address(&self, address: &str) -> Result<()> {
        self.program_of(address).map(|_| ())
    }

    fn address_of(&self, secret: &str) -> Result<String> {
        if secret == "node-wallet" || secret.starts_with("node-wallet:") {
            bail!("the node wallet's address is not known synchronously; ask the node (getnewaddress)");
        }
        let pk = PublicKey::new(secp256k1::PublicKey::from_secret_key(&Secp256k1::new(), &parse_wif(secret)?));
        self.encode(&wpkh(&pk).to_byte_array())
    }

    async fn balance(&self, address: &str) -> Result<Amount> {
        self.program_of(address)?;
        self.check_chain().await?;
        let r = self.rpc.call("scantxoutset", json!(["start", [format!("addr({address})")]])).await?;
        Ok(Amount(btc_to_sat(&r["total_amount"])? as u128))
    }

    async fn execute(&self, secret: &str, step: &PayStep) -> Result<String> {
        self.check_chain().await?;
        let amount = sats(step.amount)?;
        let payload = match step.data.as_deref() {
            Some(d) => Some(hex::decode(d).context("step data must be hex")?),
            None => None,
        };
        if let Some(p) = &payload {
            ensure!(p.len() <= MAX_OP_RETURN, "OP_RETURN payload is {} bytes; the limit is {MAX_OP_RETURN}", p.len());
        }
        ensure!(amount > 0 || payload.is_some(), "nothing to send");

        if secret == "node-wallet" || secret.starts_with("node-wallet:") {
            let wallet = secret.strip_prefix("node-wallet:");
            let mut outs = Vec::new();
            if amount > 0 {
                outs.push(json!({ step.to.clone(): btc_json(amount) }));
            }
            if let Some(p) = &payload {
                outs.push(json!({ "data": hex::encode(p) }));
            }
            return self.send_with_node(wallet, outs).await;
        }

        let mut outputs = Vec::new();
        if amount > 0 {
            outputs.push(TxOut { value: BtcAmount::from_sat(amount), script_pubkey: self.spk_for(&step.to)? });
        }
        if let Some(p) = &payload {
            outputs.push(TxOut { value: BtcAmount::ZERO, script_pubkey: op_return(p)? });
        }
        self.send_with_key(secret, outputs).await
    }

    async fn confirmations(&self, txid: &str) -> Result<u32> {
        self.check_chain().await?;
        let t = self.rpc.call("getrawtransaction", json!([txid, true])).await?;
        Ok(t["confirmations"].as_u64().unwrap_or(0) as u32)
    }

    fn prepaid_steps(&self, payee: &str, amount: Amount, reference: &str) -> Result<Vec<PayStep>> {
        self.program_of(payee)?;
        let sats_amount = sats(amount)?;
        ensure!(sats_amount >= DUST, "prepaid amount {sats_amount} is below the minimum payment {DUST}");
        ensure!(
            !reference.is_empty() && reference.len() <= MAX_OP_RETURN,
            "reference must be 1 to {MAX_OP_RETURN} bytes"
        );
        Ok(vec![PayStep {
            description: format!("pay {} to the host with a reference", self.asset.symbol),
            to: payee.to_string(),
            amount,
            data: Some(hex::encode(reference.as_bytes())),
            uri: Some(self.bip21(payee, sats_amount)),
        }])
    }

    async fn verify_prepaid(&self, proof: &PaymentProof, payee: &str, reference: &str) -> Result<Confirmation> {
        let want_spk = self.spk_for(payee)?;
        let want_memo = op_return(reference.as_bytes())?;
        self.check_chain().await?;
        let t = self.rpc.call("getrawtransaction", json!([proof.txid, true])).await?;
        let payee_hex = hex::encode(want_spk.as_bytes());
        let memo_hex = hex::encode(want_memo.as_bytes());
        let mut paid = 0u64;
        let mut memo = false;
        for o in t["vout"].as_array().cloned().unwrap_or_default() {
            let spk = o["scriptPubKey"]["hex"].as_str().unwrap_or("");
            if spk == payee_hex {
                paid += btc_to_sat(&o["value"])?;
            }
            if spk == memo_hex {
                memo = true;
            }
        }
        ensure!(paid > 0, "transaction {} does not pay {payee}", proof.txid);
        ensure!(memo, "transaction {} does not carry the expected reference", proof.txid);
        Ok(Confirmation {
            amount: Amount(paid as u128),
            confirmations: t["confirmations"].as_u64().unwrap_or(0) as u32,
        })
    }

    fn host_channel_key(&self) -> Result<Option<ChannelKey>> {
        let sk = random_secret();
        let pk = secp256k1::PublicKey::from_secret_key(&Secp256k1::new(), &sk);
        Ok(Some(ChannelKey { public: hex::encode(pk.serialize()), secret: hex::encode(sk.secret_bytes()) }))
    }

    async fn channel_prepare(&self, params: &ChannelParams) -> Result<ChannelDraft> {
        self.check_chain().await?;
        let host_hex = params.payee_key.as_deref().ok_or_else(|| anyhow!("the host must supply payee_key"))?;
        let host: PublicKey = host_hex.parse().context("payee_key is not a public key")?;
        self.program_of(&params.payee)?;
        self.program_of(&params.refund_to)?;
        let deposit = sats(params.deposit)?;
        ensure!(deposit >= DUST, "deposit {deposit} is below the minimum payment {DUST}");
        ensure!(params.expiry > 0 && params.expiry <= u32::MAX as u64, "expiry must be a unix time");

        let sk = random_secret();
        let client = PublicKey::new(secp256k1::PublicKey::from_secret_key(&Secp256k1::new(), &sk));
        let script = channel_script(&host, &client, params.expiry);
        let value = deposit + self.fee_reserve;
        let address = self.encode(&script.wscript_hash().to_byte_array())?;
        let state = json!({
            "kind": "utxo-channel",
            "secret": hex::encode(sk.secret_bytes()),
            "host_pk": hex::encode(host.to_bytes()),
            "client_pk": hex::encode(client.to_bytes()),
            "payee": params.payee,
            "refund_to": params.refund_to,
            "expiry": params.expiry,
            "fee": self.fee_reserve,
            "value": value,
            "address": address,
        });
        let funding = vec![PayStep {
            description: format!("fund the {} payment channel", self.asset.symbol),
            to: address.clone(),
            amount: Amount(value as u128),
            data: None,
            uri: Some(self.bip21(&address, value)),
        }];
        Ok(ChannelDraft { state, funding })
    }

    async fn channel_opened(&self, state: &Value, funding_txid: &str) -> Result<ChannelRef> {
        self.check_chain().await?;
        let s = |k: &str| state[k].as_str().ok_or_else(|| anyhow!("channel state is missing {k}"));
        let u = |k: &str| state[k].as_u64().ok_or_else(|| anyhow!("channel state is missing {k}"));
        let txid: Txid = funding_txid.parse().context("funding txid")?;
        let mut c = Chan {
            txid,
            vout: 0,
            value: u("value")?,
            host: s("host_pk")?.parse()?,
            client: s("client_pk")?.parse()?,
            expiry: u("expiry")?,
            payee: s("payee")?.to_string(),
            refund_to: s("refund_to")?.to_string(),
            fee: u("fee")?,
        };
        let t = self.rpc.call("getrawtransaction", json!([funding_txid, true])).await?;
        let spk_hex = hex::encode(c.funding_spk().as_bytes());
        let found = t["vout"]
            .as_array()
            .and_then(|a| {
                a.iter().find(|o| {
                    o["scriptPubKey"]["hex"].as_str() == Some(spk_hex.as_str())
                        && btc_to_sat(&o["value"]).ok() == Some(c.value)
                })
            })
            .ok_or_else(|| anyhow!("the funding transaction does not pay this channel {} sat", c.value))?;
        c.vout = found["n"].as_u64().context("vout index")? as u32;
        Ok(Self::chan_ref(&c))
    }

    async fn channel_status(&self, ch: &ChannelRef) -> Result<ChannelStatus> {
        self.check_chain().await?;
        let c = self.parse_chan(ch)?;
        ensure!(c.value > c.fee, "channel value {} does not cover its fee", c.value);
        let spk_hex = hex::encode(c.funding_spk().as_bytes());
        let out = self.rpc.call("gettxout", json!([c.txid.to_string(), c.vout, true])).await?;
        let (closed, confirmations) = if !out.is_null() {
            ensure!(
                out["scriptPubKey"]["hex"].as_str() == Some(spk_hex.as_str()) && btc_to_sat(&out["value"])? == c.value,
                "outpoint does not pay this channel script and value"
            );
            (false, out["confirmations"].as_u64().unwrap_or(0))
        } else {
            let t = self
                .rpc
                .call("getrawtransaction", json!([c.txid.to_string(), true]))
                .await
                .context("funding transaction not found (txindex=1 is needed to read spent channels)")?;
            find_output(&t, c.vout, &spk_hex, c.value)?;
            (true, t["confirmations"].as_u64().unwrap_or(0))
        };
        Ok(ChannelStatus {
            id: format!("utxo:{}:{}", c.txid, c.vout),
            payee: c.payee.clone(),
            payee_key: Some(hex::encode(c.host.to_bytes())),
            deposit: Amount(c.deposit()? as u128),
            expiry: c.expiry,
            confirmations: confirmations as u32,
            closed,
        })
    }

    fn channel_sign(&self, state: &Value, ch: &ChannelRef, cumulative: Amount) -> Result<Voucher> {
        self.ensure_verified()?;
        let c = self.parse_chan(ch)?;
        let cum = sats(cumulative)?;
        let sk =
            SecretKey::from_slice(&hex::decode(state["secret"].as_str().context("state has no session secret")?)?)?;
        let tx = self.payout_tx(&c, cum)?;
        let digest = sighash_wsh(&tx, &c.script(), c.value)?;
        Ok(Voucher { cumulative, signature: hex::encode(sign(&sk, digest)), data: Value::Null })
    }

    fn channel_check(&self, ch: &ChannelRef, v: &Voucher) -> Result<()> {
        self.ensure_verified()?;
        let c = self.parse_chan(ch)?;
        let cum = sats(v.cumulative)?;
        let tx = self.payout_tx(&c, cum)?;
        let digest = sighash_wsh(&tx, &c.script(), c.value)?;
        verify(&c.client, digest, &hex::decode(&v.signature).context("signature is not hex")?)
    }

    async fn channel_settle(
        &self,
        ch: &ChannelRef,
        v: &Voucher,
        host_key: Option<&str>,
        _wallet: Option<&str>,
    ) -> Result<Submission> {
        self.check_chain().await?;
        let c = self.parse_chan(ch)?;
        ensure!(!self.channel_status(ch).await?.closed, "channel is already closed");
        self.channel_check(ch, v)?;
        let hk = host_key.ok_or_else(|| anyhow!("settlement needs the host's channel secret"))?;
        let hsk = SecretKey::from_slice(&hex::decode(hk).context("host key is not hex")?)?;
        ensure!(
            secp256k1::PublicKey::from_secret_key(&Secp256k1::new(), &hsk) == c.host.inner,
            "host key does not match the channel's host_pk"
        );
        let mut tx = self.payout_tx(&c, sats(v.cumulative)?)?;
        let script = c.script();
        let digest = sighash_wsh(&tx, &script, c.value)?;
        let host_sig = sign(&hsk, digest);
        let client_sig = hex::decode(&v.signature)?;
        tx.input[0].witness = Witness::from_slice(&[client_sig, host_sig, vec![1u8], script.as_bytes().to_vec()]);
        Ok(Submission::Sent(self.broadcast(&tx).await?))
    }

    async fn channel_refund(&self, state: &Value, ch: &ChannelRef, _wallet: Option<&str>) -> Result<Submission> {
        self.check_chain().await?;
        let c = self.parse_chan(ch)?;
        ensure!(!self.channel_status(ch).await?.closed, "channel is already closed");
        let info = self.rpc.call("getblockchaininfo", json!([])).await?;
        let mtp = info["mediantime"].as_u64().context("node did not report mediantime")?;
        ensure!(mtp > c.expiry, "channel expires at {} and chain time is {mtp}: refund is not allowed yet", c.expiry);
        let sk =
            SecretKey::from_slice(&hex::decode(state["secret"].as_str().context("state has no session secret")?)?)?;
        ensure!(
            secp256k1::PublicKey::from_secret_key(&Secp256k1::new(), &sk) == c.client.inner,
            "session key does not match the channel's client_pk"
        );
        let mut tx = self.refund_tx(&c)?;
        let script = c.script();
        let digest = sighash_wsh(&tx, &script, c.value)?;
        let sig = sign(&sk, digest);
        tx.input[0].witness = Witness::from_slice(&[sig, Vec::new(), script.as_bytes().to_vec()]);
        Ok(Submission::Sent(self.broadcast(&tx).await?))
    }
}
