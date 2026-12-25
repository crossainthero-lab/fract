//! Persistent cryptographic identity. A node *is* its Ed25519 key; there are no accounts.

use anyhow::{Context, Result};
use libp2p_identity::Keypair;
use std::path::Path;

/// Load the node key at `path`, creating it (mode 0600) if it does not exist.
pub fn load_or_create(path: &Path) -> Result<Keypair> {
    match std::fs::read(path) {
        Ok(bytes) => Keypair::from_protobuf_encoding(&bytes)
            .with_context(|| format!("identity key {} is corrupt", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let key = Keypair::generate_ed25519();
            crate::write_private(path, &key.to_protobuf_encoding()?)?;
            Ok(key)
        }
        Err(e) => Err(e).with_context(|| format!("cannot read {}", path.display())),
    }
}
