//! Solana adapter for native SOL, prepaid payments only.
//!
//! No solana-sdk: the legacy transaction is serialised here, signed with
//! ed25519-dalek and sent over JSON-RPC. Verification reads the chain
//! (`getTransaction`, jsonParsed) and never infers an amount from balance changes.

use anyhow::{anyhow, bail, ensure, Context, Result};
use async_trait::async_trait;
use base64::Engine as _;
use ed25519_dalek::{Signer, SigningKey};
use fract_pay::{
    AdapterConfig, Amount, Asset, Capabilities, Confirmation, FeeEstimate, PayStep, PaymentAdapter, PaymentProof,
    RefundSupport, SettlementMode,
};
use serde_json::{json, Value};
use std::time::Duration;
use tokio::sync::OnceCell;

/// SPL Memo program.
pub const MEMO_PROGRAM: &str = "MemoSq4gqABAXKb96qnH8TysNcWxMyWCqXgDLGmfcHr";
const SYSTEM_PROGRAM_ID: &str = "11111111111111111111111111111111";
/// Rent-exempt minimum of a zero-data account: the smallest transfer that can create a new destination.
pub const RENT_EXEMPT_MINIMUM: u64 = 890_880;
/// One signature per transfer at 5000 lamports; no priority fee is added.
pub const LAMPORTS_PER_SIGNATURE: u64 = 5_000;
pub const SOL_DECIMALS: u8 = 9;
/// Genesis hashes of the public clusters, used to catch a mislabelled endpoint.
pub const MAINNET_GENESIS: &str = "5eykt4UsFv8P8NJdTREpY1vzqKqZKvdpKuc147dw2N9d";
pub const DEVNET_GENESIS: &str = "EtWTRABZaYq6iMfeYKouRu166VU2xqa1wcaWoxPkrZBG";
pub const TESTNET_GENESIS: &str = "4uhcVJyU9pJkvQyS88uRDiswHXSCkY3zQawwpjk2NsNY";

pub struct SolanaAdapter {
    asset: Asset,
    network: String,
    allow_mainnet: bool,
    url: String,
    http: reqwest::Client,
    /// Set once the endpoint's genesis hash has matched the network label.
    chain_ok: OnceCell<()>,
}

/// Build the adapter. Refuses mainnet unless `allow_mainnet` is set, and
/// checks the endpoint's genesis hash against the network label before any
/// chain call succeeds.
pub fn new(cfg: &AdapterConfig) -> Result<SolanaAdapter> {
    cfg.guard_mainnet()?;
    let symbol = if cfg.symbol.is_empty() { "SOL" } else { cfg.symbol.as_str() };
    ensure!(symbol.eq_ignore_ascii_case("SOL"), "the solana adapter serves SOL, not {symbol}");
    ensure!(!cfg.network.is_empty(), "solana adapter needs a network label (devnet, localnet, ...)");
    ensure!(
        cfg.rpc_url.starts_with("http://") || cfg.rpc_url.starts_with("https://"),
        "solana rpc_url must be an http(s) URL"
    );
    let http = reqwest::Client::builder().timeout(Duration::from_secs(30)).build()?;
    Ok(SolanaAdapter {
        asset: Asset::new("SOL", &cfg.network, SOL_DECIMALS),
        network: cfg.network.to_ascii_lowercase(),
        allow_mainnet: cfg.allow_mainnet,
        url: cfg.rpc_url.clone(),
        http,
        chain_ok: OnceCell::new(),
    })
}

/// Decode a base58 string to 32 bytes (public key or hash).
pub fn decode_key(s: &str) -> Result<[u8; 32]> {
    let bytes = bs58::decode(s).into_vec().with_context(|| format!("{s:?} is not base58"))?;
    <[u8; 32]>::try_from(bytes).map_err(|b| anyhow!("{s:?} decodes to {} bytes, not 32", b.len()))
}

/// Solana compact-u16 length prefix.
fn push_compact_u16(out: &mut Vec<u8>, mut v: usize) {
    loop {
        let mut byte = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            out.push(byte);
            return;
        }
        byte |= 0x80;
        out.push(byte);
    }
}

/// Legacy message with one signer (the payer): a System Program transfer to
/// `payee`, then an optional SPL Memo carrying `memo`.
pub fn transfer_message(
    payer: &[u8; 32],
    payee: &[u8; 32],
    lamports: u64,
    memo: Option<&[u8]>,
    blockhash: &[u8; 32],
) -> Result<Vec<u8>> {
    ensure!(payer != payee, "payer and payee must differ");
    ensure!(lamports > 0, "a transfer must carry at least one lamport");
    let system = [0u8; 32];
    let mut keys: Vec<[u8; 32]> = vec![*payer, *payee, system];
    if memo.is_some() {
        keys.push(decode_key(MEMO_PROGRAM)?);
    }
    // Header: one required signature, no read-only signers, and the trailing
    // read-only unsigned accounts (system program, plus the memo program if used).
    let readonly_unsigned = if memo.is_some() { 2u8 } else { 1u8 };
    let mut m = vec![1u8, 0, readonly_unsigned];
    push_compact_u16(&mut m, keys.len());
    for k in &keys {
        m.extend_from_slice(k);
    }
    m.extend_from_slice(blockhash);
    push_compact_u16(&mut m, if memo.is_some() { 2 } else { 1 });

    // System transfer: index 2 is the program; accounts [payer, payee]; data = u32 LE 2 ++ u64 LE lamports.
    m.push(2);
    push_compact_u16(&mut m, 2);
    m.extend_from_slice(&[0, 1]);
    let mut data = Vec::with_capacity(12);
    data.extend_from_slice(&2u32.to_le_bytes());
    data.extend_from_slice(&lamports.to_le_bytes());
    push_compact_u16(&mut m, data.len());
    m.extend_from_slice(&data);

    // Memo: index 3 is the program, no accounts, data = the reference bytes.
    if let Some(memo) = memo {
        m.push(3);
        push_compact_u16(&mut m, 0);
        push_compact_u16(&mut m, memo.len());
        m.extend_from_slice(memo);
    }
    Ok(m)
}

/// Serialised legacy transaction: one signature over `message`.
pub fn sign_transaction(key: &SigningKey, message: &[u8]) -> Vec<u8> {
    let sig = key.sign(message).to_bytes();
    let mut tx = Vec::with_capacity(1 + 64 + message.len());
    push_compact_u16(&mut tx, 1);
    tx.extend_from_slice(&sig);
    tx.extend_from_slice(message);
    tx
}

/// Accepts the Solana CLI keypair file (a JSON array of 64 bytes) or base58 of the same 64 bytes.
fn parse_keypair(secret: &str) -> Result<SigningKey> {
    let s = secret.trim();
    let bytes: Vec<u8> = if s.starts_with('[') {
        serde_json::from_str(s).context("keypair JSON must be an array of 64 bytes")?
    } else {
        bs58::decode(s).into_vec().context("secret is neither a JSON byte array nor base58")?
    };
    ensure!(bytes.len() == 64, "a Solana keypair is 64 bytes, got {}", bytes.len());
    let seed: [u8; 32] = bytes[..32].try_into()?;
    let key = SigningKey::from_bytes(&seed);
    ensure!(key.verifying_key().to_bytes().as_slice() == &bytes[32..], "keypair public half does not match its seed");
    Ok(key)
}

impl SolanaAdapter {
    async fn rpc(&self, method: &str, params: Value) -> Result<Value> {
        let body = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
        let resp =
            self.http.post(&self.url).json(&body).send().await.with_context(|| format!("{method}: request failed"))?;
        let status = resp.status();
        let v: Value = resp.json().await.with_context(|| format!("{method}: HTTP {status}, body is not JSON"))?;
        if let Some(e) = v.get("error") {
            bail!("{method}: RPC error {e}");
        }
        ensure!(status.is_success(), "{method}: HTTP {status}");
        v.get("result").cloned().ok_or_else(|| anyhow!("{method}: response has no result"))
    }

    /// Run once per adapter: the endpoint must be the cluster its label names.
    async fn chain_check(&self) -> Result<()> {
        self.chain_ok.get_or_try_init(|| async { self.verify_genesis().await }).await.map(drop)
    }

    async fn verify_genesis(&self) -> Result<()> {
        let got = self
            .rpc("getGenesisHash", json!([]))
            .await?
            .as_str()
            .context("getGenesisHash returned no string")?
            .to_string();
        if got == MAINNET_GENESIS {
            ensure!(
                self.allow_mainnet && matches!(self.network.as_str(), "mainnet" | "mainnet-beta"),
                "endpoint is Solana mainnet but the network label is {:?}; mainnet needs allow_mainnet and a mainnet label",
                self.network
            );
        }
        let ok = match self.network.as_str() {
            "mainnet" | "mainnet-beta" => got == MAINNET_GENESIS,
            "devnet" => got == DEVNET_GENESIS,
            "testnet" => got == TESTNET_GENESIS,
            // Local clusters have their own random genesis; they must not be a public one.
            _ => ![MAINNET_GENESIS, DEVNET_GENESIS, TESTNET_GENESIS].contains(&got.as_str()),
        };
        ensure!(ok, "endpoint genesis {got} does not match network label {:?}", self.network);
        Ok(())
    }

    async fn recent_blockhash(&self) -> Result<[u8; 32]> {
        let v = self.rpc("getLatestBlockhash", json!([{"commitment": "confirmed"}])).await?;
        decode_key(v["value"]["blockhash"].as_str().context("getLatestBlockhash returned no blockhash")?)
    }

    async fn signature_status(&self, sig: &str) -> Result<Option<Value>> {
        let v = self.rpc("getSignatureStatuses", json!([[sig], {"searchTransactionHistory": true}])).await?;
        let st = v["value"][0].clone();
        Ok(if st.is_null() { None } else { Some(st) })
    }

    /// 0 while pending; an error if the transaction failed.
    async fn count_confirmations(&self, txid: &str) -> Result<u32> {
        let Some(st) = self.signature_status(txid).await? else {
            return Ok(0);
        };
        ensure!(st["err"].is_null(), "transaction {txid} failed on chain: {}", st["err"]);
        let n = st["confirmations"].as_u64();
        let c = match st["confirmationStatus"].as_str() {
            Some("finalized") => n.unwrap_or(0).max(32),
            Some("confirmed") => n.unwrap_or(1).max(1),
            _ => 0,
        };
        Ok(u32::try_from(c).unwrap_or(u32::MAX))
    }
}

#[async_trait]
impl PaymentAdapter for SolanaAdapter {
    fn asset(&self) -> &Asset {
        &self.asset
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            adapter: "solana".into(),
            asset: self.asset.clone(),
            modes: vec![SettlementMode::Prepaid],
            refunds: RefundSupport::HostDiscretion,
            escrow: "none".into(),
            block_time_secs: 1,
            default_confirmations: 1,
            finality: "one confirmation is a confirmed block (about a second); 32 is finalized (about 13 seconds)"
                .into(),
            min_payment: Amount(RENT_EXEMPT_MINIMUM as u128),
        }
    }

    async fn fees(&self) -> Result<FeeEstimate> {
        self.chain_check().await?;
        Ok(FeeEstimate {
            fee_asset: self.asset.clone(),
            open: Amount::ZERO,
            settle: Amount::ZERO,
            refund: Amount::ZERO,
            transfer: Amount(LAMPORTS_PER_SIGNATURE as u128),
            note: "one signature per transfer; no priority fee".into(),
        })
    }

    fn validate_address(&self, address: &str) -> Result<()> {
        decode_key(address).map(drop)
    }

    fn address_of(&self, secret: &str) -> Result<String> {
        Ok(bs58::encode(parse_keypair(secret)?.verifying_key().to_bytes()).into_string())
    }

    async fn balance(&self, address: &str) -> Result<Amount> {
        self.chain_check().await?;
        self.validate_address(address)?;
        let v = self.rpc("getBalance", json!([address, {"commitment": "confirmed"}])).await?;
        Ok(Amount(v["value"].as_u64().context("getBalance returned no value")? as u128))
    }

    async fn execute(&self, secret: &str, step: &PayStep) -> Result<String> {
        self.chain_check().await?;
        let key = parse_keypair(secret)?;
        let payer = key.verifying_key().to_bytes();
        let payee = decode_key(&step.to)?;
        let lamports = u64::try_from(step.amount.0).context("amount exceeds u64 lamports")?;
        let blockhash = self.recent_blockhash().await?;
        let message = transfer_message(&payer, &payee, lamports, step.data.as_deref().map(str::as_bytes), &blockhash)?;
        let tx = base64::engine::general_purpose::STANDARD.encode(sign_transaction(&key, &message));
        let sig = self
            .rpc("sendTransaction", json!([tx, {"encoding": "base64", "preflightCommitment": "confirmed"}]))
            .await?;
        sig.as_str().map(str::to_string).context("sendTransaction returned no signature")
    }

    async fn confirmations(&self, txid: &str) -> Result<u32> {
        self.chain_check().await?;
        self.count_confirmations(txid).await
    }

    fn prepaid_steps(&self, payee: &str, amount: Amount, reference: &str) -> Result<Vec<PayStep>> {
        self.validate_address(payee)?;
        ensure!(amount.0 > 0, "amount must be positive");
        u64::try_from(amount.0).context("amount exceeds u64 lamports")?;
        ensure!(
            !reference.is_empty() && reference.len() <= 64 && reference.bytes().all(|b| b.is_ascii_alphanumeric()),
            "reference must be 1 to 64 ASCII letters or digits"
        );
        Ok(vec![PayStep {
            description: format!("Send {} to the host", self.asset.fmt_amount(amount)),
            to: payee.into(),
            amount,
            data: Some(reference.into()),
            uri: Some(format!("solana:{payee}?amount={}&memo={reference}", amount.display(SOL_DECIMALS))),
        }])
    }

    async fn verify_prepaid(&self, proof: &PaymentProof, payee: &str, reference: &str) -> Result<Confirmation> {
        self.chain_check().await?;
        self.validate_address(payee)?;
        let txid = &proof.txid;
        let tx = self
            .rpc(
                "getTransaction",
                json!([txid, {"encoding": "jsonParsed", "maxSupportedTransactionVersion": 0, "commitment": "confirmed"}]),
            )
            .await?;
        ensure!(!tx.is_null(), "transaction {txid} is not found at confirmed commitment");
        ensure!(tx["meta"]["err"].is_null(), "transaction {txid} failed: {}", tx["meta"]["err"]);
        let ixs = tx["transaction"]["message"]["instructions"].as_array().context("transaction has no instructions")?;

        let mut received: u128 = 0;
        let mut memo_matches = false;
        for ix in ixs {
            let program = ix["programId"].as_str().unwrap_or("");
            if program == SYSTEM_PROGRAM_ID && ix["parsed"]["type"].as_str() == Some("transfer") {
                let info = &ix["parsed"]["info"];
                if info["destination"].as_str() == Some(payee) {
                    received += u128::from(info["lamports"].as_u64().context("transfer has no lamports")?);
                }
            }
            if program == MEMO_PROGRAM && ix["parsed"].as_str() == Some(reference) {
                memo_matches = true;
            }
        }
        ensure!(received > 0, "transaction {txid} has no system transfer to {payee}");
        ensure!(memo_matches, "transaction {txid} has no memo equal to the reference");
        let confirmations = self.count_confirmations(txid).await?;
        Ok(Confirmation { amount: Amount(received), confirmations })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signature, Verifier};

    fn cfg(network: &str) -> AdapterConfig {
        AdapterConfig {
            symbol: "SOL".into(),
            network: network.into(),
            rpc_url: "http://127.0.0.1:8899".into(),
            ..Default::default()
        }
    }

    #[test]
    fn compact_u16_encoding() {
        let enc = |v: usize| {
            let mut o = Vec::new();
            push_compact_u16(&mut o, v);
            o
        };
        assert_eq!(enc(0), vec![0x00]);
        assert_eq!(enc(127), vec![0x7f]);
        assert_eq!(enc(128), vec![0x80, 0x01]);
        assert_eq!(enc(300), vec![0xac, 0x02]);
        assert_eq!(enc(16384), vec![0x80, 0x80, 0x01]);
    }

    /// Hand-assembled expected bytes for payer=[1;32], payee=[2;32],
    /// 1_000_000 lamports, blockhash=[3;32], memo "ab".
    #[test]
    fn transfer_message_matches_hand_checked_layout() {
        let payer = [1u8; 32];
        let payee = [2u8; 32];
        let memo_key = decode_key(MEMO_PROGRAM).unwrap();
        let mut expected = vec![0x01, 0x00, 0x02, 0x04];
        expected.extend_from_slice(&payer);
        expected.extend_from_slice(&payee);
        expected.extend_from_slice(&[0u8; 32]);
        expected.extend_from_slice(&memo_key);
        expected.extend_from_slice(&[3u8; 32]); // recent blockhash
        expected.push(0x02); // two instructions
                             // System transfer: program 2, accounts [0, 1], 12 data bytes.
        expected.extend_from_slice(&[0x02, 0x02, 0x00, 0x01, 0x0c]);
        expected.extend_from_slice(&[0x02, 0x00, 0x00, 0x00]); // u32 LE 2
        expected.extend_from_slice(&[0x40, 0x42, 0x0f, 0x00, 0x00, 0x00, 0x00, 0x00]); // u64 LE 1_000_000
                                                                                       // Memo: program 3, no accounts, data "ab".
        expected.extend_from_slice(&[0x03, 0x00, 0x02, 0x61, 0x62]);

        let got = transfer_message(&payer, &payee, 1_000_000, Some(b"ab"), &[3u8; 32]).unwrap();
        assert_eq!(got, expected);
        assert_eq!(got.len(), 187);
    }

    #[test]
    fn signed_transaction_verifies() {
        let key = SigningKey::from_bytes(&[7u8; 32]);
        let payer = key.verifying_key().to_bytes();
        let msg = transfer_message(&payer, &[9u8; 32], 5, None, &[4u8; 32]).unwrap();
        let tx = sign_transaction(&key, &msg);
        assert_eq!(tx[0], 1, "one signature");
        assert_eq!(&tx[65..], msg.as_slice());
        let sig = Signature::from_slice(&tx[1..65]).unwrap();
        key.verifying_key().verify(&msg, &sig).expect("signature verifies");
    }

    #[test]
    fn keypair_forms_agree_and_bad_input_is_rejected() {
        let key = SigningKey::from_bytes(&[5u8; 32]);
        let mut full = [0u8; 64];
        full[..32].copy_from_slice(&[5u8; 32]);
        full[32..].copy_from_slice(&key.verifying_key().to_bytes());
        let json_form = serde_json::to_string(&full.to_vec()).unwrap();
        let b58_form = bs58::encode(full).into_string();
        let a = new(&cfg("devnet")).unwrap();
        assert_eq!(a.address_of(&json_form).unwrap(), a.address_of(&b58_form).unwrap());
        assert_eq!(a.address_of(&b58_form).unwrap(), bs58::encode(key.verifying_key().to_bytes()).into_string());
        assert!(a.address_of("[1,2,3]").is_err());
        assert!(a.address_of("not base58 0OIl").is_err());
        let mut wrong = full;
        wrong[40] ^= 1;
        assert!(a.address_of(&bs58::encode(wrong).into_string()).is_err(), "mismatched public half accepted");
    }

    #[test]
    fn mainnet_and_wrong_asset_are_refused() {
        assert!(new(&cfg("mainnet-beta")).is_err());
        assert!(new(&cfg("mainnet")).is_err());
        let mut c = cfg("devnet");
        c.symbol = "ETH".into();
        assert!(new(&c).is_err());
    }

    #[test]
    fn prepaid_step_carries_reference_and_uri() {
        let a = new(&cfg("devnet")).unwrap();
        let payee = bs58::encode([2u8; 32]).into_string();
        let steps = a.prepaid_steps(&payee, Amount(10_000_000), "abc123").unwrap();
        assert_eq!(steps[0].data.as_deref(), Some("abc123"));
        assert_eq!(steps[0].uri.as_deref(), Some(format!("solana:{payee}?amount=0.01&memo=abc123").as_str()));
        assert!(a.validate_address("not-an-address").is_err());
        assert_eq!(a.capabilities().min_payment, Amount(890_880));
        assert_eq!(a.capabilities().modes, vec![SettlementMode::Prepaid]);
    }
}
