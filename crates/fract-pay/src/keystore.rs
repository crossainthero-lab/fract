//! Optional local signing: secrets encrypted at rest with Argon2id and
//! ChaCha20-Poly1305. External wallets need none of this.

use anyhow::{anyhow, bail, Context, Result};
use argon2::Argon2;
use chacha20poly1305::{aead::Aead, ChaCha20Poly1305, KeyInit, Nonce};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;

#[derive(Debug, Serialize, Deserialize)]
struct Entry {
    salt: String,
    nonce: String,
    data: String,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Keystore {
    entries: BTreeMap<String, Entry>,
}

fn cipher(passphrase: &str, salt: &[u8]) -> Result<ChaCha20Poly1305> {
    let mut key = [0u8; 32];
    Argon2::default()
        .hash_password_into(passphrase.as_bytes(), salt, &mut key)
        .map_err(|e| anyhow!("key derivation failed: {e}"))?;
    Ok(ChaCha20Poly1305::new(&key.into()))
}

impl Keystore {
    pub fn load(path: &Path) -> Result<Self> {
        match std::fs::read(path) {
            Ok(b) => serde_json::from_slice(&b).context("keystore is corrupt"),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e.into()),
        }
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        fract_core::write_private(path, &serde_json::to_vec_pretty(self)?)
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.entries.keys().map(String::as_str)
    }

    pub fn put(&mut self, name: &str, secret: &str, passphrase: &str) -> Result<()> {
        if passphrase.chars().count() < 8 {
            bail!("passphrase must be at least 8 characters");
        }
        let mut salt = [0u8; 16];
        let mut nonce = [0u8; 12];
        rand::rngs::OsRng.fill_bytes(&mut salt);
        rand::rngs::OsRng.fill_bytes(&mut nonce);
        let data = cipher(passphrase, &salt)?
            .encrypt(Nonce::from_slice(&nonce), secret.as_bytes())
            .map_err(|_| anyhow!("encryption failed"))?;
        self.entries.insert(
            name.to_string(),
            Entry { salt: hex::encode(salt), nonce: hex::encode(nonce), data: hex::encode(data) },
        );
        Ok(())
    }

    pub fn get(&self, name: &str, passphrase: &str) -> Result<String> {
        let e = self.entries.get(name).with_context(|| format!("no key stored for {name}"))?;
        let salt = hex::decode(&e.salt)?;
        let nonce = hex::decode(&e.nonce)?;
        if nonce.len() != 12 {
            bail!("keystore is corrupt");
        }
        let plain = cipher(passphrase, &salt)?
            .decrypt(Nonce::from_slice(&nonce), hex::decode(&e.data)?.as_slice())
            .map_err(|_| anyhow!("wrong passphrase or corrupted entry"))?;
        Ok(String::from_utf8(plain)?)
    }

    pub fn remove(&mut self, name: &str) -> bool {
        self.entries.remove(name).is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn encrypts_and_rejects_wrong_passphrase() {
        let mut k = Keystore::default();
        k.put("a", "s3cret-key", "correct horse").unwrap();
        assert_eq!(k.get("a", "correct horse").unwrap(), "s3cret-key");
        assert!(k.get("a", "wrong horse!").is_err());
        assert!(!serde_json::to_string(&k).unwrap().contains("s3cret"));
    }
}
