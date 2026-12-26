//! Client commands: search, run, follow and settle jobs.

use crate::{ui, wallet, Ctx};
use anyhow::{bail, ensure, Context, Result};
use clap::{Args, Subcommand};
use fract_client::market::{rank, Filter, Offer, Strategy};
use fract_client::store::{JobRecord, Store};
use fract_client::{Client, ClientConfig, ClientWallet, Event, Events, PayPrompt, RunOutcome, RunRequest, Session};
use fract_core::money::{format_fixed, parse_fixed};
use fract_core::proto::*;
use fract_core::signed::Signed;
use fract_core::units::{format_duration, format_mb, parse_duration, parse_size_mb};
use fract_core::PeerId;
use serde_json::json;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};

#[derive(Args, Default, Clone)]
pub struct HardwareArgs {
    /// GPU model, e.g. RTX-5090.
    #[arg(long)]
    gpu: Option<String>,
    /// Smallest VRAM per GPU, e.g. 24GB.
    #[arg(long)]
    min_vram: Option<String>,
    /// Number of GPUs.
    #[arg(long)]
    gpus: Option<u32>,
}

#[derive(Args, Clone)]
pub struct SearchArgs {
    #[command(flatten)]
    hw: HardwareArgs,
    /// Only hosts that accept this currency.
    #[arg(long)]
    currency: Option<String>,
    /// cheapest, fastest, best-value, latency or reputation.
    #[arg(long)]
    sort: Option<String>,
    /// blender, python, batch, container or inference.
    #[arg(long)]
    workload: Option<String>,
    /// Highest price per hour in your reference currency.
    #[arg(long)]
    max_hourly: Option<String>,
    /// Only hosts in this region
    #[arg(long)]
    region: Option<String>,
    /// Highest round-trip time in milliseconds
    #[arg(long)]
    max_latency: Option<u64>,
    /// Lowest upload limit, in Mbit/s
    #[arg(long)]
    min_bandwidth: Option<u32>,
    /// Lowest score from your own history (0-100)
    #[arg(long)]
    min_reputation: Option<u32>,
    /// Also ask this address directly (repeatable).
    #[arg(long)]
    peer: Vec<String>,
    /// Lowest isolation to accept: trusted, restricted or isolated.
    #[arg(long)]
    security: Option<String>,
    /// Seconds to look for hosts.
    #[arg(long, default_value_t = 5)]
    wait: u64,
}

#[derive(Args, Clone)]
pub struct RunOpts {
    #[command(flatten)]
    hw: HardwareArgs,
    /// CPU threads wanted
    #[arg(long)]
    cpu: Option<u32>,
    /// Memory wanted, e.g. 16GB
    #[arg(long)]
    ram: Option<String>,
    /// Disk wanted, e.g. 20GB
    #[arg(long)]
    disk: Option<String>,
    /// Longest the job may run; it also sets the most you can be charged.
    #[arg(long, default_value = "1h")]
    max_duration: String,
    /// Currency to pay with (a connected wallet).
    #[arg(long)]
    currency: Option<String>,
    /// channel (escrow) or prepaid.
    #[arg(long, value_parser = ["channel", "prepaid"])]
    mode: Option<String>,
    /// Buy the host's fixed whole-job price.
    #[arg(long)]
    fixed: bool,
    /// Use this host: its name, or the end of its id.
    #[arg(long)]
    provider: Option<String>,
    /// Host address to dial directly (repeatable).
    #[arg(long)]
    peer: Vec<String>,
    /// cheapest, fastest, best-value, latency or reputation
    #[arg(long)]
    sort: Option<String>,
    /// Refuse quotes above this, e.g. "5" (reference currency) or "0.1 SOL".
    #[arg(long)]
    budget: Option<String>,
    /// Accept the quote without asking.
    #[arg(short, long)]
    yes: bool,
    /// Show the quote and stop.
    #[arg(long)]
    quote_only: bool,
    /// Where results are written.
    #[arg(long, default_value = "fract-results")]
    out: PathBuf,
    /// Lowest isolation to accept: trusted, restricted or isolated.
    #[arg(long)]
    security: Option<String>,
    /// Ask for network access inside the sandbox.
    #[arg(long)]
    network: bool,
    /// Try another host this many times if one fails.
    #[arg(long, default_value_t = 1)]
    retry: u32,
    /// Seconds to look for hosts
    #[arg(long, default_value_t = 5)]
    wait: u64,
}

#[derive(Subcommand)]
pub enum RunCmd {
    /// Render a .blend file.
    Blender {
        /// The .blend file
        scene: PathBuf,
        /// e.g. 1, 1-24 or 1,5,9
        #[arg(long, default_value = "1")]
        frames: String,
        /// Render samples
        #[arg(long)]
        samples: Option<u32>,
        /// Percentage of the scene's resolution.
        #[arg(long)]
        resolution: Option<u32>,
        /// cycles, eevee or workbench
        #[arg(long)]
        engine: Option<String>,
        /// Divide the frames between this many hosts.
        #[arg(long, default_value_t = 1)]
        split: usize,
        #[command(flatten)]
        opts: RunOpts,
    },
    /// Use a model served by a host.
    Ollama {
        /// Model name as the host lists it
        #[arg(long)]
        model: String,
        /// Answer one prompt and finish. Without it, an interactive session.
        #[arg(long)]
        prompt: Option<String>,
        /// Longest reply in tokens
        #[arg(long)]
        max_tokens: Option<u32>,
        /// Expose the session as a local Ollama-style `/api/generate` endpoint.
        #[arg(long)]
        serve: Option<String>,
        /// Use the host's OpenAI-compatible server (llama.cpp, vLLM) instead.
        #[arg(long)]
        openai: bool,
        #[command(flatten)]
        opts: RunOpts,
    },
    /// Run a Python script.
    Python {
        /// The Python script
        script: PathBuf,
        /// Extra files or directories to send (repeatable).
        #[arg(long)]
        input: Vec<PathBuf>,
        #[command(flatten)]
        opts: RunOpts,
        /// Arguments for the script, after `--`.
        #[arg(last = true)]
        args: Vec<String>,
    },
    /// Run a command over your files.
    Batch {
        /// Files or directories to send (repeatable)
        #[arg(long)]
        input: Vec<PathBuf>,
        #[command(flatten)]
        opts: RunOpts,
        /// Command and arguments, after `--`
        #[arg(last = true, required = true)]
        command: Vec<String>,
    },
    /// Run a container image the host allows.
    Container {
        /// Image name, exactly as the host allows it
        image: String,
        /// Files or directories to send (repeatable)
        #[arg(long)]
        input: Vec<PathBuf>,
        #[command(flatten)]
        opts: RunOpts,
        /// Command and arguments, after `--`
        #[arg(last = true, required = true)]
        command: Vec<String>,
    },
}

fn client_config(ctx: &Ctx) -> Result<ClientConfig> {
    ClientConfig::load(&ctx.client_config())
}

async fn client(ctx: &Ctx, cfg: ClientConfig) -> Result<Client> {
    // Keys stay locked until a command needs to sign with one.
    let mut wallets = Vec::new();
    for e in wallet::load(ctx)?.entries {
        match wallet::build(&e.adapter) {
            Ok(adapter) => wallets.push(ClientWallet { adapter, secret: None, address: e.address.clone() }),
            Err(err) => tracing::warn!("{}@{}: {err:#}", e.adapter.symbol, e.adapter.network),
        }
    }
    Client::connect(ctx.key("client")?, cfg, ctx.client_dir(), wallets).await
}

fn unlock(ctx: &Ctx, client: &mut Client, asset: &str) -> Result<()> {
    let entries = wallet::load(ctx)?.entries;
    for w in client.wallets.iter_mut().filter(|w| w.adapter.asset().matches(asset)) {
        let a = w.adapter.asset();
        let entry = entries.iter().find(|e| e.adapter.symbol == a.symbol && e.adapter.network == a.network);
        if let Some(name) = entry.and_then(|e| e.key.clone()) {
            w.secret = Some(wallet::secret(ctx, &name)?);
        }
    }
    Ok(())
}

fn wanted_security(text: Option<&str>) -> Result<Option<Security>> {
    text.map(|s| Security::parse(s).context("security is trusted, restricted or isolated")).transpose()
}

fn filter_from(hw: &HardwareArgs) -> Result<Filter> {
    Ok(Filter {
        gpus: hw.gpus.unwrap_or(0),
        gpu_model: hw.gpu.clone(),
        min_vram_mb: hw.min_vram.as_deref().map(parse_size_mb).transpose()?.unwrap_or(0),
        ..Default::default()
    })
}

fn fiat(micro: Option<u64>, currency: &str) -> String {
    match micro {
        Some(m) => format!("{currency} {}", format_fixed((m as u128 + 5000) / 10_000, 2)),
        None => "unknown".into(),
    }
}

async fn dial_all(client: &Client, peers: &[String]) -> Result<Vec<PeerId>> {
    let mut out = Vec::new();
    for p in peers {
        let addr = p.parse().with_context(|| format!("bad address {p:?}"))?;
        out.push(client.dial(addr).await?);
    }
    Ok(out)
}

pub async fn search(ctx: &Ctx, args: SearchArgs) -> Result<()> {
    let cfg = client_config(ctx)?;
    let reference = cfg.reference_currency.clone();
    let strategy = Strategy::parse(args.sort.as_deref().unwrap_or(&cfg.strategy))?;
    let mut filter = filter_from(&args.hw)?;
    filter.asset = args.currency.clone();
    filter.workload = args
        .workload
        .as_deref()
        .map(|w| WorkloadKind::parse(w).with_context(|| format!("unknown workload {w:?}")))
        .transpose()?;
    filter.region = args.region.clone().or(cfg.region.clone());
    filter.max_latency_ms = args.max_latency.or(cfg.max_latency_ms);
    filter.min_upload_mbps = args.min_bandwidth;
    filter.min_reputation = args.min_reputation.or(cfg.min_reputation);
    filter.max_hourly_micro = args
        .max_hourly
        .as_deref()
        .or(cfg.max_hourly.as_deref())
        .map(|v| parse_fixed(v, 6).map(|m| m as u64))
        .transpose()?;
    filter.security = wanted_security(args.security.as_deref().or(cfg.min_security.as_deref()))?;
    let client = client(ctx, cfg).await?;
    dial_all(&client, &args.peer).await?;
    let mut offers = client.search(&filter, Duration::from_secs(args.wait)).await?;
    client.shutdown().await;
    rank(&mut offers, strategy);
    if ctx.json {
        return ui::print_json(&offers);
    }
    if offers.is_empty() {
        println!("No hosts match. Check `fract network status`, or relax the filters.");
        return Ok(());
    }
    let rows: Vec<Vec<String>> = offers
        .iter()
        .map(|o| {
            let gpus = if o.matching.is_empty() { &o.ad.gpus } else { &o.matching };
            let mut models: Vec<String> = Vec::new();
            for g in gpus {
                let label = format!(
                    "{} {}",
                    g.model.trim_start_matches("NVIDIA ").trim_start_matches("GeForce "),
                    format_mb(g.vram_mb)
                );
                let n = gpus.iter().filter(|x| x.model == g.model && x.vram_mb == g.vram_mb).count();
                let label = if n > 1 { format!("{n} × {label}") } else { label };
                if !models.contains(&label) {
                    models.push(label);
                }
            }
            let mut assets: Vec<String> =
                gpus.iter().flat_map(|g| &g.assets).chain(&o.ad.cpu_assets).map(|a| a.id()).collect();
            assets.sort();
            assets.dedup();
            vec![
                format!("{} {}", o.ad.name, ui::short(&o.peer.to_string())),
                if models.is_empty() { format!("{} CPU threads", o.ad.cpu_cores) } else { models.join(", ") },
                match o.hourly_micro {
                    Some(_) => fiat(o.hourly_micro, &reference),
                    // No exchange rate: show the price as the host lists it.
                    None => gpus
                        .first()
                        .map(|g| &g.rate)
                        .or(o.ad.cpu_rate.as_ref())
                        .and_then(|r| Some(format!("{} {}", r.hourly.as_ref()?, r.denomination)))
                        .unwrap_or_else(|| "on quote".into()),
                },
                assets.join(" "),
                o.latency_ms.map(|l| format!("{l} ms")).unwrap_or_default(),
                if o.jobs_with_host == 0 {
                    "no history".into()
                } else {
                    format!("{} ({} jobs)", o.reputation, o.jobs_with_host)
                },
                if o.others.good + o.others.bad == 0 {
                    "none".into()
                } else {
                    format!("{} good, {} bad", o.others.good, o.others.bad)
                },
            ]
        })
        .collect();
    ui::table(&["Host", "Hardware", "Per hour", "Accepts", "Latency", "Your record", "Other clients"], &rows);
    Ok(())
}

// ---------------------------------------------------------------- running

struct Candidate {
    peer: PeerId,
    name: String,
    addrs: Vec<String>,
    latency_ms: Option<u64>,
    record: String,
    quote: Signed<Quote>,
    terms: Quote,
}

/// Find hosts and get firm quotes, best first.
async fn candidates(client: &Client, opts: &RunOpts, workload: &Workload, input_bytes: u64) -> Result<Vec<Candidate>> {
    let cfg = &client.cfg;
    let strategy = Strategy::parse(opts.sort.as_deref().unwrap_or(&cfg.strategy))?;
    let asset = opts
        .currency
        .clone()
        .or_else(|| cfg.preferred_asset.clone())
        .or_else(|| client.wallets.first().map(|w| w.adapter.asset().id()))
        .context("connect a wallet first: `fract wallet connect <currency>`")?;
    client.wallet(&asset)?;
    let mut filter = filter_from(&opts.hw)?;
    let kind = workload.kind();
    filter.workload = Some(kind);
    filter.asset = Some(asset.clone());
    filter.region = cfg.region.clone();
    filter.max_latency_ms = cfg.max_latency_ms;
    filter.min_reputation = cfg.min_reputation;
    filter.max_hourly_micro = cfg.max_hourly.as_deref().map(|v| parse_fixed(v, 6).map(|m| m as u64)).transpose()?;
    match workload {
        Workload::Container { image, .. } => filter.image = Some(image.clone()),
        Workload::Inference { model, .. } => filter.model = Some(model.clone()),
        _ => {}
    }
    // Renders and inference default to one GPU; other jobs rent one if asked.
    let gpus = opts.hw.gpus.unwrap_or_else(|| {
        u32::from(
            opts.hw.gpu.is_some()
                || opts.hw.min_vram.is_some()
                || matches!(kind, WorkloadKind::Blender | WorkloadKind::Inference),
        )
    });
    filter.gpus = gpus;
    filter.security = wanted_security(opts.security.as_deref().or(cfg.min_security.as_deref()))?;
    let resources = ResourceRequest {
        gpus,
        min_vram_mb: filter.min_vram_mb,
        gpu_model: opts.hw.gpu.clone(),
        cpu_cores: opts.cpu.unwrap_or(0),
        ram_mb: opts.ram.as_deref().map(parse_size_mb).transpose()?.unwrap_or(0),
        disk_mb: opts.disk.as_deref().map(parse_size_mb).transpose()?.unwrap_or(0),
        network: opts.network,
        max_duration_secs: parse_duration(&opts.max_duration)?,
    };
    let request = QuoteRequest {
        workload: workload.clone(),
        resources,
        asset,
        mode: opts
            .mode
            .as_deref()
            .map(|m| if m == "channel" { SettlementMode::Channel } else { SettlementMode::Prepaid }),
        input_bytes,
        prefer_fixed: opts.fixed,
    };

    let dialled = dial_all(client, &opts.peer).await?;
    let mut offers = client.search(&filter, Duration::from_secs(opts.wait)).await?;
    // A host named by address may be private and so not advertised at all.
    let direct: Vec<PeerId> = dialled.into_iter().filter(|p| !offers.iter().any(|o| o.peer == *p)).collect();
    if !opts.peer.is_empty() {
        let named: Vec<PeerId> =
            opts.peer.iter().filter_map(|a| a.parse().ok().and_then(|a| fract_net::peer_of(&a))).collect();
        offers.retain(|o| named.contains(&o.peer));
    }
    if gpus == 0 {
        // Hosts sell time without a GPU only if they set a price for it.
        let before = offers.len();
        offers.retain(|o| o.ad.cpu_assets.iter().any(|a| a.matches(&request.asset)));
        ensure!(
            before == 0 || !offers.is_empty() || !direct.is_empty(),
            "no host sells CPU-only time for this; add `--gpus 1` to rent a GPU"
        );
    }
    rank(&mut offers, strategy);
    if let Some(p) = &opts.provider {
        offers.retain(|o| o.ad.name.eq_ignore_ascii_case(p) || o.peer.to_string().ends_with(p.trim_start_matches('…')));
    }
    let describe = |o: &Offer| {
        if o.jobs_with_host == 0 {
            "no history".to_string()
        } else {
            format!("{} over {} jobs", o.reputation, o.jobs_with_host)
        }
    };
    let mut targets: Vec<(PeerId, String, Vec<String>, Option<u64>, String)> = offers
        .iter()
        .take(6)
        .map(|o| (o.peer, o.ad.name.clone(), o.ad.addrs.clone(), o.latency_ms, describe(o)))
        .collect();
    for p in direct {
        targets.push((p, "private host".into(), opts.peer.clone(), None, "no history".into()));
    }
    let mut out = Vec::new();
    let mut refusals = Vec::new();
    for (peer, name, addrs, latency_ms, record) in targets {
        match client.quote(peer, &request).await {
            Ok((quote, terms)) => out.push(Candidate { peer, name, addrs, latency_ms, record, quote, terms }),
            Err(e) => refusals.push(format!("{}: {e:#}", ui::clean(&name))),
        }
    }
    if out.is_empty() {
        if refusals.is_empty() {
            bail!("no host offers this right now");
        }
        bail!("no quote obtained: {}", refusals.join("; "));
    }
    if strategy == Strategy::Cheapest {
        out.sort_by_key(|c| c.terms.ceiling);
    }
    Ok(out)
}

fn fiat_of(q: &Quote, amount: fract_core::money::Amount) -> String {
    match &q.fx {
        Some(f) => {
            let micro = amount.0.saturating_mul(f.price_micro as u128) / 10u128.pow(q.asset.decimals as u32);
            format!(" (about {} {})", f.fiat, format_fixed((micro + 5000) / 10_000, 2))
        }
        None => String::new(),
    }
}

fn show_quote(c: &Candidate) {
    let q = &c.terms;
    let a = &q.asset;
    let r = &q.resources;
    let hardware = if q.gpu_models.is_empty() { "no GPU".to_string() } else { q.gpu_models.join(", ") };
    let rate = match &q.charge {
        fract_core::billing::Charge::Metered { per_hour, min_secs, min_amount } => {
            let mut s = format!("{} per hour{}", a.fmt_amount(*per_hour), fiat_of(q, *per_hour));
            if *min_secs > 0 {
                s.push_str(&format!(", at least {}", format_duration(*min_secs)));
            }
            if min_amount.0 > 0 {
                s.push_str(&format!(", at least {}", a.fmt_amount(*min_amount)));
            }
            s
        }
        fract_core::billing::Charge::Fixed { total } => {
            format!("{} for the job{}", a.fmt_amount(*total), fiat_of(q, *total))
        }
    };
    let exchange = q.fx.as_ref().map(|f| {
        format!("{} {} per {} from {}", f.fiat, format_fixed(f.price_micro as u128, 6), a.symbol, f.sources.join(", "))
    });
    let settlement = match &q.payment {
        PaymentTerms::Channel { deposit, confirmations, .. } => {
            format!(
                "escrow channel on {}: deposit {}, {confirmations} confirmation(s)",
                a.network,
                a.fmt_amount(*deposit)
            )
        }
        PaymentTerms::Prepaid { increment, .. } => {
            format!("instalments of {} on {}", a.fmt_amount(*increment), a.network)
        }
    };
    let mut rows = vec![
        (
            "Host",
            format!(
                "{} {}{}, {}",
                c.name,
                ui::short(&q.host),
                c.latency_ms.map(|l| format!(", {l} ms")).unwrap_or_default(),
                c.record
            ),
        ),
        (
            "Hardware",
            format!(
                "{hardware}, {} CPU threads, {} RAM, up to {}",
                r.cpu_cores,
                format_mb(r.ram_mb),
                format_duration(r.max_duration_secs)
            ),
        ),
        ("Rate", rate),
        ("Basis", q.rate_note.clone()),
    ];
    if let Some(e) = exchange {
        rows.push(("Exchange", e));
    }
    rows.extend([
        ("Most you pay", format!("{}{}", a.fmt_amount(q.ceiling), fiat_of(q, q.ceiling))),
        ("Settlement", settlement),
        ("Chain fees", q.network_fee_note.clone()),
    ]);
    ui::fields(&rows);
    for line in &q.conditions {
        println!("  - {}", ui::clean(line));
    }
    println!("Price held for {}.", format_duration(q.expires.saturating_sub(fract_core::now_unix())));
}

fn events(json_out: bool, quiet_logs: bool) -> Events {
    Arc::new(move |e| match e {
        Event::Accepted { job } => eprintln!("Job {job} accepted"),
        Event::Waiting(w) if !w.is_empty() => eprintln!("Waiting: {}", ui::clean(&w)),
        Event::Waiting(_) => {}
        Event::Funded { txid } => eprintln!("Deposit sent: {txid}"),
        Event::Paid { .. } => {}
        Event::Uploaded { path } => eprintln!("Sent {path}"),
        Event::State(s) => eprintln!("Job is {}", ui::clean(&s.label())),
        Event::Log(data) => {
            if quiet_logs {
            } else if json_out {
                eprint!("{}", ui::clean(&data));
            } else {
                print!("{}", ui::clean(&data));
                let _ = std::io::stdout().flush();
            }
        }
        Event::Warning(w) => eprintln!("Warning: {}", ui::clean(&w)),
        Event::Downloaded { path } => eprintln!("Saved {}", path.display()),
        Event::Settled { verified } => eprintln!(
            "{}",
            if verified { "Settlement confirmed" } else { "Settlement not yet visible; check `fract jobs` later" }
        ),
    })
}

fn prompt() -> PayPrompt {
    Arc::new(|steps| {
        ensure!(
            std::io::stdin().is_terminal(),
            "no signing key: import one with `fract wallet connect --import-key`, or run this interactively"
        );
        eprintln!("\nSend the following from your wallet:");
        for (i, s) in steps.iter().enumerate() {
            eprintln!("\n{}. {}", i + 1, s.description);
            eprintln!("   to     {}", s.to);
            eprintln!("   amount {} (smallest units)", s.amount);
            if let Some(d) = &s.data {
                eprintln!("   data   {d}");
            }
            if let Some(u) = &s.uri {
                eprintln!("   link   {u}");
            }
        }
        let txid = ui::ask("\nTransaction id of the last step", "")?;
        ensure!(!txid.is_empty(), "no transaction id given");
        Ok(txid)
    })
}

/// Ctrl-C once stops the job cleanly; twice leaves immediately.
fn cancel_on_interrupt() -> tokio::sync::watch::Receiver<bool> {
    let (tx, rx) = tokio::sync::watch::channel(false);
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            eprintln!("\nCancelling (Ctrl-C again to leave without settling)");
            let _ = tx.send(true);
            if tokio::signal::ctrl_c().await.is_ok() {
                std::process::exit(130);
            }
        }
        // Keep the channel open so the receiver does not see it as closed.
        std::future::pending::<()>().await;
        drop(tx);
    });
    rx
}

/// Files to send, as `(name on the host, local path)`. Directories keep their
/// structure; symlinks are not followed.
fn gather(paths: &[PathBuf]) -> Result<(Vec<(String, PathBuf)>, u64)> {
    let mut out: Vec<(String, PathBuf)> = Vec::new();
    let mut total = 0;
    for p in paths {
        let meta = std::fs::metadata(p).with_context(|| format!("cannot read {}", p.display()))?;
        let name =
            std::fs::canonicalize(p)?.file_name().and_then(|n| n.to_str()).context("unusable file name")?.to_string();
        let mut stack = vec![(name, p.clone(), meta)];
        while let Some((name, path, meta)) = stack.pop() {
            if meta.is_dir() {
                for e in std::fs::read_dir(&path)? {
                    let e = e?;
                    let child = e.file_name().to_str().context("file names must be UTF-8")?.to_string();
                    let m = std::fs::symlink_metadata(e.path())?;
                    if !m.file_type().is_symlink() {
                        stack.push((format!("{name}/{child}"), e.path(), m));
                    }
                }
            } else {
                ensure!(safe_relative_path(&name).is_some(), "cannot send a file named {name:?}");
                ensure!(out.iter().all(|(n, _)| n != &name), "two inputs are both called {name}");
                total += meta.len();
                out.push((name, path));
                ensure!(out.len() <= 1000, "too many input files; archive them first");
            }
        }
    }
    Ok((out, total))
}

fn parse_frames(s: &str) -> Result<Vec<u32>> {
    let mut out = Vec::new();
    for part in s.split(',') {
        match part.trim().split_once('-') {
            Some((a, b)) => {
                let (a, b): (u32, u32) = (a.parse()?, b.parse()?);
                ensure!(a <= b && b - a < 10_000, "bad frame range {part:?}");
                out.extend(a..=b);
            }
            None => out.push(part.trim().parse().with_context(|| format!("bad frame {part:?}"))?),
        }
    }
    out.sort_unstable();
    out.dedup();
    ensure!(out.len() <= 10_000, "too many frames");
    Ok(out)
}

struct Job<'a> {
    workload: Workload,
    inputs: &'a [(String, PathBuf)],
}

async fn run_on(client: &Client, c: &Candidate, job: &Job<'_>, opts: &RunOpts, ev: Events) -> Result<RunOutcome> {
    let request = RunRequest {
        peer: c.peer,
        quote: c.quote.clone(),
        workload: job.workload.clone(),
        inputs: job.inputs.to_vec(),
        host_addrs: c.addrs.clone(),
    };
    let session = Session::open(client, request, ev, prompt()).await?;
    session.wait(&opts.out, cancel_on_interrupt()).await
}

fn host_at_fault(state: &JobState) -> bool {
    match state {
        JobState::Failed(r) => r.starts_with("host") || r.contains("the host restarted"),
        JobState::Cancelled(r) => r == "by the host" || r.starts_with("suspended"),
        _ => false,
    }
}

fn outcome_json(o: &RunOutcome, q: &Quote) -> serde_json::Value {
    let mut v = serde_json::to_value(o).unwrap_or_default();
    v["asset"] = json!(q.asset.id());
    v["decimals"] = json!(q.asset.decimals);
    v["host"] = json!(q.host);
    v["ceiling"] = json!(q.ceiling);
    v
}

fn summarise(o: &RunOutcome, q: &Quote) {
    println!();
    ui::fields(&[
        ("Job", o.job.clone()),
        ("Result", o.state.label()),
        ("Billed time", format_duration(o.billable_secs)),
        ("Cost", format!("{}{}", q.asset.fmt_amount(o.due), fiat_of(q, o.due))),
        ("Settlement", if o.settlement_verified { "confirmed".into() } else { "pending".into() }),
        (
            "Files",
            if o.files.is_empty() {
                "none".into()
            } else {
                o.files.iter().map(|f| f.display().to_string()).collect::<Vec<_>>().join(", ")
            },
        ),
    ]);
}

/// Quote, confirm, run; move to the next host if one fails.
async fn run_job(
    ctx: &Ctx,
    client: &mut Client,
    opts: &RunOpts,
    job: Job<'_>,
    input_bytes: u64,
) -> Result<Option<(RunOutcome, Quote)>> {
    let mut found = candidates(client, opts, &job.workload, input_bytes).await?;
    let mut tried = 0;
    loop {
        let c = found.remove(0);
        if !ctx.json {
            show_quote(&c);
        }
        if opts.quote_only {
            if ctx.json {
                ui::print_json(&c.terms)?;
            }
            return Ok(None);
        }
        if !opts.yes {
            ensure!(ui::interactive(), "pass --yes to accept a quote without a terminal");
            ensure!(ui::confirm("Accept this quote?")?, "not accepted");
        }
        unlock(ctx, client, &c.terms.asset.id())?;
        let result = run_on(client, &c, &job, opts, events(ctx.json, false)).await;
        let failed_by_host = match &result {
            Ok(o) => host_at_fault(&o.state),
            // Only retry if no money could have left our hands.
            Err(e) => {
                format!("{e:#}").starts_with("host:")
                    && Store::new(&client.data_dir)
                        .all()
                        .iter()
                        .all(|r| r.quote.digest() != c.quote.digest() || r.payments.is_empty())
            }
        };
        if failed_by_host && tried < opts.retry && !found.is_empty() {
            tried += 1;
            eprintln!("That host failed; trying another.");
            continue;
        }
        return result.map(|o| Some((o, c.terms)));
    }
}

pub async fn run(ctx: &Ctx, cmd: RunCmd) -> Result<()> {
    let mut cfg = client_config(ctx)?;
    let budget = |cfg: &mut ClientConfig, o: &RunOpts| {
        if o.budget.is_some() {
            cfg.max_total = o.budget.clone();
        }
    };
    match cmd {
        RunCmd::Blender { scene, frames, samples, resolution, engine, split, opts } => {
            budget(&mut cfg, &opts);
            let frames = parse_frames(&frames)?;
            let (inputs, bytes) = gather(std::slice::from_ref(&scene))?;
            ensure!(inputs.len() == 1, "give the .blend file itself");
            let workload = |frames: Vec<u32>| Workload::Blender {
                scene: inputs[0].0.clone(),
                frames,
                samples,
                resolution_pct: resolution,
                engine: engine.clone(),
            };
            let mut client = client(ctx, cfg).await?;
            if split <= 1 {
                let job = Job { workload: workload(frames), inputs: &inputs };
                let done = run_job(ctx, &mut client, &opts, job, bytes).await;
                client.shutdown().await;
                let Some((o, q)) = done? else { return Ok(()) };
                return finish(ctx, &o, &q);
            }
            let result = split_render(ctx, &mut client, &opts, &inputs, bytes, frames, split, workload).await;
            client.shutdown().await;
            result
        }
        RunCmd::Ollama { model, prompt: text, max_tokens, serve, openai, opts } => {
            budget(&mut cfg, &opts);
            let engine = if openai { InferenceEngine::OpenAi } else { InferenceEngine::Ollama };
            let session = text.is_none() || serve.is_some();
            let workload =
                Workload::Inference { engine, model: model.clone(), prompt: text.clone(), max_tokens, session };
            let mut client = client(ctx, cfg).await?;
            if !session {
                let job = Job { workload, inputs: &[] };
                let done = run_job(ctx, &mut client, &opts, job, 0).await;
                client.shutdown().await;
                let Some((o, q)) = done? else { return Ok(()) };
                if !ctx.json {
                    if let Some(f) = o.files.iter().find(|f| f.ends_with("response.txt")) {
                        println!("\n{}", ui::clean(&std::fs::read_to_string(f)?));
                    }
                }
                return finish(ctx, &o, &q);
            }
            let result = inference_session(ctx, &mut client, &opts, workload, &model, text, max_tokens, serve).await;
            client.shutdown().await;
            result
        }
        RunCmd::Python { script, input, args, opts } => {
            budget(&mut cfg, &opts);
            let mut paths = vec![script.clone()];
            paths.extend(input);
            let (inputs, bytes) = gather(&paths)?;
            let name = script.file_name().and_then(|n| n.to_str()).context("unusable script name")?.to_string();
            simple(ctx, cfg, &opts, Workload::Python { script: name, args }, inputs, bytes).await
        }
        RunCmd::Batch { input, command, opts } => {
            budget(&mut cfg, &opts);
            let (inputs, bytes) = gather(&input)?;
            simple(ctx, cfg, &opts, Workload::Batch { command }, inputs, bytes).await
        }
        RunCmd::Container { image, input, command, opts } => {
            budget(&mut cfg, &opts);
            let (inputs, bytes) = gather(&input)?;
            simple(ctx, cfg, &opts, Workload::Container { image, command }, inputs, bytes).await
        }
    }
}

async fn simple(
    ctx: &Ctx,
    cfg: ClientConfig,
    opts: &RunOpts,
    workload: Workload,
    inputs: Vec<(String, PathBuf)>,
    bytes: u64,
) -> Result<()> {
    let mut client = client(ctx, cfg).await?;
    let result = run_job(ctx, &mut client, opts, Job { workload, inputs: &inputs }, bytes).await;
    client.shutdown().await;
    let Some((o, q)) = result? else { return Ok(()) };
    finish(ctx, &o, &q)
}

fn finish(ctx: &Ctx, o: &RunOutcome, q: &Quote) -> Result<()> {
    if ctx.json {
        ui::print_json(&outcome_json(o, q))?;
    } else {
        summarise(o, q);
    }
    if o.state != JobState::Succeeded {
        return Err(ui::Reported(format!("the job {}", o.state.label())).into());
    }
    Ok(())
}

/// A new firm quote from the same host for a different piece of work.
async fn requote(
    client: &Client,
    c: &Candidate,
    workload: Workload,
    input_bytes: u64,
    opts: &RunOpts,
) -> Result<Candidate> {
    let request = QuoteRequest {
        workload,
        resources: c.terms.resources.clone(),
        asset: c.terms.asset.id(),
        mode: opts
            .mode
            .as_deref()
            .map(|m| if m == "channel" { SettlementMode::Channel } else { SettlementMode::Prepaid }),
        input_bytes,
        prefer_fixed: opts.fixed,
    };
    let (quote, terms) = client.quote(c.peer, &request).await?;
    Ok(Candidate {
        peer: c.peer,
        name: c.name.clone(),
        addrs: c.addrs.clone(),
        latency_ms: c.latency_ms,
        record: c.record.clone(),
        quote,
        terms,
    })
}

/// Frames are independent, so a render can be shared between hosts and any
/// failed share moved to another.
#[allow(clippy::too_many_arguments)]
async fn split_render(
    ctx: &Ctx,
    client: &mut Client,
    opts: &RunOpts,
    inputs: &[(String, PathBuf)],
    bytes: u64,
    frames: Vec<u32>,
    split: usize,
    workload: impl Fn(Vec<u32>) -> Workload,
) -> Result<()> {
    let found = candidates(client, opts, &workload(frames.clone()), bytes).await?;
    let n = split.min(found.len()).min(frames.len());
    ensure!(n > 0, "nothing to render");
    if n < split {
        eprintln!("Only {n} host(s) can take a share.");
    }
    let shares: Vec<Vec<u32>> = (0..n).map(|i| frames.iter().copied().skip(i).step_by(n).collect()).collect();
    // One firm quote per share, from the host that will run it.
    let mut planned = Vec::new();
    for (c, share) in found.iter().zip(&shares) {
        planned.push(requote(client, c, workload(share.clone()), bytes, opts).await?);
    }
    if !ctx.json {
        for (c, share) in planned.iter().zip(&shares) {
            println!("Share of {} frame(s)", share.len());
            show_quote(c);
            println!();
        }
    }
    if opts.quote_only {
        if ctx.json {
            ui::print_json(&planned.iter().map(|c| &c.terms).collect::<Vec<_>>())?;
        }
        return Ok(());
    }
    if !opts.yes {
        ensure!(ui::interactive(), "pass --yes to accept quotes without a terminal");
        ensure!(ui::confirm(&format!("Accept these {n} quotes?"))?, "not accepted");
    }
    for c in &planned {
        unlock(ctx, client, &c.terms.asset.id())?;
    }
    // A share moved to another host may not cost more than what was accepted.
    let approved = planned.iter().map(|c| c.terms.ceiling).max().unwrap_or_default();
    let client = &*client;
    let shared = &workload;
    let attempts = shares.into_iter().zip(&planned).enumerate().map(|(i, (share, first))| {
        let found = &found;
        async move {
            let job = Job { workload: shared(share.clone()), inputs };
            // Its own host first, then every other one in turn.
            let mut last = String::new();
            for k in 0..=(opts.retry as usize).min(found.len() - 1) {
                let c = &found[(i + k) % found.len()];
                let attempt = async {
                    let fresh;
                    let c = if k == 0 {
                        first
                    } else {
                        fresh = requote(client, c, job.workload.clone(), bytes, opts).await?;
                        ensure!(fresh.terms.ceiling <= approved, "its price is above what you accepted");
                        &fresh
                    };
                    let o = run_on(client, c, &job, opts, events(ctx.json, true)).await?;
                    ensure!(o.state == JobState::Succeeded, "the job {}", o.state.label());
                    Ok::<_, anyhow::Error>((o, c.terms.clone()))
                };
                match attempt.await {
                    Ok(done) => return Ok((share, done)),
                    Err(e) => {
                        last = format!("{e:#}");
                        eprintln!("Share {} failed on {}: {last}", i + 1, ui::clean(&c.name));
                    }
                }
            }
            Err((share, last))
        }
    });
    let results = futures::future::join_all(attempts).await;
    let mut report = Vec::new();
    let mut missing = Vec::new();
    for r in results {
        match r {
            Ok((share, (o, q))) => {
                let mut v = outcome_json(&o, &q);
                v["frames"] = json!(share);
                report.push(v);
                if !ctx.json {
                    summarise(&o, &q);
                }
            }
            Err((share, why)) => missing.push(format!("{} frame(s) {:?}: {why}", share.len(), share)),
        }
    }
    if ctx.json {
        ui::print_json(&report)?;
    }
    if !missing.is_empty() {
        return Err(ui::Reported(format!("not rendered: {}", missing.join("; "))).into());
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn inference_session(
    ctx: &Ctx,
    client: &mut Client,
    opts: &RunOpts,
    workload: Workload,
    model: &str,
    first: Option<String>,
    max_tokens: Option<u32>,
    serve: Option<String>,
) -> Result<()> {
    let listener = match &serve {
        Some(a) => Some(tokio::net::TcpListener::bind(a).await.with_context(|| format!("cannot listen on {a}"))?),
        None => None,
    };
    if let Some(l) = &listener {
        ensure!(l.local_addr()?.ip().is_loopback(), "--serve has no authentication, so it must be a loopback address");
    }
    let mut found = candidates(client, opts, &workload, 0).await?;
    let c = found.remove(0);
    if !ctx.json {
        show_quote(&c);
    }
    if opts.quote_only {
        return Ok(());
    }
    if !opts.yes {
        ensure!(ui::interactive(), "pass --yes to accept a quote without a terminal");
        ensure!(ui::confirm("Accept this quote?")?, "not accepted");
    }
    unlock(ctx, client, &c.terms.asset.id())?;
    let request =
        RunRequest { peer: c.peer, quote: c.quote.clone(), workload, inputs: vec![], host_addrs: c.addrs.clone() };
    let mut session = Session::open(client, request, events(ctx.json, true), prompt()).await?;
    let mut cancel = cancel_on_interrupt();
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    let mut lines = tokio::io::BufReader::new(tokio::io::stdin()).lines();
    let stdin_open = listener.is_none();
    match &listener {
        Some(l) => eprintln!("Serving {model} on http://{}/api/generate. Ctrl-C ends the session.", l.local_addr()?),
        None => eprintln!("Session open with {model}. Type a prompt; Ctrl-D ends the session."),
    }
    // Wait until the host has started it.
    for _ in 0..100 {
        session.tick().await?;
        if session.status.state == JobState::Running {
            break;
        }
        ensure!(!session.status.state.is_terminal(), "the session {}", session.status.state.label());
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    if let Some(p) = first {
        let r = session.infer(&p, max_tokens).await?;
        println!("{}", ui::clean(&r.text));
    }
    let end = session.quote.resources.max_duration_secs;
    loop {
        tokio::select! {
            _ = tick.tick() => {
                if session.tick().await? || session.status.billable_secs >= end { break; }
            }
            _ = cancel.changed() => break,
            line = lines.next_line(), if stdin_open => match line? {
                Some(p) if !p.trim().is_empty() => {
                    let r = session.infer(&p, max_tokens).await?;
                    println!("{}", ui::clean(&r.text));
                }
                Some(_) => {}
                None => break,
            },
            conn = async { match &listener { Some(l) => l.accept().await, None => std::future::pending().await } } => {
                let (sock, _) = conn?;
                if let Err(e) = serve_one(sock, &mut session, model, max_tokens).await {
                    eprintln!("Request failed: {e:#}");
                }
            }
        }
    }
    let q = session.quote.clone();
    let o = session.finish(&opts.out).await?;
    if ctx.json {
        ui::print_json(&outcome_json(&o, &q))?;
    } else {
        summarise(&o, &q);
    }
    Ok(())
}

/// Just enough HTTP for Ollama-style clients on this machine.
async fn serve_one(
    sock: tokio::net::TcpStream,
    session: &mut Session<'_>,
    model: &str,
    max_tokens: Option<u32>,
) -> Result<()> {
    let mut r = tokio::io::BufReader::new(sock);
    let (request_line, body) = tokio::time::timeout(Duration::from_secs(10), async {
        let mut first = String::new();
        (&mut r).take(8192).read_line(&mut first).await?;
        let mut length = 0usize;
        for _ in 0..100 {
            let mut h = String::new();
            (&mut r).take(8192).read_line(&mut h).await?;
            if h.trim().is_empty() {
                break;
            }
            if let Some((k, v)) = h.split_once(':') {
                if k.eq_ignore_ascii_case("content-length") {
                    length = v.trim().parse()?;
                }
                // A web page must not be able to spend your money.
                ensure!(!k.eq_ignore_ascii_case("origin"), "browser requests are refused");
            }
        }
        ensure!(length <= 64 * 1024, "request too large");
        let mut body = vec![0u8; length];
        r.read_exact(&mut body).await?;
        Ok::<_, anyhow::Error>((first, body))
    })
    .await??;
    let (status, reply) = if !request_line.starts_with("POST /api/generate ") {
        ("404 Not Found", json!({"error": "only POST /api/generate is served"}))
    } else {
        let v: serde_json::Value = serde_json::from_slice(&body)?;
        match v["prompt"].as_str() {
            Some(p) => match session.infer(p, max_tokens).await {
                Ok(a) => (
                    "200 OK",
                    json!({"model": model, "response": a.text, "done": true, "prompt_eval_count": a.prompt_tokens, "eval_count": a.output_tokens}),
                ),
                Err(e) => ("502 Bad Gateway", json!({"error": format!("{e:#}")})),
            },
            None => ("400 Bad Request", json!({"error": "missing prompt"})),
        }
    };
    let text = reply.to_string();
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        text.len()
    );
    r.get_mut().write_all(head.as_bytes()).await?;
    r.get_mut().write_all(text.as_bytes()).await?;
    r.get_mut().shutdown().await?;
    Ok(())
}

// ---------------------------------------------------------------- after the fact

async fn connect_record(ctx: &Ctx, id: &str) -> Result<(Client, JobRecord)> {
    let record = Store::new(&ctx.client_dir()).find(id)?;
    let client = client(ctx, client_config(ctx)?).await?;
    Ok((client, record))
}

fn asset_of(r: &JobRecord) -> Option<fract_core::money::Asset> {
    r.quote.verify().ok().map(|(q, _)| q.asset)
}

pub async fn jobs(ctx: &Ctx) -> Result<()> {
    let store = Store::new(&ctx.client_dir());
    let mut records = store.all();
    if records.iter().any(|r| !r.status.as_ref().is_some_and(|s| s.state.is_terminal())) {
        let client = client(ctx, client_config(ctx)?).await?;
        for r in records.iter_mut().filter(|r| !r.status.as_ref().is_some_and(|s| s.state.is_terminal())) {
            let refresh = async {
                client.reconnect(&r.host, &r.host_addrs).await?;
                client.status_and_logs(r, u64::MAX).await
            };
            if let Ok(Ok((status, ..))) = tokio::time::timeout(Duration::from_secs(10), refresh).await {
                r.status = Some(status);
                store.save(r)?;
            }
        }
        client.shutdown().await;
    }
    if ctx.json {
        return ui::print_json(
            &records
                .iter()
                .map(|r| {
                    json!({
                        "job": r.job, "host": r.host, "status": r.status, "asset": asset_of(r).map(|a| a.id()),
                        "committed": r.committed, "settled": r.settled, "payments": r.payments,
                    })
                })
                .collect::<Vec<_>>(),
        );
    }
    if records.is_empty() {
        println!("No jobs yet.");
        return Ok(());
    }
    let rows: Vec<Vec<String>> = records
        .iter()
        .map(|r| {
            let a = asset_of(r);
            vec![
                r.job.clone(),
                ui::short(&r.host),
                r.status.as_ref().map(|s| s.state.label()).unwrap_or_default(),
                a.as_ref()
                    .map(|a| a.fmt_amount(r.status.as_ref().map(|s| s.due).unwrap_or_default()))
                    .unwrap_or_default(),
                if r.settled { "confirmed".into() } else { "open".into() },
            ]
        })
        .collect();
    ui::table(&["Job", "Host", "State", "Cost", "Settlement"], &rows);
    Ok(())
}

pub async fn logs(ctx: &Ctx, id: &str, follow: bool) -> Result<()> {
    let (client, record) = connect_record(ctx, id).await?;
    client.reconnect(&record.host, &record.host_addrs).await?;
    let mut offset = 0;
    loop {
        let (status, data, next, eof) = client.status_and_logs(&record, offset).await?;
        print!("{}", ui::clean(&data));
        std::io::stdout().flush()?;
        offset = next;
        if eof || (!follow && data.is_empty()) {
            break;
        }
        if follow && data.is_empty() {
            if status.state.is_terminal() {
                break;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }
    client.shutdown().await;
    Ok(())
}

pub async fn cancel(ctx: &Ctx, id: &str) -> Result<()> {
    let (client, record) = connect_record(ctx, id).await?;
    client.reconnect(&record.host, &record.host_addrs).await?;
    let status = client.cancel(&record).await?;
    client.shutdown().await;
    if ctx.json {
        return ui::print_json(&status);
    }
    println!("Cancel sent. Run `fract download {}` to settle and collect any partial results.", record.job);
    Ok(())
}

/// Resume following a job: pay, settle, download. Also how results are fetched.
pub async fn attach(ctx: &Ctx, id: &str, out: &Path) -> Result<()> {
    let (mut client, record) = connect_record(ctx, id).await?;
    client.reconnect(&record.host, &record.host_addrs).await?;
    let asset = asset_of(&record).context("the job record is damaged")?;
    unlock(ctx, &mut client, &asset.id())?;
    let session = Session::resume(&client, record, events(ctx.json, false), prompt()).await?;
    let quote = session.quote.clone();
    let o = session.wait(out, cancel_on_interrupt()).await;
    client.shutdown().await;
    let o = o?;
    if ctx.json {
        ui::print_json(&outcome_json(&o, &quote))?;
    } else {
        summarise(&o, &quote);
    }
    Ok(())
}

pub async fn refund(ctx: &Ctx, id: &str) -> Result<()> {
    let (mut client, record) = connect_record(ctx, id).await?;
    let asset = asset_of(&record).context("the job record is damaged")?;
    unlock(ctx, &mut client, &asset.id())?;
    let expiry = record.channel_expiry.context("this job has no channel")?;
    let now = fract_core::now_unix();
    let result = client.refund(&record).await;
    client.shutdown().await;
    let result = match result {
        Err(e) if now < expiry => {
            return Err(e.context(format!("the channel expires in {}", format_duration(expiry - now))))
        }
        other => other?,
    };
    match result {
        fract_pay::Submission::Sent(txid) => println!("Refund sent: {txid}"),
        fract_pay::Submission::Manual(steps) => {
            println!("Send from any wallet:");
            for s in steps {
                ui::fields(&[("What", s.description), ("To", s.to), ("Data", s.data.unwrap_or_default())]);
            }
        }
    }
    Ok(())
}

pub async fn rate(ctx: &Ctx, id: &str, good: bool) -> Result<()> {
    let (client, record) = connect_record(ctx, id).await?;
    let host = client.reconnect(&record.host, &record.host_addrs).await;
    let mut stored = 0;
    // Bootstrap nodes keep ratings too, so the host cannot simply drop bad ones.
    let mut targets: Vec<PeerId> = host.into_iter().collect();
    for a in &client.cfg.bootstrap {
        if let Ok(addr) = a.parse() {
            if let Ok(p) = client.dial(addr).await {
                targets.push(p);
            }
        }
    }
    for t in targets {
        if client.rate(&record, good, t).await.is_ok() {
            stored += 1;
        }
    }
    client.shutdown().await;
    ensure!(stored > 0, "no node accepted the rating");
    println!("Rating stored on {stored} node(s).");
    Ok(())
}

// ---------------------------------------------------------------- verifying

#[derive(clap::Args)]
pub struct VerifyArgs {
    /// MiB of GPU memory the probe allocates.
    #[arg(long, default_value_t = 1024)]
    alloc_mib: u64,
    #[command(flatten)]
    opts: RunOpts,
}

#[derive(serde::Deserialize)]
struct ProbeResult {
    device: String,
    memory_mb: u64,
    allocated_mb: u64,
    giga_iterations_per_second: f64,
    values: Vec<u32>,
}

/// What the probe's kernel computes for element `index`.
fn probe_value(index: u32, nonce: u32) -> u32 {
    (0..32).fold(index ^ nonce, |x, _| x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223))
}

/// Model names differ in vendor prefixes and spacing between tools.
fn same_model(advertised: &str, reported: &str) -> bool {
    let plain = |s: &str| {
        s.to_ascii_lowercase()
            .replace("nvidia", "")
            .replace("geforce", "")
            .chars()
            .filter(char::is_ascii_alphanumeric)
            .collect::<String>()
    };
    let (a, r) = (plain(advertised), plain(reported));
    !a.is_empty() && !r.is_empty() && (a.contains(&r) || r.contains(&a))
}

/// Rent a host's GPU briefly and check that it computes correctly and matches
/// what was advertised. A dishonest host controls the machine the probe runs on,
/// so this catches mistakes and crude lies, not a determined one.
pub async fn verify(ctx: &Ctx, mut args: VerifyArgs) -> Result<()> {
    let mut cfg = client_config(ctx)?;
    if args.opts.budget.is_some() {
        cfg.max_total = args.opts.budget.clone();
    }
    let opts = &mut args.opts;
    opts.hw.gpus = Some(1);
    // The quote's ceiling covers the whole duration; keep it short.
    if opts.max_duration == "1h" {
        opts.max_duration = "3m".into();
    }
    opts.retry = 0;
    let out = ctx.client_dir().join("verify").join(format!("{}", fract_core::now_unix()));
    opts.out = out.clone();
    std::fs::create_dir_all(&out)?;
    let script = out.join("fract_probe.py");
    std::fs::write(&script, include_str!("probe.py"))?;

    let nonce: u32 = rand::random();
    let elements = (args.alloc_mib.clamp(1, 16 * 1024) * 1024 * 1024 / 4) as u32;
    let positions: Vec<u32> = (0..64).map(|_| rand::random::<u32>() % elements).collect();
    let mut probe_args = vec![nonce.to_string(), args.alloc_mib.clamp(1, 16 * 1024).to_string()];
    probe_args.extend(positions.iter().map(u32::to_string));
    let (inputs, bytes) = gather(std::slice::from_ref(&script))?;
    let workload = Workload::Python { script: "fract_probe.py".into(), args: probe_args };

    let mut client = client(ctx, cfg).await?;
    dial_all(&client, &args.opts.peer).await?;
    let filter = Filter { gpus: 1, ..Default::default() };
    let advertised: Vec<(String, u64)> = client
        .search(&filter, Duration::from_secs(args.opts.wait))
        .await?
        .iter()
        .flat_map(|o| o.ad.gpus.iter().map(|g| (g.model.clone(), g.vram_mb)))
        .collect();
    let done = run_job(ctx, &mut client, &args.opts, Job { workload, inputs: &inputs }, bytes).await;
    client.shutdown().await;
    let Some((o, q)) = done? else { return Ok(()) };
    ensure!(o.state == JobState::Succeeded, "the probe {}", o.state.label());
    let file = o.files.iter().find(|f| f.ends_with("probe.json")).context("the host returned no probe result")?;
    let r: ProbeResult = serde_json::from_slice(&std::fs::read(file)?)?;

    let correct =
        r.values.len() == positions.len() && positions.iter().zip(&r.values).all(|(p, v)| probe_value(*p, nonce) == *v);
    let claimed = q.gpu_models.first().cloned().unwrap_or_default();
    let vram = advertised.iter().filter(|(m, _)| *m == claimed).map(|(_, v)| *v).max();
    let model_ok = same_model(&claimed, &r.device);
    let memory_ok = vram.is_none_or(|v| r.memory_mb.saturating_mul(10) >= v.saturating_mul(9));
    let passed = correct && model_ok && memory_ok;
    if ctx.json {
        ui::print_json(&serde_json::json!({
            "passed": passed, "computation_correct": correct, "advertised_model": claimed,
            "reported_model": r.device, "advertised_vram_mb": vram, "reported_memory_mb": r.memory_mb,
            "allocated_mb": r.allocated_mb, "giga_iterations_per_second": r.giga_iterations_per_second,
            "job": o.job,
        }))?;
    } else {
        let mark = |ok: bool| if ok { "matches" } else { "DOES NOT MATCH" };
        ui::fields(&[
            ("Computation", if correct { "correct".into() } else { "WRONG".into() }),
            (
                "Model",
                format!("{}: advertised {}, reported {}", mark(model_ok), ui::clean(&claimed), ui::clean(&r.device)),
            ),
            (
                "Memory",
                format!(
                    "{}: advertised {}, reported {}, {} allocated",
                    mark(memory_ok),
                    vram.map(format_mb).unwrap_or_else(|| "unknown".into()),
                    format_mb(r.memory_mb),
                    format_mb(r.allocated_mb)
                ),
            ),
            ("Speed", format!("{} billion simple operations per second", r.giga_iterations_per_second)),
        ]);
        println!("\nThe host runs the machine this was measured on, so this cannot rule out a deliberate fake.");
    }
    if !passed {
        return Err(ui::Reported("the host failed verification".into()).into());
    }
    Ok(())
}

#[cfg(test)]
mod verify_tests {
    #[test]
    fn model_names_and_probe_arithmetic() {
        assert!(super::same_model("NVIDIA GeForce RTX 4060 Ti", "RTX 4060 Ti"));
        assert!(!super::same_model("NVIDIA GeForce RTX 5090", "NVIDIA GeForce RTX 4060 Ti"));
        assert!(!super::same_model("", "x"));
        assert_eq!(super::probe_value(0, 0), {
            let mut x = 0u32;
            for _ in 0..32 {
                x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            }
            x
        });
    }
}
