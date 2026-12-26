//! Running, metering, suspending and settling jobs.

use crate::config::HostConfig;
use crate::engine::{images, Host, State, Stop};
use crate::job::{Funds, Job, Settlement};
use anyhow::{Context, Result};
use fract_core::billing::Charge;
use fract_core::money::Amount;
use fract_core::now_unix;
use fract_core::proto::{FileMeta, InferenceEngine, JobState, Security, Workload};
use fract_core::units::parse_duration;
use fract_exec::sandbox::{dir_size, Running, SandboxSpec};
use fract_pay::Submission;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::watch;

pub(crate) const CLIENT_DONE: &str = "final payment received";
const LOG_LIMIT: u64 = 4 * 1024 * 1024;
/// Jobs are stopped before the disk fills, whatever their own allowance.
const DISK_FLOOR_MB: u64 = 512;
/// After a job ends, how long to wait for the client's final voucher.
const FINAL_VOUCHER_GRACE_SECS: u64 = 60;
/// How long a channel with nothing owed waits for the client's release.
const RELEASE_WAIT_SECS: u64 = 7 * 24 * 3600;

pub(crate) async fn scheduler(host: Arc<Host>) {
    let mut tick = tokio::time::interval(Duration::from_millis(200));
    loop {
        tick.tick().await;
        let max = host.config().max_jobs as usize;
        let mut st = host.lock();
        while st.running.len() < max {
            let Some(id) = st
                .jobs
                .values()
                .filter(|j| j.state == JobState::Queued && !st.running.contains_key(&j.id))
                .min_by_key(|j| j.created)
                .map(|j| j.id.clone())
            else {
                break;
            };
            let (tx, rx) = watch::channel(None);
            st.running.insert(id.clone(), tx);
            tokio::spawn(run_job(host.clone(), id, rx));
        }
    }
}

enum Work {
    Process(Running),
    /// A single prompt being answered.
    Prompt(tokio::task::JoinHandle<Result<String>>),
    /// An inference session: nothing runs between requests.
    Session,
}

struct Outcome {
    state: JobState,
    /// The host failed to deliver: nothing is owed.
    waived: bool,
}

fn outcome(state: JobState) -> Outcome {
    Outcome { state, waived: false }
}

fn host_fault(reason: impl std::fmt::Display) -> Outcome {
    Outcome { state: JobState::Failed(format!("host error: {reason}")), waived: true }
}

async fn launch(host: &Host, job: &Job) -> Result<Work> {
    let cfg = host.config();
    if let Workload::Inference { engine, model, prompt, max_tokens, session } = &job.workload {
        if *session {
            return Ok(Work::Session);
        }
        let url = match engine {
            InferenceEngine::Ollama => cfg.inference.ollama_url.clone(),
            InferenceEngine::OpenAi => cfg.inference.openai_url.clone(),
        }
        .context("the engine is no longer offered")?;
        let (engine, model) = (*engine, model.clone());
        let prompt = prompt.clone().context("no prompt given")?;
        let max = max_tokens.unwrap_or(512).min(4096);
        let gpu = !job.real_gpus().is_empty();
        let out = host.dirs.work(&job.id).join("out");
        let log = host.dirs.log(&job.id);
        return Ok(Work::Prompt(tokio::spawn(async move {
            let reply = fract_exec::inference::generate(engine, &url, &model, &prompt, max).await?;
            if gpu && fract_exec::inference::on_cpu(engine, &url, &model).await {
                anyhow::bail!("the model ran on the CPU, not the rented GPU");
            }
            tokio::fs::create_dir_all(&out).await?;
            tokio::fs::write(out.join("response.txt"), &reply.text).await?;
            tokio::fs::write(
                &log,
                format!("{} prompt tokens, {} output tokens\n", reply.prompt_tokens, reply.output_tokens),
            )
            .await?;
            Ok(reply.text)
        })));
    }
    // Memory may have gone elsewhere since the job was quoted.
    host.memory_room(&cfg, job.quote.resources.ram_mb)?;
    let plan = fract_exec::workload::plan(
        &job.workload,
        &job.inputs,
        &host.backend,
        &images(&cfg),
        !job.real_gpus().is_empty(),
    )?;
    let spec = SandboxSpec {
        id: job.id.clone(),
        work: host.dirs.work(&job.id),
        argv: plan.argv,
        image: plan.image,
        env: vec![],
        gpu_indices: job.real_gpus(),
        network: job.quote.resources.network,
        mem_mb: job.quote.resources.ram_mb,
        cpu_cores: job.quote.resources.cpu_cores,
        pids: 1024,
        read_only: plan.read_only,
        log: host.dirs.log(&job.id),
        log_limit: LOG_LIMIT,
        disk_mb: job.quote.resources.disk_mb,
        owner: host.node.peer_id().to_string(),
    };
    Ok(Work::Process(host.backend.spawn(&spec).await?))
}

/// Why the job should be suspended right now, if it should be.
fn suspend_reason(host: &Host, cfg: &HostConfig, st: &State, job: &Job, paused: Option<&str>) -> Option<&'static str> {
    let owed = match job.charge() {
        Charge::Metered { .. } => job.charge().due(job.billable_secs() + 1).min(job.quote.ceiling),
        Charge::Fixed { total } if job.workload.is_session() => *total,
        Charge::Fixed { .. } => Amount::ZERO,
    };
    if job.paid() < owed {
        return Some("awaiting payment");
    }
    for i in &job.quote.gpu_indices {
        if let Some(limit) = cfg.safety.max_temperature_c {
            let temp = st.gpus.iter().find(|g| g.index == *i).and_then(|g| g.temperature_c).unwrap_or(0);
            // Come back only once it has cooled a little, to avoid flapping.
            let limit = if paused == Some("GPU temperature limit") { limit.saturating_sub(3) } else { limit };
            if temp > limit {
                return Some("GPU temperature limit");
            }
        }
        if let Some(limit) = cfg.safety.max_foreign_gpu_memory_mb {
            if st.foreign_mb.get(i).copied().unwrap_or(0) > limit {
                return Some("the owner is using the GPU");
            }
        }
    }
    if cfg.pause_outside_availability && !host.available_now(cfg) {
        return Some("outside the availability schedule");
    }
    None
}

async fn run_job(host: Arc<Host>, id: String, mut stop: watch::Receiver<Option<Stop>>) {
    let job = {
        let mut st = host.lock();
        match st.jobs.get_mut(&id) {
            Some(j) if j.state == JobState::Queued => {
                j.set_state(JobState::Running);
                j.started = Some(now_unix());
                j.progress = None;
                let _ = host.dirs.save(j);
                j.clone()
            }
            _ => {
                st.running.remove(&id);
                return;
            }
        }
    };
    let mut work = match launch(&host, &job).await {
        Ok(w) => w,
        Err(e) => return finalize(&host, &id, None, host_fault(format!("cannot start the job: {e:#}"))).await,
    };

    let mut tick = tokio::time::interval(Duration::from_millis(250));
    let mut last = Instant::now();
    let mut paused: Option<(&'static str, Instant)> = None;
    let mut ticks = 0u64;
    let end = loop {
        tokio::select! {
            _ = tick.tick() => {}
            _ = stop.changed() => {}
        }
        ticks += 1;
        let elapsed = last.elapsed();
        last = Instant::now();
        let request = stop.borrow().clone();
        match request {
            Some(Stop::ClientCancelled) => break outcome(JobState::Cancelled("by the client".into())),
            Some(Stop::HostCancelled) => {
                break Outcome { state: JobState::Cancelled("by the host".into()), waived: true }
            }
            Some(Stop::Finished) => break outcome(JobState::Succeeded),
            Some(Stop::NoGpu) => break host_fault("the model ran on the CPU, not the rented GPU"),
            None => {}
        }

        match &mut work {
            Work::Process(p) => match p.try_wait().await {
                Ok(Some(s)) if s.success() => break outcome(JobState::Succeeded),
                Ok(Some(s))
                    if s.code == Some(fract_exec::workload::NO_GPU_EXIT)
                        && matches!(job.workload, Workload::Blender { .. })
                        && !job.real_gpus().is_empty() =>
                {
                    break host_fault("the render could not use the rented GPU")
                }
                Ok(Some(s)) if s.code.is_none() && job.quote.security == Some(Security::Isolated) => {
                    break outcome(JobState::Failed(s.text))
                }
                Ok(Some(s)) => break outcome(JobState::Failed(format!("the workload exited with {}", s.text))),
                Ok(None) => {}
                Err(e) => break host_fault(e),
            },
            Work::Prompt(h) if h.is_finished() => {
                break match h.await {
                    Ok(Ok(_)) => outcome(JobState::Succeeded),
                    Ok(Err(e)) => host_fault(format!("{e:#}")),
                    Err(e) => host_fault(e),
                };
            }
            _ => {}
        }

        let cfg = host.config();
        let max_ms = job.quote.resources.max_duration_secs.saturating_mul(1000);
        let timeout = Duration::from_secs(parse_duration(&cfg.payments.timeout).unwrap_or(600));
        let (reason, billed_ms) = {
            let mut st = host.lock();
            if let Work::Process(p) = &work {
                if ticks % 4 == 1 {
                    let pids = p.pids();
                    st.job_pids.insert(id.clone(), pids);
                }
            }
            let Some(j) = st.jobs.get_mut(&id) else { break host_fault("job record lost") };
            if paused.is_none() {
                j.billable_ms = (j.billable_ms + elapsed.as_millis() as u64).min(max_ms);
            }
            let snapshot = j.clone();
            let reason = suspend_reason(&host, &cfg, &st, &snapshot, paused.map(|p| p.0));
            if let Some(j) = st.jobs.get_mut(&id) {
                match reason {
                    Some(r) => j.set_state(JobState::Paused(r.into())),
                    None => j.set_state(JobState::Running),
                }
                if ticks.is_multiple_of(20) {
                    let _ = host.dirs.save(j);
                }
            }
            (reason, snapshot.billable_ms)
        };

        match (reason, paused) {
            (Some(r), None) => {
                if let Work::Process(p) = &work {
                    p.pause().await;
                }
                paused = Some((r, Instant::now()));
            }
            (None, Some(_)) => {
                if let Work::Process(p) = &work {
                    p.resume().await;
                }
                paused = None;
                last = Instant::now();
            }
            (Some(r), Some((_, since))) => {
                if since.elapsed() > timeout {
                    break if r == "awaiting payment" {
                        outcome(JobState::Failed("payments stopped".into()))
                    } else {
                        Outcome { state: JobState::Cancelled(format!("suspended too long: {r}")), waived: true }
                    };
                }
                paused = Some((r, since));
            }
            (None, None) => {}
        }

        if billed_ms >= max_ms {
            break match work {
                Work::Session => outcome(JobState::Succeeded),
                _ => outcome(JobState::Failed("reached the agreed maximum duration".into())),
            };
        }
        if let Work::Process(p) = &work {
            if ticks.is_multiple_of(4) {
                let dir = host.dirs.work(&id);
                let unlinked = p.unlinked_bytes(&dir);
                let measured = dir.clone();
                let used = tokio::task::spawn_blocking(move || dir_size(&measured)).await.unwrap_or(0);
                if used.saturating_add(unlinked) > job.quote.resources.disk_mb.saturating_mul(1024 * 1024) {
                    break outcome(JobState::Failed("exceeded its disk allowance".into()));
                }
                if fract_exec::hardware::disk_free_mb(&dir) < DISK_FLOOR_MB {
                    break host_fault("the host is running out of disk space");
                }
                if host.memory_reserve(&cfg).is_some_and(|r| fract_exec::hardware::memory().available_mb < r / 2) {
                    break host_fault("the host ran short of memory");
                }
            }
            if p.rss_mb() > job.quote.resources.ram_mb {
                break outcome(JobState::Failed("exceeded its memory allowance".into()));
            }
        }
    };
    finalize(&host, &id, Some(work), end).await;
}

async fn gather_outputs(host: &Host, job: &Job) -> Result<Vec<FileMeta>> {
    let work = host.dirs.work(&job.id);
    let limit = job.quote.resources.disk_mb.saturating_mul(1024 * 1024);
    let mut outputs = Vec::new();
    for (path, file, _) in fract_exec::workload::collect_outputs(&work, limit)? {
        let (size, sha256) = fract_net::files::hash_file(&file).await?;
        outputs.push(FileMeta { path, size, sha256 });
    }
    Ok(outputs)
}

async fn finalize(host: &Host, id: &str, work: Option<Work>, mut end: Outcome) {
    let has_files = matches!(work, Some(Work::Process(_) | Work::Prompt(_)));
    match work {
        Some(Work::Process(mut p)) => p.kill().await,
        Some(Work::Prompt(h)) => h.abort(),
        _ => {}
    }
    let job = host.lock().jobs.get(id).cloned();
    let Some(job) = job else { return };
    let mut outputs = Vec::new();
    if has_files && !end.waived {
        match gather_outputs(host, &job).await {
            Ok(o) => outputs = o,
            Err(e) => {
                if end.state == JobState::Succeeded {
                    end = outcome(JobState::Failed(format!("{e:#}")));
                }
            }
        }
    }
    unload_model(host, &job).await;
    // Advertise the freed slot at once.
    host.changed.notify_one();
    let mut st = host.lock();
    st.running.remove(id);
    st.job_pids.remove(id);
    if let Some(j) = st.jobs.get_mut(id) {
        j.ended = Some(now_unix());
        j.waived = end.waived;
        j.outputs = outputs;
        j.progress = None;
        j.set_state(end.state);
        if let Err(e) = host.dirs.save(j) {
            tracing::error!("cannot save job {id}: {e}");
        }
    }
}

/// Give the GPU memory back as soon as a job is done with a model, unless
/// another job still wants it.
async fn unload_model(host: &Host, job: &Job) {
    let Workload::Inference { engine: InferenceEngine::Ollama, model, .. } = &job.workload else { return };
    let cfg = host.config();
    let Some(url) = &cfg.inference.ollama_url else { return };
    let wanted = host.lock().jobs.values().any(|j| {
        j.id != job.id
            && !j.state.is_terminal()
            && matches!(&j.workload, Workload::Inference { model: m, .. } if m == model)
    });
    if !wanted {
        if let Err(e) = fract_exec::inference::unload(url, model).await {
            tracing::warn!("could not unload {model}: {e:#}");
        }
    }
}

/// Collect what finished jobs owe, straight to the owner's address.
pub(crate) async fn settlement(host: Arc<Host>) {
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    let mut retry_after: HashMap<String, Instant> = HashMap::new();
    loop {
        tick.tick().await;
        let now = now_unix();
        let pending: Vec<Job> = host
            .lock()
            .jobs
            .values()
            .filter(|j| j.state.is_terminal() && matches!(j.settlement, None | Some(Settlement::Failed { .. })))
            .cloned()
            .collect();
        for job in pending {
            if retry_after.get(&job.id).is_some_and(|t| *t > Instant::now()) {
                continue;
            }
            let ready = job.progress.as_deref() == Some(CLIENT_DONE)
                || now.saturating_sub(job.ended.unwrap_or(0)) >= FINAL_VOUCHER_GRACE_SECS;
            let result = match &job.funds {
                Funds::Prepaid { .. } | Funds::Channel { channel: None, .. } => Settlement::Nothing,
                Funds::Channel { .. } if !ready => continue,
                Funds::Channel { channel: Some(channel), host_key, .. } => match job.settlement_voucher() {
                    // Nothing owed and no release signed yet: the client may
                    // still come back for its deposit.
                    None if job.due() == Amount::ZERO
                        && now.saturating_sub(job.ended.unwrap_or(0)) < RELEASE_WAIT_SECS =>
                    {
                        continue
                    }
                    None => Settlement::Nothing,
                    Some(v) => match host.wallet_for(&job.quote.asset) {
                        Err(e) => Settlement::Failed { error: e.to_string() },
                        Ok(w) => match w
                            .adapter
                            .channel_settle(channel, v, host_key.as_deref(), w.gas_secret.as_deref())
                            .await
                        {
                            Ok(Submission::Sent(txid)) => Settlement::Submitted { txid, amount: v.cumulative },
                            Ok(Submission::Manual(steps)) => Settlement::Manual { steps, amount: v.cumulative },
                            Err(e) => Settlement::Failed { error: format!("{e:#}") },
                        },
                    },
                },
            };
            if let Settlement::Failed { error } = &result {
                tracing::warn!("settlement of job {} failed, will retry: {error}", job.id);
                retry_after.insert(job.id.clone(), Instant::now() + Duration::from_secs(30));
            }
            let mut st = host.lock();
            if let Some(j) = st.jobs.get_mut(&job.id) {
                j.settlement = Some(result);
                let _ = host.dirs.save(j);
            }
        }
    }
}
