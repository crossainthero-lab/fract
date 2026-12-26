//! Admission: who may rent what, at which price, and whether they have paid.

use crate::config::HostConfig;
use crate::job::{Funds, Job, JobDirs, Settlement};
use crate::{HostOptions, HostWallet};
use anyhow::{anyhow, bail, ensure, Context, Result};
use chrono::Local;
use fract_core::money::Amount;
use fract_core::proto::*;
use fract_core::signed::Signed;
use fract_core::units::{format_duration, parse_duration};
use fract_core::{now_unix, Keypair, PeerId};
use fract_exec::{hardware, Backend, Gpu, Hardware};
use fract_net::{Inbound, Node};
use fract_pay::random_hex;
use fract_pricing::{quote_price, FxOracle, OfferPricing, QuoteContext};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};
use std::time::Duration;
use tokio::sync::{mpsc, watch};

const MAX_PENDING_PER_CLIENT: usize = 10;
/// Longest a stopping host stays reachable for the clients it cancelled.
const STOP_LINGER: Duration = Duration::from_secs(10);
const MAX_PENDING: usize = 500;
const MAX_INPUT_FILES: usize = 1000;
const AD_TTL_SECS: u64 = 180;
const UNPAID_TIMEOUT: &str = "timed out waiting for the client";
const UNPAID_COOLDOWN_SECS: u64 = 3600;

pub struct StartInfo {
    pub peer_id: String,
    pub addresses: Vec<String>,
    pub sandbox: String,
    pub workloads: Vec<WorkloadKind>,
    pub gpus: usize,
    pub public: bool,
    pub currencies: Vec<String>,
}

pub(crate) struct Pending {
    quote: Quote,
    digest: String,
    host_key: Option<String>,
}

pub(crate) struct State {
    pub jobs: BTreeMap<String, Job>,
    pub quotes: HashMap<String, Pending>,
    /// Channel ids and transaction ids already counted towards some job.
    pub used: BTreeSet<String>,
    /// Stop signals of running jobs; the value is the reason.
    pub running: HashMap<String, watch::Sender<Option<Stop>>>,
    pub gpus: Vec<Gpu>,
    /// MiB of each GPU's memory held by processes that are not our jobs.
    pub foreign_mb: HashMap<u32, u64>,
    /// Process ids of our own jobs.
    pub job_pids: HashMap<String, Vec<u32>>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Stop {
    ClientCancelled,
    HostCancelled,
    Finished,
    /// The rented GPU turned out not to be doing the work.
    NoGpu,
}

pub struct Host {
    pub(crate) key: Keypair,
    pub(crate) node: Node,
    pub(crate) config_path: PathBuf,
    pub(crate) data_dir: PathBuf,
    pub(crate) cfg: RwLock<Arc<HostConfig>>,
    pub(crate) fx: RwLock<Arc<FxOracle>>,
    pub(crate) wallets: Vec<HostWallet>,
    pub(crate) backend: Backend,
    pub(crate) hardware: Hardware,
    pub(crate) dirs: JobDirs,
    pub(crate) state: Mutex<State>,
    pub(crate) shutdown: watch::Sender<bool>,
    /// Set once the host is on its way out: no new work, no new advertisement.
    stopping: AtomicBool,
    /// Why GPUs cannot be used by jobs, if a start-up test found that they cannot.
    gpu_unusable: Option<String>,
    /// Signalled when what the host offers changes.
    pub(crate) changed: tokio::sync::Notify,
}

fn normalise_id(txid: &str) -> String {
    // Chains accept hex with or without `0x` and in either case; count it once.
    let bare = txid.strip_prefix("0x").or_else(|| txid.strip_prefix("0X")).unwrap_or(txid);
    if bare.bytes().all(|b| b.is_ascii_hexdigit()) {
        bare.to_ascii_lowercase()
    } else {
        txid.to_string()
    }
}

struct Selection {
    gpus: Vec<Gpu>,
    cards: Vec<OfferPricing>,
    max_secs: u64,
}

impl Host {
    pub(crate) async fn start(opts: HostOptions) -> Result<(Arc<Host>, mpsc::Receiver<Inbound>, StartInfo)> {
        let cfg = HostConfig::load(&opts.config_path)?;
        ensure!(
            !opts.wallets.is_empty(),
            "no receiving wallet: run `fract wallet connect <currency> --address <addr>`"
        );
        for w in &opts.wallets {
            w.adapter
                .validate_address(&w.address)
                .with_context(|| format!("receiving address for {}", w.adapter.asset()))?;
        }
        std::fs::create_dir_all(&opts.data_dir)?;
        let data_dir = std::fs::canonicalize(&opts.data_dir)?;
        crate::control::ensure_not_running(&data_dir).await?;

        // Fail closed: no backend that meets the profile, no host.
        let backend = fract_exec::security::assess(
            cfg.security.profile,
            &cfg.sandbox,
            cfg.public,
            &data_dir.join("vm"),
            &vm_images(&cfg),
        )
        .require()?;
        let hardware = hardware::discover(&data_dir);
        if let Some(watts) = cfg.safety.power_limit_w {
            for g in &hardware.gpus {
                if let Err(e) = hardware::set_power_limit(g.index, watts) {
                    tracing::warn!("GPU {}: power limit not applied: {e}", g.index);
                }
            }
        }
        if matches!(backend, Backend::Bubblewrap { cgroups: false }) {
            tracing::warn!("no user cgroups: CPU and process limits are not enforced");
        }

        let dirs = JobDirs { root: data_dir.join("jobs") };
        std::fs::create_dir_all(&dirs.root)?;
        let used: BTreeSet<String> = std::fs::read(data_dir.join("used.json"))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        let mut jobs = BTreeMap::new();
        let records = JobDirs::load_all(&dirs.root);
        // A process killed outright may have left a container or scope running.
        let unfinished: Vec<String> = records.iter().filter(|j| !j.state.is_terminal()).map(|j| j.id.clone()).collect();
        fract_exec::sandbox::clean_up_leftovers(&backend, &opts.key.public().to_peer_id().to_string(), &unfinished);
        for j in &records {
            let _ = std::fs::remove_dir_all(dirs.dir(&j.id).join("vm"));
        }
        for mut j in records {
            // Anything unfinished died with the previous process: the host's fault.
            if !j.state.is_terminal() {
                j.waived = true;
                j.ended = Some(now_unix());
                j.set_state(JobState::Failed("the host restarted".into()));
                // A channel stays open for the client to take its deposit back.
                if !matches!(j.funds, Funds::Channel { .. }) {
                    j.settlement = Some(Settlement::Nothing);
                }
                dirs.save(&j)?;
            }
            jobs.insert(j.id.clone(), j);
        }

        let mut net = cfg.net.to_net_config(data_dir.join("peers.json"))?;
        if !cfg.public {
            net.mdns = false;
        }
        let (node, inbound) = Node::start(opts.key.clone(), net).await?;
        let addresses = node.wait_listening().await.unwrap_or_default();
        let mut workloads = fract_exec::workload::supported(&backend, &images(&cfg));
        if offers_inference(&cfg) {
            workloads.push(WorkloadKind::Inference);
        }
        workloads.retain(|k| allowed_by(&cfg, *k));
        ensure!(
            cfg.security.profile != Security::Isolated || cfg.cpu_pricing.is_some() || offers_inference(&cfg),
            "isolated jobs run in a virtual machine without a GPU: set a price for them with --cpu-hourly"
        );
        let info = StartInfo {
            peer_id: node.peer_id().to_string(),
            addresses: addresses.iter().map(ToString::to_string).collect(),
            sandbox: backend.name(),
            workloads,
            gpus: hardware.gpus.len(),
            public: cfg.public,
            currencies: opts.wallets.iter().map(|w| w.adapter.asset().id()).collect(),
        };
        let gpu_unusable = check_gpu_passthrough(&backend, &cfg, &hardware, &data_dir).await;
        if let Some(why) = &gpu_unusable {
            tracing::warn!("GPU jobs are refused: {why}");
        }
        let (shutdown, _) = watch::channel(false);
        let host = Arc::new(Host {
            key: opts.key,
            node,
            config_path: opts.config_path,
            data_dir,
            fx: RwLock::new(Arc::new(FxOracle::new(cfg.fx.clone())?)),
            cfg: RwLock::new(Arc::new(cfg)),
            wallets: opts.wallets,
            backend,
            state: Mutex::new(State {
                jobs,
                quotes: HashMap::new(),
                used,
                running: HashMap::new(),
                gpus: hardware.gpus.clone(),
                foreign_mb: HashMap::new(),
                job_pids: HashMap::new(),
            }),
            hardware,
            dirs,
            shutdown,
            stopping: AtomicBool::new(false),
            gpu_unusable,
            changed: tokio::sync::Notify::new(),
        });
        Ok((host, inbound, info))
    }

    pub(crate) fn config(&self) -> Arc<HostConfig> {
        self.cfg.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub(crate) fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn reload(&self) -> Result<()> {
        let cfg = HostConfig::load(&self.config_path)?;
        *self.fx.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(FxOracle::new(cfg.fx.clone())?);
        *self.cfg.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(cfg);
        Ok(())
    }

    pub(crate) fn save_used(&self, used: &BTreeSet<String>) -> Result<()> {
        fract_core::write_private(&self.data_dir.join("used.json"), &serde_json::to_vec(used)?)
    }

    pub(crate) fn wallet_for(&self, asset: &fract_core::money::Asset) -> Result<&HostWallet> {
        self.wallets.iter().find(|w| w.adapter.asset() == asset).context("that currency is no longer configured")
    }

    pub(crate) async fn serve(self: Arc<Self>, mut inbound: mpsc::Receiver<Inbound>) -> Result<()> {
        let mut stop = self.shutdown.subscribe();
        let background = [
            tokio::spawn(crate::transfer::serve(self.clone())),
            tokio::spawn(crate::control::serve(self.clone())),
            tokio::spawn(crate::runner::scheduler(self.clone())),
            tokio::spawn(crate::runner::settlement(self.clone())),
            tokio::spawn(self.clone().monitor()),
        ];
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        loop {
            tokio::select! {
                Some(i) = inbound.recv() => self.answer(i),
                _ = stop.changed() => break,
                _ = tokio::signal::ctrl_c() => break,
                _ = term.recv() => break,
            }
        }
        tracing::info!("stopping");
        self.stopping.store(true, Ordering::SeqCst);
        let _ = self.node.withdraw().await;
        let cancelled = self.cancel_all();
        if !cancelled.is_empty() {
            // Stay reachable so that clients learn their job was cancelled and
            // can release their deposits. A second signal leaves at once.
            let deadline = tokio::time::sleep(STOP_LINGER);
            tokio::pin!(deadline);
            let mut tick = tokio::time::interval(Duration::from_millis(200));
            let mut settled_at = None;
            loop {
                tokio::select! {
                    Some(i) = inbound.recv() => self.answer(i),
                    _ = tick.tick() => {
                        if self.all_settled(&cancelled) {
                            // A moment more for the last receipt to be fetched.
                            let since = *settled_at.get_or_insert_with(std::time::Instant::now);
                            if since.elapsed() > Duration::from_secs(2) {
                                break;
                            }
                        }
                    }
                    _ = &mut deadline => break,
                    _ = tokio::signal::ctrl_c() => break,
                    _ = term.recv() => break,
                }
            }
        }
        for t in background {
            t.abort();
        }
        self.node.shutdown().await;
        crate::control::remove(&self.data_dir);
        Ok(())
    }

    fn answer(self: &Arc<Self>, i: Inbound) {
        let host = self.clone();
        tokio::spawn(async move {
            let response =
                host.handle(i.peer, i.request).await.unwrap_or_else(|e| Response::error("refused", format!("{e:#}")));
            let _ = i.reply.send(response);
        });
    }

    /// Cancel every unfinished job, returning their ids.
    fn cancel_all(&self) -> Vec<String> {
        let mut st = self.lock();
        let State { jobs, running, .. } = &mut *st;
        let mut ids = Vec::new();
        for job in jobs.values_mut().filter(|j| !j.state.is_terminal()) {
            if let Err(e) = self.cancel(job, running, Stop::HostCancelled) {
                tracing::error!("cannot cancel job {}: {e}", job.id);
            }
            ids.push(job.id.clone());
        }
        ids
    }

    fn all_settled(&self, ids: &[String]) -> bool {
        let st = self.lock();
        st.running.is_empty() && ids.iter().all(|id| st.jobs.get(id).is_some_and(|j| j.settlement.is_some()))
    }

    /// Watch the GPUs and keep the advertisement current.
    async fn monitor(self: Arc<Self>) {
        let mut tick = tokio::time::interval(Duration::from_secs(2));
        let mut seq_at = 0u64;
        let mut last_ad = String::new();
        loop {
            tokio::select! {
                _ = tick.tick() => {}
                _ = self.changed.notified() => {}
            }
            let (gpus, apps) =
                tokio::task::spawn_blocking(|| (hardware::gpus(), hardware::compute_apps())).await.unwrap_or_default();
            {
                let mut st = self.lock();
                let ours: BTreeSet<u32> = st.job_pids.values().flatten().copied().collect();
                // Memory held for a job by a container or by the inference server is
                // not in our process tree, so those GPUs cannot be judged.
                let containers = matches!(self.backend, Backend::Oci { .. });
                let opaque_gpus: BTreeSet<u32> = st
                    .running
                    .keys()
                    .filter_map(|id| st.jobs.get(id))
                    .filter(|j| containers || matches!(j.workload, Workload::Inference { .. }))
                    .flat_map(|j| j.quote.gpu_indices.clone())
                    .collect();
                st.foreign_mb = gpus
                    .iter()
                    .filter(|g| !opaque_gpus.contains(&g.index))
                    .map(|g| {
                        let mb = apps.iter().filter(|a| a.0 == g.uuid && !ours.contains(&a.1)).map(|a| a.2).sum();
                        (g.index, mb)
                    })
                    .collect();
                if !gpus.is_empty() {
                    st.gpus = gpus;
                }
                let now = now_unix();
                st.quotes.retain(|_, p| p.quote.expires > now);
            }
            self.expire_waiting();
            let cfg = self.config();
            if cfg.public && !self.stopping.load(Ordering::SeqCst) {
                let ad = self.build_ad();
                // Re-sign when something changed or the old one is getting stale.
                let body =
                    serde_json::to_string(&(&ad.name, &ad.gpus, &ad.workloads, &ad.models, ad.open_slots, &ad.addrs))
                        .unwrap_or_default();
                if body != last_ad || now_unix().saturating_sub(seq_at) > AD_TTL_SECS / 3 {
                    last_ad = body;
                    seq_at = now_unix();
                    match Signed::new(&ad, &self.key) {
                        Ok(s) => {
                            if let Err(e) = self.node.advertise(s).await {
                                tracing::warn!("cannot advertise: {e}");
                            }
                        }
                        Err(e) => tracing::warn!("cannot sign advertisement: {e}"),
                    }
                }
            } else {
                let _ = self.node.withdraw().await;
            }
        }
    }

    /// Release hardware held by jobs that never paid, uploaded or got approval.
    fn expire_waiting(&self) {
        let cfg = self.config();
        let timeout = parse_duration(&cfg.payments.timeout).unwrap_or(600);
        let keep = parse_duration(&cfg.keep_outputs).unwrap_or(86_400);
        let now = now_unix();
        let mut st = self.lock();
        for j in st.jobs.values_mut() {
            let waiting =
                matches!(j.state, JobState::PendingApproval | JobState::AwaitingPayment | JobState::AwaitingInputs);
            if waiting && now.saturating_sub(j.state_since) > timeout {
                j.ended = Some(now);
                j.set_state(JobState::Cancelled(UNPAID_TIMEOUT.into()));
                let _ = self.dirs.save(j);
            }
            if j.state.is_terminal() && j.ended.is_some_and(|e| now.saturating_sub(e) > keep) {
                for part in ["work", "incoming"] {
                    let _ = fract_exec::sandbox::remove_tree(&self.dirs.dir(&j.id).join(part));
                }
            }
        }
    }

    pub(crate) fn available_now(&self, cfg: &HostConfig) -> bool {
        cfg.availability.is_empty() || cfg.availability.iter().any(|w| w.covers(Local::now()))
    }

    fn check_client(&self, cfg: &HostConfig, client: &str) -> Result<()> {
        ensure!(!cfg.clients.block.iter().any(|c| c == client), "this host does not accept your identity");
        let listed = cfg.clients.allow.iter().any(|c| c == client);
        if !cfg.public || cfg.security.profile == Security::Trusted {
            ensure!(listed, "this is a private host and your client id is not on its allow list");
        }
        if listed {
            return Ok(());
        }
        let st = self.lock();
        let history: Vec<&Job> =
            st.jobs.values().filter(|j| j.client == client && j.started.is_some() && j.state.is_terminal()).collect();
        let paid = history.iter().filter(|j| j.paid() >= j.due()).count() as u32;
        ensure!(
            paid >= cfg.clients.min_completed_jobs,
            "this host requires {} earlier paid jobs",
            cfg.clients.min_completed_jobs
        );
        if !history.is_empty() {
            let percent = paid * 100 / history.len() as u32;
            ensure!(percent >= cfg.clients.min_paid_percent, "your payment record with this host is below its minimum");
        }
        Ok(())
    }

    fn allocated(st: &State) -> BTreeSet<u32> {
        st.jobs.values().filter(|j| !j.state.is_terminal()).flat_map(|j| j.quote.gpu_indices.clone()).collect()
    }

    fn active_jobs(st: &State) -> u32 {
        st.jobs.values().filter(|j| !j.state.is_terminal()).count() as u32
    }

    /// Why a GPU cannot be rented right now, if anything.
    pub(crate) fn gpu_blocked(cfg: &HostConfig, st: &State, g: &Gpu) -> Option<&'static str> {
        if !cfg.gpu_config(g.index).enabled {
            return Some("disabled");
        }
        if Self::allocated(st).contains(&g.index) {
            return Some("rented");
        }
        if cfg.safety.max_foreign_gpu_memory_mb.is_some_and(|m| st.foreign_mb.get(&g.index).copied().unwrap_or(0) > m) {
            return Some("in use by the owner");
        }
        if cfg.safety.max_utilisation_percent.is_some_and(|m| g.utilisation_percent.unwrap_or(0) > m) {
            return Some("busy");
        }
        if cfg.safety.max_temperature_c.is_some_and(|m| g.temperature_c.unwrap_or(0) > m) {
            return Some("too hot");
        }
        None
    }

    /// Free memory a job may not eat into, if this host keeps such a reserve.
    pub(crate) fn memory_reserve(&self, cfg: &HostConfig) -> Option<u64> {
        let unified = self.hardware.gpus.iter().any(|g| g.unified);
        cfg.security.memory_reserve_mb.or(unified.then_some(crate::config::UNIFIED_RESERVE_MB))
    }

    /// Refuse work that would leave the rest of the machine short of memory.
    pub(crate) fn memory_room(&self, cfg: &HostConfig, job_mb: u64) -> Result<()> {
        let Some(reserve) = self.memory_reserve(cfg) else { return Ok(()) };
        let memory = hardware::memory();
        ensure!(
            memory.available_mb >= reserve.saturating_add(job_mb),
            "not enough free memory: {} MiB is available and {} MiB must stay free",
            memory.available_mb,
            reserve
        );
        // On shared memory, a full swap means the machine is already struggling.
        ensure!(
            !self.hardware.gpus.iter().any(|g| g.unified) || memory.swap_used_percent() <= 85,
            "the host's swap is nearly full"
        );
        Ok(())
    }

    /// Where the GPU shares system memory, only what jobs may use counts.
    fn usable_vram(&self, cfg: &HostConfig, g: &Gpu) -> u64 {
        if !g.unified {
            return g.vram_mb;
        }
        let reserve = self.memory_reserve(cfg).unwrap_or(0);
        g.vram_mb.saturating_sub(reserve).min(cfg.ram_mb.unwrap_or(u64::MAX))
    }

    fn accepted_assets(&self, cfg: &HostConfig, per_gpu: &[String]) -> Vec<fract_core::money::Asset> {
        let list = if per_gpu.is_empty() { &cfg.accept } else { per_gpu };
        self.wallets
            .iter()
            .map(|w| w.adapter.asset().clone())
            .filter(|a| list.is_empty() || list.iter().any(|s| a.matches(s)))
            .collect()
    }

    fn workloads(&self, cfg: &HostConfig) -> Vec<WorkloadKind> {
        let mut kinds = fract_exec::workload::supported(&self.backend, &images(cfg));
        if offers_inference(cfg) {
            kinds.push(WorkloadKind::Inference);
        }
        kinds.retain(|k| allowed_by(cfg, *k));
        kinds
    }

    pub(crate) fn build_ad(&self) -> Advertisement {
        let cfg = self.config();
        let now = now_unix();
        let st = self.lock();
        // Do not list a GPU that nobody reading the advertisement could rent.
        let shows_gpus = !matches!(self.backend, Backend::Vm { .. })
            && (cfg.security.profile != Security::Restricted
                || cfg.security.public_gpu
                || !cfg.clients.allow.is_empty());
        let gpus = st
            .gpus
            .iter()
            .filter(|g| shows_gpus && cfg.gpu_config(g.index).enabled)
            .map(|g| {
                let gc = cfg.gpu_config(g.index);
                GpuAd {
                    index: g.index,
                    model: g.model.clone(),
                    vram_mb: self.usable_vram(&cfg, g),
                    unified: g.unified,
                    busy: Self::gpu_blocked(&cfg, &st, g).is_some(),
                    rate: gc.pricing.as_ref().unwrap_or(&cfg.pricing).summary(),
                    assets: self.accepted_assets(&cfg, &gc.accept),
                }
            })
            .collect();
        let slots = if self.available_now(&cfg) { cfg.max_jobs.saturating_sub(Self::active_jobs(&st)) } else { 0 };
        Advertisement {
            version: PROTOCOL_VERSION,
            peer: self.node.peer_id().to_string(),
            seq: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0),
            issued: now,
            expires: now + AD_TTL_SECS,
            name: cfg.name.chars().take(64).collect(),
            region: cfg.region.clone(),
            addrs: self
                .node
                .listen_addrs()
                .iter()
                .map(ToString::to_string)
                .chain(cfg.net.external.clone())
                .take(12)
                .collect(),
            gpus,
            cpu_cores: cfg.cpu_cores.unwrap_or(self.hardware.cpu_cores).min(self.hardware.cpu_cores),
            ram_mb: cfg.ram_mb.unwrap_or(self.hardware.ram_mb).min(self.hardware.ram_mb),
            disk_mb: cfg.disk_mb.unwrap_or(self.hardware.disk_free_mb).min(self.hardware.disk_free_mb),
            cpu_rate: cfg.cpu_pricing.as_ref().map(OfferPricing::summary),
            cpu_assets: cfg.cpu_pricing.as_ref().map(|_| self.accepted_assets(&cfg, &[])).unwrap_or_default(),
            workloads: self.workloads(&cfg),
            security: Some(cfg.security.profile),
            images: if self.backend.uses_images() {
                cfg.images.allowed.iter().filter(|i| self.backend.has_image(i)).take(50).cloned().collect()
            } else {
                vec![]
            },
            models: cfg.inference.models.iter().take(50).cloned().collect(),
            max_job_secs: parse_duration(&cfg.max_job_duration).unwrap_or(0),
            upload_mbps: cfg.upload_limit_mbps,
            open_slots: slots,
        }
    }

    fn select(&self, cfg: &HostConfig, st: &State, q: &QuoteRequest) -> Result<Selection> {
        let r = &q.resources;
        let mut max_secs = parse_duration(&cfg.max_job_duration)?;
        let takes = |assets: &[fract_core::money::Asset]| assets.iter().any(|a| a.matches(&q.asset));
        if r.gpus == 0 {
            let card = cfg.cpu_pricing.clone().context("this host only rents GPUs (ask for one with --gpus 1)")?;
            ensure!(takes(&self.accepted_assets(cfg, &[])), "this host does not accept {}", q.asset);
            return Ok(Selection { gpus: vec![], cards: vec![card], max_secs });
        }
        if let Some(why) = &self.gpu_unusable {
            bail!("this host's GPUs cannot be used by jobs: {why}");
        }
        ensure!(
            !matches!(self.backend, Backend::Vm { .. }),
            "this host runs jobs in virtual machines, which have no GPU"
        );
        let mut reasons = BTreeSet::new();
        let mut chosen: Vec<Gpu> = Vec::new();
        for g in &st.gpus {
            if chosen.len() == r.gpus as usize {
                break;
            }
            let gc = cfg.gpu_config(g.index);
            let why = if let Some(b) = Self::gpu_blocked(cfg, st, g) {
                Some(b)
            } else if r.gpu_model.as_deref().is_some_and(|m| !gpu_model_matches(&g.model, m)) {
                Some("different model")
            } else if self.usable_vram(cfg, g) < r.min_vram_mb {
                Some("not enough VRAM")
            } else if !takes(&self.accepted_assets(cfg, &gc.accept)) {
                Some("does not accept that currency")
            } else {
                None
            };
            match why {
                Some(w) => {
                    reasons.insert(w);
                }
                None => chosen.push(g.clone()),
            }
        }
        ensure!(
            chosen.len() == r.gpus as usize,
            "{} of {} requested GPUs are available ({})",
            chosen.len(),
            r.gpus,
            reasons.into_iter().collect::<Vec<_>>().join(", ")
        );
        let mut cards = Vec::new();
        for g in &chosen {
            let gc = cfg.gpu_config(g.index);
            if let Some(d) = &gc.max_job_duration {
                max_secs = max_secs.min(parse_duration(d)?);
            }
            cards.push(gc.pricing.unwrap_or_else(|| cfg.pricing.clone()));
        }
        Ok(Selection { gpus: chosen, cards, max_secs })
    }

    async fn quote(&self, client: PeerId, mut q: QuoteRequest) -> Result<Signed<Quote>> {
        let cfg = self.config();
        ensure!(!self.stopping.load(Ordering::SeqCst), "this host is shutting down");
        let client = client.to_string();
        self.check_client(&cfg, &client)?;
        ensure!(
            q.resources.gpus == 0
                || cfg.security.profile != Security::Restricted
                || cfg.security.public_gpu
                || cfg.clients.allow.iter().any(|c| c == &client),
            "this host shares its GPU only with clients it has listed"
        );
        ensure!(self.available_now(&cfg), "the host is outside its availability schedule");
        let kind = q.workload.kind();
        ensure!(self.workloads(&cfg).contains(&kind), "this host does not run {} jobs", kind.name());
        match &q.workload {
            Workload::Container { image, .. } => {
                ensure!(cfg.images.allowed.contains(image), "this host does not allow image {image:?}");
            }
            Workload::Inference { model, engine, .. } => {
                ensure!(cfg.inference.models.contains(model), "this host does not offer model {model:?}");
                let url = match engine {
                    InferenceEngine::Ollama => &cfg.inference.ollama_url,
                    InferenceEngine::OpenAi => &cfg.inference.openai_url,
                };
                ensure!(url.is_some(), "this host does not run that engine");
            }
            _ => {}
        }
        let max_cpu = cfg.cpu_cores.unwrap_or(self.hardware.cpu_cores).min(self.hardware.cpu_cores);
        let max_ram = cfg.ram_mb.unwrap_or(self.hardware.ram_mb).min(self.hardware.ram_mb);
        let max_disk = cfg.disk_mb.unwrap_or(self.hardware.disk_free_mb).min(self.hardware.disk_free_mb);
        let r = &mut q.resources;
        if r.cpu_cores == 0 {
            r.cpu_cores = 4.min(max_cpu);
        }
        if r.ram_mb == 0 {
            r.ram_mb = 8192.min(max_ram / 2);
        }
        if r.disk_mb == 0 {
            r.disk_mb = 2048.min(max_disk);
        }
        ensure!(
            !r.network
                || cfg.allow_network
                    && cfg.security.profile == Security::Trusted
                    && matches!(self.backend, Backend::Oci { .. }),
            "this host does not give jobs network access"
        );
        ensure!(r.max_duration_secs > 0, "give a maximum duration");
        ensure!(
            q.input_bytes <= r.disk_mb.saturating_mul(1024 * 1024),
            "the inputs are larger than the disk allowance"
        );

        ensure!(r.cpu_cores <= max_cpu, "not enough free CPU cores");
        ensure!(r.ram_mb <= max_ram, "not enough free memory");
        ensure!(r.disk_mb <= max_disk, "not enough free disk");

        let (selection, utilisation) = {
            let st = self.lock();
            ensure!(Self::active_jobs(&st) < cfg.max_jobs, "the host is at its job limit");
            let committed = |f: fn(&ResourceRequest) -> u64| -> u64 {
                st.jobs.values().filter(|j| !j.state.is_terminal()).map(|j| f(&j.quote.resources)).sum()
            };
            let r = &q.resources;
            ensure!(
                committed(|r| r.cpu_cores as u64) + r.cpu_cores as u64 <= max_cpu as u64,
                "not enough free CPU cores"
            );
            ensure!(committed(|r| r.ram_mb) + r.ram_mb <= max_ram, "not enough free memory");
            ensure!(committed(|r| r.disk_mb) + r.disk_mb <= max_disk, "not enough free disk");
            let selection = self.select(&cfg, &st, &q)?;
            let enabled = st.gpus.iter().filter(|g| cfg.gpu_config(g.index).enabled).count().max(1);
            (selection, (Self::allocated(&st).len() * 100 / enabled) as u32)
        };
        ensure!(
            q.resources.max_duration_secs <= selection.max_secs,
            "the longest job this hardware takes is {}",
            format_duration(selection.max_secs)
        );

        let shared = if selection.gpus.iter().any(|g| g.unified) { q.resources.min_vram_mb } else { 0 };
        self.memory_room(&cfg, q.resources.ram_mb.saturating_add(shared))?;

        let indices: Vec<u32> = selection.gpus.iter().map(|g| g.index).collect();
        let wallet = self
            .wallets
            .iter()
            .find(|w| {
                w.adapter.asset().matches(&q.asset)
                    && indices
                        .iter()
                        .all(|i| self.accepted_assets(&cfg, &cfg.gpu_config(*i).accept).contains(w.adapter.asset()))
            })
            .with_context(|| format!("this host does not accept {}", q.asset))?;
        let adapter = &wallet.adapter;
        let caps = adapter.capabilities();
        let mode = q.mode.unwrap_or(if caps.modes.contains(&SettlementMode::Channel) {
            SettlementMode::Channel
        } else {
            SettlementMode::Prepaid
        });
        ensure!(caps.modes.contains(&mode), "{} does not support {mode:?} settlement", adapter.asset());

        let fx = self.fx.read().unwrap_or_else(|e| e.into_inner()).clone();
        let ctx = QuoteContext {
            duration_secs: q.resources.max_duration_secs,
            at: Local::now(),
            utilisation_percent: utilisation,
            prefer_fixed: q.prefer_fixed,
        };
        let cards: Vec<&OfferPricing> = selection.cards.iter().collect();
        let price = quote_price(&cards, &fx, adapter.asset(), ctx).await?;
        let ceiling = price.charge.ceiling(q.resources.max_duration_secs);
        ensure!(ceiling > Amount::ZERO, "this would cost nothing; the host's price is not set");
        ensure!(ceiling >= caps.min_payment, "the job is too small to pay for on {}", adapter.asset());

        let window = parse_duration(&cfg.payments.window)?.max(4);
        let confirmations =
            *cfg.payments.confirmations.get(&adapter.asset().symbol).unwrap_or(&caps.default_confirmations);
        let margin = parse_duration(&cfg.payments.settle_margin)?;
        let id = random_hex(16);
        let mut host_key = None;
        let payment = match mode {
            SettlementMode::Channel => {
                let key = adapter.host_channel_key()?;
                host_key = key.as_ref().map(|k| k.secret.clone());
                PaymentTerms::Channel {
                    payee: wallet.address.clone(),
                    payee_key: key.map(|k| k.public),
                    deposit: ceiling,
                    min_expiry_secs: q.resources.max_duration_secs + margin,
                    confirmations,
                    window_secs: window,
                }
            }
            SettlementMode::Prepaid => {
                let step = match &price.charge {
                    // Instalments, so an abandoned job loses little on either side.
                    fract_core::billing::Charge::Metered { .. } => price.charge.due(window),
                    fract_core::billing::Charge::Fixed { total } => Amount(total.0.div_ceil(2)),
                };
                PaymentTerms::Prepaid {
                    payee: wallet.address.clone(),
                    reference: random_hex(16),
                    increment: step.max(caps.min_payment).min(ceiling.max(caps.min_payment)),
                    confirmations,
                    window_secs: window,
                }
            }
        };
        let fees = adapter.fees().await.context("cannot reach the payment network")?;
        let fee = |a: Amount| fees.fee_asset.fmt_amount(a);
        let network_fee_note = match mode {
            SettlementMode::Channel => format!(
                "estimated: open {}, settle {} (paid by {}), refund {}. {}",
                fee(fees.open),
                fee(fees.settle),
                if caps.adapter == "bitcoin" || caps.adapter == "utxo" { "the channel" } else { "the host" },
                fee(fees.refund),
                fees.note
            ),
            SettlementMode::Prepaid => format!("estimated {} per payment. {}", fee(fees.transfer), fees.note),
        };
        let conditions = match mode {
            SettlementMode::Channel => vec![
                format!("Escrow by {}. You sign running totals about {}s ahead of use. The host can never take more than the highest one you signed.", caps.escrow, window),
                "Unspent deposit returns to you at settlement, or by your refund after the channel expires.".into(),
                "Nothing on chain proves the output is correct. Check results and stop paying if they are wrong.".into(),
                format!("Finality: {}", caps.finality),
            ],
            SettlementMode::Prepaid => vec![
                format!("You pay in instalments about {window}s ahead of use. There is no escrow: unused prepayment comes back only if the host sends it."),
                "Nothing on chain proves the output is correct. Stop paying if results are wrong.".into(),
                format!("Finality: {}", caps.finality),
            ],
        };
        let now = now_unix();
        let quote = Quote {
            version: PROTOCOL_VERSION,
            id: id.clone(),
            host: self.node.peer_id().to_string(),
            client: client.clone(),
            issued: now,
            expires: now + parse_duration(&cfg.payments.quote_ttl)?,
            job_digest: job_digest(&q.workload, &q.resources),
            resources: q.resources.clone(),
            gpu_indices: indices,
            gpu_models: selection.gpus.iter().map(|g| g.model.clone()).collect(),
            asset: adapter.asset().clone(),
            charge: price.charge,
            ceiling,
            rate_note: price.note,
            fx: price.fx,
            payment,
            network_fee_note,
            conditions,
            security: Some(cfg.security.profile),
        };
        let signed = Signed::new(&quote, &self.key)?;
        let mut st = self.lock();
        ensure!(st.quotes.len() < MAX_PENDING, "too many open quotes");
        ensure!(
            st.quotes.values().filter(|p| p.quote.client == client).count() < MAX_PENDING_PER_CLIENT,
            "you have too many unaccepted quotes"
        );
        st.quotes.insert(id, Pending { quote, digest: signed.digest(), host_key });
        Ok(signed)
    }

    fn accept(&self, peer: PeerId, signed: Signed<Agreement>) -> Result<Response> {
        let cfg = self.config();
        let agreement = signed.verify_from(&peer)?;
        ensure!(agreement.client == peer.to_string(), "agreement names a different client");
        ensure!(agreement.inputs.len() <= MAX_INPUT_FILES, "too many input files");
        let mut paths = BTreeSet::new();
        for f in &agreement.inputs {
            ensure!(safe_relative_path(&f.path).is_some(), "unsafe input path {:?}", f.path);
            ensure!(
                !f.path.starts_with("out/") && f.path != "out" && f.path != "home" && !f.path.starts_with("home/"),
                "{:?} is a reserved path",
                f.path
            );
            ensure!(paths.insert(f.path.clone()), "duplicate input {:?}", f.path);
        }
        let mut st = self.lock();
        let pending = st.quotes.get(&agreement.quote_id).context("unknown or expired quote; ask for a new one")?;
        ensure!(pending.quote.client == agreement.client, "that quote was made for someone else");
        ensure!(pending.quote.expires > now_unix(), "the quote has expired");
        ensure!(pending.digest == agreement.quote_digest, "the agreement is for different terms");
        ensure!(
            job_digest(&agreement.workload, &pending.quote.resources) == pending.quote.job_digest,
            "the workload differs from the one quoted"
        );
        let total: u64 = agreement.inputs.iter().fold(0, |a, f| a.saturating_add(f.size));
        ensure!(
            total <= pending.quote.resources.disk_mb.saturating_mul(1024 * 1024),
            "inputs exceed the disk allowance"
        );
        ensure!(Self::active_jobs(&st) < cfg.max_jobs, "the host is at its job limit");
        let now = now_unix();
        for j in st.jobs.values().filter(|j| j.client == agreement.client) {
            ensure!(
                !matches!(j.state, JobState::PendingApproval | JobState::AwaitingPayment),
                "pay for your other job first"
            );
            let abandoned = j.started.is_none() && matches!(&j.state, JobState::Cancelled(r) if r == UNPAID_TIMEOUT);
            ensure!(
                !abandoned || j.ended.is_none_or(|e| now.saturating_sub(e) > UNPAID_COOLDOWN_SECS),
                "your last job here was never paid for; try again later"
            );
        }
        let taken = Self::allocated(&st);
        ensure!(pending.quote.gpu_indices.iter().all(|i| !taken.contains(i)), "that GPU was just rented");
        if !matches!(agreement.workload, Workload::Inference { .. }) {
            fract_exec::workload::plan(
                &agreement.workload,
                &agreement.inputs,
                &self.backend,
                &images(&cfg),
                !pending.quote.gpu_indices.is_empty(),
            )?;
        }
        let pending = st.quotes.remove(&agreement.quote_id).context("quote vanished")?;
        let funds = match &pending.quote.payment {
            PaymentTerms::Channel { .. } => Funds::Channel {
                channel: None,
                channel_id: None,
                host_key: pending.host_key.clone(),
                expiry: 0,
                vouchers: vec![],
            },
            PaymentTerms::Prepaid { .. } => Funds::Prepaid { txids: vec![], total: Amount::ZERO },
        };
        let id = random_hex(8);
        let now = now_unix();
        let job = Job {
            id: id.clone(),
            client: agreement.client.clone(),
            quote: pending.quote,
            quote_digest: pending.digest,
            workload: agreement.workload,
            inputs: agreement.inputs,
            agreement: signed,
            received: BTreeSet::new(),
            state: if cfg.manual_approval { JobState::PendingApproval } else { JobState::AwaitingPayment },
            funds,
            created: now,
            state_since: now,
            started: None,
            ended: None,
            billable_ms: 0,
            progress: None,
            outputs: vec![],
            waived: false,
            receipt: None,
            settlement: None,
        };
        std::fs::create_dir_all(self.dirs.work(&id))?;
        self.dirs.save(&job)?;
        let status = job.status();
        st.jobs.insert(id.clone(), job);
        Ok(Response::Accepted { job: id, status })
    }

    /// The caller's own job, or nothing: ids of other people's jobs do not exist.
    pub(crate) fn owned<'a>(st: &'a mut State, peer: &PeerId, id: &str) -> Result<&'a mut Job> {
        let me = peer.to_string();
        st.jobs.get_mut(id).filter(|j| j.client == me).ok_or_else(|| anyhow!("no such job"))
    }

    /// Save and describe a job after a payment, moving it on if now covered.
    fn after_payment(&self, job: &mut Job) -> Result<Response> {
        let window = match job.quote.payment {
            PaymentTerms::Channel { window_secs, .. } | PaymentTerms::Prepaid { window_secs, .. } => window_secs,
        };
        if job.state == JobState::AwaitingPayment
            && job.paid() >= job.required_ahead(window)
            && job.paid() > Amount::ZERO
        {
            job.progress = None;
            job.set_state(JobState::AwaitingInputs);
        }
        self.dirs.save(job)?;
        Ok(Response::Status { status: job.status() })
    }

    async fn open_channel(&self, peer: PeerId, id: String, channel: ChannelRef) -> Result<Response> {
        let (quote, host_key_needed) = {
            let mut st = self.lock();
            let job = Self::owned(&mut st, &peer, &id)?;
            ensure!(job.state == JobState::AwaitingPayment, "the job is not waiting for payment");
            (job.quote.clone(), ())
        };
        let () = host_key_needed;
        let PaymentTerms::Channel { payee, payee_key, deposit, min_expiry_secs, confirmations, .. } = &quote.payment
        else {
            bail!("this job is not paid by channel")
        };
        let wallet = self.wallet_for(&quote.asset)?;
        let st_chain = wallet.adapter.channel_status(&channel).await.context("cannot read the channel yet")?;
        ensure!(wallet.adapter.same_address(&st_chain.payee, payee), "the channel pays a different address");
        ensure!(&st_chain.payee_key == payee_key, "the channel uses a different host key");
        ensure!(!st_chain.closed, "the channel is already closed");
        ensure!(st_chain.deposit >= *deposit, "the deposit is {} but {} is required", st_chain.deposit, deposit);
        ensure!(st_chain.expiry >= now_unix() + min_expiry_secs, "the channel expires too soon");

        let mut st = self.lock();
        let used_id = format!("channel:{}:{}", quote.asset.id(), st_chain.id);
        let already = st.used.contains(&used_id);
        let job = Self::owned(&mut st, &peer, &id)?;
        ensure!(job.state == JobState::AwaitingPayment, "the job is not waiting for payment");
        if st_chain.confirmations < *confirmations {
            job.progress = Some(format!("channel has {}/{} confirmations", st_chain.confirmations, confirmations));
            job.state_since = now_unix();
            return Ok(Response::Status { status: job.status() });
        }
        ensure!(!already, "that channel already pays for another job");
        if let Funds::Channel { channel: c, channel_id, expiry, .. } = &mut job.funds {
            *c = Some(channel);
            *channel_id = Some(st_chain.id);
            *expiry = st_chain.expiry;
        }
        job.progress = Some("channel open".into());
        job.state_since = now_unix();
        self.dirs.save(job)?;
        let status = job.status();
        st.used.insert(used_id);
        self.save_used(&st.used)?;
        Ok(Response::Status { status })
    }

    /// After a restart an adapter has not seen the chain yet, and some cannot
    /// check a voucher until it has. Only finished jobs can be in that state.
    async fn look_at_channel(&self, peer: PeerId, id: &str) {
        let found = {
            let mut st = self.lock();
            Self::owned(&mut st, &peer, id).ok().and_then(|j| match &j.funds {
                Funds::Channel { channel: Some(c), .. } if j.state.is_terminal() => {
                    Some((j.quote.asset.clone(), c.clone()))
                }
                _ => None,
            })
        };
        if let Some((asset, channel)) = found {
            if let Ok(wallet) = self.wallet_for(&asset) {
                let _ = wallet.adapter.channel_status(&channel).await;
            }
        }
    }

    fn voucher(&self, peer: PeerId, id: String, voucher: Voucher) -> Result<Response> {
        let mut st = self.lock();
        let job = Self::owned(&mut st, &peer, &id)?;
        ensure!(job.settlement.is_none(), "the job is already settled");
        let asset = job.quote.asset.clone();
        let adapter = &self.wallet_for(&asset)?.adapter;
        let Funds::Channel { channel: Some(channel), vouchers, .. } = &mut job.funds else {
            bail!("no open channel for this job")
        };
        adapter.channel_check(channel, &voucher)?;
        ensure!(vouchers.len() < 100_000, "too many vouchers");
        if !vouchers.iter().any(|v| v.cumulative == voucher.cumulative) {
            vouchers.push(voucher);
        }
        self.after_payment(job)
    }

    async fn prepay(&self, peer: PeerId, id: String, proof: PaymentProof) -> Result<Response> {
        let quote = {
            let mut st = self.lock();
            Self::owned(&mut st, &peer, &id)?.quote.clone()
        };
        let PaymentTerms::Prepaid { payee, reference, confirmations, .. } = &quote.payment else {
            bail!("this job is not prepaid")
        };
        let used_id = format!("tx:{}:{}", quote.asset.id(), normalise_id(&proof.txid));
        ensure!(!self.lock().used.contains(&used_id), "that payment has already been counted");
        let c = self.wallet_for(&quote.asset)?.adapter.verify_prepaid(&proof, payee, reference).await?;
        let mut st = self.lock();
        // Checked again: the lock was released while reading the chain.
        ensure!(!st.used.contains(&used_id), "that payment has already been counted");
        let job = Self::owned(&mut st, &peer, &id)?;
        if c.confirmations < *confirmations {
            job.progress = Some(format!("payment has {}/{} confirmations", c.confirmations, confirmations));
            job.state_since = now_unix();
            return Ok(Response::Status { status: job.status() });
        }
        if let Funds::Prepaid { txids, total } = &mut job.funds {
            txids.push(proof.txid.clone());
            *total = total.saturating_add(c.amount);
        }
        let response = self.after_payment(job)?;
        st.used.insert(used_id);
        self.save_used(&st.used)?;
        Ok(response)
    }

    fn start_job(&self, peer: PeerId, id: String) -> Result<Response> {
        let mut st = self.lock();
        let job = Self::owned(&mut st, &peer, &id)?;
        if matches!(job.state, JobState::Queued | JobState::Running | JobState::Paused(_)) {
            return Ok(Response::Status { status: job.status() });
        }
        ensure!(job.state == JobState::AwaitingInputs, "the job is {}", job.state.label());
        let missing: Vec<&str> =
            job.inputs.iter().filter(|f| !job.received.contains(&f.path)).map(|f| f.path.as_str()).collect();
        ensure!(missing.is_empty(), "still waiting for {}", missing.join(", "));
        job.set_state(JobState::Queued);
        self.dirs.save(job)?;
        Ok(Response::Status { status: job.status() })
    }

    pub(crate) fn cancel(
        &self,
        job: &mut Job,
        running: &HashMap<String, watch::Sender<Option<Stop>>>,
        by: Stop,
    ) -> Result<()> {
        if job.state.is_terminal() {
            return Ok(());
        }
        match running.get(&job.id) {
            Some(tx) => {
                let _ = tx.send(Some(by));
            }
            None => {
                let who = if by == Stop::HostCancelled { "by the host" } else { "by the client" };
                job.ended = Some(now_unix());
                job.set_state(JobState::Cancelled(who.into()));
                self.dirs.save(job)?;
            }
        }
        Ok(())
    }

    fn receipt(&self, peer: PeerId, id: String) -> Result<Response> {
        let mut st = self.lock();
        let host = self.node.peer_id().to_string();
        let job = Self::owned(&mut st, &peer, &id)?;
        ensure!(job.state.is_terminal(), "the job has not finished");
        let receipt = UsageReceipt {
            job: job.id.clone(),
            quote_digest: job.quote_digest.clone(),
            host,
            client: job.client.clone(),
            asset: job.quote.asset.clone(),
            started: job.started.unwrap_or(0),
            ended: job.ended.unwrap_or(0),
            billable_secs: job.billable_secs(),
            due: job.due(),
            paid: job.paid(),
            outcome: job.state.clone(),
            outputs: job.outputs.clone(),
        };
        let signed = Signed::new(&receipt, &self.key)?;
        job.receipt = Some(signed.clone());
        self.dirs.save(job)?;
        Ok(Response::Receipt { receipt: signed })
    }

    async fn handle(self: &Arc<Self>, peer: PeerId, request: Request) -> Result<Response> {
        Ok(match request {
            // Answered by the network layer from the published advertisement; a
            // private host answers listed clients here.
            Request::GetAd => Response::Ad { ad: None },
            // Also answered by the network layer.
            Request::Peers => Response::Peers { addrs: vec![] },
            Request::Quote(q) => Response::Quote { quote: self.quote(peer, q).await? },
            Request::Accept { agreement } => self.accept(peer, agreement)?,
            Request::OpenChannel { job, channel } => self.open_channel(peer, job, channel).await?,
            Request::Voucher { job, voucher } => {
                self.look_at_channel(peer, &job).await;
                self.voucher(peer, job, voucher)?
            }
            Request::Prepay { job, proof } => self.prepay(peer, job, proof).await?,
            Request::Start { job } => self.start_job(peer, job)?,
            Request::Status { job } => {
                Response::Status { status: Self::owned(&mut self.lock(), &peer, &job)?.status() }
            }
            Request::Logs { job, offset } => {
                let terminal = Self::owned(&mut self.lock(), &peer, &job)?.state.is_terminal();
                let path = self.dirs.log(&job);
                let (data, next_offset, len) = read_from(&path, offset, 48 * 1024)?;
                Response::Logs { data, next_offset, eof: terminal && next_offset >= len }
            }
            Request::Cancel { job } => {
                let mut st = self.lock();
                Self::owned(&mut st, &peer, &job)?;
                let State { jobs, running, .. } = &mut *st;
                let j = jobs.get_mut(&job).context("no such job")?;
                self.cancel(j, running, Stop::ClientCancelled)?;
                Response::Status { status: j.status() }
            }
            Request::Infer { job, prompt, max_tokens } => self.infer(peer, job, prompt, max_tokens).await?,
            Request::Finish { job } => {
                let mut st = self.lock();
                Self::owned(&mut st, &peer, &job)?;
                let State { jobs, running, .. } = &mut *st;
                let j = jobs.get_mut(&job).context("no such job")?;
                if j.state.is_terminal() {
                    // The client has sent its final voucher: settle now.
                    j.progress = Some(crate::runner::CLIENT_DONE.into());
                    self.dirs.save(j)?;
                } else if let Some(tx) = running.get(&job) {
                    let _ = tx.send(Some(Stop::Finished));
                }
                Response::Status { status: j.status() }
            }
            Request::Receipt { job } => self.receipt(peer, job)?,
            Request::Rate { attestation } => {
                crate::control::store_attestation(&self.data_dir, peer, attestation)?;
                Response::Ok
            }
            Request::Attestations { subject } => {
                Response::Attestations { items: crate::control::attestations(&self.data_dir, &subject) }
            }
        })
    }

    async fn infer(&self, peer: PeerId, id: String, prompt: String, max_tokens: Option<u32>) -> Result<Response> {
        let (engine, model, limit, gpu) = {
            let mut st = self.lock();
            let job = Self::owned(&mut st, &peer, &id)?;
            ensure!(job.state == JobState::Running, "the session is {}", job.state.label());
            let Workload::Inference { engine, model, session: true, max_tokens: limit, .. } = &job.workload else {
                bail!("this job is not an inference session")
            };
            (*engine, model.clone(), limit.unwrap_or(512), !job.real_gpus().is_empty())
        };
        let cfg = self.config();
        let url = match engine {
            InferenceEngine::Ollama => cfg.inference.ollama_url.clone(),
            InferenceEngine::OpenAi => cfg.inference.openai_url.clone(),
        }
        .context("the engine is no longer offered")?;
        let n = max_tokens.unwrap_or(limit).min(limit).min(4096);
        let reply = fract_exec::inference::generate(engine, &url, &model, &prompt, n).await?;
        if gpu && fract_exec::inference::on_cpu(engine, &url, &model).await {
            if let Some(tx) = self.lock().running.get(&id) {
                let _ = tx.send(Some(Stop::NoGpu));
            }
            bail!("this host ran the model on its CPU; the session is over and costs nothing");
        }
        let status = Self::owned(&mut self.lock(), &peer, &id)?.status();
        Ok(Response::Infer { reply, status })
    }
}

/// Try the real GPUs in a container once. `Some` explains why they cannot be used.
async fn check_gpu_passthrough(
    backend: &Backend,
    cfg: &HostConfig,
    hardware: &Hardware,
    data_dir: &std::path::Path,
) -> Option<String> {
    let gpus: Vec<u32> = hardware.gpus.iter().filter(|g| !g.model.starts_with("Simulated ")).map(|g| g.index).collect();
    let i = &cfg.images;
    let image = i.python.iter().chain(&i.batch).chain(&i.blender).chain(&i.allowed).find(|i| backend.has_image(i))?;
    if gpus.is_empty() {
        return None;
    }
    let error = backend.check_container_gpu(image, gpus, &data_dir.join("gpu-check")).await.err()?;
    Some(format!("a container cannot reach the GPU: {error:#}"))
}

/// Images a virtual machine host could have built a guest from.
fn vm_images(cfg: &HostConfig) -> Vec<String> {
    let i = images(cfg);
    i.python.into_iter().chain(i.batch).chain(i.blender).chain(i.allowed).collect()
}

fn offers_inference(cfg: &HostConfig) -> bool {
    let inf = &cfg.inference;
    !inf.models.is_empty() && (inf.ollama_url.is_some() || inf.openai_url.is_some())
}

/// Whether the owner's workload list, if any, includes this kind.
fn allowed_by(cfg: &HostConfig, kind: WorkloadKind) -> bool {
    cfg.workloads.is_empty() || cfg.workloads.iter().any(|w| WorkloadKind::parse(w) == Some(kind))
}

pub(crate) fn images(cfg: &HostConfig) -> fract_exec::workload::Images {
    // A virtual machine needs some root image; containers need it said aloud.
    let vm = cfg.sandbox == "vm" || cfg.security.profile == Security::Isolated;
    let or_default = |i: &Option<String>| i.clone().or_else(|| vm.then(|| fract_exec::vm::DEFAULT_IMAGE.to_string()));
    fract_exec::workload::Images {
        blender: cfg.images.blender.clone(),
        blender_program: cfg.blender_path.as_ref().map(Into::into),
        python: or_default(&cfg.images.python),
        batch: or_default(&cfg.images.batch),
        allowed: cfg.images.allowed.clone(),
    }
}

/// Up to `max` bytes of a file from `offset`: text, the next offset and the size.
fn read_from(path: &std::path::Path, offset: u64, max: usize) -> Result<(String, u64, u64)> {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut f) = std::fs::File::open(path) else { return Ok((String::new(), offset, 0)) };
    let len = f.metadata()?.len();
    let start = offset.min(len);
    f.seek(SeekFrom::Start(start))?;
    let mut buf = Vec::new();
    f.take(max as u64).read_to_end(&mut buf)?;
    let next = start + buf.len() as u64;
    Ok((String::from_utf8_lossy(&buf).into_owned(), next, len))
}

#[cfg(test)]
mod tests {
    #[test]
    fn one_payment_has_one_identity() {
        let id = super::normalise_id("0xAbCd01");
        for other in ["abcd01", "ABCD01", "0XabCD01"] {
            assert_eq!(super::normalise_id(other), id);
        }
        assert_eq!(super::normalise_id("5Kd3NonHexSig"), "5Kd3NonHexSig");
    }
}
