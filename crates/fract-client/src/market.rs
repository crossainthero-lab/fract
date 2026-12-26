//! Searching and ranking what is on offer.

use crate::store::host_records;
use crate::Client;
use anyhow::{bail, Result};
use fract_core::money::{parse_fixed, Denomination, FIAT_DECIMALS};
use fract_core::proto::*;
use fract_core::PeerId;
use fract_pricing::FxOracle;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Default)]
pub struct Filter {
    pub gpus: u32,
    pub gpu_model: Option<String>,
    pub min_vram_mb: u64,
    pub asset: Option<String>,
    pub workload: Option<WorkloadKind>,
    pub image: Option<String>,
    pub model: Option<String>,
    pub region: Option<String>,
    pub max_latency_ms: Option<u64>,
    pub min_upload_mbps: Option<u32>,
    pub min_reputation: Option<u32>,
    /// Millionths of the reference currency.
    pub max_hourly_micro: Option<u64>,
    /// Lowest isolation the host must claim.
    pub security: Option<Security>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Strategy {
    Cheapest,
    Fastest,
    #[default]
    BestValue,
    LowestLatency,
    HighestReputation,
}

impl Strategy {
    pub fn parse(s: &str) -> Result<Strategy> {
        Ok(match s.to_ascii_lowercase().replace('_', "-").as_str() {
            "cheapest" => Self::Cheapest,
            "fastest" => Self::Fastest,
            "best-value" | "value" => Self::BestValue,
            "latency" | "lowest-latency" => Self::LowestLatency,
            "reputation" | "highest-reputation" => Self::HighestReputation,
            other => bail!("unknown strategy {other:?}: cheapest, fastest, best-value, latency, reputation"),
        })
    }
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct Offer {
    #[serde(serialize_with = "as_string")]
    pub peer: PeerId,
    pub ad: Advertisement,
    /// GPUs that satisfy the filter (empty for CPU-only searches).
    pub matching: Vec<GpuAd>,
    /// Round trip, measured by this client.
    pub latency_ms: Option<u64>,
    /// List price per hour for the requested hardware, in millionths of the
    /// reference currency. `None` if it cannot be converted.
    pub hourly_micro: Option<u64>,
    /// Estimated FP32 TFLOPS of the requested hardware.
    pub speed: u32,
    /// This client's own record with the host, 0 to 100 (50 = unknown).
    pub reputation: u32,
    pub jobs_with_host: u32,
    /// Ratings other clients left with your bootstrap nodes.
    pub others: crate::Ratings,
}

fn as_string<S: serde::Serializer>(p: &PeerId, s: S) -> std::result::Result<S::Ok, S::Error> {
    s.serialize_str(&p.to_string())
}

/// Published FP32 throughput, rounded. An estimate for ranking only; hosts are
/// not benchmarked. Unknown models score by memory size.
pub fn speed_score(model: &str, vram_mb: u64) -> u32 {
    const TABLE: &[(&str, u32)] = &[
        ("5090", 105),
        ("4090", 83),
        ("5080", 56),
        ("4080", 49),
        ("4070ti", 40),
        ("5070ti", 44),
        ("5070", 31),
        ("4070", 29),
        ("3090", 36),
        ("3080", 30),
        ("4060ti", 22),
        ("5060ti", 23),
        ("4060", 15),
        ("3060", 13),
        ("a100", 20),
        ("h100", 51),
        ("h200", 51),
        ("l40", 90),
        ("a6000", 91),
        ("gb10", 15),
    ];
    let m: String = model.chars().filter(char::is_ascii_alphanumeric).collect::<String>().to_ascii_lowercase();
    TABLE.iter().find(|(k, _)| m.contains(k)).map(|(_, v)| *v).unwrap_or_else(|| (vram_mb / 2048).clamp(1, 60) as u32)
}

async fn hourly_reference(rate: &RateSummary, reference: &str, fx: &FxOracle) -> Option<u64> {
    let hourly = rate.hourly.as_ref()?;
    match Denomination::parse(&rate.denomination) {
        Denomination::Fiat(f) if f.eq_ignore_ascii_case(reference) => {
            parse_fixed(hourly, FIAT_DECIMALS).ok()?.try_into().ok()
        }
        // Cross rate through bitcoin's price in both currencies.
        Denomination::Fiat(f) => {
            let there = fx.rate("BTC", &f).await.ok()?.price_micro as u128;
            let here = fx.rate("BTC", reference).await.ok()?.price_micro as u128;
            let v = parse_fixed(hourly, FIAT_DECIMALS).ok()?;
            u64::try_from(v.checked_mul(here)? / there.max(1)).ok()
        }
        Denomination::Crypto(sym) => {
            let price = fx.rate(&sym, reference).await.ok()?.price_micro as u128;
            // Eighteen places hold any asset's decimal string.
            let v = parse_fixed(hourly, 18).ok()?;
            u64::try_from(v.checked_mul(price)? / 10u128.pow(18)).ok()
        }
    }
}

/// Order offers; ties and unknowns are broken toward lower latency.
pub fn rank(offers: &mut [Offer], strategy: Strategy) {
    let price = |o: &Offer| o.hourly_micro.unwrap_or(u64::MAX);
    let latency = |o: &Offer| o.latency_ms.unwrap_or(u64::MAX);
    offers.sort_by(|a, b| {
        let primary = match strategy {
            Strategy::Cheapest => price(a).cmp(&price(b)),
            Strategy::Fastest => b.speed.cmp(&a.speed),
            Strategy::LowestLatency => latency(a).cmp(&latency(b)),
            Strategy::HighestReputation => {
                b.reputation.cmp(&a.reputation).then(b.jobs_with_host.cmp(&a.jobs_with_host))
            }
            // Speed per unit of price, compared without division.
            Strategy::BestValue => {
                let va = a.speed as u128 * price(b) as u128;
                let vb = b.speed as u128 * price(a) as u128;
                vb.cmp(&va)
            }
        };
        primary.then(latency(a).cmp(&latency(b)))
    });
}

impl Client {
    /// Discover hosts that satisfy `filter`.
    pub async fn search(&self, filter: &Filter, wait: Duration) -> Result<Vec<Offer>> {
        let fx = FxOracle::new(self.cfg.fx.clone())?;
        let records = host_records(&self.data_dir);
        let mut offers = Vec::new();
        for signed in self.node.discover(wait).await? {
            let Ok((peer, ad)) = fract_net::check_ad(&signed) else { continue };
            if ad.version != PROTOCOL_VERSION || ad.open_slots == 0 {
                continue;
            }
            if filter.security.is_some_and(|s| !ad.security.is_some_and(|have| have >= s))
                || filter.workload.is_some_and(|w| !ad.workloads.contains(&w))
                || filter.image.as_ref().is_some_and(|i| !ad.images.contains(i))
                || filter.model.as_ref().is_some_and(|m| !ad.models.contains(m))
                || filter
                    .region
                    .as_ref()
                    .is_some_and(|r| !ad.region.as_ref().is_some_and(|x| x.eq_ignore_ascii_case(r)))
                || filter.min_upload_mbps.is_some_and(|m| ad.upload_mbps.is_some_and(|u| u < m))
            {
                continue;
            }
            let takes = |assets: &[fract_core::money::Asset]| {
                filter.asset.as_ref().is_none_or(|s| assets.iter().any(|a| a.matches(s)))
            };
            let wants_gpu = filter.gpus > 0 || filter.gpu_model.is_some() || filter.min_vram_mb > 0;
            let matching: Vec<GpuAd> = ad
                .gpus
                .iter()
                .filter(|g| {
                    !g.busy
                        && g.vram_mb >= filter.min_vram_mb
                        && filter.gpu_model.as_ref().is_none_or(|m| gpu_model_matches(&g.model, m))
                        && takes(&g.assets)
                })
                .cloned()
                .collect();
            let need = filter.gpus.max(u32::from(wants_gpu)) as usize;
            if matching.len() < need
                || (need == 0 && filter.asset.is_some() && !takes(&ad.cpu_assets) && matching.is_empty())
            {
                continue;
            }

            let start = Instant::now();
            let latency_ms =
                match tokio::time::timeout(Duration::from_secs(5), self.node.request(peer, Request::GetAd)).await {
                    Ok(Ok(_)) => Some(start.elapsed().as_millis() as u64),
                    _ => None,
                };
            // A host that cannot be reached is no offer at all.
            if latency_ms.is_none() || filter.max_latency_ms.is_some_and(|m| latency_ms.is_some_and(|l| l > m)) {
                continue;
            }
            let mut hourly_micro = None;
            let mut speed = 0;
            if need > 0 {
                let mut priced = Vec::new();
                for g in &matching {
                    priced.push((hourly_reference(&g.rate, &self.cfg.reference_currency, &fx).await, g));
                }
                priced.sort_by_key(|p| p.0.unwrap_or(u64::MAX));
                hourly_micro = priced.iter().take(need).map(|p| p.0).try_fold(0u64, |a, b| Some(a.saturating_add(b?)));
                speed = priced.iter().take(need).map(|p| speed_score(&p.1.model, p.1.vram_mb)).sum();
            } else if let Some(r) = &ad.cpu_rate {
                hourly_micro = hourly_reference(r, &self.cfg.reference_currency, &fx).await;
                speed = ad.cpu_cores;
            }
            if let Some(max) = filter.max_hourly_micro {
                if hourly_micro.is_none_or(|h| h > max) {
                    continue;
                }
            }
            let rec = records.get(&peer.to_string()).copied().unwrap_or_default();
            if filter.min_reputation.is_some_and(|m| rec.score() < m) {
                continue;
            }
            offers.push(Offer {
                peer,
                ad,
                matching,
                latency_ms,
                hourly_micro,
                speed,
                reputation: rec.score(),
                jobs_with_host: rec.succeeded + rec.failed,
                others: Default::default(),
            });
        }
        let ratings = futures::future::join_all(offers.iter().map(|o| self.network_ratings(o.peer))).await;
        for (offer, others) in offers.iter_mut().zip(ratings) {
            offer.others = others;
        }
        Ok(offers)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn offer(price: Option<u64>, speed: u32, latency: u64) -> Offer {
        Offer {
            peer: fract_core::Keypair::generate_ed25519().public().to_peer_id(),
            ad: Advertisement {
                version: 1,
                peer: String::new(),
                seq: 0,
                issued: 0,
                expires: 0,
                name: String::new(),
                region: None,
                addrs: vec![],
                gpus: vec![],
                cpu_cores: 1,
                ram_mb: 1,
                disk_mb: 1,
                cpu_rate: None,
                cpu_assets: vec![],
                workloads: vec![],
                images: vec![],
                models: vec![],
                max_job_secs: 1,
                upload_mbps: None,
                open_slots: 1,
                security: None,
            },
            matching: vec![],
            latency_ms: Some(latency),
            hourly_micro: price,
            speed,
            reputation: 50,
            jobs_with_host: 0,
            others: Default::default(),
        }
    }

    #[test]
    fn strategies_rank_differently() {
        let mut o =
            vec![offer(Some(100), 10, 5), offer(Some(300), 100, 50), offer(None, 200, 1), offer(Some(90), 5, 90)];
        rank(&mut o, Strategy::Cheapest);
        assert_eq!(o[0].hourly_micro, Some(90));
        assert_eq!(o[3].hourly_micro, None);
        rank(&mut o, Strategy::Fastest);
        assert_eq!(o[0].speed, 200);
        rank(&mut o, Strategy::BestValue);
        assert_eq!(o[0].speed, 100);
        assert_eq!(o[3].hourly_micro, None);
        rank(&mut o, Strategy::LowestLatency);
        assert_eq!(o[0].latency_ms, Some(1));
    }

    #[test]
    fn speed_table_reads_marketing_names() {
        assert!(speed_score("NVIDIA GeForce RTX 5090", 32_768) > speed_score("NVIDIA GeForce RTX 4060 Ti", 16_384));
        assert_eq!(speed_score("NVIDIA GeForce RTX 4070 Ti", 12_000), 40);
    }
}
