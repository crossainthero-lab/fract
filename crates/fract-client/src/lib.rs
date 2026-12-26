//! The client: finds hosts, compares their prices, buys compute, pays only as
//! work is delivered and checks what comes back.

pub mod config;
pub mod market;
mod session;
pub mod store;

pub use config::ClientConfig;
pub use market::{Filter, Offer, Strategy};
pub use session::{Event, Events, PayPrompt, RunOutcome, RunRequest, Session};

use anyhow::{bail, ensure, Context, Result};
use fract_core::proto::*;
use fract_core::signed::Signed;
use fract_core::{now_unix, Keypair, PeerId};
use fract_net::{Multiaddr, Node};
use fract_pay::PaymentAdapter;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

/// A currency the client can pay with.
#[derive(Clone)]
pub struct ClientWallet {
    pub adapter: Arc<dyn PaymentAdapter>,
    /// Local signing key. Without it the client is shown what to send from their
    /// own wallet.
    pub secret: Option<String>,
    /// Where refunds go; defaults to the local key's address.
    pub address: Option<String>,
}

pub struct Client {
    pub key: Keypair,
    pub node: Node,
    pub cfg: ClientConfig,
    pub data_dir: PathBuf,
    pub wallets: Vec<ClientWallet>,
}

impl Client {
    pub async fn connect(
        key: Keypair,
        cfg: ClientConfig,
        data_dir: PathBuf,
        wallets: Vec<ClientWallet>,
    ) -> Result<Client> {
        std::fs::create_dir_all(&data_dir)?;
        let net = cfg.net_config(data_dir.join("peers.json"))?;
        let (node, _inbound) = Node::start(key.clone(), net).await?;
        Ok(Client { key, node, cfg, data_dir, wallets })
    }

    pub async fn shutdown(&self) {
        self.node.shutdown().await;
    }

    pub fn wallet(&self, spec: &str) -> Result<&ClientWallet> {
        self.wallets
            .iter()
            .find(|w| w.adapter.asset().matches(spec))
            .with_context(|| format!("no wallet for {spec}; see `fract wallet connect`"))
    }

    /// Connect to a host given by address rather than discovery.
    pub async fn dial(&self, addr: Multiaddr) -> Result<PeerId> {
        let peer = fract_net::peer_of(&addr).context("the address must end in /p2p/<peer id>")?;
        self.node.dial(addr).await?;
        // Wait until the connection answers.
        for _ in 0..50 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            if self.node.request(peer, Request::GetAd).await.is_ok() {
                return Ok(peer);
            }
        }
        bail!("cannot reach {peer}")
    }

    /// Reconnect to the host of a stored job.
    pub async fn reconnect(&self, host: &str, addrs: &[String]) -> Result<PeerId> {
        let peer: PeerId = host.parse().context("bad host id")?;
        self.node.add_addresses(peer, addrs.iter().filter_map(|a| a.parse().ok()).collect()).await?;
        if self.node.request(peer, Request::GetAd).await.is_ok() {
            return Ok(peer);
        }
        // Its address may have changed: look for it again.
        self.node.discover(Duration::from_secs(5)).await?;
        self.node.request(peer, Request::GetAd).await.context("cannot reach the job's host")?;
        Ok(peer)
    }

    /// What other clients said about `host`, as kept by your bootstrap nodes.
    /// Shown, never scored: invented identities can rate invented jobs.
    pub async fn network_ratings(&self, host: PeerId) -> Ratings {
        let keepers = self.cfg.bootstrap.iter().filter_map(|a| {
            let addr: fract_net::Multiaddr = a.parse().ok()?;
            Some((fract_net::peer_of(&addr)?, addr))
        });
        let answers = futures::future::join_all(keepers.take(4).map(|(peer, addr)| async move {
            self.node.add_addresses(peer, vec![addr]).await.ok()?;
            let ask = self.node.request(peer, Request::Attestations { subject: host.to_string() });
            match tokio::time::timeout(Duration::from_secs(3), ask).await {
                Ok(Ok(Response::Attestations { items })) => Some(items),
                _ => None,
            }
        }))
        .await;
        Ratings::tally(host, answers.into_iter().flatten().flatten())
    }

    pub(crate) async fn call(&self, peer: PeerId, request: Request) -> Result<Response> {
        match self.node.request(peer, request).await? {
            Response::Error { message, .. } => bail!("host: {message}"),
            r => Ok(r),
        }
    }

    /// Ask a host for a firm price and check the answer says what was asked.
    pub async fn quote(&self, peer: PeerId, request: &QuoteRequest) -> Result<(Signed<Quote>, Quote)> {
        let Response::Quote { quote: signed } = self.call(peer, Request::Quote(request.clone())).await? else {
            bail!("unexpected reply to a quote request")
        };
        let q = signed.verify_from(&peer).context("the quote is not signed by the host")?;
        self.check_quote(peer, request, &q)?;
        Ok((signed, q))
    }

    fn check_quote(&self, peer: PeerId, asked: &QuoteRequest, q: &Quote) -> Result<()> {
        ensure!(q.host == peer.to_string(), "quote names a different host");
        if let Some(wanted) = self.cfg.min_security.as_deref() {
            let wanted = Security::parse(wanted).context("min_security must be trusted, restricted or isolated")?;
            ensure!(
                q.security.is_some_and(|have| have >= wanted),
                "the host offers less isolation than the {} you require",
                wanted.name()
            );
        }
        ensure!(q.client == self.key.public().to_peer_id().to_string(), "quote was made for someone else");
        ensure!(q.expires > now_unix(), "quote already expired");
        ensure!(q.asset.matches(&asked.asset), "quote is in {} rather than {}", q.asset, asked.asset);
        let wallet = self.wallet(&asked.asset)?;
        ensure!(
            wallet.adapter.asset() == &q.asset,
            "quote is for {}, your wallet is on {}",
            q.asset,
            wallet.adapter.asset()
        );
        // The host may fill in defaults, but may not change what was specified.
        let (a, r) = (&asked.resources, &q.resources);
        ensure!(
            r.gpus == a.gpus
                && r.max_duration_secs == a.max_duration_secs
                && r.network == a.network
                && r.min_vram_mb == a.min_vram_mb
                && r.gpu_model == a.gpu_model
                && (a.cpu_cores == 0 || r.cpu_cores == a.cpu_cores)
                && (a.ram_mb == 0 || r.ram_mb == a.ram_mb)
                && (a.disk_mb == 0 || r.disk_mb == a.disk_mb),
            "quote changed the requested resources"
        );
        ensure!(q.gpu_indices.len() == r.gpus as usize, "quote offers the wrong number of GPUs");
        ensure!(q.job_digest == job_digest(&asked.workload, &q.resources), "quote is for a different workload");
        ensure!(q.ceiling == q.charge.ceiling(r.max_duration_secs), "quoted maximum does not match the quoted rate");
        match &q.payment {
            PaymentTerms::Channel { deposit, payee, .. } => {
                ensure!(*deposit == q.ceiling, "deposit differs from the quoted maximum");
                wallet.adapter.validate_address(payee).context("host's payment address")?;
            }
            PaymentTerms::Prepaid { increment, payee, .. } => {
                ensure!(
                    increment.0 <= q.ceiling.0.max(wallet.adapter.capabilities().min_payment.0),
                    "instalment exceeds the quoted maximum"
                );
                wallet.adapter.validate_address(payee).context("host's payment address")?;
            }
        }
        if let Some(max) = self.cfg.max_total.as_deref() {
            let limit = self.cfg.parse_max_total(max, q)?;
            ensure!(
                q.ceiling <= limit,
                "quote ceiling {} exceeds your budget {}",
                q.asset.fmt_amount(q.ceiling),
                q.asset.fmt_amount(limit)
            );
        }
        Ok(())
    }
}

/// How many distinct clients rated a host each way.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
pub struct Ratings {
    pub good: u32,
    pub bad: u32,
}

impl Ratings {
    /// Count only ratings that check out: signed by a client, about a receipt
    /// this host signed for that same client. One client counts once.
    pub fn tally(host: PeerId, items: impl Iterator<Item = Signed<Attestation>>) -> Self {
        let mut by_rater = std::collections::BTreeMap::new();
        for signed in items.take(400) {
            let Ok((a, rater)) = signed.verify() else { continue };
            let Ok((receipt, signer)) = a.receipt.verify() else { continue };
            if signer != host
                || receipt.host != host.to_string()
                || a.rater != rater.to_string()
                || receipt.client != a.rater
            {
                continue;
            }
            let latest = by_rater.entry(rater).or_insert((a.at, a.positive));
            if a.at >= latest.0 {
                *latest = (a.at, a.positive);
            }
        }
        let good = by_rater.values().filter(|v| v.1).count() as u32;
        Self { good, bad: by_rater.len() as u32 - good }
    }
}
