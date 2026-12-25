//! Wire types shared by every FRACT node: identity, signed envelopes, integer money,
//! billing arithmetic and the request/response protocol.
//!
//! Nothing in this crate does I/O beyond reading and writing the identity key file.

pub mod billing;
pub mod identity;
pub mod money;
pub mod proto;
pub mod signed;
pub mod units;

pub use libp2p_identity::{Keypair, PeerId, PublicKey};

/// Seconds since the Unix epoch.
pub fn now_unix() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Hex SHA-256 of a byte slice.
pub fn sha256_hex(data: &[u8]) -> String {
    use sha2::Digest;
    hex::encode(sha2::Sha256::digest(data))
}

/// The directory FRACT keeps its state in: `$FRACT_HOME`, else `~/.fract`.
pub fn fract_home() -> std::path::PathBuf {
    if let Some(h) = std::env::var_os("FRACT_HOME") {
        return h.into();
    }
    let home = std::env::var_os("HOME").unwrap_or_else(|| ".".into());
    std::path::PathBuf::from(home).join(".fract")
}

/// Write a file atomically with owner-only permissions.
pub fn write_private(path: &std::path::Path, data: &[u8]) -> anyhow::Result<()> {
    use std::io::Write;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(&tmp)?;
    f.write_all(data)?;
    f.sync_all()?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}
