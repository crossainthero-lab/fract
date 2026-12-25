//! Signed envelopes. The signed bytes are carried verbatim, so verification never
//! depends on re-serialising a structure the same way twice.

use anyhow::{bail, Context, Result};
use base64::Engine;
use libp2p_identity::{Keypair, PeerId, PublicKey};
use serde::{de::DeserializeOwned, Deserialize, Serialize};

const B64: base64::engine::GeneralPurpose = base64::engine::general_purpose::STANDARD;

/// Types that can be signed carry a domain tag, so a signature over one kind of
/// message can never be replayed as another.
pub trait Domain {
    const DOMAIN: &'static str;
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Signed<T> {
    /// JSON bytes of the payload, exactly as signed.
    pub body: String,
    /// Protobuf-encoded public key, base64.
    pub key: String,
    pub sig: String,
    #[serde(skip)]
    _marker: std::marker::PhantomData<T>,
}

fn preimage(domain: &str, body: &str) -> Vec<u8> {
    let mut v = Vec::with_capacity(domain.len() + body.len() + 10);
    v.extend_from_slice(b"fract/1/");
    v.extend_from_slice(domain.as_bytes());
    v.push(0);
    v.extend_from_slice(body.as_bytes());
    v
}

impl<T: Domain + Serialize + DeserializeOwned> Signed<T> {
    pub fn new(payload: &T, key: &Keypair) -> Result<Self> {
        let body = serde_json::to_string(payload)?;
        let sig = key.sign(&preimage(T::DOMAIN, &body))?;
        Ok(Self {
            body,
            key: B64.encode(key.public().encode_protobuf()),
            sig: B64.encode(sig),
            _marker: Default::default(),
        })
    }

    /// Check the signature and return the payload together with the signer's peer id.
    /// The caller must still check the signer is who it expects.
    pub fn verify(&self) -> Result<(T, PeerId)> {
        let pk = PublicKey::try_decode_protobuf(&B64.decode(&self.key)?).context("bad public key")?;
        let sig = B64.decode(&self.sig)?;
        if !pk.verify(&preimage(T::DOMAIN, &self.body), &sig) {
            bail!("invalid {} signature", T::DOMAIN);
        }
        Ok((serde_json::from_str(&self.body)?, pk.to_peer_id()))
    }

    /// Verify and require a specific signer.
    pub fn verify_from(&self, signer: &PeerId) -> Result<T> {
        let (payload, who) = self.verify()?;
        if &who != signer {
            bail!("{} signed by {who}, expected {signer}", T::DOMAIN);
        }
        Ok(payload)
    }

    pub fn digest(&self) -> String {
        crate::sha256_hex(self.body.as_bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Serialize, Deserialize, Debug, Clone)]
    struct A {
        n: u32,
    }
    impl Domain for A {
        const DOMAIN: &'static str = "a";
    }
    #[derive(Serialize, Deserialize, Debug)]
    struct B {
        n: u32,
    }
    impl Domain for B {
        const DOMAIN: &'static str = "b";
    }

    #[test]
    fn verifies_and_rejects_tampering_and_cross_domain_replay() {
        let key = Keypair::generate_ed25519();
        let s = Signed::new(&A { n: 7 }, &key).unwrap();
        assert_eq!(s.verify().unwrap().0.n, 7);
        assert!(s.verify_from(&Keypair::generate_ed25519().public().to_peer_id()).is_err());

        let mut bad = s.clone();
        bad.body = bad.body.replace('7', "8");
        assert!(bad.verify().is_err());

        let replay: Signed<B> = serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        assert!(replay.verify().is_err());
    }
}
