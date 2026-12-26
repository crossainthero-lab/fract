//! `client.toml`: the client's budget, preferences and network entry points.

use anyhow::{Context, Result};
use fract_core::money::{parse_fixed, Amount, FIAT_DECIMALS};
use fract_core::proto::Quote;
use fract_pricing::FxConfig;
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ClientConfig {
    /// Fiat currency used to compare prices and express budgets.
    pub reference_currency: String,
    /// Skip hosts whose price per hour is above this, in the reference currency.
    pub max_hourly: Option<String>,
    /// Refuse quotes that could cost more than this, in the reference currency.
    pub max_total: Option<String>,
    pub preferred_asset: Option<String>,
    pub strategy: String,
    pub region: Option<String>,
    pub max_latency_ms: Option<u64>,
    pub min_reputation: Option<u32>,
    pub bootstrap: Vec<String>,
    pub mdns: bool,
    /// 64 hex characters shared by the members of a private network.
    pub private_key: Option<String>,
    /// Lowest isolation to accept: trusted, restricted or isolated.
    pub min_security: Option<String>,
    pub fx: FxConfig,
}

impl Default for ClientConfig {
    fn default() -> Self {
        Self {
            reference_currency: "AUD".into(),
            max_hourly: None,
            max_total: None,
            preferred_asset: None,
            strategy: "best-value".into(),
            region: None,
            max_latency_ms: None,
            min_reputation: None,
            bootstrap: vec![],
            mdns: true,
            private_key: None,
            min_security: None,
            fx: FxConfig::default(),
        }
    }
}

impl ClientConfig {
    pub fn load(path: &Path) -> Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(t) => toml::from_str(&t).with_context(|| format!("invalid {}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e.into()),
        }
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        fract_core::write_private(path, toml::to_string_pretty(self)?.as_bytes())
    }

    pub fn net_config(&self, peers_file: std::path::PathBuf) -> Result<fract_net::NetConfig> {
        let bootstrap = self
            .bootstrap
            .iter()
            .map(|a| a.parse().with_context(|| format!("bad bootstrap address {a:?}")))
            .collect::<Result<_>>()?;
        // Listening on any free port gives hole punching a socket to reuse.
        let listen = ["/ip4/0.0.0.0/tcp/0", "/ip4/0.0.0.0/udp/0/quic-v1", "/ip6/::/tcp/0", "/ip6/::/udp/0/quic-v1"]
            .iter()
            .filter_map(|a| a.parse().ok())
            .collect();
        Ok(fract_net::NetConfig {
            listen,
            bootstrap,
            client_only: true,
            mdns: self.mdns,
            peers_file: Some(peers_file),
            private_key: self.private_key.as_deref().map(fract_net::parse_private_key).transpose()?,
            ..Default::default()
        })
    }

    /// The budget in the quote's asset, converted at the rate the quote itself
    /// used. A quote with a fixed crypto price has no rate, so the budget must
    /// then be written as `0.5 SOL`.
    pub(crate) fn parse_max_total(&self, text: &str, q: &Quote) -> Result<Amount> {
        let (number, unit) = text.trim().split_once(' ').unwrap_or((text.trim(), ""));
        if unit.eq_ignore_ascii_case(&q.asset.symbol) {
            return Amount::parse(number, q.asset.decimals);
        }
        let currency = if unit.is_empty() { self.reference_currency.as_str() } else { unit };
        let fx = q.fx.as_ref().filter(|f| f.fiat.eq_ignore_ascii_case(currency) && f.price_micro > 0).with_context(
            || format!("cannot compare a {currency} budget with this quote; give the budget in {}", q.asset.symbol),
        )?;
        let micro = parse_fixed(number, FIAT_DECIMALS)?;
        let unit_size = 10u128.pow(q.asset.decimals as u32);
        Ok(Amount(micro.saturating_mul(unit_size) / fx.price_micro as u128))
    }
}
