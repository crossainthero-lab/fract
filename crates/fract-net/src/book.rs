//! Addresses of nodes seen before, so that a later start needs no bootstrap node.

use crate::peer_of;
use fract_core::now_unix;
use libp2p::multiaddr::Protocol;
use libp2p::{Multiaddr, PeerId};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;

const MAX_ENTRIES: usize = 500;
/// Addresses a single peer may occupy, so one node cannot fill the book.
const MAX_PER_PEER: usize = 4;
/// Give up on an address after this many failures in a row.
const MAX_FAILURES: u32 = 30;
const MAX_BACKOFF_SECS: u64 = 1800;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Entry {
    pub addr: Multiaddr,
    /// When a connection last worked; 0 if never.
    #[serde(default)]
    pub seen: u64,
    #[serde(default)]
    pub failures: u32,
    #[serde(default)]
    retry_at: u64,
}

#[derive(Debug, Default)]
pub struct AddressBook {
    path: Option<PathBuf>,
    entries: HashMap<Multiaddr, Entry>,
}

/// Addresses that mean nothing to another run or another machine.
pub fn worth_keeping(a: &Multiaddr) -> bool {
    !a.iter().any(|p| match p {
        Protocol::Ip4(ip) => ip.is_unspecified() || ip.is_link_local(),
        Protocol::Ip6(ip) => ip.is_unspecified() || (ip.segments()[0] & 0xffc0) == 0xfe80,
        Protocol::Tcp(0) | Protocol::Udp(0) => true,
        _ => false,
    })
}

impl AddressBook {
    pub fn load(path: Option<PathBuf>) -> Self {
        let mut book = AddressBook { path, entries: HashMap::new() };
        let Some(bytes) = book.path.as_ref().and_then(|p| std::fs::read(p).ok()) else { return book };
        let entries: Vec<Entry> = serde_json::from_slice(&bytes).unwrap_or_else(|_| {
            // Version 0.1 stored a plain list of addresses.
            serde_json::from_slice::<Vec<Multiaddr>>(&bytes)
                .unwrap_or_default()
                .into_iter()
                .map(|addr| Entry { addr, seen: 0, failures: 0, retry_at: 0 })
                .collect()
        });
        for e in entries.into_iter().take(MAX_ENTRIES) {
            book.entries.insert(e.addr.clone(), e);
        }
        book
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    fn named(addr: &Multiaddr, peer: PeerId) -> Option<Multiaddr> {
        match peer_of(addr) {
            Some(p) if p == peer => Some(addr.clone()),
            Some(_) => None,
            None => Some(addr.clone().with(Protocol::P2p(peer))),
        }
    }

    /// Note an address heard of but not yet tried.
    pub fn heard(&mut self, addr: &Multiaddr) {
        let Some(peer) = peer_of(addr) else { return };
        if !worth_keeping(addr) || self.entries.contains_key(addr) || self.entries.len() >= MAX_ENTRIES {
            return;
        }
        if self.entries.keys().filter(|a| peer_of(a) == Some(peer)).count() >= MAX_PER_PEER {
            return;
        }
        self.entries.insert(addr.clone(), Entry { addr: addr.clone(), seen: 0, failures: 0, retry_at: 0 });
    }

    /// A connection to `addr` succeeded.
    pub fn worked(&mut self, peer: PeerId, addr: &Multiaddr) {
        let Some(addr) = Self::named(addr, peer) else { return };
        if !worth_keeping(&addr) {
            return;
        }
        if !self.entries.contains_key(&addr) {
            let oldest = |e: &&Entry| (e.seen, u32::MAX - e.failures);
            let same: Vec<&Entry> = self.entries.values().filter(|e| peer_of(&e.addr) == Some(peer)).collect();
            if same.len() >= MAX_PER_PEER {
                if let Some(worst) = same.into_iter().min_by_key(oldest).map(|e| e.addr.clone()) {
                    self.entries.remove(&worst);
                }
            }
        }
        if self.entries.len() >= MAX_ENTRIES && !self.entries.contains_key(&addr) {
            if let Some(worst) = self.entries.values().min_by_key(|e| (e.seen, u32::MAX - e.failures)) {
                let worst = worst.addr.clone();
                self.entries.remove(&worst);
            }
        }
        let e = self.entries.entry(addr.clone()).or_insert(Entry { addr, seen: 0, failures: 0, retry_at: 0 });
        e.seen = now_unix();
        e.failures = 0;
        e.retry_at = 0;
    }

    pub fn failed(&mut self, addr: &Multiaddr) {
        let Some(e) = self.entries.get_mut(addr) else { return };
        e.failures += 1;
        e.retry_at = now_unix() + (5u64 << e.failures.min(9)).min(MAX_BACKOFF_SECS);
        if e.failures > MAX_FAILURES {
            self.entries.remove(addr);
        }
    }

    /// Up to `n` addresses due for another try, most recently good first.
    pub fn due(&self, n: usize) -> Vec<Multiaddr> {
        let now = now_unix();
        let mut due: Vec<&Entry> = self.entries.values().filter(|e| e.retry_at <= now).collect();
        due.sort_by_key(|e| (e.failures, u64::MAX - e.seen));
        due.into_iter().take(n).map(|e| e.addr.clone()).collect()
    }

    /// Addresses that have worked, to hand to other nodes.
    pub fn good(&self, n: usize) -> Vec<Multiaddr> {
        let mut good: Vec<&Entry> = self.entries.values().filter(|e| e.seen > 0 && e.failures == 0).collect();
        good.sort_by_key(|e| u64::MAX - e.seen);
        good.into_iter().take(n).map(|e| e.addr.clone()).collect()
    }

    pub fn save(&self) {
        let Some(path) = &self.path else { return };
        if self.entries.is_empty() && !path.exists() {
            return;
        }
        let mut all: Vec<&Entry> = self.entries.values().collect();
        all.sort_by_key(|e| (e.failures, u64::MAX - e.seen));
        if let Ok(j) = serde_json::to_vec_pretty(&all) {
            let _ = fract_core::write_private(path, &j);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remembers_what_worked_and_backs_off_what_did_not() {
        let dir = std::env::temp_dir().join(format!("fract-book-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("peers.json");
        let peer = PeerId::random();
        let good: Multiaddr = format!("/ip4/192.0.2.1/tcp/4600/p2p/{peer}").parse().unwrap();
        let old: Multiaddr = format!("/ip4/192.0.2.2/tcp/4600/p2p/{}", PeerId::random()).parse().unwrap();
        // The old file format is still read.
        std::fs::write(&path, serde_json::to_vec(&vec![old.clone()]).unwrap()).unwrap();
        let mut book = AddressBook::load(Some(path.clone()));
        book.worked(peer, &"/ip4/192.0.2.1/tcp/4600".parse().unwrap());
        assert_eq!(book.good(5), vec![good.clone()]);
        book.failed(&old);
        assert_eq!(book.due(5), vec![good.clone()]);
        book.save();
        assert_eq!(AddressBook::load(Some(path)).len(), 2);
        assert!(!worth_keeping(&"/ip4/0.0.0.0/tcp/1".parse().unwrap()));
        std::fs::remove_dir_all(dir).ok();
    }
}
