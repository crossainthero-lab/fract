//! `host.toml`: everything the owner of the hardware decides.

use anyhow::{bail, ensure, Context, Result};
use fract_core::proto::Security;
use fract_core::units::parse_duration;
use fract_pricing::{FxConfig, OfferPricing, ScheduleRule};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HostConfig {
    pub name: String,
    pub region: Option<String>,
    /// `auto`, `bwrap`, `docker` or `podman`.
    pub sandbox: String,
    /// Advertise to the network. A private host serves only listed clients who
    /// already know its address.
    pub public: bool,
    /// Hold each job until `fract host approve`.
    pub manual_approval: bool,
    pub max_jobs: u32,
    pub max_job_duration: String,
    /// Empty means every kind this machine can run.
    pub workloads: Vec<String>,
    /// Let clients ask for outbound network (container sandbox only).
    pub allow_network: bool,
    pub upload_limit_mbps: Option<u32>,
    /// The most jobs may use altogether; what is left stays yours.
    pub cpu_cores: Option<u32>,
    pub ram_mb: Option<u64>,
    pub disk_mb: Option<u64>,
    pub keep_outputs: String,
    /// Default currencies, `SYMBOL` or `SYMBOL@network`. Empty accepts every
    /// connected wallet.
    pub accept: Vec<String>,
    /// Pause, rather than finish, running jobs when the availability window ends.
    pub pause_outside_availability: bool,
    pub availability: Vec<Window>,
    pub clients: Access,
    pub images: ImagesConfig,
    pub inference: InferenceConfig,
    /// Blender to render with, if not the one on PATH. Ignored by container sandboxes.
    pub blender_path: Option<String>,
    pub safety: Safety,
    pub security: SecurityConfig,
    pub pricing: OfferPricing,
    /// Price for jobs that rent no GPU. Unset means GPU jobs only.
    pub cpu_pricing: Option<OfferPricing>,
    /// Per-GPU settings keyed by index.
    pub gpu: BTreeMap<String, GpuConfig>,
    pub payments: Payments,
    pub fx: FxConfig,
    pub net: NetSettings,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Window {
    #[serde(default)]
    pub days: Vec<String>,
    pub from: String,
    pub to: String,
}

impl Window {
    pub fn covers(&self, at: chrono::DateTime<chrono::Local>) -> bool {
        let rule = ScheduleRule { days: self.days.clone(), from: self.from.clone(), to: self.to.clone(), percent: 100 };
        rule.covers(at).unwrap_or(false)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Access {
    pub allow: Vec<String>,
    pub block: Vec<String>,
    /// Require this many earlier paid jobs on this host.
    pub min_completed_jobs: u32,
    /// Require this share of a returning client's jobs to have been paid in full.
    pub min_paid_percent: u32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ImagesConfig {
    pub blender: Option<String>,
    pub python: Option<String>,
    pub batch: Option<String>,
    pub allowed: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct InferenceConfig {
    pub ollama_url: Option<String>,
    pub openai_url: Option<String>,
    /// Only these models can be used.
    pub models: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Safety {
    /// Pause jobs while a rented GPU is hotter than this.
    pub max_temperature_c: Option<u32>,
    /// Treat a GPU as in use by you (do not rent it, pause jobs on it) when
    /// processes that are not FRACT jobs hold more than this much of its memory.
    pub max_foreign_gpu_memory_mb: Option<u64>,
    /// Do not start new jobs on a GPU busier than this.
    pub max_utilisation_percent: Option<u32>,
    /// Applied with nvidia-smi at start; needs privileges most accounts lack.
    pub power_limit_w: Option<u32>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SecurityConfig {
    /// What a job is kept away from, and so who may send one. The host refuses
    /// to run if this machine cannot deliver it.
    pub profile: Security,
    /// Under `restricted`, let clients who are not on the allow list use the
    /// GPU. A GPU job talks to the NVIDIA kernel driver directly, and a flaw in
    /// that driver can hand the job the machine.
    pub public_gpu: bool,
    /// Memory to leave free for everything that is not a job. Jobs are refused
    /// below it, and stopped if free memory falls below half of it. Unset means
    /// 16 GiB where the GPU shares system memory, and no check elsewhere.
    pub memory_reserve_mb: Option<u64>,
}

/// The reserve on a machine whose GPU memory is system memory.
pub const UNIFIED_RESERVE_MB: u64 = 16 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GpuConfig {
    pub enabled: bool,
    pub max_job_duration: Option<String>,
    pub accept: Vec<String>,
    pub pricing: Option<OfferPricing>,
}

impl Default for GpuConfig {
    fn default() -> Self {
        Self { enabled: true, max_job_duration: None, accept: vec![], pricing: None }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Payments {
    /// How long a quoted price is held.
    pub quote_ttl: String,
    /// How far ahead of usage the client must have paid.
    pub window: String,
    /// How long an accepted job may wait for payment or inputs, and how long a
    /// running job may wait when payments stop.
    pub timeout: String,
    /// Extra life a payment channel must have after the longest possible job.
    pub settle_margin: String,
    /// Confirmations required, by symbol; adapters have defaults.
    pub confirmations: BTreeMap<String, u32>,
}

impl Default for Payments {
    fn default() -> Self {
        Self {
            quote_ttl: "5m".into(),
            window: "30s".into(),
            timeout: "10m".into(),
            settle_margin: "6h".into(),
            confirmations: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NetSettings {
    pub listen: Vec<String>,
    pub bootstrap: Vec<String>,
    pub external: Vec<String>,
    pub relays: Vec<String>,
    /// Carry traffic for others, within `relay_limits`.
    pub relay_server: bool,
    pub relay_limits: fract_net::RelayLimits,
    /// Behind a NAT, borrow a relay from connected peers without being told one.
    pub auto_relay: bool,
    pub mdns: bool,
    /// 64 hex characters shared by the members of a private network.
    pub private_key: Option<String>,
}

impl Default for NetSettings {
    fn default() -> Self {
        Self {
            listen: vec![
                "/ip4/0.0.0.0/tcp/4610".into(),
                "/ip4/0.0.0.0/udp/4610/quic-v1".into(),
                "/ip6/::/tcp/4610".into(),
                "/ip6/::/udp/4610/quic-v1".into(),
            ],
            bootstrap: vec![],
            external: vec![],
            relays: vec![],
            relay_server: false,
            relay_limits: Default::default(),
            auto_relay: true,
            mdns: true,
            private_key: None,
        }
    }
}

impl NetSettings {
    pub fn to_net_config(&self, peers_file: std::path::PathBuf) -> Result<fract_net::NetConfig> {
        let parse = |v: &[String]| -> Result<Vec<fract_net::Multiaddr>> {
            v.iter().map(|a| a.parse().with_context(|| format!("bad multiaddr {a:?}"))).collect()
        };
        Ok(fract_net::NetConfig {
            listen: parse(&self.listen)?,
            bootstrap: parse(&self.bootstrap)?,
            external: parse(&self.external)?,
            relays: parse(&self.relays)?,
            relay_server: self.relay_server.then(|| self.relay_limits.clone()),
            auto_relay: self.auto_relay,
            client_only: false,
            mdns: self.mdns,
            peers_file: Some(peers_file),
            private_key: self.private_key.as_deref().map(fract_net::parse_private_key).transpose()?,
        })
    }
}

impl Default for HostConfig {
    fn default() -> Self {
        Self {
            name: "fract-host".into(),
            region: None,
            sandbox: "auto".into(),
            public: true,
            manual_approval: false,
            max_jobs: 1,
            max_job_duration: "6h".into(),
            workloads: vec![],
            allow_network: false,
            upload_limit_mbps: None,
            cpu_cores: None,
            ram_mb: None,
            disk_mb: None,
            keep_outputs: "24h".into(),
            accept: vec![],
            pause_outside_availability: false,
            availability: vec![],
            clients: Access::default(),
            images: ImagesConfig::default(),
            inference: InferenceConfig::default(),
            blender_path: None,
            safety: Safety { max_temperature_c: Some(85), ..Default::default() },
            security: SecurityConfig::default(),
            pricing: OfferPricing { hourly: Some("1.00".into()), ..Default::default() },
            cpu_pricing: None,
            gpu: BTreeMap::new(),
            payments: Payments::default(),
            fx: FxConfig::default(),
            net: NetSettings::default(),
        }
    }
}

impl HostConfig {
    pub fn load(path: &Path) -> Result<Self> {
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                bail!("{} does not exist; run `fract host configure` first", path.display())
            }
            Err(e) => return Err(e.into()),
        };
        let cfg: Self = toml::from_str(&text).with_context(|| format!("invalid {}", path.display()))?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        self.validate()?;
        fract_core::write_private(path, toml::to_string_pretty(self)?.as_bytes())
    }

    pub fn validate(&self) -> Result<()> {
        for d in [
            &self.max_job_duration,
            &self.keep_outputs,
            &self.payments.quote_ttl,
            &self.payments.window,
            &self.payments.timeout,
            &self.payments.settle_margin,
            &self.fx.update_interval,
        ] {
            parse_duration(d)?;
        }
        self.pricing.validate().context("[pricing]")?;
        if let Some(c) = &self.cpu_pricing {
            c.validate().context("[cpu_pricing]")?;
        }
        for (i, g) in &self.gpu {
            i.parse::<u32>().with_context(|| format!("[gpu.{i}]: index must be a number"))?;
            if let Some(p) = &g.pricing {
                p.validate().with_context(|| format!("[gpu.{i}.pricing]"))?;
            }
            if let Some(d) = &g.max_job_duration {
                parse_duration(d)?;
            }
        }
        for w in &self.workloads {
            if fract_core::proto::WorkloadKind::parse(w).is_none() {
                bail!("unknown workload kind {w:?}");
            }
        }
        if self.max_jobs == 0 {
            bail!("max_jobs must be at least 1");
        }
        ensure!(
            self.security.profile != Security::Trusted || !self.public,
            "the trusted profile is only for clients you list: set `public = false`, or use restricted or isolated"
        );
        ensure!(
            !self.allow_network || self.security.profile == Security::Trusted,
            "network access reaches your own services and your local network, so it needs the trusted profile"
        );
        self.net.to_net_config(Default::default())?;
        Ok(())
    }

    pub fn gpu_config(&self, index: u32) -> GpuConfig {
        self.gpu.get(&index.to_string()).cloned().unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn default_round_trips_and_rejects_unknown_keys() {
        let mut c = HostConfig::default();
        c.gpu.insert("0".into(), GpuConfig { accept: vec!["SOL".into()], ..Default::default() });
        let mut open = c.clone();
        open.security.profile = Security::Trusted;
        assert!(open.validate().is_err(), "a public host cannot trust everyone");
        open = c.clone();
        open.allow_network = true;
        assert!(open.validate().is_err(), "strangers never get the network");
        let t = toml::to_string_pretty(&c).unwrap();
        toml::from_str::<HostConfig>(&t).unwrap().validate().unwrap();
        assert!(toml::from_str::<HostConfig>("maxjobs = 2").is_err());
    }
}
