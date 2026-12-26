//! One job from the client's side: agree, pay as it goes, collect the results and
//! check the settlement.

use crate::store::{record_host, JobRecord, Store};
use crate::{Client, ClientWallet};
use anyhow::{bail, ensure, Context, Result};
use fract_core::billing::Charge;
use fract_core::money::Amount;
use fract_core::now_unix;
use fract_core::proto::*;
use fract_core::signed::Signed;
use fract_core::PeerId;
use fract_net::files;
use fract_pay::{ChannelParams, PayStep};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Longest wait for a payment to confirm (slow chains take an hour).
const CONFIRM_TIMEOUT: Duration = Duration::from_secs(2 * 3600);
/// Longest time the host may be unreachable before giving up (the job can be
/// picked up again with `fract attach`).
const UNREACHABLE_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Debug, Clone)]
pub enum Event {
    Accepted { job: String },
    Waiting(String),
    Funded { txid: String },
    Paid { total: Amount },
    Uploaded { path: String },
    State(JobState),
    Log(String),
    Warning(String),
    Downloaded { path: PathBuf },
    Settled { verified: bool },
}

pub type Events = Arc<dyn Fn(Event) + Send + Sync>;
/// Asks the person to carry out payment steps in their own wallet and returns the
/// transaction id of the last one.
pub type PayPrompt = Arc<dyn Fn(&[PayStep]) -> Result<String> + Send + Sync>;

/// A failure of the connection rather than a refusal by the host.
fn retryable(e: &anyhow::Error) -> bool {
    let text = format!("{e:#}");
    !(text.contains("host refused") || text.contains("integrity check") || text.contains("size differs"))
        || text.contains("already being uploaded")
}

pub struct RunRequest {
    pub peer: PeerId,
    pub quote: Signed<Quote>,
    pub workload: Workload,
    /// `(name on the host, local file)`.
    pub inputs: Vec<(String, PathBuf)>,
    /// Where the host can be dialled, remembered for later commands.
    pub host_addrs: Vec<String>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct RunOutcome {
    pub job: String,
    pub state: JobState,
    pub billable_secs: u64,
    pub due: Amount,
    pub paid: Amount,
    pub files: Vec<PathBuf>,
    /// The channel was seen closed on chain (or the payments confirmed).
    pub settlement_verified: bool,
    pub receipt: Option<UsageReceipt>,
}

pub struct Session<'a> {
    client: &'a Client,
    wallet: ClientWallet,
    peer: PeerId,
    pub quote: Quote,
    pub record: JobRecord,
    pub status: JobStatus,
    events: Events,
    prompt: PayPrompt,
    log_offset: u64,
    last_state: Option<JobState>,
}

impl<'a> Session<'a> {
    /// Agree to a quote, pay the first instalment, send the inputs and start.
    pub async fn open(client: &'a Client, req: RunRequest, events: Events, prompt: PayPrompt) -> Result<Session<'a>> {
        let quote = req.quote.verify_from(&req.peer)?;
        let wallet = client.wallet(&quote.asset.id())?.clone();
        let mut inputs = Vec::new();
        for (name, local) in &req.inputs {
            ensure!(safe_relative_path(name).is_some(), "unsafe input name {name:?}");
            let (size, sha256) = files::hash_file(local).await?;
            inputs.push(FileMeta { path: name.clone(), size, sha256 });
        }
        let agreement = Agreement {
            quote_id: quote.id.clone(),
            quote_digest: req.quote.digest(),
            client: client.node.peer_id().to_string(),
            accepted_at: now_unix(),
            workload: req.workload.clone(),
            inputs: inputs.clone(),
        };
        let agreement = Signed::new(&agreement, &client.key)?;
        let Response::Accepted { job, status } = client.call(req.peer, Request::Accept { agreement }).await? else {
            bail!("unexpected reply to the agreement")
        };
        events(Event::Accepted { job: job.clone() });
        let record = JobRecord {
            job,
            host: req.peer.to_string(),
            host_addrs: req.host_addrs.clone(),
            quote: req.quote,
            created: now_unix(),
            channel_state: None,
            channel: None,
            channel_expiry: None,
            committed: Amount::ZERO,
            payments: vec![],
            status: Some(status.clone()),
            receipt: None,
            downloaded_to: None,
            session: req.workload.is_session(),
            settled: false,
        };
        Store::new(&client.data_dir).save(&record)?;
        let mut s = Session {
            client,
            wallet,
            peer: req.peer,
            quote,
            record,
            status,
            events,
            prompt,
            log_offset: 0,
            last_state: None,
        };
        s.prepare(&req.inputs, &inputs).await?;
        Ok(s)
    }

    /// Pick up a job started earlier.
    pub async fn resume(
        client: &'a Client,
        record: JobRecord,
        events: Events,
        prompt: PayPrompt,
    ) -> Result<Session<'a>> {
        let peer: PeerId = record.host.parse().context("bad host id in job record")?;
        let quote = record.quote.verify_from(&peer)?;
        let wallet = client.wallet(&quote.asset.id())?.clone();
        // Some adapters can only sign once they have looked at the chain. If it
        // is unreachable, signing reports that itself.
        if let Some(channel) = &record.channel {
            let _ = wallet.adapter.channel_status(channel).await;
        }
        let Response::Status { status } = client.call(peer, Request::Status { job: record.job.clone() }).await? else {
            bail!("unexpected reply")
        };
        Ok(Session { client, wallet, peer, quote, record, status, events, prompt, log_offset: 0, last_state: None })
    }

    fn save(&self) -> Result<()> {
        Store::new(&self.client.data_dir).save(&self.record)
    }

    fn job(&self) -> String {
        self.record.job.clone()
    }

    async fn status_call(&mut self, request: Request) -> Result<()> {
        let Response::Status { status } = self.client.call(self.peer, request).await? else {
            bail!("unexpected reply from the host")
        };
        self.observe(status)
    }

    fn observe(&mut self, status: JobStatus) -> Result<()> {
        ensure!(status.job == self.record.job, "host answered about a different job");
        if self.last_state.as_ref() != Some(&status.state) {
            self.last_state = Some(status.state.clone());
            (self.events)(Event::State(status.state.clone()));
        }
        self.record.status = Some(status.clone());
        self.status = status;
        Ok(())
    }

    fn window(&self) -> u64 {
        match self.quote.payment {
            PaymentTerms::Channel { window_secs, .. } | PaymentTerms::Prepaid { window_secs, .. } => window_secs,
        }
    }

    /// The host's count of billable seconds, never more than the time that has
    /// actually passed since we agreed.
    fn trusted_secs(&self) -> u64 {
        let elapsed = now_unix().saturating_sub(self.record.created) + 2;
        self.status.billable_secs.min(elapsed).min(self.quote.resources.max_duration_secs)
    }

    /// The total we should have committed to keep the host `window` ahead.
    fn target(&self, ahead: u64) -> Amount {
        let secs = (self.trusted_secs() + ahead).min(self.quote.resources.max_duration_secs);
        match &self.quote.charge {
            Charge::Fixed { total } if self.record.session => *total,
            Charge::Fixed { total } => Amount(total.0.div_ceil(2)),
            c => c.due(secs).min(self.quote.ceiling),
        }
    }

    /// Top up when less than half a window is covered.
    async fn keep_paid(&mut self) -> Result<()> {
        if self.status.state == JobState::PendingApproval || self.status.state.is_terminal() {
            return Ok(());
        }
        let w = self.window();
        if self.record.committed < self.target(w / 2) || self.record.committed == Amount::ZERO {
            let target = self.target(w);
            self.commit(target).await?;
        }
        Ok(())
    }

    /// Raise the total paid or signed for to `total`.
    async fn commit(&mut self, total: Amount) -> Result<()> {
        let min = self.wallet.adapter.capabilities().min_payment;
        match self.quote.payment.clone() {
            PaymentTerms::Channel { .. } => {
                let (Some(state), Some(channel)) = (&self.record.channel_state, &self.record.channel) else {
                    bail!("the channel was never opened")
                };
                let amount = total.max(min).min(self.quote.ceiling);
                let voucher = self.wallet.adapter.channel_sign(state, channel, amount)?;
                // Recorded before sending: once signed, the host may take it.
                self.record.committed = self.record.committed.max(amount);
                self.save()?;
                let job = self.job();
                self.status_call(Request::Voucher { job, voucher }).await?;
                (self.events)(Event::Paid { total: self.record.committed });
            }
            PaymentTerms::Prepaid { payee, reference, increment, confirmations, .. } => {
                let shortfall = total.saturating_sub(self.record.committed);
                if shortfall == Amount::ZERO {
                    return Ok(());
                }
                let amount =
                    shortfall.max(min).max(increment.min(self.quote.ceiling.saturating_sub(self.record.committed)));
                ensure!(
                    self.record.committed.saturating_add(amount) <= self.quote.ceiling.saturating_add(min),
                    "refusing to pay beyond the agreed maximum"
                );
                let steps = self.wallet.adapter.prepaid_steps(&payee, amount, &reference)?;
                let txid = self.execute(&steps).await?;
                self.record.committed = self.record.committed.saturating_add(amount);
                self.record.payments.push(txid.clone());
                self.save()?;
                fract_pay::wait_confirmations(
                    self.wallet.adapter.as_ref(),
                    &txid,
                    confirmations.min(1),
                    CONFIRM_TIMEOUT,
                )
                .await?;
                let proof = self.wallet.adapter.prove_payment(&txid, &payee, &reference).await?;
                let before = self.status.paid;
                let start = Instant::now();
                loop {
                    let job = self.job();
                    match self.status_call(Request::Prepay { job, proof: proof.clone() }).await {
                        Ok(()) if self.status.paid > before => break,
                        Ok(()) => (self.events)(Event::Waiting(self.status.progress.clone().unwrap_or_default())),
                        Err(e) if start.elapsed() < Duration::from_secs(120) => {
                            (self.events)(Event::Waiting(format!("{e:#}")));
                        }
                        Err(e) => return Err(e),
                    }
                    ensure!(start.elapsed() < CONFIRM_TIMEOUT, "the payment never confirmed");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
                (self.events)(Event::Paid { total: self.record.committed });
            }
        }
        Ok(())
    }

    /// Send wallet steps with the local key, or ask the person to.
    async fn execute(&mut self, steps: &[PayStep]) -> Result<String> {
        match self.wallet.secret.clone() {
            Some(secret) => {
                let mut txid = String::new();
                for (i, step) in steps.iter().enumerate() {
                    txid =
                        self.wallet.adapter.execute(&secret, step).await.with_context(|| step.description.clone())?;
                    if i + 1 < steps.len() {
                        fract_pay::wait_confirmations(self.wallet.adapter.as_ref(), &txid, 1, CONFIRM_TIMEOUT).await?;
                    }
                }
                Ok(txid)
            }
            None => {
                let prompt = self.prompt.clone();
                let steps = steps.to_vec();
                tokio::task::spawn_blocking(move || prompt(&steps)).await?
            }
        }
    }

    async fn open_channel(&mut self) -> Result<()> {
        let PaymentTerms::Channel { payee, payee_key, deposit, min_expiry_secs, .. } = self.quote.payment.clone()
        else {
            return Ok(());
        };
        let refund_to = match (&self.wallet.address, &self.wallet.secret) {
            (Some(a), _) => a.clone(),
            (None, Some(s)) => self.wallet.adapter.address_of(s)?,
            (None, None) => bail!("set a refund address with `fract wallet connect --address`"),
        };
        let params = ChannelParams {
            payee,
            payee_key,
            deposit,
            // Extra slack for confirmation time and clock differences.
            expiry: now_unix() + min_expiry_secs + 900,
            refund_to,
        };
        let draft = self.wallet.adapter.channel_prepare(&params).await?;
        // The session key must be on disk before money can depend on it.
        self.record.channel_state = Some(draft.state.clone());
        self.record.channel_expiry = Some(params.expiry);
        self.save()?;
        let txid = self.execute(&draft.funding).await?;
        self.record.payments.push(txid.clone());
        self.save()?;
        (self.events)(Event::Funded { txid: txid.clone() });

        let start = Instant::now();
        let channel = loop {
            match self.wallet.adapter.channel_opened(&draft.state, &txid).await {
                Ok(c) => break c,
                Err(e) if start.elapsed() > CONFIRM_TIMEOUT => return Err(e.context("the channel never appeared")),
                Err(_) => tokio::time::sleep(Duration::from_secs(1)).await,
            }
        };
        self.record.channel = Some(channel.clone());
        self.save()?;
        loop {
            let job = self.job();
            match self.status_call(Request::OpenChannel { job, channel: channel.clone() }).await {
                Ok(()) if self.status.progress.as_deref() == Some("channel open") => break,
                Ok(()) if self.status.state.is_terminal() => bail!("the job was {}", self.status.state.label()),
                Ok(()) => (self.events)(Event::Waiting(self.status.progress.clone().unwrap_or_default())),
                Err(e) if format!("{e:#}").contains("cannot read the channel yet") => {
                    (self.events)(Event::Waiting("waiting for the host to see the channel".into()));
                }
                Err(e) => return Err(e),
            }
            ensure!(start.elapsed() < CONFIRM_TIMEOUT, "the channel never confirmed");
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        Ok(())
    }

    async fn prepare(&mut self, local: &[(String, PathBuf)], metas: &[FileMeta]) -> Result<()> {
        if self.status.state == JobState::PendingApproval {
            (self.events)(Event::Waiting("waiting for the host operator to approve".into()));
        }
        while self.status.state == JobState::PendingApproval {
            tokio::time::sleep(Duration::from_secs(2)).await;
            let job = self.job();
            self.status_call(Request::Status { job }).await?;
        }
        ensure!(!self.status.state.is_terminal(), "the job was {}", self.status.state.label());
        self.open_channel().await?;
        let w = self.window();
        let first = self.target(w);
        self.commit(first).await?;
        ensure!(
            self.status.state == JobState::AwaitingInputs,
            "the host did not accept the payment (job is {})",
            self.status.state.label()
        );
        let mut control = self.client.node.streams();
        for ((_, path), meta) in local.iter().zip(metas) {
            // A dropped connection resumes where it left off.
            let mut since = Instant::now();
            loop {
                match files::upload(&mut control, self.peer, &self.record.job, meta, path).await {
                    Ok(()) => break,
                    Err(e) if retryable(&e) && since.elapsed() < UNREACHABLE_TIMEOUT => {
                        (self.events)(Event::Warning(format!("upload interrupted, resuming: {e:#}")));
                        tokio::time::sleep(Duration::from_secs(2)).await;
                        // The host may have finished it as the reply was lost.
                        let job = self.job();
                        if self.status_call(Request::Status { job }).await.is_ok() {
                            since = Instant::now();
                        }
                    }
                    Err(e) if format!("{e:#}").contains("already received") => break,
                    Err(e) => return Err(e),
                }
            }
            (self.events)(Event::Uploaded { path: meta.path.clone() });
        }
        let job = self.job();
        self.status_call(Request::Start { job }).await
    }

    async fn pull_logs(&mut self) -> Result<()> {
        // Bounded so a chatty job cannot starve payments.
        for _ in 0..4 {
            let request = Request::Logs { job: self.job(), offset: self.log_offset };
            let Response::Logs { data, next_offset, .. } = self.client.call(self.peer, request).await? else {
                break;
            };
            if data.is_empty() {
                break;
            }
            self.log_offset = next_offset;
            (self.events)(Event::Log(data));
        }
        Ok(())
    }

    /// One round: progress, logs, payment. Returns true when the job is over.
    pub async fn tick(&mut self) -> Result<bool> {
        let job = self.job();
        self.status_call(Request::Status { job }).await?;
        self.pull_logs().await?;
        self.keep_paid().await?;
        Ok(self.status.state.is_terminal())
    }

    /// Follow the job to its end, then settle and collect. A message on `cancel`
    /// stops the job.
    pub async fn wait(mut self, out: &Path, mut cancel: tokio::sync::watch::Receiver<bool>) -> Result<RunOutcome> {
        let mut unreachable_since: Option<Instant> = None;
        let mut cancelled = false;
        loop {
            if *cancel.borrow_and_update() && !cancelled {
                cancelled = true;
                let job = self.job();
                self.status_call(Request::Cancel { job }).await?;
            }
            match self.tick().await {
                Ok(true) => break,
                Ok(false) => unreachable_since = None,
                Err(e) => {
                    let since = *unreachable_since.get_or_insert_with(Instant::now);
                    if since.elapsed() > UNREACHABLE_TIMEOUT {
                        return Err(e.context(format!("lost the host; resume with `fract attach {}`", self.record.job)));
                    }
                    (self.events)(Event::Warning(format!("{e:#}")));
                }
            }
            tokio::time::sleep(Duration::from_millis(700)).await;
        }
        self.complete(out).await
    }

    pub async fn infer(&mut self, prompt: &str, max_tokens: Option<u32>) -> Result<InferenceReply> {
        let request = Request::Infer { job: self.job(), prompt: prompt.into(), max_tokens };
        let Response::Infer { reply, status } = self.client.call(self.peer, request).await? else {
            bail!("unexpected reply to a prompt")
        };
        self.observe(status)?;
        Ok(reply)
    }

    /// End an inference session.
    pub async fn finish(mut self, out: &Path) -> Result<RunOutcome> {
        let job = self.job();
        self.status_call(Request::Finish { job }).await?;
        for _ in 0..100 {
            if self.tick().await? {
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        self.complete(out).await
    }

    /// Pay what is owed, download and verify the results, keep the receipt and
    /// check the settlement happened.
    pub async fn complete(mut self, out: &Path) -> Result<RunOutcome> {
        ensure!(self.status.state.is_terminal(), "the job has not finished");
        self.pull_logs().await.ok();
        let elapsed = now_unix().saturating_sub(self.record.created) + 2;
        let allowed = match &self.quote.charge {
            Charge::Fixed { total }
                if self.status.state == JobState::Succeeded || self.record.session && self.status.billable_secs > 0 =>
            {
                *total
            }
            Charge::Fixed { .. } => Amount::ZERO,
            c => c.due(elapsed.min(self.quote.resources.max_duration_secs)).min(self.quote.ceiling),
        };
        let due = self.status.due.min(allowed);
        if self.status.due > allowed {
            (self.events)(Event::Warning(format!(
                "the host bills {} but the time that passed only justifies {}; paying the latter",
                self.quote.asset.fmt_amount(self.status.due),
                self.quote.asset.fmt_amount(allowed)
            )));
        }
        if due > Amount::ZERO {
            match self.quote.payment {
                // The exact final total; the host settles with this one.
                PaymentTerms::Channel { .. } if self.record.channel.is_some() => self.commit(due).await?,
                PaymentTerms::Prepaid { .. } if self.record.committed < due => self.commit(due).await?,
                _ => {}
            }
        } else if let Err(e) = self.release().await {
            (self.events)(Event::Warning(format!("the host would not release the deposit: {e:#}")));
        }
        let job = self.job();
        self.status_call(Request::Finish { job }).await?;

        let mut saved = Vec::new();
        if !self.status.outputs.is_empty() {
            let total: u64 = self.status.outputs.iter().fold(0, |a, f| a.saturating_add(f.size));
            ensure!(
                total <= self.quote.resources.disk_mb.saturating_mul(1024 * 1024)
                    && self.status.outputs.len() <= 20_000,
                "the host reports more output than the job could produce"
            );
            let mut control = self.client.node.streams();
            for meta in self.status.outputs.clone() {
                let rel = safe_relative_path(&meta.path)
                    .with_context(|| format!("host sent an unsafe file name {:?}", meta.path))?;
                let dest = out.join(rel);
                if let Some(dir) = dest.parent() {
                    tokio::fs::create_dir_all(dir).await?;
                }
                let since = Instant::now();
                while let Err(e) = files::download(&mut control, self.peer, &self.record.job, &meta, &dest).await {
                    if !retryable(&e) || since.elapsed() > UNREACHABLE_TIMEOUT {
                        return Err(e.context(format!("fetch the rest with `fract download {}`", self.record.job)));
                    }
                    (self.events)(Event::Warning(format!("download interrupted, resuming: {e:#}")));
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
                (self.events)(Event::Downloaded { path: dest.clone() });
                saved.push(dest);
            }
            self.record.downloaded_to = Some(out.to_path_buf());
        }

        let job = self.job();
        let receipt = match self.client.call(self.peer, Request::Receipt { job }).await? {
            Response::Receipt { receipt } => {
                let r = receipt.verify_from(&self.peer).context("the receipt is not signed by the host")?;
                ensure!(
                    r.job == self.record.job && r.quote_digest == self.record.quote.digest(),
                    "receipt is for another job"
                );
                ensure!(r.asset == self.quote.asset && r.due <= self.quote.ceiling, "receipt exceeds the agreement");
                self.record.receipt = Some(receipt);
                Some(r)
            }
            _ => None,
        };

        let verified = self.verify_settlement(due, Duration::from_secs(45)).await;
        self.record.settled = verified;
        self.save()?;
        (self.events)(Event::Settled { verified });

        match &self.status.state {
            JobState::Succeeded => record_host(&self.client.data_dir, &self.record.host, true)?,
            JobState::Failed(r) if r.starts_with("host") || r.contains("the host restarted") => {
                record_host(&self.client.data_dir, &self.record.host, false)?
            }
            JobState::Cancelled(r) if r == "by the host" || r.starts_with("suspended") => {
                record_host(&self.client.data_dir, &self.record.host, false)?
            }
            _ => {}
        }
        Ok(RunOutcome {
            job: self.record.job.clone(),
            state: self.status.state.clone(),
            billable_secs: self.status.billable_secs,
            due,
            paid: self.record.committed,
            files: saved,
            settlement_verified: verified,
            receipt,
        })
    }

    /// Nothing is owed: sign for zero, so the host can return the deposit now
    /// instead of leaving it locked until the channel expires.
    async fn release(&mut self) -> Result<()> {
        let (Some(state), Some(channel)) = (&self.record.channel_state, &self.record.channel) else {
            return Ok(());
        };
        let voucher = self.wallet.adapter.channel_sign(state, channel, Amount::ZERO)?;
        let job = self.job();
        self.status_call(Request::Voucher { job, voucher }).await
    }

    async fn verify_settlement(&self, due: Amount, wait: Duration) -> bool {
        match &self.quote.payment {
            PaymentTerms::Channel { .. } => {
                // No channel means no money ever left the wallet.
                let Some(channel) = &self.record.channel else { return due == Amount::ZERO };
                let start = Instant::now();
                while start.elapsed() < wait {
                    if self.wallet.adapter.channel_status(channel).await.is_ok_and(|s| s.closed) {
                        return true;
                    }
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
                false
            }
            PaymentTerms::Prepaid { .. } => {
                for txid in &self.record.payments {
                    if !self.wallet.adapter.confirmations(txid).await.is_ok_and(|c| c > 0) {
                        return false;
                    }
                }
                self.record.committed >= due
            }
        }
    }
}

impl Client {
    /// Take back an expired channel's deposit.
    pub async fn refund(&self, record: &JobRecord) -> Result<fract_pay::Submission> {
        let peer: PeerId = record.host.parse()?;
        let quote = record.quote.verify_from(&peer)?;
        let wallet = self.wallet(&quote.asset.id())?;
        let (Some(state), Some(channel)) = (&record.channel_state, &record.channel) else {
            bail!("this job has no channel to refund")
        };
        let status = wallet.adapter.channel_status(channel).await?;
        ensure!(!status.closed, "the channel is already closed");
        wallet.adapter.channel_refund(state, channel, wallet.secret.as_deref()).await
    }

    pub async fn cancel(&self, record: &JobRecord) -> Result<JobStatus> {
        let peer: PeerId = record.host.parse()?;
        match self.call(peer, Request::Cancel { job: record.job.clone() }).await? {
            Response::Status { status } => Ok(status),
            _ => bail!("unexpected reply"),
        }
    }

    /// Current state and log from the host.
    pub async fn status_and_logs(&self, record: &JobRecord, offset: u64) -> Result<(JobStatus, String, u64, bool)> {
        let peer: PeerId = record.host.parse()?;
        let Response::Status { status } = self.call(peer, Request::Status { job: record.job.clone() }).await? else {
            bail!("unexpected reply")
        };
        let Response::Logs { data, next_offset, eof } =
            self.call(peer, Request::Logs { job: record.job.clone(), offset }).await?
        else {
            bail!("unexpected reply")
        };
        Ok((status, data, next_offset, eof))
    }

    /// Sign a rating tied to the host's own receipt and hand it to `to`.
    pub async fn rate(&self, record: &JobRecord, positive: bool, to: PeerId) -> Result<()> {
        let receipt = record.receipt.clone().context("no receipt for that job yet")?;
        let attestation = Attestation { receipt, rater: self.node.peer_id().to_string(), positive, at: now_unix() };
        let attestation = Signed::new(&attestation, &self.key)?;
        match self.call(to, Request::Rate { attestation }).await? {
            Response::Ok => Ok(()),
            _ => bail!("the rating was not stored"),
        }
    }
}
