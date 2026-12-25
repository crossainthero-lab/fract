//! The payment adapter contract. One adapter instance serves one asset on one
//! network. Read the adapter section of docs/payments.md before writing one.
//!
//! Rules every adapter keeps:
//! * FRACT never holds funds. Money moves from the client's wallet to the host's
//!   own address, or into a contract/script only those two can spend from.
//! * Long-lived private keys stay in the user's wallet. The only keys FRACT
//!   creates are single-channel session keys that can spend nothing but that
//!   channel's deposit.
//! * Verification reads the chain. Nothing a peer says is trusted.

pub mod conformance;
pub mod keystore;
pub mod mock;

pub use fract_core::money::{Amount, Asset};
pub use fract_core::proto::{ChannelRef, PaymentProof, SettlementMode, Voucher};

use anyhow::{bail, Result};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

/// Settings for one adapter instance, as written in the user's config.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AdapterConfig {
    /// `BTC`, `ETH`, `USDC`, `SOL`, `LTC`, `XMR`, `MOCK`.
    pub symbol: String,
    /// `regtest`, `signet`, `anvil`, `sepolia`, `localnet`, `devnet`, `stagenet`, ...
    pub network: String,
    #[serde(default)]
    pub rpc_url: String,
    /// Adapter-specific keys (contract address, token address, RPC credentials).
    #[serde(default)]
    pub options: BTreeMap<String, String>,
    /// Must be set to use a network carrying real money.
    #[serde(default)]
    pub allow_mainnet: bool,
}

impl AdapterConfig {
    pub fn opt(&self, key: &str) -> Option<&str> {
        self.options.get(key).map(String::as_str)
    }

    /// Every adapter constructor calls this first.
    pub fn guard_mainnet(&self) -> Result<()> {
        let n = self.network.to_ascii_lowercase();
        if (n == "mainnet" || n == "mainnet-beta" || n == "bitcoin") && !self.allow_mainnet {
            bail!("{} {}: mainnet is disabled; set allow_mainnet = true to move real money", self.symbol, n);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RefundSupport {
    /// The client can recover unspent funds after expiry without the host.
    AfterExpiry,
    /// Only if the host chooses to send money back.
    HostDiscretion,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Capabilities {
    pub adapter: String,
    pub asset: Asset,
    pub modes: Vec<SettlementMode>,
    pub refunds: RefundSupport,
    /// "smart contract", "script", or "none".
    pub escrow: String,
    pub block_time_secs: u64,
    pub default_confirmations: u32,
    /// Plain-language finality statement shown to users.
    pub finality: String,
    /// Smallest amount a voucher or payment can carry (dust limit).
    pub min_payment: Amount,
}

/// Estimated chain fees, in `fee_asset` units (which is ETH for USDC, for instance).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FeeEstimate {
    pub fee_asset: Asset,
    pub open: Amount,
    pub settle: Amount,
    pub refund: Amount,
    pub transfer: Amount,
    pub note: String,
}

/// One action for a wallet: send value, and/or call with data. An external
/// wallet can carry it out by hand; `execute` does it with a local key.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PayStep {
    pub description: String,
    /// Destination address (or contract).
    pub to: String,
    /// Native/token units of this adapter's asset. Zero for pure contract calls.
    pub amount: Amount,
    /// Calldata (`0x…`), memo or reference, meaning defined by the adapter.
    #[serde(default)]
    pub data: Option<String>,
    /// A payment URI (BIP-21, EIP-681, Solana Pay) when the chain has one.
    #[serde(default)]
    pub uri: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ChannelKey {
    pub public: String,
    pub secret: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChannelParams {
    /// Host's receiving address.
    pub payee: String,
    /// Host's channel public key, for adapters whose `host_channel_key` returns one.
    pub payee_key: Option<String>,
    /// Spendable by vouchers. Adapters add any fee reserve on top themselves.
    pub deposit: Amount,
    /// Unix time after which the client can reclaim what was not settled.
    pub expiry: u64,
    /// Client's address for refunds.
    pub refund_to: String,
}

#[derive(Debug, Clone)]
pub struct ChannelDraft {
    /// Client-private state including the session key. Persist before funding:
    /// losing it can strand the deposit.
    pub state: Value,
    pub funding: Vec<PayStep>,
}

#[derive(Debug, Clone)]
pub struct ChannelStatus {
    /// Unique per channel; used to stop one channel paying for two jobs.
    pub id: String,
    pub payee: String,
    pub payee_key: Option<String>,
    pub deposit: Amount,
    pub expiry: u64,
    pub confirmations: u32,
    pub closed: bool,
}

#[derive(Debug, Clone)]
pub struct Confirmation {
    /// Amount that actually reached the payee in this transaction.
    pub amount: Amount,
    pub confirmations: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Submission {
    Sent(String),
    /// No key available to send it: the user runs these steps in their wallet.
    Manual(Vec<PayStep>),
}

#[async_trait]
pub trait PaymentAdapter: Send + Sync {
    fn asset(&self) -> &Asset;
    fn capabilities(&self) -> Capabilities;
    async fn fees(&self) -> Result<FeeEstimate>;
    fn validate_address(&self, address: &str) -> Result<()>;
    /// Whether two spellings name the same account.
    fn same_address(&self, a: &str, b: &str) -> bool {
        a == b
    }
    /// Address controlled by a local-signing secret.
    fn address_of(&self, secret: &str) -> Result<String>;
    async fn balance(&self, address: &str) -> Result<Amount>;
    /// Carry out one step with a local secret; returns the transaction id.
    async fn execute(&self, secret: &str, step: &PayStep) -> Result<String>;
    /// Confirmations of a transaction; error if it failed, 0 if still pending.
    async fn confirmations(&self, txid: &str) -> Result<u32>;

    // ---- push payments ----

    fn prepaid_steps(&self, payee: &str, amount: Amount, reference: &str) -> Result<Vec<PayStep>>;

    /// Check on chain that `proof` pays `payee` and carries `reference`. Returns
    /// what was actually received; the caller compares it with what is owed and
    /// refuses transaction ids it has already counted.
    async fn verify_prepaid(&self, proof: &PaymentProof, payee: &str, reference: &str) -> Result<Confirmation>;

    /// Build the proof for a payment this side just made. Chains whose
    /// transactions are publicly readable need only the txid.
    async fn prove_payment(&self, txid: &str, _payee: &str, _reference: &str) -> Result<PaymentProof> {
        Ok(PaymentProof { txid: txid.to_string(), data: Value::Null })
    }

    // ---- channels (optional) ----

    /// Host: a fresh key for one channel, if the channel type needs one.
    fn host_channel_key(&self) -> Result<Option<ChannelKey>> {
        Ok(None)
    }
    /// Client: create the session key and the funding steps.
    async fn channel_prepare(&self, _params: &ChannelParams) -> Result<ChannelDraft> {
        bail!("{} does not support payment channels", self.asset())
    }
    /// Client: after the funding transaction is broadcast, describe the channel.
    /// For multi-step funding, `funding_txid` is the last step's transaction.
    async fn channel_opened(&self, _state: &Value, _funding_txid: &str) -> Result<ChannelRef> {
        bail!("{} does not support payment channels", self.asset())
    }
    /// Host: read the channel from the chain.
    async fn channel_status(&self, _channel: &ChannelRef) -> Result<ChannelStatus> {
        bail!("{} does not support payment channels", self.asset())
    }
    /// Client: sign a new running total.
    fn channel_sign(&self, _state: &Value, _channel: &ChannelRef, _cumulative: Amount) -> Result<Voucher> {
        bail!("{} does not support payment channels", self.asset())
    }
    /// Host: verify a voucher offline against a channel already checked with
    /// `channel_status`. Must reject totals above the deposit.
    fn channel_check(&self, _channel: &ChannelRef, _voucher: &Voucher) -> Result<()> {
        bail!("{} does not support payment channels", self.asset())
    }
    /// Host: take the voucher's amount on chain. The rest goes back to the client
    /// where the chain allows.
    async fn channel_settle(
        &self,
        _channel: &ChannelRef,
        _voucher: &Voucher,
        _host_key: Option<&str>,
        _wallet: Option<&str>,
    ) -> Result<Submission> {
        bail!("{} does not support payment channels", self.asset())
    }
    /// Client: reclaim the deposit after expiry.
    async fn channel_refund(&self, _state: &Value, _channel: &ChannelRef, _wallet: Option<&str>) -> Result<Submission> {
        bail!("{} does not support payment channels", self.asset())
    }
}

pub fn random_hex(bytes: usize) -> String {
    use rand::RngCore;
    let mut b = vec![0u8; bytes];
    rand::rngs::OsRng.fill_bytes(&mut b);
    hex::encode(b)
}

/// Poll until `txid` has at least `want` confirmations.
pub async fn wait_confirmations(
    a: &dyn PaymentAdapter,
    txid: &str,
    want: u32,
    timeout: std::time::Duration,
) -> Result<u32> {
    let start = std::time::Instant::now();
    loop {
        // A transaction the node has not indexed yet reads as an error for a moment.
        let got = a.confirmations(txid).await;
        if let Ok(n) = got {
            if n >= want {
                return Ok(n);
            }
        }
        if start.elapsed() > timeout {
            match got {
                Ok(n) => bail!("timed out with {n}/{want} confirmations for {txid}"),
                Err(e) => return Err(e.context(format!("timed out waiting for {txid}"))),
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    }
}
