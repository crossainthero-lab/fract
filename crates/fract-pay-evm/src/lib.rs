//! EVM payment adapter: ETH or one ERC-20 token, as prepaid transfers and as
//! payment channels through `FractChannel` (source in contracts/evm).
//!
//! Development networks only. The channel contract has not been audited.

pub mod rpc;

use alloy_consensus::{SignableTransaction, TxEip1559, TxEnvelope};
use alloy_eips::eip2718::Encodable2718;
use alloy_primitives::{keccak256, Address, Bytes, Signature, TxKind, B256, U256};
use alloy_signer::SignerSync;
use alloy_signer_local::PrivateKeySigner;
use alloy_sol_types::{sol, SolCall, SolEvent};
use anyhow::{anyhow, bail, ensure, Context, Result};
use async_trait::async_trait;
use fract_pay::{
    random_hex, AdapterConfig, Amount, Asset, Capabilities, ChannelDraft, ChannelParams, ChannelRef, ChannelStatus,
    Confirmation, FeeEstimate, PayStep, PaymentAdapter, PaymentProof, RefundSupport, SettlementMode, Submission,
    Voucher,
};
use rpc::{qty, Rpc};
use serde_json::{json, Value};
use std::str::FromStr;
use std::time::{Duration, Instant};

/// Creation bytecode of `contracts/evm/FractChannel.sol`, hex, no 0x.
const FRACT_CHANNEL_BIN: &str = include_str!("FractChannel.bin");
/// Creation bytecode of `contracts/evm/TestToken.sol` (constructor takes the supply), hex.
const TEST_TOKEN_BIN: &str = include_str!("TestToken.bin");
const HALF_N_HEX: &str = "7FFFFFFFFFFFFFFFFFFFFFFFFFFFFFFF5D576E7357A4501DDFE92F46681B20A0";

sol! {
    interface IFractChannel {
        event Opened(bytes32 indexed channelId, address indexed opener, address payee, address signer, address token, uint256 deposit, uint64 expiry, address refundTo);
        function open(bytes32 salt, address payee, address signer, address token, uint256 amount, uint64 expiry, address refundTo) external payable returns (bytes32 id);
        function redeem(bytes32 id, uint256 cumulative, bytes signature) external;
        function refund(bytes32 id) external;
        function getChannel(bytes32 id) external view returns (address payee, address signer, address refundTo, address token, uint256 deposit, uint256 paid, uint64 expiry, bool used, bool closed);
    }

    interface IERC20 {
        event Transfer(address indexed from, address indexed to, uint256 value);
        function transfer(address to, uint256 value) external returns (bool);
        function approve(address spender, uint256 value) external returns (bool);
        function balanceOf(address who) external view returns (uint256);
    }
}

/// Gas budgets used for fee estimates. Real costs vary; see `fees`.
const GAS_OPEN: u128 = 150_000;
const GAS_APPROVE: u128 = 50_000;
const GAS_REDEEM: u128 = 120_000;
const GAS_REFUND: u128 = 90_000;
const GAS_TRANSFER_ETH: u128 = 21_000;
const GAS_TRANSFER_TOKEN: u128 = 60_000;

pub struct EvmAdapter {
    asset: Asset,
    rpc: Rpc,
    chain_id: u64,
    /// `None` for ETH, otherwise the configured ERC-20.
    token: Option<Address>,
    /// Configured FractChannel address. `None` disables channels.
    contract: Option<Address>,
    confirmations: u32,
}

/// Chain id a configured network name must report.
fn expected_chain_id(network: &str) -> Result<u64> {
    Ok(match network.to_ascii_lowercase().as_str() {
        "anvil" => 31337,
        "sepolia" => 11155111,
        "holesky" => 17000,
        "mainnet" | "mainnet-beta" => 1,
        other => bail!("unknown EVM network {other:?}: use anvil, sepolia or holesky"),
    })
}

fn parse_addr(s: &str) -> Result<Address> {
    Address::from_str(s.trim()).with_context(|| format!("not an EVM address: {s:?}"))
}

fn json_addr(v: &Value) -> Result<Address> {
    parse_addr(v.as_str().context("expected an address string")?)
}

fn parse_b256(s: &str) -> Result<B256> {
    B256::from_str(s.trim()).with_context(|| format!("not a 32-byte hash: {s:?}"))
}

fn hex0x(b: impl AsRef<[u8]>) -> String {
    format!("0x{}", hex::encode(b))
}

fn unhex(s: &str) -> Result<Vec<u8>> {
    hex::decode(s.trim().strip_prefix("0x").unwrap_or(s.trim())).with_context(|| "bad hex data")
}

fn signer_from_secret(secret: &str) -> Result<PrivateKeySigner> {
    let b = unhex(secret)?;
    ensure!(b.len() == 32, "a secret key is 32 bytes");
    PrivateKeySigner::from_slice(&b).map_err(|e| anyhow!("invalid secret key: {e}"))
}

fn half_n() -> U256 {
    U256::from_str_radix(HALF_N_HEX, 16).expect("constant is valid hex")
}

/// Channel id as the contract derives it: keccak256(abi.encode(opener, salt)).
fn channel_id(opener: Address, salt: B256) -> B256 {
    let mut buf = [0u8; 64];
    buf[12..32].copy_from_slice(opener.as_slice());
    buf[32..].copy_from_slice(salt.as_slice());
    keccak256(buf)
}

/// EIP-712 digest of a voucher, matching FractChannel.voucherDigest.
fn voucher_digest(chain_id: u64, contract: Address, id: B256, cumulative: U256) -> B256 {
    let mut dom = Vec::with_capacity(160);
    dom.extend_from_slice(
        keccak256("EIP712Domain(string name,string version,uint256 chainId,address verifyingContract)").as_slice(),
    );
    dom.extend_from_slice(keccak256("FractChannel").as_slice());
    dom.extend_from_slice(keccak256("1").as_slice());
    dom.extend_from_slice(&U256::from(chain_id).to_be_bytes::<32>());
    dom.extend_from_slice(&[0u8; 12]);
    dom.extend_from_slice(contract.as_slice());
    let domain_separator = keccak256(&dom);

    let mut st = Vec::with_capacity(96);
    st.extend_from_slice(keccak256("Voucher(bytes32 channelId,uint256 cumulative)").as_slice());
    st.extend_from_slice(id.as_slice());
    st.extend_from_slice(&cumulative.to_be_bytes::<32>());
    let struct_hash = keccak256(&st);

    let mut msg = Vec::with_capacity(66);
    msg.extend_from_slice(&[0x19, 0x01]);
    msg.extend_from_slice(domain_separator.as_slice());
    msg.extend_from_slice(struct_hash.as_slice());
    keccak256(&msg)
}

/// A fresh random key, as (32 secret bytes, signer).
fn new_session_key() -> Result<(String, PrivateKeySigner)> {
    loop {
        let secret = random_hex(32);
        if let Ok(signer) = signer_from_secret(&secret) {
            return Ok((secret, signer));
        }
    }
}

fn receipt_ok(r: &Value) -> Result<bool> {
    Ok(qty(&r["status"])? == 1)
}

async fn chain_id(rpc: &Rpc) -> Result<u64> {
    u64::try_from(qty(&rpc.call("eth_chainId", json!([])).await?)?).context("chain id too large")
}

/// Sign and broadcast an EIP-1559 transaction. Returns the transaction hash.
async fn send_tx(
    rpc: &Rpc,
    chain_id: u64,
    signer: &PrivateKeySigner,
    to: Option<Address>,
    value: U256,
    input: Vec<u8>,
) -> Result<B256> {
    let from = signer.address();
    let nonce =
        u64::try_from(qty(&rpc.call("eth_getTransactionCount", json!([from.to_string(), "pending"])).await?)?)?;
    let gas_price = qty(&rpc.call("eth_gasPrice", json!([])).await?)?;
    let priority = rpc.call("eth_maxPriorityFeePerGas", json!([])).await.and_then(|v| qty(&v)).unwrap_or(1_000_000_000);
    let max_fee = gas_price.saturating_mul(2).max(priority);

    let mut est = json!({"from": from.to_string(), "value": format!("0x{value:x}"), "data": hex0x(&input)});
    if let Some(t) = to {
        est["to"] = json!(t.to_string());
    }
    let gas = qty(&rpc.call("eth_estimateGas", json!([est])).await?)?;

    let tx = TxEip1559 {
        chain_id,
        nonce,
        gas_limit: u64::try_from(gas + gas / 5)?,
        max_fee_per_gas: max_fee,
        max_priority_fee_per_gas: priority,
        to: to.map_or(TxKind::Create, TxKind::Call),
        value,
        access_list: Default::default(),
        input: Bytes::from(input),
    };
    let sig = signer.sign_hash_sync(&tx.signature_hash())?;
    let env: TxEnvelope = tx.into_signed(sig).into();
    let raw = env.encoded_2718();
    let id = rpc.call("eth_sendRawTransaction", json!([hex0x(&raw)])).await?;
    parse_b256(id.as_str().context("eth_sendRawTransaction returned no hash")?)
}

async fn wait_receipt(rpc: &Rpc, txid: B256, within: Duration) -> Result<Value> {
    let start = Instant::now();
    loop {
        let r = rpc.call("eth_getTransactionReceipt", json!([txid.to_string()])).await?;
        if !r.is_null() {
            return Ok(r);
        }
        ensure!(start.elapsed() < within, "transaction {txid} was not mined within {within:?}");
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
}

async fn deploy_raw(rpc_url: &str, secret: &str, code: Vec<u8>) -> Result<String> {
    let rpc = Rpc::new(rpc_url)?;
    let chain = chain_id(&rpc).await?;
    ensure!(chain != 1, "refusing to deploy to Ethereum mainnet (chain id 1)");
    let signer = signer_from_secret(secret)?;
    let txid = send_tx(&rpc, chain, &signer, None, U256::ZERO, code).await?;
    let r = wait_receipt(&rpc, txid, Duration::from_secs(120)).await?;
    ensure!(receipt_ok(&r)?, "deployment {txid} failed");
    Ok(r["contractAddress"].as_str().context("receipt has no contractAddress")?.to_string())
}

/// Deploy FractChannel. Refuses chain id 1. Returns the contract address.
pub async fn deploy_contract(rpc_url: &str, secret: &str) -> Result<String> {
    deploy_raw(rpc_url, secret, unhex(FRACT_CHANNEL_BIN)?).await
}

/// Deploy the development ERC-20 with `supply` base units, all sent to the deployer.
/// Refuses chain id 1. Returns the token address.
pub async fn deploy_test_token(rpc_url: &str, secret: &str, supply: u128) -> Result<String> {
    let mut code = unhex(TEST_TOKEN_BIN)?;
    code.extend_from_slice(&U256::from(supply).to_be_bytes::<32>());
    deploy_raw(rpc_url, secret, code).await
}

struct OnChain {
    payee: Address,
    signer: Address,
    deposit: Amount,
    expiry: u64,
    used: bool,
    closed: bool,
}

fn channel_id_of(ch: &ChannelRef) -> Result<B256> {
    parse_b256(ch.data["channel_id"].as_str().context("channel reference has no channel_id")?)
}

fn deposit_of(ch: &ChannelRef) -> Result<Amount> {
    let s = ch.data["deposit"].as_str().context("channel reference has no deposit")?;
    Ok(Amount(s.parse().context("bad deposit in channel reference")?))
}

fn session_signer(state: &Value) -> Result<PrivateKeySigner> {
    signer_from_secret(state["session_secret"].as_str().context("draft state has no session key")?)
}

/// True if the receipt holds an `Opened` event of `contract` for channel `id`.
fn opened_in(r: &Value, contract: Address, id: B256) -> Result<bool> {
    for log in r["logs"].as_array().map(Vec::as_slice).unwrap_or(&[]) {
        if json_addr(&log["address"])? != contract {
            continue;
        }
        let topics = log["topics"].as_array().map(Vec::as_slice).unwrap_or(&[]);
        if topics.len() >= 2
            && topics[0].as_str() == Some(IFractChannel::Opened::SIGNATURE_HASH.to_string().as_str())
            && topics[1].as_str() == Some(id.to_string().as_str())
        {
            return Ok(true);
        }
    }
    Ok(false)
}

impl EvmAdapter {
    fn contract(&self) -> Result<Address> {
        self.contract.context("no channel contract configured (options.contract)")
    }

    fn chain_block_time(&self) -> u64 {
        if self.chain_id == 31337 {
            1
        } else {
            12
        }
    }

    async fn receipt(&self, txid: B256) -> Result<Option<Value>> {
        let r = self.rpc.call("eth_getTransactionReceipt", json!([txid.to_string()])).await?;
        Ok(if r.is_null() { None } else { Some(r) })
    }

    async fn tx(&self, txid: B256) -> Result<Option<Value>> {
        let t = self.rpc.call("eth_getTransactionByHash", json!([txid.to_string()])).await?;
        Ok(if t.is_null() { None } else { Some(t) })
    }

    async fn head(&self) -> Result<u64> {
        u64::try_from(qty(&self.rpc.call("eth_blockNumber", json!([])).await?)?).context("block number too large")
    }

    async fn head_timestamp(&self) -> Result<u64> {
        let b = self.rpc.call("eth_getBlockByNumber", json!(["latest", false])).await?;
        u64::try_from(qty(&b["timestamp"])?).context("timestamp too large")
    }

    /// Confirmations of a mined receipt, counting the block it is in as one.
    async fn depth(&self, r: &Value) -> Result<u32> {
        let bn = u64::try_from(qty(&r["blockNumber"])?)?;
        let head = self.head().await?;
        Ok(u32::try_from(head.saturating_sub(bn) + 1).unwrap_or(u32::MAX))
    }

    async fn eth_call(&self, to: Address, data: Vec<u8>) -> Result<Vec<u8>> {
        let v = self.rpc.call("eth_call", json!([{"to": to.to_string(), "data": hex0x(data)}, "latest"])).await?;
        unhex(v.as_str().context("eth_call returned no data")?)
    }

    async fn get_channel(&self, contract: Address, id: B256) -> Result<OnChain> {
        let out = self.eth_call(contract, IFractChannel::getChannelCall { id }.abi_encode()).await?;
        let r =
            IFractChannel::getChannelCall::abi_decode_returns(&out).context("getChannel returned malformed data")?;
        Ok(OnChain {
            payee: r.payee,
            signer: r.signer,
            deposit: Amount(u128::try_from(r.deposit).context("deposit too large")?),
            expiry: r.expiry,
            used: r.used,
            closed: r.closed,
        })
    }

    /// Carry out a contract call: a wallet-ready step when no wallet is given,
    /// otherwise broadcast it from that wallet.
    async fn submit(&self, to: Address, input: Vec<u8>, wallet: Option<&str>, description: &str) -> Result<Submission> {
        match wallet {
            None => Ok(Submission::Manual(vec![PayStep {
                description: description.into(),
                to: to.to_string(),
                amount: Amount::ZERO,
                data: Some(hex0x(input)),
                uri: None,
            }])),
            Some(secret) => {
                let signer = signer_from_secret(secret)?;
                let txid = send_tx(&self.rpc, self.chain_id, &signer, Some(to), U256::ZERO, input).await?;
                Ok(Submission::Sent(txid.to_string()))
            }
        }
    }

    fn recover(&self, contract: Address, id: B256, v: &Voucher) -> Result<Address> {
        let raw = unhex(&v.signature)?;
        ensure!(raw.len() == 65, "a voucher signature is 65 bytes");
        let s = U256::from_be_slice(&raw[32..64]);
        ensure!(s <= half_n(), "high-s signature rejected");
        let parity = match raw[64] {
            27 => false,
            28 => true,
            _ => bail!("bad recovery byte in voucher signature"),
        };
        let sig = Signature::new(U256::from_be_slice(&raw[0..32]), s, parity);
        let digest = voucher_digest(self.chain_id, contract, id, U256::from(v.cumulative.0));
        let addr = sig.recover_address_from_prehash(&digest).context("signature does not recover")?;
        ensure!(addr != Address::ZERO, "signature recovers to the zero address");
        Ok(addr)
    }
}

pub fn new(cfg: &AdapterConfig) -> Result<EvmAdapter> {
    EvmAdapter::new(cfg)
}

impl EvmAdapter {
    /// Build an adapter. Checks the mainnet guard and that the RPC reports the
    /// chain id of `cfg.network` before anything is signed or verified.
    pub fn new(cfg: &AdapterConfig) -> Result<EvmAdapter> {
        cfg.guard_mainnet()?;
        let expected = expected_chain_id(&cfg.network)?;
        let rpc = Rpc::new(&cfg.rpc_url).context("evm adapter needs rpc_url")?;

        let (token, decimals) = if cfg.symbol.eq_ignore_ascii_case("ETH") {
            ensure!(cfg.opt("token").is_none(), "ETH has no token option; remove options.token");
            (None, 18u8)
        } else {
            let t = cfg.opt("token").context("an ERC-20 adapter needs options.token")?;
            let d: u8 = cfg
                .opt("decimals")
                .context("an ERC-20 adapter needs options.decimals")?
                .parse()
                .context("options.decimals")?;
            (Some(parse_addr(t)?), d)
        };
        let contract = cfg.opt("contract").map(parse_addr).transpose()?;
        let confirmations = cfg.opt("confirmations").and_then(|c| c.parse().ok()).unwrap_or(1);

        // Query the chain on a helper thread so this works from sync or async callers.
        let probe = rpc.clone();
        let chain = std::thread::spawn(move || -> Result<u64> {
            tokio::runtime::Builder::new_current_thread().enable_all().build()?.block_on(chain_id(&probe))
        })
        .join()
        .map_err(|_| anyhow!("chain id query panicked"))??;

        if chain == 1 {
            ensure!(cfg.allow_mainnet, "chain id 1 is Ethereum mainnet: set allow_mainnet to use it");
        }
        ensure!(chain == expected, "RPC reports chain id {chain} but network {:?} is {expected}", cfg.network);

        Ok(EvmAdapter {
            asset: Asset::new(&cfg.symbol, &cfg.network, decimals),
            rpc,
            chain_id: chain,
            token,
            contract,
            confirmations,
        })
    }
}

#[async_trait]
impl PaymentAdapter for EvmAdapter {
    fn asset(&self) -> &Asset {
        &self.asset
    }

    fn capabilities(&self) -> Capabilities {
        let channels = self.contract.is_some();
        let mut modes = Vec::new();
        if channels {
            modes.push(SettlementMode::Channel);
        }
        modes.push(SettlementMode::Prepaid);
        Capabilities {
            adapter: "evm".into(),
            asset: self.asset.clone(),
            modes,
            refunds: if channels { RefundSupport::AfterExpiry } else { RefundSupport::HostDiscretion },
            escrow: if channels { "smart contract".into() } else { "none".into() },
            block_time_secs: self.chain_block_time(),
            default_confirmations: self.confirmations,
            finality: if self.chain_id == 31337 {
                "local anvil chain: test value only".into()
            } else {
                "public test network: test value only, final after the configured confirmations".into()
            },
            min_payment: Amount(1),
        }
    }

    async fn fees(&self) -> Result<FeeEstimate> {
        let price = qty(&self.rpc.call("eth_gasPrice", json!([])).await?)?;
        let cost = |gas: u128| Amount(gas.saturating_mul(price));
        let native = self.token.is_none();
        Ok(FeeEstimate {
            fee_asset: Asset::new("ETH", &self.asset.network, 18),
            open: cost(GAS_OPEN + if native { 0 } else { GAS_APPROVE }),
            settle: cost(GAS_REDEEM),
            refund: cost(GAS_REFUND),
            transfer: cost(if native { GAS_TRANSFER_ETH } else { GAS_TRANSFER_TOKEN }),
            note: "estimates from fixed gas budgets at the current gas price; a token channel also needs one approve"
                .into(),
        })
    }

    fn validate_address(&self, address: &str) -> Result<()> {
        parse_addr(address).map(drop)
    }

    // The chain returns checksummed capitals; people paste either form.
    fn same_address(&self, a: &str, b: &str) -> bool {
        matches!((parse_addr(a), parse_addr(b)), (Ok(a), Ok(b)) if a == b)
    }

    fn address_of(&self, secret: &str) -> Result<String> {
        Ok(signer_from_secret(secret)?.address().to_string())
    }

    async fn balance(&self, address: &str) -> Result<Amount> {
        let who = parse_addr(address)?;
        match self.token {
            None => {
                let v = self.rpc.call("eth_getBalance", json!([who.to_string(), "latest"])).await?;
                Ok(Amount(qty(&v)?))
            }
            Some(token) => {
                let out = self.eth_call(token, IERC20::balanceOfCall { who }.abi_encode()).await?;
                ensure!(out.len() >= 32, "balanceOf returned no data");
                Ok(Amount(u128::try_from(U256::from_be_slice(&out[..32])).context("balance too large")?))
            }
        }
    }

    async fn execute(&self, secret: &str, step: &PayStep) -> Result<String> {
        let signer = signer_from_secret(secret)?;
        let to = parse_addr(&step.to)?;
        // Token amounts live in the calldata; only ETH is sent as value.
        let value = if self.token.is_none() { U256::from(step.amount.0) } else { U256::ZERO };
        let input = match &step.data {
            Some(d) => unhex(d)?,
            None => Vec::new(),
        };
        let txid = send_tx(&self.rpc, self.chain_id, &signer, Some(to), value, input).await?;
        Ok(txid.to_string())
    }

    async fn confirmations(&self, txid: &str) -> Result<u32> {
        match self.receipt(parse_b256(txid)?).await? {
            None => Ok(0),
            Some(r) => {
                ensure!(receipt_ok(&r)?, "transaction {txid} failed");
                self.depth(&r).await
            }
        }
    }

    fn prepaid_steps(&self, payee: &str, amount: Amount, reference: &str) -> Result<Vec<PayStep>> {
        let payee = parse_addr(payee)?;
        ensure!(!reference.is_empty(), "a payment needs a reference");
        let reference = reference.as_bytes();
        Ok(vec![match self.token {
            None => PayStep {
                description: format!("Send {} to the host", self.asset.fmt_amount(amount)),
                to: payee.to_string(),
                amount,
                data: Some(hex0x(reference)),
                uri: None,
            },
            Some(token) => {
                let mut input = IERC20::transferCall { to: payee, value: U256::from(amount.0) }.abi_encode();
                input.extend_from_slice(reference);
                PayStep {
                    description: format!(
                        "Send {} to the host: token transfer to the token contract, send 0 ETH",
                        self.asset.fmt_amount(amount)
                    ),
                    to: token.to_string(),
                    amount,
                    data: Some(hex0x(input)),
                    uri: None,
                }
            }
        }])
    }

    async fn verify_prepaid(&self, proof: &PaymentProof, payee: &str, reference: &str) -> Result<Confirmation> {
        let txid = parse_b256(&proof.txid)?;
        let payee = parse_addr(payee)?;
        ensure!(!reference.is_empty(), "empty reference");
        let rcpt = self.receipt(txid).await?.context("payment transaction is not mined")?;
        ensure!(receipt_ok(&rcpt)?, "payment transaction failed");
        let tx = self.tx(txid).await?.context("payment transaction not found")?;
        let confirmations = self.depth(&rcpt).await?;
        let refb = reference.as_bytes();
        let input = unhex(tx["input"].as_str().unwrap_or("0x"))?;

        let amount = match self.token {
            None => {
                ensure!(json_addr(&tx["to"])? == payee, "payment is not to the host");
                ensure!(input == refb, "payment reference does not match");
                Amount(qty(&tx["value"])?)
            }
            Some(token) => {
                ensure!(json_addr(&tx["to"])? == token, "payment is not a call to the configured token");
                let sel = IERC20::transferCall::SELECTOR;
                ensure!(
                    input.len() == 68 + refb.len() && input[..4] == sel,
                    "payment is not a token transfer carrying the reference"
                );
                ensure!(Address::from_slice(&input[16..36]) == payee, "payment is not to the host");
                ensure!(&input[68..] == refb, "payment reference does not match");
                // What really arrived: sum the token's Transfer logs to the payee.
                let mut received = U256::ZERO;
                for log in rcpt["logs"].as_array().map(Vec::as_slice).unwrap_or(&[]) {
                    if json_addr(&log["address"])? != token {
                        continue;
                    }
                    let topics = log["topics"].as_array().map(Vec::as_slice).unwrap_or(&[]);
                    if topics.len() != 3
                        || topics[0].as_str() != Some(IERC20::Transfer::SIGNATURE_HASH.to_string().as_str())
                    {
                        continue;
                    }
                    let to = parse_b256(topics[2].as_str().unwrap_or(""))?;
                    if Address::from_slice(&to[12..]) != payee {
                        continue;
                    }
                    let data = unhex(log["data"].as_str().unwrap_or("0x"))?;
                    received += U256::try_from_be_slice(&data).context("bad Transfer amount")?;
                }
                ensure!(received > U256::ZERO, "no token Transfer to the host in this transaction");
                Amount(u128::try_from(received).context("amount too large")?)
            }
        };
        Ok(Confirmation { amount, confirmations })
    }

    // ---- channels ----

    async fn channel_prepare(&self, p: &ChannelParams) -> Result<ChannelDraft> {
        let contract = self.contract()?;
        let payee = parse_addr(&p.payee)?;
        let refund_to = parse_addr(&p.refund_to)?;
        ensure!(p.deposit.0 > 0, "a channel needs a deposit");
        ensure!(p.expiry > fract_core::now_unix(), "channel expiry is in the past");

        let (session_secret, session) = new_session_key()?;
        let salt = B256::from_slice(&unhex(&random_hex(32))?);
        let token = self.token.unwrap_or(Address::ZERO);
        let deposit = U256::from(p.deposit.0);
        let open = IFractChannel::openCall {
            salt,
            payee,
            signer: session.address(),
            token,
            amount: deposit,
            expiry: p.expiry,
            refundTo: refund_to,
        }
        .abi_encode();

        let funding = match self.token {
            None => vec![PayStep {
                description: format!("Deposit {} into the channel", self.asset.fmt_amount(p.deposit)),
                to: contract.to_string(),
                amount: p.deposit,
                data: Some(hex0x(open)),
                uri: None,
            }],
            Some(t) => {
                let approve = IERC20::approveCall { spender: contract, value: deposit }.abi_encode();
                vec![
                    PayStep {
                        description: format!(
                            "Approve the channel contract to take {}",
                            self.asset.fmt_amount(p.deposit)
                        ),
                        to: t.to_string(),
                        amount: Amount::ZERO,
                        data: Some(hex0x(approve)),
                        uri: None,
                    },
                    PayStep {
                        description: format!("Deposit {} into the channel", self.asset.fmt_amount(p.deposit)),
                        to: contract.to_string(),
                        amount: Amount::ZERO,
                        data: Some(hex0x(open)),
                        uri: None,
                    },
                ]
            }
        };

        Ok(ChannelDraft {
            state: json!({
                "session_secret": session_secret,
                "session": session.address().to_string(),
                "salt": salt.to_string(),
                "contract": contract.to_string(),
                "payee": payee.to_string(),
                "refund_to": refund_to.to_string(),
                "deposit": p.deposit.0.to_string(),
                "expiry": p.expiry,
            }),
            funding,
        })
    }

    async fn channel_opened(&self, state: &Value, funding_txid: &str) -> Result<ChannelRef> {
        let contract = self.contract()?;
        let txid = parse_b256(funding_txid)?;
        let tx = self.tx(txid).await?.context("funding transaction not found")?;
        let r = self.receipt(txid).await?.context("funding transaction is not mined")?;
        ensure!(receipt_ok(&r)?, "funding transaction failed");

        // The opener is whoever sent the funding transaction: the channel id is
        // derived from it, and the Opened event must carry the same id.
        let salt = parse_b256(state["salt"].as_str().context("draft has no salt")?)?;
        let opener = json_addr(&tx["from"])?;
        let id = channel_id(opener, salt);
        ensure!(opened_in(&r, contract, id)?, "funding transaction does not open a channel on the configured contract");

        let on = self.get_channel(contract, id).await?;
        let session = session_signer(state)?.address();
        ensure!(on.used, "channel is not registered on chain");
        ensure!(on.signer == session, "channel session key does not match the draft");
        ensure!(on.payee == json_addr(&state["payee"])?, "channel payee does not match the draft");
        ensure!(
            on.deposit.0.to_string() == state["deposit"].as_str().unwrap_or(""),
            "channel deposit does not match the draft"
        );

        Ok(ChannelRef {
            funding_txid: txid.to_string(),
            data: json!({
                "channel_id": id.to_string(),
                "signer": session.to_string(),
                "deposit": on.deposit.0.to_string(),
            }),
        })
    }

    async fn channel_status(&self, ch: &ChannelRef) -> Result<ChannelStatus> {
        let contract = self.contract()?;
        let id = channel_id_of(ch)?;
        let on = self.get_channel(contract, id).await?;
        ensure!(on.used, "channel {id} does not exist on the configured contract");
        ensure!(
            on.signer == json_addr(&ch.data["signer"])?,
            "session key in the channel reference does not match the chain"
        );
        ensure!(on.deposit == deposit_of(ch)?, "deposit in the channel reference does not match the chain");

        let confirmations = match self.receipt(parse_b256(&ch.funding_txid)?).await? {
            None => 0,
            Some(r) => {
                ensure!(
                    receipt_ok(&r)? && opened_in(&r, contract, id)?,
                    "funding transaction did not open this channel"
                );
                self.depth(&r).await?
            }
        };
        Ok(ChannelStatus {
            id: id.to_string(),
            payee: on.payee.to_string(),
            payee_key: None,
            deposit: on.deposit,
            expiry: on.expiry,
            confirmations,
            closed: on.closed,
        })
    }

    fn channel_sign(&self, state: &Value, ch: &ChannelRef, cumulative: Amount) -> Result<Voucher> {
        let contract = self.contract()?;
        let id = channel_id_of(ch)?;
        let signer = session_signer(state)?;
        ensure!(signer.address() == json_addr(&ch.data["signer"])?, "session key does not match the channel");
        let digest = voucher_digest(self.chain_id, contract, id, U256::from(cumulative.0));
        let sig = signer.sign_hash_sync(&digest)?;
        let mut out = [0u8; 65];
        out[..32].copy_from_slice(&sig.r().to_be_bytes::<32>());
        out[32..64].copy_from_slice(&sig.s().to_be_bytes::<32>());
        out[64] = 27 + u8::from(sig.v());
        Ok(Voucher { cumulative, signature: hex0x(out), data: Value::Null })
    }

    fn channel_check(&self, ch: &ChannelRef, v: &Voucher) -> Result<()> {
        let contract = self.contract()?;
        let id = channel_id_of(ch)?;
        ensure!(v.cumulative <= deposit_of(ch)?, "voucher exceeds deposit");
        let recovered = self.recover(contract, id, v)?;
        ensure!(recovered == json_addr(&ch.data["signer"])?, "voucher is not signed by the channel session key");
        Ok(())
    }

    async fn channel_settle(
        &self,
        ch: &ChannelRef,
        voucher: &Voucher,
        _host_key: Option<&str>,
        wallet: Option<&str>,
    ) -> Result<Submission> {
        let contract = self.contract()?;
        let id = channel_id_of(ch)?;
        self.channel_check(ch, voucher)?;
        ensure!(!self.get_channel(contract, id).await?.closed, "channel is already closed");
        let input = IFractChannel::redeemCall {
            id,
            cumulative: U256::from(voucher.cumulative.0),
            signature: Bytes::from(unhex(&voucher.signature)?),
        }
        .abi_encode();
        self.submit(
            contract,
            input,
            wallet,
            "Settle the channel: pay the host's voucher, return the rest to the client",
        )
        .await
    }

    async fn channel_refund(&self, _state: &Value, ch: &ChannelRef, wallet: Option<&str>) -> Result<Submission> {
        let contract = self.contract()?;
        let id = channel_id_of(ch)?;
        let on = self.get_channel(contract, id).await?;
        ensure!(on.used, "channel does not exist on chain");
        ensure!(!on.closed, "channel is already closed");
        let now = self.head_timestamp().await?;
        ensure!(
            now >= on.expiry,
            "channel has not expired: refund is possible from unix time {} (chain time {now})",
            on.expiry
        );
        let input = IFractChannel::refundCall { id }.abi_encode();
        self.submit(contract, input, wallet, "Refund the unspent channel deposit to the client").await
    }
}
