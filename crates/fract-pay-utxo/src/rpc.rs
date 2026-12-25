//! Minimal JSON-RPC client for Bitcoin Core and Litecoin Core.

use anyhow::{anyhow, bail, ensure, Context, Result};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::time::Duration;

/// How to authenticate. `Cookie` is re-read on every call, because the node
/// rewrites its `.cookie` file each time it starts.
#[derive(Clone, Debug)]
pub enum Auth {
    UserPass { user: String, password: String },
    Cookie(PathBuf),
}

#[derive(Clone)]
pub struct Rpc {
    base: String,
    auth: Auth,
    http: reqwest::Client,
}

impl Rpc {
    pub fn new(url: &str, auth: Auth) -> Result<Self> {
        ensure!(url.starts_with("http://") || url.starts_with("https://"), "rpc_url must be an http(s) URL");
        let http = reqwest::Client::builder().timeout(Duration::from_secs(120)).build()?;
        Ok(Self { base: url.trim_end_matches('/').to_string(), auth, http })
    }

    /// Endpoint of a named wallet, or the default one.
    pub fn wallet_url(&self, wallet: Option<&str>) -> Result<String> {
        match wallet {
            None => Ok(self.base.clone()),
            Some(w) => {
                ensure!(
                    !w.is_empty() && w.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.'),
                    "wallet name {w:?} has characters that are not allowed in a URL"
                );
                Ok(format!("{}/wallet/{w}", self.base))
            }
        }
    }

    pub async fn call(&self, method: &str, params: Value) -> Result<Value> {
        self.call_at(&self.base, method, params).await
    }

    pub async fn call_at(&self, url: &str, method: &str, params: Value) -> Result<Value> {
        let (user, password) = self.credentials()?;
        let resp = self
            .http
            .post(url)
            .basic_auth(user, Some(password))
            .json(&json!({"jsonrpc": "1.0", "id": "fract", "method": method, "params": params}))
            .send()
            .await
            .with_context(|| format!("{method}: cannot reach the node"))?;
        let status = resp.status();
        let body: Value = resp.json().await.with_context(|| format!("{method}: HTTP {status} with no JSON body"))?;
        if !body["error"].is_null() {
            let msg = body["error"]["message"].as_str().unwrap_or("unknown error");
            bail!("{method}: {msg}");
        }
        Ok(body["result"].clone())
    }

    fn credentials(&self) -> Result<(String, String)> {
        match &self.auth {
            Auth::UserPass { user, password } => Ok((user.clone(), password.clone())),
            Auth::Cookie(path) => {
                let s =
                    std::fs::read_to_string(path).with_context(|| format!("reading cookie file {}", path.display()))?;
                let (u, p) = s.trim().split_once(':').ok_or_else(|| anyhow!("malformed cookie file"))?;
                Ok((u.to_string(), p.to_string()))
            }
        }
    }
}
