//! A job as the host remembers it, on disk, across restarts.

use anyhow::Result;
use fract_core::billing::Charge;
use fract_core::money::Amount;
use fract_core::proto::{Agreement, ChannelRef, FileMeta, JobState, JobStatus, Quote, UsageReceipt, Voucher};
use fract_core::signed::Signed;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Funds {
    Channel {
        channel: Option<ChannelRef>,
        channel_id: Option<String>,
        /// The host's session key for this channel, where the chain needs one.
        host_key: Option<String>,
        expiry: u64,
        vouchers: Vec<Voucher>,
    },
    Prepaid {
        txids: Vec<String>,
        total: Amount,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Settlement {
    Nothing,
    Submitted {
        txid: String,
        amount: Amount,
    },
    /// No gas key configured: the owner sends these from their wallet.
    Manual {
        steps: Vec<fract_pay::PayStep>,
        amount: Amount,
    },
    Failed {
        error: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Job {
    pub id: String,
    pub client: String,
    pub quote: Quote,
    pub quote_digest: String,
    pub agreement: Signed<Agreement>,
    pub workload: fract_core::proto::Workload,
    pub inputs: Vec<FileMeta>,
    /// Inputs received and verified.
    pub received: BTreeSet<String>,
    pub state: JobState,
    pub funds: Funds,
    pub created: u64,
    pub state_since: u64,
    pub started: Option<u64>,
    pub ended: Option<u64>,
    pub billable_ms: u64,
    pub progress: Option<String>,
    pub outputs: Vec<FileMeta>,
    /// The host failed to deliver, so nothing is owed.
    #[serde(default)]
    pub waived: bool,
    pub receipt: Option<Signed<UsageReceipt>>,
    pub settlement: Option<Settlement>,
}

impl Job {
    pub fn charge(&self) -> &Charge {
        &self.quote.charge
    }

    /// Whole seconds billed, rounding a started second up.
    pub fn billable_secs(&self) -> u64 {
        self.billable_ms.div_ceil(1000)
    }

    /// Owed for work so far. A fixed price falls due only on success.
    pub fn due(&self) -> Amount {
        if self.waived || self.started.is_none() {
            return Amount::ZERO;
        }
        match self.charge() {
            Charge::Fixed { total } => {
                if self.state == JobState::Succeeded || self.workload.is_session() {
                    *total
                } else {
                    Amount::ZERO
                }
            }
            c => c.due(self.billable_secs()).min(self.quote.ceiling),
        }
    }

    pub fn paid(&self) -> Amount {
        match &self.funds {
            Funds::Channel { vouchers, .. } => vouchers.iter().map(|v| v.cumulative).max().unwrap_or(Amount::ZERO),
            Funds::Prepaid { total, .. } => *total,
        }
    }

    /// What must be covered for the job to keep running `window` more seconds.
    pub fn required_ahead(&self, window: u64) -> Amount {
        match self.charge() {
            // Half now and the balance when the result exists; a session's
            // results arrive as it runs, so all of it now.
            Charge::Fixed { total } if self.workload.is_session() => *total,
            Charge::Fixed { total } => Amount(total.0 / 2),
            c => c.due(self.billable_secs() + window / 2).min(self.quote.ceiling),
        }
    }

    /// The voucher that takes what is owed and no more. With nothing owed it is
    /// the client's zero voucher, which returns the whole deposit.
    pub fn settlement_voucher(&self) -> Option<&Voucher> {
        let Funds::Channel { vouchers, .. } = &self.funds else { return None };
        let due = self.due();
        if due == Amount::ZERO {
            return vouchers.iter().find(|v| v.cumulative == Amount::ZERO);
        }
        vouchers
            .iter()
            .filter(|v| v.cumulative >= due)
            .min_by_key(|v| v.cumulative)
            .or_else(|| vouchers.iter().max_by_key(|v| v.cumulative))
    }

    /// Rented GPUs with a device behind them; simulated test GPUs have none.
    pub fn real_gpus(&self) -> Vec<u32> {
        if self.quote.gpu_models.iter().any(|m| m.starts_with("Simulated ")) {
            return Vec::new();
        }
        self.quote.gpu_indices.clone()
    }

    pub fn status(&self) -> JobStatus {
        JobStatus {
            job: self.id.clone(),
            state: self.state.clone(),
            billable_secs: self.billable_secs(),
            due: self.due(),
            paid: self.paid(),
            progress: self.progress.clone(),
            outputs: self.outputs.clone(),
        }
    }

    pub fn set_state(&mut self, s: JobState) {
        if self.state != s {
            self.state = s;
            self.state_since = fract_core::now_unix();
        }
    }
}

pub struct JobDirs {
    pub root: PathBuf,
}

impl JobDirs {
    pub fn dir(&self, id: &str) -> PathBuf {
        self.root.join(id)
    }
    pub fn work(&self, id: &str) -> PathBuf {
        self.dir(id).join("work")
    }
    pub fn log(&self, id: &str) -> PathBuf {
        self.dir(id).join("log.txt")
    }
    pub fn save(&self, job: &Job) -> Result<()> {
        fract_core::write_private(&self.dir(&job.id).join("job.json"), &serde_json::to_vec_pretty(job)?)
    }
    pub fn load_all(root: &Path) -> Vec<Job> {
        std::fs::read_dir(root)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| std::fs::read(e.path().join("job.json")).ok())
            .filter_map(|b| match serde_json::from_slice(&b) {
                Ok(j) => Some(j),
                Err(e) => {
                    tracing::warn!("unreadable job record: {e}");
                    None
                }
            })
            .collect()
    }
}
