//! What the client remembers: its jobs (including channel keys, so deposits can
//! always be recovered) and its own experience of each host.

use anyhow::{Context, Result};
use fract_core::money::Amount;
use fract_core::proto::*;
use fract_core::signed::Signed;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobRecord {
    pub job: String,
    pub host: String,
    pub host_addrs: Vec<String>,
    pub quote: Signed<Quote>,
    pub created: u64,
    /// Client-side channel state, including its session key.
    pub channel_state: Option<serde_json::Value>,
    pub channel: Option<ChannelRef>,
    pub channel_expiry: Option<u64>,
    /// Highest total signed (channel) or sent (prepaid).
    pub committed: Amount,
    pub payments: Vec<String>,
    pub status: Option<JobStatus>,
    pub receipt: Option<Signed<UsageReceipt>>,
    pub downloaded_to: Option<PathBuf>,
    /// An interactive session: a fixed price is owed once it has run.
    #[serde(default)]
    pub session: bool,
    /// The host's settlement was seen on chain.
    pub settled: bool,
}

pub struct Store {
    dir: PathBuf,
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

impl Store {
    pub fn new(data_dir: &Path) -> Self {
        Self { dir: data_dir.join("jobs") }
    }

    fn path(&self, host: &str, job: &str) -> Result<PathBuf> {
        // Both come from the network, so neither may steer the path.
        anyhow::ensure!(valid_id(job) && valid_id(host), "invalid job id");
        Ok(self.dir.join(format!("{}-{job}.json", &host[host.len().saturating_sub(8)..])))
    }

    pub fn save(&self, r: &JobRecord) -> Result<()> {
        fract_core::write_private(&self.path(&r.host, &r.job)?, &serde_json::to_vec_pretty(r)?)
    }

    pub fn all(&self) -> Vec<JobRecord> {
        let mut v: Vec<JobRecord> = std::fs::read_dir(&self.dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| serde_json::from_slice(&std::fs::read(e.path()).ok()?).ok())
            .collect();
        v.sort_by_key(|r| r.created);
        v
    }

    /// Find a job by id or unambiguous prefix.
    pub fn find(&self, id: &str) -> Result<JobRecord> {
        let mut hits: Vec<JobRecord> = self.all().into_iter().filter(|r| r.job.starts_with(id)).collect();
        anyhow::ensure!(hits.len() < 2, "{id} matches several jobs");
        hits.pop().with_context(|| format!("no job {id}"))
    }
}

/// First-hand experience of a host. It cannot be forged by others, and it says
/// nothing about hosts never used.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct HostRecord {
    pub succeeded: u32,
    pub failed: u32,
}

impl HostRecord {
    /// 0 to 100; 50 for a host with no history.
    pub fn score(&self) -> u32 {
        ((self.succeeded as u64 + 1) * 100 / (self.succeeded as u64 + self.failed as u64 + 2)) as u32
    }
}

pub fn host_records(data_dir: &Path) -> BTreeMap<String, HostRecord> {
    std::fs::read(data_dir.join("hosts.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

pub fn record_host(data_dir: &Path, host: &str, success: bool) -> Result<()> {
    let mut all = host_records(data_dir);
    let r = all.entry(host.to_string()).or_default();
    if success {
        r.succeeded += 1;
    } else {
        r.failed += 1;
    }
    fract_core::write_private(&data_dir.join("hosts.json"), &serde_json::to_vec_pretty(&all)?)
}
