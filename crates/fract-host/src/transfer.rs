//! Inputs in, results out, one stream per file.

use crate::engine::Host;
use anyhow::{bail, ensure, Context, Result};
use fract_core::proto::{safe_relative_path, JobState};
use fract_core::PeerId;
use fract_net::files::{self, Header, Reply};
use futures::{AsyncWriteExt, StreamExt};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use tokio::io::AsyncSeekExt;
use tokio::sync::Semaphore;

pub(crate) async fn serve(host: Arc<Host>) {
    let mut control = host.node.streams();
    let Ok(mut incoming) = control.accept(files::PROTOCOL) else {
        tracing::error!("file transfer protocol already registered");
        return;
    };
    let slots = Arc::new(Semaphore::new(8));
    let busy: Arc<Mutex<HashMap<PeerId, usize>>> = Default::default();
    let uploading: Uploads = Default::default();
    let limit = host.config().upload_limit_mbps.map(files::throttle);
    while let Some((peer, mut stream)) = incoming.next().await {
        let Some(share) = Share::take(&busy, peer) else { continue };
        let Ok(slot) = slots.clone().try_acquire_owned() else { continue };
        let host = host.clone();
        let limit = limit.clone();
        let uploading = uploading.clone();
        tokio::spawn(async move {
            if let Err(e) = transfer(&host, peer, &mut stream, &limit, &uploading).await {
                tracing::debug!("transfer from {peer}: {e:#}");
                let reply = Reply { ok: false, error: Some(format!("{e:#}")), size: 0 };
                let _ = files::write_line(&mut stream, &reply).await;
            }
            let _ = stream.close().await;
            drop((slot, share));
        });
    }
}

const TRANSFERS_PER_PEER: usize = 2;
const HEADER_TIMEOUT: Duration = Duration::from_secs(10);

/// One of a peer's few concurrent transfers, released on drop.
struct Share {
    busy: Arc<Mutex<HashMap<PeerId, usize>>>,
    peer: PeerId,
}

impl Share {
    fn take(busy: &Arc<Mutex<HashMap<PeerId, usize>>>, peer: PeerId) -> Option<Self> {
        let mut map = busy.lock().unwrap_or_else(|e| e.into_inner());
        let n = map.entry(peer).or_insert(0);
        if *n >= TRANSFERS_PER_PEER {
            return None;
        }
        *n += 1;
        Some(Self { busy: busy.clone(), peer })
    }
}

impl Drop for Share {
    fn drop(&mut self) {
        let mut map = self.busy.lock().unwrap_or_else(|e| e.into_inner());
        match map.get_mut(&self.peer) {
            Some(n) if *n > 1 => *n -= 1,
            _ => {
                map.remove(&self.peer);
            }
        }
    }
}

type Uploads = Arc<Mutex<HashSet<String>>>;

/// The one upload in progress for a file, released on drop.
struct Uploading {
    all: Uploads,
    key: String,
}

impl Uploading {
    fn take(all: &Uploads, key: String) -> Option<Self> {
        all.lock().unwrap_or_else(|e| e.into_inner()).insert(key.clone()).then(|| Self { all: all.clone(), key })
    }
}

impl Drop for Uploading {
    fn drop(&mut self) {
        self.all.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.key);
    }
}

fn ok(size: u64) -> Reply {
    Reply { ok: true, error: None, size }
}

async fn transfer(
    host: &Host,
    peer: PeerId,
    s: &mut libp2p::Stream,
    limit: &Option<files::Throttle>,
    uploading: &Uploads,
) -> Result<()> {
    let header = tokio::time::timeout(HEADER_TIMEOUT, files::read_line::<Header>(s));
    match header.await.context("no request header")?? {
        Header::Put { job: id, path, size, resume } => {
            let meta = {
                let mut st = host.lock();
                let job = Host::owned(&mut st, &peer, &id)?;
                ensure!(job.state == JobState::AwaitingInputs, "pay before uploading");
                ensure!(!job.received.contains(&path), "already received");
                job.inputs.iter().find(|f| f.path == path).cloned().context("that file is not part of the agreement")?
            };
            ensure!(meta.size == size, "size differs from the agreement");
            let relative = safe_relative_path(&meta.path).context("unsafe path")?;
            // Inputs are assembled outside the job's directory and moved in only
            // while it has not run, so nothing a job does to that directory can
            // redirect a later write or delete.
            let part = host.dirs.dir(&id).join("incoming").join(fract_core::sha256_hex(meta.path.as_bytes()));
            let _one = Uploading::take(uploading, format!("{id}/{}", meta.path))
                .context("that file is already being uploaded")?;
            let have = match tokio::fs::symlink_metadata(&part).await {
                Ok(m) if resume && m.len() <= size => m.len(),
                _ => {
                    let _ = tokio::fs::remove_file(&part).await;
                    0
                }
            };
            files::write_line(s, &ok(if resume { have } else { size })).await?;
            let hash = files::receive(s, &part, have, size, limit).await?;
            if hash != meta.sha256 {
                let _ = tokio::fs::remove_file(&part).await;
                bail!("integrity check failed");
            }
            {
                let mut st = host.lock();
                let job = Host::owned(&mut st, &peer, &id)?;
                ensure!(job.state == JobState::AwaitingInputs, "the job no longer takes inputs");
                let dest = host.dirs.work(&id).join(relative);
                if let Some(dir) = dest.parent() {
                    std::fs::create_dir_all(dir)?;
                }
                std::fs::rename(&part, &dest)?;
                job.received.insert(meta.path);
                job.state_since = fract_core::now_unix();
                host.dirs.save(job)?;
            }
            files::write_line(s, &ok(size)).await?;
        }
        Header::Get { job: id, path, offset } => {
            let meta = {
                let mut st = host.lock();
                let job = Host::owned(&mut st, &peer, &id)?;
                ensure!(job.state.is_terminal(), "the job has not finished");
                ensure!(job.paid() >= job.due(), "pay what is owed before downloading results");
                job.outputs.iter().find(|f| f.path == path).cloned().context("no such result")?
            };
            ensure!(offset <= meta.size, "resume point is past the end of the file");
            let file = host.dirs.work(&id).join("out").join(safe_relative_path(&meta.path).context("unsafe path")?);
            let mut file = tokio::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&file)
                .await
                .context("the result is no longer available")?;
            file.seek(std::io::SeekFrom::Start(offset)).await?;
            files::write_line(s, &ok(meta.size)).await?;
            files::send(s, file, meta.size - offset, limit).await?;
        }
    }
    Ok(())
}
