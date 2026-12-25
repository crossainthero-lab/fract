//! File transfer over a dedicated stream. One stream, one file: a JSON header
//! line, then the bytes. Every file is checked against its SHA-256.

use crate::Bucket;
use anyhow::{bail, ensure, Context, Result};
use fract_core::proto::{FileMeta, FILES_PROTOCOL};
use fract_core::PeerId;
use futures::{AsyncReadExt, AsyncWriteExt};
use libp2p::{Stream, StreamProtocol};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::sync::Mutex;

pub const PROTOCOL: StreamProtocol = StreamProtocol::new(FILES_PROTOCOL);
const MAX_HEADER: usize = 4096;
const CHUNK: usize = 64 * 1024;
/// A transfer with no progress for this long is abandoned.
const STALL: Duration = Duration::from_secs(60);

/// Shared bandwidth cap, in bytes per second.
pub type Throttle = Arc<Mutex<Bucket>>;

pub fn throttle(mbps: u32) -> Throttle {
    let bytes = mbps.max(1) as f64 * 125_000.0;
    Arc::new(Mutex::new(Bucket::new(bytes.max(CHUNK as f64), bytes)))
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "lowercase")]
pub enum Header {
    Put { job: String, path: String, size: u64 },
    Get { job: String, path: String },
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Reply {
    pub ok: bool,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub size: u64,
}

pub async fn write_line<T: Serialize>(s: &mut Stream, v: &T) -> Result<()> {
    let mut line = serde_json::to_vec(v)?;
    line.push(b'\n');
    s.write_all(&line).await?;
    s.flush().await?;
    Ok(())
}

pub async fn read_line<T: DeserializeOwned>(s: &mut Stream) -> Result<T> {
    let mut line = Vec::new();
    let mut byte = [0u8; 1];
    let fut = async {
        loop {
            s.read_exact(&mut byte).await?;
            if byte[0] == b'\n' {
                return Ok::<_, anyhow::Error>(serde_json::from_slice::<T>(&line)?);
            }
            line.push(byte[0]);
            ensure!(line.len() <= MAX_HEADER, "header too long");
        }
    };
    tokio::time::timeout(STALL, fut).await.context("peer sent no header")?
}

async fn pace(t: &Option<Throttle>, n: usize) {
    if let Some(t) = t {
        let wait = t.lock().await.take(n as f64);
        if !wait.is_zero() {
            tokio::time::sleep(wait).await;
        }
    }
}

/// Receive exactly `size` bytes into `path` (which must not yet exist) and return
/// their SHA-256.
pub async fn receive(s: &mut Stream, path: &Path, size: u64, limit: &Option<Throttle>) -> Result<String> {
    if let Some(dir) = path.parent() {
        tokio::fs::create_dir_all(dir).await?;
    }
    let mut f = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .await
        .with_context(|| format!("cannot create {}", path.display()))?;
    let mut hash = Sha256::new();
    let mut buf = vec![0u8; CHUNK];
    let mut left = size;
    while left > 0 {
        let want = left.min(CHUNK as u64) as usize;
        let n = tokio::time::timeout(STALL, s.read(&mut buf[..want])).await.context("transfer stalled")??;
        ensure!(n > 0, "transfer ended {left} bytes early");
        pace(limit, n).await;
        hash.update(&buf[..n]);
        f.write_all(&buf[..n]).await?;
        left -= n as u64;
    }
    f.flush().await?;
    Ok(hex::encode(hash.finalize()))
}

/// Stream `size` bytes of `file` to the peer.
pub async fn send(s: &mut Stream, mut file: tokio::fs::File, size: u64, limit: &Option<Throttle>) -> Result<()> {
    let mut buf = vec![0u8; CHUNK];
    let mut left = size;
    while left > 0 {
        let want = left.min(CHUNK as u64) as usize;
        let n = file.read(&mut buf[..want]).await?;
        ensure!(n > 0, "file shrank while being sent");
        pace(limit, n).await;
        tokio::time::timeout(STALL, s.write_all(&buf[..n])).await.context("transfer stalled")??;
        left -= n as u64;
    }
    s.flush().await?;
    Ok(())
}

pub async fn hash_file(path: &Path) -> Result<(u64, String)> {
    let mut f = tokio::fs::File::open(path).await.with_context(|| format!("cannot read {}", path.display()))?;
    let mut hash = Sha256::new();
    let mut buf = vec![0u8; CHUNK];
    let mut size = 0u64;
    loop {
        let n = f.read(&mut buf).await?;
        if n == 0 {
            return Ok((size, hex::encode(hash.finalize())));
        }
        hash.update(&buf[..n]);
        size += n as u64;
    }
}

async fn open(control: &mut libp2p_stream::Control, peer: PeerId) -> Result<Stream> {
    tokio::time::timeout(STALL, control.open_stream(peer, PROTOCOL))
        .await
        .context("timed out opening a transfer stream")?
        .map_err(|e| anyhow::anyhow!("cannot open transfer stream: {e}"))
}

/// Upload one local file as input `meta` of `job`.
pub async fn upload(
    control: &mut libp2p_stream::Control,
    peer: PeerId,
    job: &str,
    meta: &FileMeta,
    local: &Path,
) -> Result<()> {
    let mut s = open(control, peer).await?;
    write_line(&mut s, &Header::Put { job: job.into(), path: meta.path.clone(), size: meta.size }).await?;
    let go: Reply = read_line(&mut s).await?;
    if !go.ok {
        bail!("host refused {}: {}", meta.path, go.error.unwrap_or_default());
    }
    let file = tokio::fs::File::open(local).await?;
    send(&mut s, file, meta.size, &None).await?;
    let done: Reply = read_line(&mut s).await?;
    s.close().await.ok();
    if !done.ok {
        bail!("upload of {} failed: {}", meta.path, done.error.unwrap_or_default());
    }
    Ok(())
}

/// Download one output of `job` to `dest` and verify it against the host's
/// declared hash. An existing file is only replaced once the new one verifies.
pub async fn download(
    control: &mut libp2p_stream::Control,
    peer: PeerId,
    job: &str,
    meta: &FileMeta,
    dest: &Path,
) -> Result<()> {
    let mut s = open(control, peer).await?;
    write_line(&mut s, &Header::Get { job: job.into(), path: meta.path.clone() }).await?;
    let r: Reply = read_line(&mut s).await?;
    if !r.ok {
        bail!("host refused {}: {}", meta.path, r.error.unwrap_or_default());
    }
    ensure!(r.size == meta.size, "{}: size differs from the job record", meta.path);
    let tmp = dest.with_extension(format!("part-{}", std::process::id()));
    let _ = tokio::fs::remove_file(&tmp).await;
    let got = receive(&mut s, &tmp, meta.size, &None).await;
    s.close().await.ok();
    match got {
        Ok(h) if h == meta.sha256 => {
            tokio::fs::rename(&tmp, dest).await?;
            Ok(())
        }
        Ok(_) => {
            let _ = tokio::fs::remove_file(&tmp).await;
            bail!("{}: integrity check failed", meta.path)
        }
        Err(e) => {
            let _ = tokio::fs::remove_file(&tmp).await;
            Err(e)
        }
    }
}
