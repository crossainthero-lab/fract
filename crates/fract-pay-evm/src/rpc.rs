//! Minimal JSON-RPC over HTTP. Each call builds its own HTTP client so no
//! connection pool outlives the runtime that created it.

use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct Rpc {
    url: String,
}

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

impl Rpc {
    pub fn new(url: &str) -> Result<Self> {
        ensure!(
            url.starts_with("http://") || url.starts_with("https://"),
            "rpc_url must start with http:// or https:// (got {url:?})"
        );
        Ok(Self { url: url.to_string() })
    }

    pub async fn call(&self, method: &str, params: Value) -> Result<Value> {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let http = reqwest::Client::builder().timeout(Duration::from_secs(30)).build()?;
        let body = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        let resp: Value = http
            .post(&self.url)
            .json(&body)
            .send()
            .await
            .with_context(|| format!("{method}: request failed"))?
            .json()
            .await
            .with_context(|| format!("{method}: response is not JSON"))?;
        if let Some(e) = resp.get("error") {
            bail!("{method}: {e}");
        }
        Ok(resp.get("result").cloned().unwrap_or(Value::Null))
    }
}

/// Parse a JSON-RPC hex quantity such as `"0x1a"`.
pub fn qty(v: &Value) -> Result<u128> {
    let s = v.as_str().context("expected a hex quantity")?;
    let digits = s.strip_prefix("0x").with_context(|| format!("quantity without 0x prefix: {s}"))?;
    u128::from_str_radix(digits, 16).with_context(|| format!("bad hex quantity: {s}"))
}
