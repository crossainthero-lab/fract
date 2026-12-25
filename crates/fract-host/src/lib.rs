//! The host: quotes work at the owner's prices, admits it within the owner's
//! limits, runs it sandboxed, meters it, and collects payment to the owner's own
//! wallet.

pub mod config;
pub mod control;
mod engine;
pub mod job;
mod runner;
mod transfer;

pub use config::HostConfig;
pub use control::{control_path, send_control};
pub use job::{Funds, Job, Settlement};

use anyhow::{Context, Result};
use fract_core::money::Amount;
use fract_core::Keypair;
use fract_pay::PaymentAdapter;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// One currency the host can be paid in.
pub struct HostWallet {
    pub adapter: Arc<dyn PaymentAdapter>,
    /// The owner's receiving address.
    pub address: String,
    /// Key that pays settlement gas on chains that need it. Without it,
    /// settlements are printed for the owner to send by hand.
    pub gas_secret: Option<String>,
}

pub struct HostOptions {
    pub key: Keypair,
    pub config_path: PathBuf,
    pub data_dir: PathBuf,
    pub wallets: Vec<HostWallet>,
}

/// Run until asked to stop (control socket, SIGINT or SIGTERM).
pub async fn run(opts: HostOptions, ready: impl FnOnce(&engine::StartInfo)) -> Result<()> {
    let (host, inbound, info) = engine::Host::start(opts).await.context("host failed to start")?;
    ready(&info);
    host.serve(inbound).await
}

/// What the job records say was earned, by asset id.
#[derive(Debug, Default, serde::Serialize)]
pub struct Earnings {
    /// Collected on chain or credited by push payment.
    pub settled: Amount,
    /// Covered by a voucher but not yet on chain.
    pub pending: Amount,
    /// Billed but never paid for.
    pub unpaid: Amount,
    pub jobs: u32,
}

pub fn earnings(data_dir: &Path) -> BTreeMap<String, (fract_core::money::Asset, Earnings)> {
    let mut out = BTreeMap::new();
    for j in job::JobDirs::load_all(&data_dir.join("jobs")) {
        let (_, e) = out.entry(j.quote.asset.id()).or_insert_with(|| (j.quote.asset.clone(), Earnings::default()));
        e.jobs += 1;
        let (due, paid) = (j.due(), j.paid());
        match (&j.funds, &j.settlement) {
            (Funds::Prepaid { total, .. }, _) => e.settled = e.settled.saturating_add(*total),
            (_, Some(Settlement::Submitted { amount, .. })) => e.settled = e.settled.saturating_add(*amount),
            _ => e.pending = e.pending.saturating_add(due.min(paid)),
        }
        if j.state.is_terminal() {
            e.unpaid = e.unpaid.saturating_add(due.saturating_sub(paid));
        }
    }
    out
}
