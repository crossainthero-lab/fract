//! Helpers shared by the localnet and devnet conformance tests.
#![allow(dead_code)]

use anyhow::{anyhow, bail, Context, Result};
use async_trait::async_trait;
use ed25519_dalek::SigningKey;
use fract_pay::conformance::DevChain;
use rand::RngCore;
use serde_json::{json, Value};
use std::time::{Duration, Instant};

/// Fresh keypair: (secret as base58 of 64 bytes, address). Throwaway, holds no value.
pub fn fresh_keypair() -> (String, String) {
    let mut seed = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut seed);
    let pubkey = SigningKey::from_bytes(&seed).verifying_key().to_bytes();
    let mut full = [0u8; 64];
    full[..32].copy_from_slice(&seed);
    full[32..].copy_from_slice(&pubkey);
    (bs58::encode(full).into_string(), bs58::encode(pubkey).into_string())
}

/// JSON-RPC call. A node error is returned verbatim in the message.
pub async fn rpc(http: &reqwest::Client, url: &str, method: &str, params: Value) -> Result<Value> {
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
    let resp = http.post(url).json(&body).send().await.with_context(|| format!("{method}: request failed"))?;
    let status = resp.status();
    let v: Value = resp.json().await.with_context(|| format!("{method}: HTTP {status}, not JSON"))?;
    if let Some(e) = v.get("error") {
        bail!("{method}: RPC error {e}");
    }
    v.get("result").cloned().ok_or_else(|| anyhow!("{method}: no result"))
}

/// Request an airdrop and wait until it is confirmed and the balance shows.
pub async fn airdrop(http: &reqwest::Client, url: &str, address: &str, lamports: u64) -> Result<String> {
    let sig = rpc(http, url, "requestAirdrop", json!([address, lamports])).await?;
    let sig = sig.as_str().context("requestAirdrop returned no signature")?.to_string();
    let start = Instant::now();
    loop {
        let st = rpc(http, url, "getSignatureStatuses", json!([[sig], {"searchTransactionHistory": true}])).await?;
        let st = &st["value"][0];
        if !st["err"].is_null() {
            bail!("airdrop {sig} failed: {}", st["err"]);
        }
        if matches!(st["confirmationStatus"].as_str(), Some("confirmed") | Some("finalized")) {
            break;
        }
        if start.elapsed() > Duration::from_secs(60) {
            bail!("airdrop {sig} not confirmed after 60 s");
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    Ok(sig)
}

/// DevChain for a live cluster: slots advance on their own, so mining waits
/// and time travel polls the cluster clock.
pub struct RpcChain {
    pub http: reqwest::Client,
    pub url: String,
}

#[async_trait]
impl DevChain for RpcChain {
    async fn mine(&self, blocks: u32) -> Result<()> {
        tokio::time::sleep(Duration::from_millis(400 * blocks as u64)).await;
        Ok(())
    }

    async fn advance_to(&self, unix: u64) -> Result<()> {
        let start = Instant::now();
        loop {
            let slot = rpc(&self.http, &self.url, "getSlot", json!([])).await?;
            let t = rpc(&self.http, &self.url, "getBlockTime", json!([slot])).await?;
            if t.as_u64().unwrap_or(0) >= unix {
                return Ok(());
            }
            if start.elapsed() > Duration::from_secs(300) {
                bail!("cluster clock did not reach {unix}");
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }
}
