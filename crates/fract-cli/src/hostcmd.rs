//! `fract host …` and `fract init`.

use crate::{ui, wallet, Ctx};
use anyhow::{bail, ensure, Context, Result};
use clap::Subcommand;
use fract_core::proto::Security;
use fract_core::units::{format_duration, format_mb, parse_duration};
use fract_host::config::GpuConfig;
use fract_host::{HostConfig, HostOptions, HostWallet};
use fract_pricing::{quote_price, Demand, Discount, FxOracle, OfferPricing, QuoteContext, ScheduleRule};
use serde_json::json;

#[derive(Subcommand)]
pub enum HostCmd {
    /// Set up hosting. With no flags, asks questions.
    Configure(ConfigureArgs),
    /// Offer this machine to the network.
    Start {
        /// Keep running after this command returns (logs to host/host.log).
        #[arg(long)]
        detach: bool,
    },
    /// Stop the running host.
    Stop,
    /// Show the running host.
    Status,
    /// Show this machine's hardware and how each GPU is offered.
    Hardware,
    /// Totals earned per currency.
    Earnings,
    /// Each job's settlement, including any you must send yourself.
    Payments,
    /// Current prices, converted into each accepted currency.
    Pricing,
    /// How jobs are kept away from the rest of this machine.
    Security {
        #[command(subcommand)]
        command: SecurityCmd,
    },
    /// Jobs this host has taken.
    Jobs,
    /// Approve a job waiting for you.
    Approve {
        /// Job id (a unique prefix is enough)
        job: String,
    },
    /// Turn down a job waiting for you.
    Reject {
        /// Job id (a unique prefix is enough)
        job: String,
    },
    /// Stop a job.
    Cancel {
        /// Job id (a unique prefix is enough)
        job: String,
    },
    /// Settings for one GPU.
    Gpu {
        /// GPU number, as shown by `fract host hardware`
        index: u32,
        #[command(subcommand)]
        command: GpuCmd,
    },
}

#[derive(Subcommand)]
pub enum SecurityCmd {
    /// The profile in force, what it promises and whether this machine can keep it.
    Status,
    /// Choose a profile; for `isolated`, also build the virtual machine images.
    Configure {
        /// trusted, restricted or isolated
        #[arg(long)]
        profile: Option<String>,
        /// Under restricted, let clients you have not listed use the GPU.
        #[arg(long)]
        public_gpu: Option<bool>,
        /// Memory to keep free of jobs, e.g. 16GB
        #[arg(long)]
        memory_reserve: Option<String>,
        /// Another image to build a virtual machine from (repeatable).
        #[arg(long)]
        image: Vec<String>,
        /// Container runtime used to build images: podman or docker.
        #[arg(long)]
        engine: Option<String>,
    },
}

#[derive(clap::Args, Default)]
pub struct ConfigureArgs {
    /// Name shown to others
    #[arg(long)]
    name: Option<String>,
    /// Where this machine is, e.g. au (clients can filter on it)
    #[arg(long)]
    region: Option<String>,
    /// Default price per GPU-hour.
    #[arg(long)]
    hourly: Option<String>,
    /// Currency of that price: AUD, USD, EUR, or a coin such as SOL.
    #[arg(long)]
    denomination: Option<String>,
    /// Price per hour for jobs without a GPU.
    #[arg(long)]
    cpu_hourly: Option<String>,
    /// Longest job, e.g. 6h
    #[arg(long)]
    max_job_duration: Option<String>,
    /// Jobs that may run at once
    #[arg(long)]
    max_jobs: Option<u32>,
    /// CPU threads jobs may use
    #[arg(long)]
    cpu_cores: Option<u32>,
    /// Memory jobs may use, e.g. 32GB
    #[arg(long)]
    ram: Option<String>,
    /// Disk jobs may use, e.g. 100GB
    #[arg(long)]
    disk: Option<String>,
    /// Upload speed limit
    #[arg(long)]
    upload_mbps: Option<u32>,
    /// Comma-separated: blender, python, batch, container, inference.
    #[arg(long, value_delimiter = ',')]
    workloads: Option<Vec<String>>,
    /// auto, bwrap, docker, podman or vm.
    #[arg(long)]
    sandbox: Option<String>,
    /// Container images clients may run (repeatable).
    #[arg(long)]
    allow_image: Vec<String>,
    /// Image for Python jobs (container sandbox)
    #[arg(long)]
    python_image: Option<String>,
    /// Image for batch jobs (container sandbox)
    #[arg(long)]
    batch_image: Option<String>,
    /// Image for renders (container sandbox)
    #[arg(long)]
    blender_image: Option<String>,
    /// Blender to render with, e.g. an official build with GPU support
    #[arg(long)]
    blender_path: Option<String>,
    /// Inference models clients may use (repeatable).
    #[arg(long)]
    model: Vec<String>,
    /// Your Ollama server
    #[arg(long)]
    ollama_url: Option<String>,
    /// Your OpenAI-compatible server
    #[arg(long)]
    openai_url: Option<String>,
    /// Suspend jobs above this GPU temperature (C)
    #[arg(long)]
    max_temperature: Option<u32>,
    /// Advertise to everyone (false: allow list only)
    #[arg(long)]
    public: Option<bool>,
    /// trusted, restricted or isolated
    #[arg(long)]
    security: Option<String>,
    /// Under restricted, let clients you have not listed use the GPU.
    #[arg(long)]
    public_gpu: Option<bool>,
    /// The key of a private network (64 hex characters), or "none".
    #[arg(long)]
    network_key: Option<String>,
    /// Behind NAT, find relays without being told one
    #[arg(long)]
    auto_relay: Option<bool>,
    /// Carry traffic for other peers
    #[arg(long)]
    relay_server: Option<bool>,
    /// Approve each job by hand
    #[arg(long)]
    manual_approval: Option<bool>,
    /// Allow only these client ids (repeatable).
    #[arg(long)]
    allow_client: Vec<String>,
    /// Refuse this client id (repeatable)
    #[arg(long)]
    block_client: Vec<String>,
    /// Jobs a client must have completed with you
    #[arg(long)]
    min_completed_jobs: Option<u32>,
    /// Multiaddresses to listen on (repeatable).
    #[arg(long)]
    listen: Vec<String>,
    /// Network entry points (repeatable).
    #[arg(long)]
    bootstrap: Vec<String>,
    /// Relays to be reachable through (repeatable).
    #[arg(long)]
    relay: Vec<String>,
    /// Find peers on the local network
    #[arg(long)]
    mdns: Option<bool>,
    /// Exchange rate to use instead of live sources, e.g. SOL/AUD=250.
    #[arg(long)]
    rate: Vec<String>,
    /// How far ahead of usage clients must pay.
    #[arg(long)]
    payment_window: Option<String>,
    /// Availability, e.g. "mon,tue 18:00-08:00" (repeatable). Clears with "always".
    #[arg(long)]
    available: Vec<String>,
}

impl ConfigureArgs {
    fn is_empty(&self) -> bool {
        let d = ConfigureArgs::default();
        macro_rules! same { ($($f:ident),*) => { true $(&& self.$f == d.$f)* } }
        same!(
            name,
            region,
            hourly,
            denomination,
            cpu_hourly,
            max_job_duration,
            max_jobs,
            cpu_cores,
            ram,
            disk,
            upload_mbps,
            workloads,
            sandbox,
            allow_image,
            python_image,
            batch_image,
            blender_image,
            model,
            ollama_url,
            openai_url,
            max_temperature,
            public,
            manual_approval,
            allow_client,
            block_client,
            min_completed_jobs,
            listen,
            bootstrap,
            relay,
            security,
            public_gpu,
            network_key,
            auto_relay,
            relay_server,
            mdns,
            rate,
            payment_window,
            available
        )
    }
}

#[derive(Subcommand)]
pub enum GpuCmd {
    /// Offer this GPU.
    Enable,
    /// Keep this GPU for yourself.
    Disable,
    /// Show its settings.
    Show,
    /// Set its rate card.
    Price {
        /// Price per minute
        #[arg(long)]
        per_minute: Option<String>,
        /// Price per hour
        #[arg(long)]
        hourly: Option<String>,
        /// Price per day
        #[arg(long)]
        daily: Option<String>,
        /// Price per week
        #[arg(long)]
        weekly: Option<String>,
        /// Price for a whole job
        #[arg(long)]
        fixed_job: Option<String>,
        /// Currency of these prices: AUD, USD, EUR or a coin
        #[arg(long)]
        denomination: Option<String>,
        /// Shortest billed time, e.g. 10m
        #[arg(long)]
        min_duration: Option<String>,
        /// Smallest total charge
        #[arg(long)]
        min_payment: Option<String>,
        /// Long-reservation discount, e.g. 24h=10 (repeatable).
        #[arg(long)]
        discount: Vec<String>,
        /// Scheduled price, e.g. "sat,sun 00:00-24:00=150" (repeatable).
        #[arg(long)]
        schedule: Vec<String>,
        /// Price at full occupancy, as a percentage of base (e.g. 150).
        #[arg(long)]
        demand_max: Option<u32>,
    },
    /// Currencies accepted for this GPU, comma-separated.
    Accept {
        /// e.g. SOL,BTC,ETH
        currencies: String,
    },
    /// `enable` keeps fiat value as the coin moves; `disable` freezes today's
    /// price in a coin.
    AutoAdjust {
        #[arg(value_parser = ["enable", "disable"])]
        state: String,
        /// Fiat to peg to when enabling.
        #[arg(long, default_value = "AUD")]
        reference: String,
        /// Coin to freeze the price in when disabling.
        #[arg(long)]
        asset: Option<String>,
    },
    /// Longest job on this GPU.
    MaxJobDuration {
        /// e.g. 6h
        duration: String,
    },
}

pub async fn init(ctx: &Ctx, name: Option<String>, bootstrap: Vec<String>) -> Result<()> {
    std::fs::create_dir_all(&ctx.home)?;
    let host_id = ctx.key("host")?.public().to_peer_id().to_string();
    let client_id = ctx.key("client")?.public().to_peer_id().to_string();
    if !ctx.client_config().exists() {
        let cfg = fract_client::ClientConfig { bootstrap: bootstrap.clone(), ..Default::default() };
        cfg.save(&ctx.client_config())?;
    }
    if !ctx.host_config().exists() {
        let mut cfg = HostConfig::default();
        if let Some(n) = name {
            cfg.name = n;
        }
        cfg.net.bootstrap = bootstrap;
        cfg.save(&ctx.host_config())?;
    }
    if ctx.json {
        return ui::print_json(&json!({"home": ctx.home, "host_id": host_id, "client_id": client_id}));
    }
    println!("{}\n", ui::mark());
    ui::fields(&[("Home", ctx.home.display().to_string()), ("Host id", host_id), ("Client id", client_id)]);
    println!("\nNext: `fract wallet connect <currency>`, then `fract host configure` or `fract search`.");
    Ok(())
}

/// What each profile promises, as far as this software can deliver it.
fn guarantees(p: Security) -> &'static [&'static str] {
    match p {
        Security::Trusted => &[
            "Only clients on your allow list are served.",
            "Jobs are sandboxed but may be given network access, which reaches your local network.",
            "Not safe for code from people you do not know.",
        ],
        Security::Restricted => &[
            "Jobs run unprivileged, without network, in a sandbox or rootless container with limits.",
            "They share your kernel: a kernel or GPU driver flaw can let one out.",
            "Your GPU is offered only to listed clients unless you set public_gpu.",
        ],
        Security::Isolated => &[
            "Each job runs in its own virtual machine with no network device.",
            "Getting out needs a flaw in KVM or QEMU as well as in the guest.",
            "No GPU: virtual machines here cannot use one.",
        ],
    }
}

fn assessment(ctx: &Ctx, cfg: &HostConfig) -> fract_exec::security::Choice {
    let images: Vec<String> = cfg
        .images
        .python
        .iter()
        .chain(&cfg.images.batch)
        .chain(&cfg.images.blender)
        .chain(&cfg.images.allowed)
        .cloned()
        .chain([fract_exec::vm::DEFAULT_IMAGE.to_string()])
        .collect();
    fract_exec::security::assess(cfg.security.profile, &cfg.sandbox, cfg.public, &ctx.host_dir().join("vm"), &images)
}

async fn security(ctx: &Ctx, cmd: SecurityCmd) -> Result<()> {
    let mut cfg = if ctx.host_config().exists() { load_cfg(ctx)? } else { HostConfig::default() };
    if let SecurityCmd::Configure { profile, public_gpu, memory_reserve, image, engine } = cmd {
        if let Some(p) = profile {
            cfg.security.profile = Security::parse(&p).context("the profile is trusted, restricted or isolated")?;
        }
        if let Some(v) = public_gpu {
            cfg.security.public_gpu = v;
        }
        if let Some(m) = memory_reserve {
            cfg.security.memory_reserve_mb = Some(fract_core::units::parse_size_mb(&m)?);
        }
        cfg.validate()?;
        if cfg.security.profile == Security::Isolated {
            let engine = match engine {
                Some(e) => e,
                None => ["podman", "docker"]
                    .into_iter()
                    .find(|e| fract_exec::Backend::detect(e).is_ok())
                    .context("building images needs podman or docker")?
                    .to_string(),
            };
            let mut images: Vec<String> = cfg
                .images
                .python
                .iter()
                .chain(&cfg.images.batch)
                .chain(&cfg.images.blender)
                .chain(&cfg.images.allowed)
                .cloned()
                .chain(image)
                .collect();
            if cfg.images.python.is_none() || cfg.images.batch.is_none() {
                images.push(fract_exec::vm::DEFAULT_IMAGE.into());
            }
            images.sort();
            images.dedup();
            std::fs::create_dir_all(ctx.host_dir())?;
            fract_exec::vm::build(&engine, &ctx.host_dir().join("vm"), &images, &|what| {
                eprintln!("Building the {what}…")
            })?;
        }
        save_cfg(ctx, &cfg).await?;
    }
    let choice = assessment(ctx, &cfg);
    let profile = cfg.security.profile;
    if ctx.json {
        return ui::print_json(&json!({
            "profile": profile,
            "public": cfg.public,
            "public_gpu": cfg.security.public_gpu,
            "satisfied": choice.backend.is_some(),
            "sandbox": choice.backend.as_ref().map(|b| b.name()),
            "checks": choice.checks,
            "guarantees": guarantees(profile),
        }));
    }
    ui::fields(&[
        ("Profile", profile.name().into()),
        ("Sandbox", choice.backend.as_ref().map(|b| b.name()).unwrap_or_else(|| "none".into())),
        ("Accepts strangers", if cfg.public && profile != Security::Trusted { "yes".into() } else { "no".into() }),
        (
            "GPU for strangers",
            if cfg.public && cfg.security.public_gpu && profile == Security::Restricted {
                "yes".into()
            } else {
                "no".into()
            },
        ),
    ]);
    println!();
    for c in &choice.checks {
        println!("  {}  {}: {}", if c.ok { "ok     " } else { "MISSING" }, c.name, c.detail);
    }
    println!();
    for g in guarantees(profile) {
        println!("{g}");
    }
    println!("None of this has been independently audited.");
    if choice.backend.is_none() {
        println!("\nThe host will refuse to start until the missing items are fixed.");
    }
    Ok(())
}

fn load_cfg(ctx: &Ctx) -> Result<HostConfig> {
    HostConfig::load(&ctx.host_config())
}

/// Save and, if the host is running, tell it.
async fn save_cfg(ctx: &Ctx, cfg: &HostConfig) -> Result<bool> {
    cfg.save(&ctx.host_config())?;
    Ok(fract_host::send_control(&ctx.host_dir(), &json!({"cmd": "reload"})).await.is_ok())
}

/// `mon,tue 18:00-08:00` or `18:00-08:00`.
fn parse_window(s: &str) -> Result<(Vec<String>, String, String)> {
    let (days, range) = match s.trim().rsplit_once(' ') {
        Some((d, r)) => (d.split(',').map(|x| x.trim().to_ascii_lowercase()).collect(), r),
        None => (vec![], s.trim()),
    };
    let (from, to) = range.split_once('-').with_context(|| format!("{s:?} is not `[days] HH:MM-HH:MM`"))?;
    for d in &days {
        ensure!(["mon", "tue", "wed", "thu", "fri", "sat", "sun"].contains(&d.as_str()), "unknown day {d:?}");
    }
    Ok((days, from.into(), to.into()))
}

fn apply(cfg: &mut HostConfig, a: ConfigureArgs) -> Result<()> {
    macro_rules! set {
        ($from:expr => $to:expr) => {
            if let Some(v) = $from {
                $to = v;
            }
        };
    }
    macro_rules! opt {
        ($from:expr => $to:expr) => {
            if let Some(v) = $from {
                $to = Some(v);
            }
        };
    }
    set!(a.name => cfg.name);
    opt!(a.region => cfg.region);
    if let Some(d) = a.denomination {
        cfg.pricing.denomination = d.to_ascii_uppercase();
    }
    opt!(a.hourly => cfg.pricing.hourly);
    if let Some(h) = a.cpu_hourly {
        cfg.cpu_pricing = Some(OfferPricing {
            denomination: cfg.pricing.denomination.clone(),
            hourly: Some(h),
            ..Default::default()
        });
    }
    set!(a.max_job_duration => cfg.max_job_duration);
    set!(a.max_jobs => cfg.max_jobs);
    opt!(a.cpu_cores => cfg.cpu_cores);
    if let Some(r) = a.ram {
        cfg.ram_mb = Some(fract_core::units::parse_size_mb(&r)?);
    }
    if let Some(r) = a.disk {
        cfg.disk_mb = Some(fract_core::units::parse_size_mb(&r)?);
    }
    opt!(a.upload_mbps => cfg.upload_limit_mbps);
    set!(a.workloads => cfg.workloads);
    set!(a.sandbox => cfg.sandbox);
    if !a.allow_image.is_empty() {
        cfg.images.allowed = a.allow_image;
    }
    opt!(a.python_image => cfg.images.python);
    opt!(a.batch_image => cfg.images.batch);
    opt!(a.blender_image => cfg.images.blender);
    if let Some(p) = a.blender_path {
        let p = std::fs::canonicalize(&p).with_context(|| format!("no Blender at {p}"))?;
        cfg.blender_path = Some(p.to_string_lossy().into_owned());
    }
    if !a.model.is_empty() {
        cfg.inference.models = a.model;
        if cfg.inference.ollama_url.is_none() && cfg.inference.openai_url.is_none() {
            cfg.inference.ollama_url = Some("http://127.0.0.1:11434".into());
        }
    }
    opt!(a.ollama_url => cfg.inference.ollama_url);
    opt!(a.openai_url => cfg.inference.openai_url);
    opt!(a.max_temperature => cfg.safety.max_temperature_c);
    set!(a.public => cfg.public);
    if let Some(s) = a.security {
        cfg.security.profile = Security::parse(&s).context("the profile is trusted, restricted or isolated")?;
    }
    set!(a.public_gpu => cfg.security.public_gpu);
    set!(a.auto_relay => cfg.net.auto_relay);
    set!(a.relay_server => cfg.net.relay_server);
    if let Some(k) = a.network_key {
        cfg.net.private_key = (k != "none").then_some(k);
    }
    set!(a.manual_approval => cfg.manual_approval);
    if !a.allow_client.is_empty() {
        cfg.clients.allow = a.allow_client;
    }
    if !a.block_client.is_empty() {
        cfg.clients.block = a.block_client;
    }
    set!(a.min_completed_jobs => cfg.clients.min_completed_jobs);
    if !a.listen.is_empty() {
        cfg.net.listen = a.listen;
    }
    if !a.bootstrap.is_empty() {
        cfg.net.bootstrap = a.bootstrap;
    }
    if !a.relay.is_empty() {
        cfg.net.relays = a.relay;
    }
    set!(a.mdns => cfg.net.mdns);
    for r in a.rate {
        let (pair, v) = r.split_once('=').with_context(|| format!("--rate {r:?} is not PAIR=VALUE"))?;
        cfg.fx.manual.insert(pair.to_ascii_uppercase(), v.into());
    }
    set!(a.payment_window => cfg.payments.window);
    for w in a.available {
        if w == "always" {
            cfg.availability.clear();
            continue;
        }
        let (days, from, to) = parse_window(&w)?;
        cfg.availability.push(fract_host::config::Window { days, from, to });
    }
    Ok(())
}

fn wizard(cfg: &mut HostConfig) -> Result<()> {
    ensure!(ui::interactive(), "no terminal to ask questions on; pass flags (see `fract host configure --help`)");
    let hw = fract_exec::hardware::discover(&fract_core::fract_home());
    eprintln!("This machine: {} CPU threads, {} memory, {} GPU(s)", hw.cpu_cores, format_mb(hw.ram_mb), hw.gpus.len());
    for g in &hw.gpus {
        eprintln!("  GPU {}: {} ({})", g.index, g.model, format_mb(g.vram_mb));
    }
    cfg.name = ui::ask("Name others will see", &cfg.name)?;
    let region = ui::ask("Region (e.g. au, optional)", cfg.region.as_deref().unwrap_or(""))?;
    cfg.region = (!region.is_empty()).then_some(region);
    cfg.pricing.denomination =
        ui::ask("Price currency (AUD, USD, EUR, or a coin)", &cfg.pricing.denomination)?.to_ascii_uppercase();
    let current = cfg.pricing.hourly.clone().unwrap_or_else(|| "1.00".into());
    cfg.pricing.hourly = Some(ui::ask("Price per GPU-hour", &current)?);
    for g in &hw.gpus {
        let mut gc = cfg.gpu_config(g.index);
        let answer =
            ui::ask(&format!("Offer GPU {} ({})? (y/n)", g.index, g.model), if gc.enabled { "y" } else { "n" })?;
        gc.enabled = answer.starts_with('y');
        cfg.gpu.insert(g.index.to_string(), gc);
    }
    cfg.max_job_duration = ui::ask("Longest job", &cfg.max_job_duration)?;
    cfg.manual_approval =
        ui::ask("Approve each job by hand? (y/n)", if cfg.manual_approval { "y" } else { "n" })?.starts_with('y');
    if hw.gpus.is_empty() {
        let cpu = ui::ask("Price per hour for CPU jobs", "0.20")?;
        cfg.cpu_pricing = Some(OfferPricing {
            denomination: cfg.pricing.denomination.clone(),
            hourly: Some(cpu),
            ..Default::default()
        });
    }
    Ok(())
}

fn host_wallets(ctx: &Ctx) -> Result<Vec<HostWallet>> {
    let mut out = Vec::new();
    for e in wallet::load(ctx)?.entries {
        let Some(address) = e.address.clone() else { continue };
        let adapter =
            wallet::build(&e.adapter).with_context(|| format!("{}@{}", e.adapter.symbol, e.adapter.network))?;
        // A local key is used only to pay settlement gas, and only if unlockable
        // without a prompt; otherwise settlements are printed to send by hand.
        let gas_secret = e.key.as_ref().and_then(|k| wallet::secret(ctx, k).ok());
        out.push(HostWallet { adapter, address, gas_secret });
    }
    Ok(out)
}

async fn start(ctx: &Ctx, detach: bool) -> Result<()> {
    let cfg = load_cfg(ctx)?;
    if detach {
        ensure!(
            fract_host::send_control(&ctx.host_dir(), &json!({"cmd": "status"})).await.is_err(),
            "the host is already running"
        );
        std::fs::create_dir_all(ctx.host_dir())?;
        let log_path = ctx.host_dir().join("host.log");
        let log = std::fs::OpenOptions::new().create(true).append(true).open(&log_path)?;
        let mut cmd = std::process::Command::new(std::env::current_exe()?);
        cmd.arg("--home").arg(&ctx.home).args(["host", "start"]);
        cmd.stdin(std::process::Stdio::null()).stdout(log.try_clone()?).stderr(log);
        {
            use std::os::unix::process::CommandExt;
            // Its own process group, so closing this terminal does not stop it.
            cmd.process_group(0);
        }
        let mut child = cmd.spawn()?;
        for _ in 0..200 {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            if let Some(s) = child.try_wait()? {
                let tail = std::fs::read_to_string(&log_path).unwrap_or_default();
                let tail: Vec<&str> = tail.lines().rev().take(3).collect();
                bail!("the host exited ({s}): {}", tail.into_iter().rev().collect::<Vec<_>>().join(" / "));
            }
            if let Ok(st) = fract_host::send_control(&ctx.host_dir(), &json!({"cmd": "status"})).await {
                if ctx.json {
                    return ui::print_json(&json!({"pid": child.id(), "status": st}));
                }
                println!("Host running in the background (process {}). Stop it with `fract host stop`.", child.id());
                return Ok(());
            }
        }
        bail!("the host did not become ready; see {}", log_path.display());
    }
    let wallets = host_wallets(ctx)?;
    let opts = HostOptions { key: ctx.key("host")?, config_path: ctx.host_config(), data_dir: ctx.host_dir(), wallets };
    let json_out = ctx.json;
    fract_host::run(opts, move |i| {
        if json_out {
            let _ = ui::print_json(&json!({"peer_id": i.peer_id, "addresses": i.addresses, "sandbox": i.sandbox, "workloads": i.workloads, "currencies": i.currencies}));
            return;
        }
        println!("Hosting as {}", ui::accent(&i.peer_id));
        ui::fields(&[
            ("Sandbox", i.sandbox.clone()),
            ("Workloads", i.workloads.iter().map(|w| w.name()).collect::<Vec<_>>().join(", ")),
            ("GPUs", i.gpus.to_string()),
            ("Currencies", i.currencies.join(", ")),
            ("Visibility", if i.public { "public".into() } else { "private".into() }),
        ]);
        println!("Addresses");
        for a in &i.addresses {
            println!("  {a}");
        }
        let _ = &cfg;
    })
    .await
}

fn print_status(s: &serde_json::Value) {
    let text = |k: &str| s[k].as_str().map(str::to_string).unwrap_or_else(|| s[k].to_string());
    ui::fields(&[
        ("Host id", text("peer_id")),
        ("Sandbox", text("sandbox")),
        ("Visibility", if s["public"] == true { "public".into() } else { "private".into() }),
        ("Accepting", if s["accepting"] == true { "yes".into() } else { "no (outside availability)".into() }),
        ("Peers", text("connected_peers")),
        ("Active jobs", text("active_jobs")),
    ]);
    if let Some(gpus) = s["gpus"].as_array().filter(|g| !g.is_empty()) {
        println!();
        let rows: Vec<Vec<String>> = gpus
            .iter()
            .map(|g| {
                vec![
                    g["index"].to_string(),
                    g["model"].as_str().unwrap_or("").into(),
                    format_mb(g["vram_mb"].as_u64().unwrap_or(0)),
                    g["temperature_c"].as_u64().map(|t| format!("{t} C")).unwrap_or_default(),
                    g["unavailable"].as_str().unwrap_or("available").into(),
                ]
            })
            .collect();
        ui::table(&["GPU", "Model", "VRAM", "Temperature", "State"], &rows);
    }
}

async fn gpu(ctx: &Ctx, index: u32, cmd: GpuCmd) -> Result<()> {
    let mut cfg = load_cfg(ctx)?;
    let hw = fract_exec::hardware::gpus();
    ensure!(hw.iter().any(|g| g.index == index), "this machine has no GPU {index}");
    let mut gc: GpuConfig = cfg.gpu_config(index);
    let card = |gc: &GpuConfig, cfg: &HostConfig| gc.pricing.clone().unwrap_or_else(|| cfg.pricing.clone());
    match cmd {
        GpuCmd::Enable => gc.enabled = true,
        GpuCmd::Disable => gc.enabled = false,
        GpuCmd::Show => {
            let c = card(&gc, &cfg);
            if ctx.json {
                return ui::print_json(
                    &json!({"index": index, "enabled": gc.enabled, "accept": gc.accept, "max_job_duration": gc.max_job_duration, "pricing": c}),
                );
            }
            ui::fields(&[
                ("Offered", gc.enabled.to_string()),
                ("Accepts", if gc.accept.is_empty() { "default".into() } else { gc.accept.join(", ") }),
                ("Longest job", gc.max_job_duration.clone().unwrap_or_else(|| cfg.max_job_duration.clone())),
            ]);
            println!("\n{}", toml::to_string_pretty(&c)?.trim_end());
            return Ok(());
        }
        GpuCmd::Price {
            per_minute,
            hourly,
            daily,
            weekly,
            fixed_job,
            denomination,
            min_duration,
            min_payment,
            discount,
            schedule,
            demand_max,
        } => {
            let mut c = card(&gc, &cfg);
            // Naming any price replaces the old set of prices.
            if per_minute.is_some() || hourly.is_some() || daily.is_some() || weekly.is_some() || fixed_job.is_some() {
                (c.per_minute, c.hourly, c.daily, c.weekly, c.fixed_job) =
                    (per_minute, hourly, daily, weekly, fixed_job);
            }
            if let Some(d) = denomination {
                c.denomination = d.to_ascii_uppercase();
            }
            if min_duration.is_some() {
                c.min_duration = min_duration;
            }
            if min_payment.is_some() {
                c.min_payment = min_payment;
            }
            if !discount.is_empty() {
                c.discounts = discount
                    .iter()
                    .map(|d| {
                        let (t, p) =
                            d.split_once('=').with_context(|| format!("discount {d:?} is not DURATION=PERCENT"))?;
                        parse_duration(t)?;
                        Ok(Discount { min_duration: t.into(), percent: p.parse()? })
                    })
                    .collect::<Result<_>>()?;
            }
            if !schedule.is_empty() {
                c.schedule = schedule
                    .iter()
                    .map(|s| {
                        let (w, p) =
                            s.rsplit_once('=').with_context(|| format!("schedule {s:?} is not WINDOW=PERCENT"))?;
                        let (days, from, to) = parse_window(w)?;
                        Ok(ScheduleRule { days, from, to, percent: p.parse()? })
                    })
                    .collect::<Result<_>>()?;
            }
            if let Some(m) = demand_max {
                c.demand = (m > 100).then_some(Demand { max_percent: m });
            }
            c.validate()?;
            gc.pricing = Some(c);
        }
        GpuCmd::Accept { currencies } => {
            gc.accept =
                currencies.split(',').map(|s| s.trim().to_ascii_uppercase()).filter(|s| !s.is_empty()).collect();
            let known = wallet::load(ctx)?;
            for c in &gc.accept {
                if !known.entries.iter().any(|e| {
                    e.adapter.symbol == *c
                        || format!("{}@{}", e.adapter.symbol, e.adapter.network).eq_ignore_ascii_case(c)
                }) {
                    eprintln!("note: no wallet is connected for {c}, so it cannot be offered yet");
                }
            }
        }
        GpuCmd::AutoAdjust { state, reference, asset } => {
            let mut c = card(&gc, &cfg);
            if state == "enable" {
                let reference = reference.to_ascii_uppercase();
                if !c.denomination.eq_ignore_ascii_case(&reference) {
                    convert_card(&mut c, &cfg, &reference).await?;
                }
            } else {
                let asset =
                    asset.context("say which coin to freeze the price in, e.g. --asset SOL")?.to_ascii_uppercase();
                if !c.denomination.eq_ignore_ascii_case(&asset) {
                    convert_card(&mut c, &cfg, &asset).await?;
                }
            }
            println!("GPU {index} is now priced at {} {}/h", c.summary().hourly.unwrap_or_default(), c.denomination);
            gc.pricing = Some(c);
        }
        GpuCmd::MaxJobDuration { duration } => {
            println!("Longest job on GPU {index}: {}", format_duration(parse_duration(&duration)?));
            gc.max_job_duration = Some(duration);
        }
    }
    cfg.gpu.insert(index.to_string(), gc);
    let live = save_cfg(ctx, &cfg).await?;
    println!("GPU {index} saved{}", if live { " and applied to the running host" } else { "" });
    Ok(())
}

/// Rewrite a rate card in another currency at today's exchange rates.
async fn convert_card(c: &mut OfferPricing, cfg: &HostConfig, to: &str) -> Result<()> {
    use fract_core::money::{format_fixed, parse_fixed, Denomination};
    let fx = FxOracle::new(cfg.fx.clone())?;
    let decimals = |d: &Denomination| match d {
        Denomination::Fiat(_) => 6u8,
        Denomination::Crypto(s) => match s.as_str() {
            "ETH" => 18,
            "SOL" => 9,
            "XMR" => 12,
            "BTC" | "LTC" => 8,
            _ => 6,
        },
    };
    let (from_d, to_d) = (Denomination::parse(&c.denomination), Denomination::parse(to));
    let (num, den): (u128, u128) = match (&from_d, &to_d) {
        (Denomination::Fiat(f), Denomination::Crypto(coin)) => (1_000_000, fx.rate(coin, f).await?.price_micro as u128),
        (Denomination::Crypto(coin), Denomination::Fiat(f)) => (fx.rate(coin, f).await?.price_micro as u128, 1_000_000),
        _ => bail!("convert between a fiat currency and a coin"),
    };
    let (fd, td) = (decimals(&from_d), decimals(&to_d));
    let convert = |v: &mut Option<String>| -> Result<()> {
        if let Some(s) = v {
            let atoms = parse_fixed(s, fd)?;
            let scaled = atoms
                .checked_mul(10u128.pow(td as u32))
                .and_then(|x| x.checked_mul(num))
                .context("price is too large to convert")?;
            *s = format_fixed(scaled / den / 10u128.pow(fd as u32), td);
        }
        Ok(())
    };
    convert(&mut c.per_minute)?;
    convert(&mut c.hourly)?;
    convert(&mut c.daily)?;
    convert(&mut c.weekly)?;
    convert(&mut c.fixed_job)?;
    convert(&mut c.min_payment)?;
    c.denomination = to.to_string();
    c.validate()
}

async fn pricing(ctx: &Ctx) -> Result<()> {
    let cfg = load_cfg(ctx)?;
    let fx = FxOracle::new(cfg.fx.clone())?;
    let adapters: Vec<_> = wallet::load(ctx)?.entries.iter().filter_map(|e| wallet::build(&e.adapter).ok()).collect();
    let mut rows = Vec::new();
    let mut out = Vec::new();
    let mut offers: Vec<(String, OfferPricing, Vec<String>)> = fract_exec::hardware::gpus()
        .iter()
        .map(|g| {
            let gc = cfg.gpu_config(g.index);
            let label = format!("{} {}{}", g.index, g.model, if gc.enabled { "" } else { " (disabled)" });
            (label, gc.pricing.unwrap_or_else(|| cfg.pricing.clone()), gc.accept)
        })
        .collect();
    if let Some(c) = &cfg.cpu_pricing {
        offers.push(("CPU only".into(), c.clone(), vec![]));
    }
    for (label, card, accept) in offers {
        let accept = if accept.is_empty() { cfg.accept.clone() } else { accept };
        let listed = format!("{} {}/h", card.summary().hourly.unwrap_or_else(|| "-".into()), card.denomination);
        for a in adapters.iter().filter(|a| accept.is_empty() || accept.iter().any(|s| a.asset().matches(s))) {
            let ctx_q = QuoteContext {
                duration_secs: 3600,
                at: chrono::Local::now(),
                utilisation_percent: 0,
                prefer_fixed: false,
            };
            let (value, note) = match quote_price(&[&card], &fx, a.asset(), ctx_q).await {
                Ok(p) => {
                    let amount = p.charge.due(3600);
                    let src =
                        p.fx.map(|f| {
                            format!(
                                "{} {} per coin from {}",
                                fract_core::money::format_fixed(f.price_micro as u128, 6),
                                f.fiat,
                                f.sources.join(", ")
                            )
                        })
                        .unwrap_or_else(|| "fixed".into());
                    (a.asset().fmt_amount(amount), src)
                }
                Err(e) => ("unavailable".into(), format!("{e:#}")),
            };
            out.push(
                json!({"offer": label, "listed": listed, "asset": a.asset().id(), "one_hour": value, "rate": note}),
            );
            rows.push(vec![label.clone(), listed.clone(), a.asset().id(), value, note]);
        }
    }
    if ctx.json {
        return ui::print_json(&out);
    }
    if rows.is_empty() {
        println!("Nothing to price: connect a wallet and configure a rate.");
    } else {
        ui::table(&["Offer", "Your price", "Paid in", "One hour now", "Exchange rate"], &rows);
    }
    Ok(())
}

pub async fn run(ctx: &Ctx, cmd: HostCmd) -> Result<()> {
    let control = |v: serde_json::Value| {
        let dir = ctx.host_dir();
        async move { fract_host::send_control(&dir, &v).await }
    };
    match cmd {
        HostCmd::Configure(args) => {
            let mut cfg = if ctx.host_config().exists() { load_cfg(ctx)? } else { HostConfig::default() };
            if args.is_empty() {
                wizard(&mut cfg)?;
            } else {
                apply(&mut cfg, args)?;
            }
            let live = save_cfg(ctx, &cfg).await?;
            if ctx.json {
                return ui::print_json(&cfg);
            }
            println!(
                "Saved {}{}",
                ctx.host_config().display(),
                if live { " and applied to the running host (network changes need a restart)" } else { "" }
            );
        }
        HostCmd::Start { detach } => start(ctx, detach).await?,
        HostCmd::Security { command } => security(ctx, command).await?,
        HostCmd::Stop => {
            control(json!({"cmd": "stop"})).await?;
            // A host with jobs stays up for a few seconds to tell their clients.
            for _ in 0..300 {
                if control(json!({"cmd": "status"})).await.is_err() {
                    println!("Host stopped.");
                    return Ok(());
                }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
            bail!("the host is still shutting down");
        }
        HostCmd::Status => match control(json!({"cmd": "status"})).await {
            Ok(s) if ctx.json => ui::print_json(&s)?,
            Ok(s) => print_status(&s),
            Err(_) if ctx.json => ui::print_json(&json!({"running": false}))?,
            Err(_) => println!("The host is not running."),
        },
        HostCmd::Hardware => {
            let hw = fract_exec::hardware::discover(&ctx.home);
            let cfg = load_cfg(ctx).unwrap_or_default();
            if ctx.json {
                return ui::print_json(&hw);
            }
            ui::fields(&[
                ("CPU", format!("{} ({} threads)", hw.cpu_model, hw.cpu_cores)),
                ("Memory", format!("{} ({} free)", format_mb(hw.ram_mb), format_mb(hw.ram_available_mb))),
                ("Disk free", format_mb(hw.disk_free_mb)),
                ("Security", cfg.security.profile.name().into()),
                ("Sandbox", assessment(ctx, &cfg).require().map(|b| b.name()).unwrap_or_else(|e| e.to_string())),
            ]);
            if hw.gpus.iter().any(|g| g.unified) {
                let reserve = cfg.security.memory_reserve_mb.unwrap_or(fract_host::config::UNIFIED_RESERVE_MB);
                let m = fract_exec::hardware::memory();
                println!(
                    "\nThe GPU shares system memory: {} is free now, {}% of swap is used, and jobs are\nrefused unless {} would stay free.",
                    format_mb(m.available_mb),
                    m.swap_used_percent(),
                    format_mb(reserve)
                );
            }
            if !hw.gpus.is_empty() {
                println!();
                let rows: Vec<Vec<String>> = hw
                    .gpus
                    .iter()
                    .map(|g| {
                        let gc = cfg.gpu_config(g.index);
                        let card = gc.pricing.clone().unwrap_or_else(|| cfg.pricing.clone()).summary();
                        vec![
                            g.index.to_string(),
                            g.model.clone(),
                            format!("{}{}", format_mb(g.vram_mb), if g.unified { " shared" } else { "" }),
                            if gc.enabled { "offered".into() } else { "kept".into() },
                            format!("{} {}/h", card.hourly.unwrap_or_else(|| "-".into()), card.denomination),
                        ]
                    })
                    .collect();
                ui::table(&["GPU", "Model", "VRAM", "Use", "Price"], &rows);
            }
        }
        HostCmd::Earnings => {
            let e = fract_host::earnings(&ctx.host_dir());
            if ctx.json {
                return ui::print_json(
                    &e.iter()
                        .map(|(k, v)| json!({"asset": k, "decimals": v.0.decimals, "totals": v.1}))
                        .collect::<Vec<_>>(),
                );
            }
            if e.is_empty() {
                println!("No jobs yet.");
                return Ok(());
            }
            let rows: Vec<Vec<String>> = e
                .values()
                .map(|(a, t)| {
                    vec![
                        a.id(),
                        a.fmt_amount(t.settled),
                        a.fmt_amount(t.pending),
                        a.fmt_amount(t.unpaid),
                        t.jobs.to_string(),
                    ]
                })
                .collect();
            ui::table(&["Currency", "Settled", "Awaiting settlement", "Unpaid", "Jobs"], &rows);
        }
        HostCmd::Payments => {
            let jobs = fract_host::job::JobDirs::load_all(&ctx.host_dir().join("jobs"));
            let mut rows = Vec::new();
            let mut manual = Vec::new();
            for j in &jobs {
                let a = &j.quote.asset;
                let state = match &j.settlement {
                    Some(fract_host::Settlement::Submitted { txid, amount }) if amount.0 == 0 => {
                        format!("deposit returned in {txid}")
                    }
                    Some(fract_host::Settlement::Submitted { txid, amount }) => {
                        format!("sent {} in {txid}", a.fmt_amount(*amount))
                    }
                    Some(fract_host::Settlement::Manual { steps, amount }) => {
                        manual.push((j.id.clone(), steps.clone()));
                        format!("send by hand: {}", a.fmt_amount(*amount))
                    }
                    Some(fract_host::Settlement::Failed { error }) => format!("failed, retrying: {error}"),
                    Some(fract_host::Settlement::Nothing) => match &j.funds {
                        fract_host::Funds::Prepaid { total, .. } => {
                            let extra = total.saturating_sub(j.due());
                            if extra.0 > 0 {
                                format!("prepaid, {} unused (refund at your discretion)", a.fmt_amount(extra))
                            } else {
                                "prepaid".into()
                            }
                        }
                        _ => "nothing to collect".into(),
                    },
                    None if j.state.is_terminal()
                        && j.due().0 == 0
                        && matches!(j.funds, fract_host::Funds::Channel { .. }) =>
                    {
                        "nothing owed; waiting for the client's release".into()
                    }
                    None => "not yet".into(),
                };
                rows.push(vec![j.id.clone(), a.id(), a.fmt_amount(j.due()), a.fmt_amount(j.paid()), state]);
            }
            if ctx.json {
                return ui::print_json(&jobs.iter().map(|j| json!({"job": j.id, "asset": j.quote.asset.id(), "due": j.due(), "paid": j.paid(), "settlement": j.settlement})).collect::<Vec<_>>());
            }
            if rows.is_empty() {
                println!("No jobs yet.");
            } else {
                ui::table(&["Job", "Currency", "Due", "Covered", "Settlement"], &rows);
            }
            for (job, steps) in manual {
                println!("\nJob {job}: send from any wallet");
                for s in steps {
                    ui::fields(&[("What", s.description), ("To", s.to), ("Data", s.data.unwrap_or_default())]);
                }
            }
        }
        HostCmd::Pricing => pricing(ctx).await?,
        HostCmd::Jobs => {
            let jobs = fract_host::job::JobDirs::load_all(&ctx.host_dir().join("jobs"));
            if ctx.json {
                return ui::print_json(&jobs.iter().map(|j| json!({"job": j.id, "client": j.client, "kind": j.workload.kind(), "state": j.state.label(), "due": j.due(), "paid": j.paid()})).collect::<Vec<_>>());
            }
            let rows: Vec<Vec<String>> = jobs
                .iter()
                .map(|j| {
                    vec![
                        j.id.clone(),
                        ui::short(&j.client),
                        j.workload.kind().name().into(),
                        j.state.label(),
                        j.quote.asset.fmt_amount(j.due()),
                    ]
                })
                .collect();
            if rows.is_empty() {
                println!("No jobs yet.");
            } else {
                ui::table(&["Job", "Client", "Kind", "State", "Due"], &rows);
            }
        }
        HostCmd::Approve { job } => {
            control(json!({"cmd": "approve", "job": job})).await?;
            println!("Approved {job}");
        }
        HostCmd::Reject { job } => {
            control(json!({"cmd": "reject", "job": job})).await?;
            println!("Rejected {job}");
        }
        HostCmd::Cancel { job } => {
            control(json!({"cmd": "cancel", "job": job})).await?;
            println!("Cancelling {job}");
        }
        HostCmd::Gpu { index, command } => gpu(ctx, index, command).await?,
    }
    Ok(())
}
