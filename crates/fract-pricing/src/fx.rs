//! Exchange rates from independent public sources. There is no FRACT price
//! service; a host picks its own sources, or types its own rates.

use anyhow::{anyhow, bail, Context, Result};
use fract_core::money::{parse_fixed, FIAT_DECIMALS};
use fract_core::proto::FxSnapshot;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::Duration;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum FxStrategy {
    /// Median of every source that answers.
    #[default]
    Median,
    /// The first source in the list that answers; the rest are fallbacks.
    Priority,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct FxConfig {
    /// `coinbase`, `kraken`, `coingecko`, or a URL containing `{base}` and `{quote}`
    /// followed by `#` and a JSON pointer, e.g.
    /// `https://example.org/p?b={base}&q={quote}#/price`.
    pub sources: Vec<String>,
    pub strategy: FxStrategy,
    /// How long a fetched rate is reused.
    pub update_interval: String,
    /// Refuse to quote if live sources disagree by more than this.
    pub max_source_deviation_percent: u32,
    /// Refuse to quote if the rate jumped more than this since the last one
    /// accepted within the hour.
    pub max_change_percent: u32,
    /// Fixed rates that override every source, e.g. `"SOL/AUD" = "250"`.
    pub manual: BTreeMap<String, String>,
    /// Lowest fiat value per coin the host will accept the coin at. Below it the
    /// host stops quoting that currency.
    pub min_rate: BTreeMap<String, String>,
}

impl Default for FxConfig {
    fn default() -> Self {
        Self {
            sources: vec!["coinbase".into(), "kraken".into(), "coingecko".into()],
            strategy: FxStrategy::Median,
            update_interval: "60s".into(),
            max_source_deviation_percent: 3,
            max_change_percent: 25,
            manual: BTreeMap::new(),
            min_rate: BTreeMap::new(),
        }
    }
}

pub struct FxOracle {
    cfg: FxConfig,
    client: reqwest::Client,
    cache: Mutex<BTreeMap<String, FxSnapshot>>,
}

fn coingecko_id(sym: &str) -> Option<&'static str> {
    Some(match sym {
        "BTC" => "bitcoin",
        "ETH" => "ethereum",
        "SOL" => "solana",
        "LTC" => "litecoin",
        "XMR" => "monero",
        "USDC" => "usd-coin",
        _ => return None,
    })
}

/// A JSON number or string, as millionths. Extra decimals are truncated.
fn to_micro(v: &Value) -> Result<u64> {
    let s = match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => {
            let s = n.to_string();
            if s.contains(['e', 'E']) {
                format!("{:.6}", n.as_f64().context("rate")?)
            } else {
                s
            }
        }
        _ => bail!("rate is not a number"),
    };
    let (int, frac) = s.split_once('.').unwrap_or((&s, ""));
    let frac: String = frac.chars().take(FIAT_DECIMALS as usize).collect();
    let micro: u64 = parse_fixed(&format!("{int}.{frac}"), FIAT_DECIMALS)?.try_into()?;
    if micro == 0 {
        bail!("rate is zero");
    }
    Ok(micro)
}

fn spread_percent(values: &[u64]) -> u64 {
    let (lo, hi) = values.iter().fold((u64::MAX, 0), |(l, h), &v| (l.min(v), h.max(v)));
    if values.is_empty() || lo == 0 {
        return 0;
    }
    ((hi - lo) as u128 * 100 / lo as u128) as u64
}

impl FxOracle {
    pub fn new(cfg: FxConfig) -> Result<Self> {
        let client =
            reqwest::Client::builder().timeout(Duration::from_secs(8)).user_agent("fract-pricing/0.1").build()?;
        Ok(Self { cfg, client, cache: Mutex::new(BTreeMap::new()) })
    }

    async fn fetch(&self, source: &str, base: &str, quote: &str) -> Result<u64> {
        let get = |url: String| async move {
            let r = self.client.get(&url).send().await?.error_for_status()?;
            Ok::<Value, anyhow::Error>(r.json().await?)
        };
        match source {
            "coinbase" => {
                let v = get(format!("https://api.coinbase.com/v2/prices/{base}-{quote}/spot")).await?;
                to_micro(&v["data"]["amount"])
            }
            "kraken" => {
                let kb = if base == "BTC" { "XBT" } else { base };
                let v = get(format!("https://api.kraken.com/0/public/Ticker?pair={kb}{quote}")).await?;
                let pair = v["result"]
                    .as_object()
                    .and_then(|m| m.values().next())
                    .with_context(|| format!("kraken has no {base}/{quote} pair"))?;
                to_micro(&pair["c"][0])
            }
            "coingecko" => {
                let id = coingecko_id(base).context("unknown to coingecko")?;
                let q = quote.to_ascii_lowercase();
                let v =
                    get(format!("https://api.coingecko.com/api/v3/simple/price?ids={id}&vs_currencies={q}")).await?;
                to_micro(&v[id][&q])
            }
            custom => {
                let (url, pointer) = custom.split_once('#').ok_or_else(|| anyhow!("unknown rate source {custom:?}"))?;
                if !url.starts_with("https://") && !url.starts_with("http://127.0.0.1") {
                    bail!("custom rate sources must use https");
                }
                let v = get(url.replace("{base}", base).replace("{quote}", quote)).await?;
                to_micro(v.pointer(pointer).context("pointer not found in response")?)
            }
        }
    }

    /// Current price of one `base` coin in `quote` fiat.
    pub async fn rate(&self, base: &str, quote: &str) -> Result<FxSnapshot> {
        let pair = format!("{base}/{quote}");
        let now = fract_core::now_unix();
        let ttl = fract_core::units::parse_duration(&self.cfg.update_interval)?;
        let previous = self.cache.lock().unwrap_or_else(|e| e.into_inner()).get(&pair).cloned();
        if let Some(c) = &previous {
            if now.saturating_sub(c.observed_at) < ttl {
                return Ok(c.clone());
            }
        }

        let (price, used) = if let Some(m) = self.cfg.manual.get(&pair) {
            (to_micro(&Value::String(m.clone()))?, vec!["manual".to_string()])
        } else {
            let mut got = Vec::new();
            let mut errors = Vec::new();
            for s in &self.cfg.sources {
                match self.fetch(s, base, quote).await {
                    Ok(p) => got.push((p, s.clone())),
                    Err(e) => errors.push(format!("{s}: {e}")),
                }
                if self.cfg.strategy == FxStrategy::Priority && !got.is_empty() {
                    break;
                }
            }
            if got.is_empty() {
                bail!("no exchange rate for {pair} ({})", errors.join("; "));
            }
            let mut values: Vec<u64> = got.iter().map(|g| g.0).collect();
            values.sort_unstable();
            let spread = spread_percent(&values);
            if spread > self.cfg.max_source_deviation_percent as u64 {
                bail!("rate sources for {pair} disagree by {spread}%; not quoting");
            }
            let n = values.len();
            let median = if n % 2 == 1 { values[n / 2] } else { values[n / 2 - 1] / 2 + values[n / 2] / 2 };
            (median, got.into_iter().map(|g| g.1).collect())
        };

        if let Some(floor) = self.cfg.min_rate.get(&pair) {
            if price < to_micro(&Value::String(floor.clone()))? {
                bail!("{pair} is below the host's minimum acceptable rate");
            }
        }
        if let Some(p) = &previous {
            let change = spread_percent(&[p.price_micro, price]);
            if now.saturating_sub(p.observed_at) < 3600
                && change > self.cfg.max_change_percent as u64
                && !self.cfg.manual.contains_key(&pair)
            {
                bail!("{pair} moved {change}% since the last quote; not quoting");
            }
        }
        let snap = FxSnapshot { fiat: quote.into(), price_micro: price, sources: used, observed_at: now };
        self.cache.lock().unwrap_or_else(|e| e.into_inner()).insert(pair, snap.clone());
        Ok(snap)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_rates() {
        assert_eq!(to_micro(&serde_json::json!("250.1234567")).unwrap(), 250_123_456);
        assert_eq!(to_micro(&serde_json::json!(3)).unwrap(), 3_000_000);
        assert!(to_micro(&serde_json::json!("0")).is_err());
        assert_eq!(spread_percent(&[100, 110, 105]), 10);
    }

    #[tokio::test]
    async fn manual_rate_and_floor() {
        let mut cfg = FxConfig { sources: vec![], ..Default::default() };
        cfg.manual.insert("SOL/AUD".into(), "200".into());
        let o = FxOracle::new(cfg.clone()).unwrap();
        assert_eq!(o.rate("SOL", "AUD").await.unwrap().price_micro, 200_000_000);
        cfg.min_rate.insert("SOL/AUD".into(), "201".into());
        assert!(FxOracle::new(cfg).unwrap().rate("SOL", "AUD").await.is_err());
        assert!(o.rate("BTC", "AUD").await.is_err());
    }
}
