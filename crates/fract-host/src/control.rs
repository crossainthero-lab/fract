//! The owner's local control socket (mode 0600), and the store of ratings this
//! node has heard.

use crate::engine::{Host, State, Stop};
use anyhow::{bail, ensure, Context, Result};
use fract_core::proto::{Attestation, JobState};
use fract_core::signed::Signed;
use fract_core::PeerId;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};

/// Unix socket paths are limited to about 100 bytes, so long data directories
/// get a short name in the runtime directory.
pub fn control_path(data_dir: &Path) -> PathBuf {
    let direct = data_dir.join("control.sock");
    if direct.as_os_str().len() < 100 {
        return direct;
    }
    let run = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    let id = fract_core::sha256_hex(data_dir.as_os_str().as_encoded_bytes());
    run.join(format!("fract-{}.sock", &id[..16]))
}

pub async fn send_control(data_dir: &Path, command: &Value) -> Result<Value> {
    let path = control_path(&std::fs::canonicalize(data_dir).unwrap_or_else(|_| data_dir.into()));
    let sock = UnixStream::connect(&path).await.context("the host is not running")?;
    let (r, mut w) = sock.into_split();
    w.write_all(format!("{command}\n").as_bytes()).await?;
    let line = tokio::time::timeout(Duration::from_secs(30), BufReader::new(r).lines().next_line())
        .await
        .context("the host did not answer")??
        .context("the host closed the connection")?;
    let v: Value = serde_json::from_str(&line)?;
    if let Some(e) = v["error"].as_str() {
        bail!("{e}");
    }
    Ok(v)
}

pub(crate) async fn ensure_not_running(data_dir: &Path) -> Result<()> {
    let path = control_path(data_dir);
    if UnixStream::connect(&path).await.is_ok() {
        bail!("a host is already running for {}", data_dir.display());
    }
    let _ = std::fs::remove_file(path);
    Ok(())
}

pub(crate) fn remove(data_dir: &Path) {
    let _ = std::fs::remove_file(control_path(data_dir));
}

pub(crate) async fn serve(host: Arc<Host>) {
    use std::os::unix::fs::PermissionsExt;
    let path = control_path(&host.data_dir);
    let listener = match UnixListener::bind(&path) {
        Ok(l) => l,
        Err(e) => {
            tracing::error!("cannot open control socket {}: {e}", path.display());
            return;
        }
    };
    let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    while let Ok((sock, _)) = listener.accept().await {
        let host = host.clone();
        tokio::spawn(async move {
            let (r, mut w) = sock.into_split();
            let mut lines = BufReader::new(r.take(64 * 1024)).lines();
            let Ok(Some(line)) = lines.next_line().await else { return };
            let reply = match command(&host, &line).await {
                Ok(v) => v,
                Err(e) => json!({"error": format!("{e:#}")}),
            };
            let _ = w.write_all(format!("{reply}\n").as_bytes()).await;
            if line.contains("\"stop\"") {
                let _ = w.flush().await;
                let _ = host.shutdown.send(true);
            }
        });
    }
}

async fn command(host: &Host, line: &str) -> Result<Value> {
    let c: Value = serde_json::from_str(line)?;
    let job_id = || c["job"].as_str().context("missing job id");
    Ok(match c["cmd"].as_str().unwrap_or("") {
        "stop" => json!({"ok": true}),
        "reload" => {
            host.reload()?;
            json!({"ok": true})
        }
        "status" => {
            let ad = host.build_ad();
            let net = host.node.status().await?;
            let cfg = host.config();
            let st = host.lock();
            let gpus: Vec<Value> = st
                .gpus
                .iter()
                .map(|g| {
                    json!({
                        "index": g.index, "model": g.model, "vram_mb": g.vram_mb,
                        "temperature_c": g.temperature_c, "utilisation_percent": g.utilisation_percent,
                        "unavailable": Host::gpu_blocked(&cfg, &st, g),
                    })
                })
                .collect();
            json!({
                "peer_id": net.peer_id, "listening": net.listening, "connected_peers": net.connected,
                "dht_peers": net.dht_peers, "sandbox": host.backend.name(), "public": cfg.public,
                "accepting": host.available_now(&cfg), "open_slots": ad.open_slots,
                "workloads": ad.workloads, "gpus": gpus,
                "active_jobs": st.jobs.values().filter(|j| !j.state.is_terminal()).count(),
                "security": cfg.security.profile, "network": net,
                "currencies": host.wallets.iter().map(|w| json!({"asset": w.adapter.asset().id(), "address": w.address})).collect::<Vec<_>>(),
            })
        }
        "peers" => json!({"peers": host.node.peers().await?}),
        "jobs" => {
            let st = host.lock();
            json!({"jobs": st.jobs.values().map(|j| json!({
                "job": j.id, "client": j.client, "kind": j.workload.kind(), "state": j.state.label(),
                "asset": j.quote.asset.id(), "due": j.due(), "paid": j.paid(), "billable_secs": j.billable_secs(),
                "created": j.created,
            })).collect::<Vec<_>>()})
        }
        "approve" => {
            let id = job_id()?;
            let mut st = host.lock();
            let job = st.jobs.get_mut(id).context("no such job")?;
            ensure!(job.state == JobState::PendingApproval, "the job is {}", job.state.label());
            job.set_state(JobState::AwaitingPayment);
            host.dirs.save(job)?;
            json!({"ok": true})
        }
        cmd @ ("reject" | "cancel") => {
            let id = job_id()?;
            let mut st = host.lock();
            let State { jobs, running, .. } = &mut *st;
            let job = jobs.get_mut(id).context("no such job")?;
            if cmd == "reject" {
                ensure!(job.state == JobState::PendingApproval, "only a job awaiting approval can be rejected");
            }
            host.cancel(job, running, Stop::HostCancelled)?;
            json!({"ok": true})
        }
        other => bail!("unknown command {other:?}"),
    })
}

/// Keep a rating if it is signed by the peer sending it and refers to a receipt
/// the rated host really signed.
pub fn store_attestation(data_dir: &Path, from: PeerId, signed: Signed<Attestation>) -> Result<()> {
    let a = signed.verify_from(&from)?;
    let (receipt, host) = a.receipt.verify()?;
    ensure!(a.rater == from.to_string(), "rating names a different rater");
    ensure!(receipt.host == host.to_string(), "the receipt is not signed by its host");
    ensure!(receipt.client == a.rater, "only the client of a job may rate it");
    let dir = data_dir.join("attestations").join(host.to_string());
    std::fs::create_dir_all(&dir)?;
    ensure!(std::fs::read_dir(&dir)?.count() < 1000, "rating store for that host is full");
    // One rating per receipt.
    let name = format!("{}.json", a.receipt.digest());
    fract_core::write_private(&dir.join(name), &serde_json::to_vec(&signed)?)
}

pub fn attestations(data_dir: &Path, subject: &str) -> Vec<Signed<Attestation>> {
    // Only a well-formed peer id is ever used as a directory name.
    let Ok(peer) = subject.parse::<PeerId>() else { return Vec::new() };
    std::fs::read_dir(data_dir.join("attestations").join(peer.to_string()))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| serde_json::from_slice(&std::fs::read(e.path()).ok()?).ok())
        .take(50)
        .collect()
}
