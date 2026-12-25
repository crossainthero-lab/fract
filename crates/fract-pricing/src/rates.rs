//! Rate cards and how they combine into a quote.

use crate::FxOracle;
use anyhow::{anyhow, bail, Context, Result};
use chrono::{DateTime, Datelike, Local, Timelike};
use fract_core::billing::Charge;
use fract_core::money::{parse_fixed, Amount, Asset, Denomination, FIAT_DECIMALS};
use fract_core::proto::{FxSnapshot, RateSummary};
use fract_core::units::{format_duration, parse_duration};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Discount {
    /// Reservations at least this long qualify; it then also becomes the minimum billed.
    pub min_duration: String,
    pub percent: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ScheduleRule {
    /// `mon`..`sun`; empty means every day.
    #[serde(default)]
    pub days: Vec<String>,
    /// Local `HH:MM`. A window may cross midnight.
    pub from: String,
    pub to: String,
    /// Price as a percentage of the base rate (150 = half as much again).
    pub percent: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Demand {
    /// Price rises linearly with the share of the host's GPUs already rented, up
    /// to this percentage of base when all are.
    pub max_percent: u32,
}

/// One rate card. A host has a default and may override it per GPU.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct OfferPricing {
    /// `AUD`, `USD`, `EUR`, ... for fiat-pegged prices, or an asset symbol such as
    /// `SOL` for fixed crypto prices.
    pub denomination: String,
    pub per_minute: Option<String>,
    pub hourly: Option<String>,
    pub daily: Option<String>,
    pub weekly: Option<String>,
    /// One price per job, regardless of how long it runs.
    pub fixed_job: Option<String>,
    pub min_duration: Option<String>,
    pub min_payment: Option<String>,
    pub discounts: Vec<Discount>,
    pub schedule: Vec<ScheduleRule>,
    pub demand: Option<Demand>,
}

impl Default for OfferPricing {
    fn default() -> Self {
        Self {
            denomination: "AUD".into(),
            per_minute: None,
            hourly: None,
            daily: None,
            weekly: None,
            fixed_job: None,
            min_duration: None,
            min_payment: None,
            discounts: vec![],
            schedule: vec![],
            demand: None,
        }
    }
}

/// Decimal places prices are parsed with when the denomination is crypto.
fn crypto_decimals(symbol: &str) -> u8 {
    match symbol {
        "ETH" => 18,
        "SOL" => 9,
        "XMR" => 12,
        "BTC" | "LTC" => 8,
        _ => 6,
    }
}

fn minutes_of(hhmm: &str) -> Result<u32> {
    let (h, m) = hhmm.split_once(':').with_context(|| format!("time {hhmm:?} is not HH:MM"))?;
    let (h, m): (u32, u32) = (h.parse()?, m.parse()?);
    if m > 59 || h > 24 || (h == 24 && m != 0) {
        bail!("time {hhmm:?} is out of range");
    }
    Ok(h * 60 + m)
}

impl ScheduleRule {
    pub fn covers(&self, at: DateTime<Local>) -> Result<bool> {
        let (from, to) = (minutes_of(&self.from)?, minutes_of(&self.to)?);
        let now = at.hour() * 60 + at.minute();
        let day = at.weekday().to_string().to_ascii_lowercase();
        let day_ok = self.days.is_empty() || self.days.iter().any(|d| d.eq_ignore_ascii_case(&day));
        let time_ok = if from <= to { now >= from && now < to } else { now >= from || now < to };
        Ok(day_ok && time_ok)
    }
}

impl OfferPricing {
    pub fn validate(&self) -> Result<()> {
        let denom = Denomination::parse(&self.denomination);
        let decimals = match &denom {
            Denomination::Fiat(_) => FIAT_DECIMALS,
            Denomination::Crypto(s) => crypto_decimals(s),
        };
        let prices = [&self.per_minute, &self.hourly, &self.daily, &self.weekly, &self.fixed_job];
        if prices.iter().all(|p| p.is_none()) {
            bail!("a rate card needs at least one price");
        }
        for p in prices.into_iter().chain([&self.min_payment]).flatten() {
            parse_fixed(p, decimals)?;
        }
        if let Some(d) = &self.min_duration {
            parse_duration(d)?;
        }
        for d in &self.discounts {
            parse_duration(&d.min_duration)?;
            if d.percent >= 100 {
                bail!("a discount must be under 100%");
            }
        }
        for r in &self.schedule {
            minutes_of(&r.from)?;
            minutes_of(&r.to)?;
            if r.percent == 0 {
                bail!("a schedule percentage of 0 would give the hardware away");
            }
        }
        Ok(())
    }

    /// What the advertisement shows.
    pub fn summary(&self) -> RateSummary {
        let hourly = self.hourly.clone().or_else(|| {
            let (v, per): (&String, u128) = if let Some(m) = &self.per_minute {
                (m, 0)
            } else if let Some(d) = &self.daily {
                (d, 24)
            } else {
                (self.weekly.as_ref()?, 168)
            };
            let dec = match Denomination::parse(&self.denomination) {
                Denomination::Fiat(_) => FIAT_DECIMALS,
                Denomination::Crypto(s) => crypto_decimals(&s),
            };
            let n = parse_fixed(v, dec).ok()?;
            // A per-minute price has no divisor: sixty of them make the hour.
            let h = n.checked_div(per).or_else(|| n.checked_mul(60))?;
            Some(fract_core::money::format_fixed(h, dec))
        });
        RateSummary {
            denomination: self.denomination.to_ascii_uppercase(),
            hourly,
            fixed_job: self.fixed_job.clone(),
            min_secs: self.min_duration.as_deref().and_then(|d| parse_duration(d).ok()).unwrap_or(0),
        }
    }

    /// The hourly base price for a reservation of `secs`, as `(price, per_secs)`,
    /// plus any minimum the chosen basis implies.
    fn base(&self, secs: u64, decimals: u8) -> Result<(u128, u64, u64)> {
        let parse = |p: &String| parse_fixed(p, decimals);
        let short = match (&self.hourly, &self.per_minute) {
            (Some(h), _) => Some((parse(h)?, 3600)),
            (None, Some(m)) => Some((parse(m)?, 60)),
            _ => None,
        };
        if let Some(w) = &self.weekly {
            if secs >= 604_800 {
                return Ok((parse(w)?, 604_800, 604_800));
            }
        }
        if let Some(d) = &self.daily {
            if secs >= 86_400 {
                return Ok((parse(d)?, 86_400, 86_400));
            }
        }
        if let Some((p, per)) = short {
            return Ok((p, per, 0));
        }
        // Sold only by the day or week: that unit is the minimum.
        if let Some(d) = &self.daily {
            return Ok((parse(d)?, 86_400, 86_400));
        }
        if let Some(w) = &self.weekly {
            return Ok((parse(w)?, 604_800, 604_800));
        }
        bail!("this rate card has no time-based price")
    }
}

#[derive(Debug, Clone, Copy)]
pub struct QuoteContext {
    pub duration_secs: u64,
    pub at: DateTime<Local>,
    /// Share of the host's GPUs already rented, 0 to 100.
    pub utilisation_percent: u32,
    pub prefer_fixed: bool,
}

#[derive(Debug, Clone)]
pub struct Price {
    pub charge: Charge,
    pub fx: Option<FxSnapshot>,
    pub note: String,
}

fn mul_div_ceil(a: u128, b: u128, d: u128) -> Result<u128> {
    if d == 0 {
        bail!("division by zero in pricing");
    }
    let q = (a / d).checked_mul(b).context("price overflows")?;
    let r = (a % d).checked_mul(b).context("price overflows")?;
    q.checked_add(r.div_ceil(d)).context("price overflows")
}

/// Price the combined use of several rate cards (one per GPU rented) in `asset`.
pub async fn quote_price(cards: &[&OfferPricing], fx: &FxOracle, asset: &Asset, ctx: QuoteContext) -> Result<Price> {
    if cards.is_empty() {
        bail!("nothing to price");
    }
    let fixed = cards.iter().all(|c| c.fixed_job.is_some())
        && (ctx.prefer_fixed
            || cards
                .iter()
                .all(|c| c.hourly.is_none() && c.per_minute.is_none() && c.daily.is_none() && c.weekly.is_none()));
    if ctx.prefer_fixed && !fixed {
        bail!("this host does not sell fixed-price jobs for that hardware");
    }

    let unit = 10u128.checked_pow(asset.decimals as u32).context("bad decimals")?;
    let mut total_hour: u128 = 0;
    let mut total_fixed: u128 = 0;
    let mut min_amount: u128 = 0;
    let mut min_secs: u64 = 0;
    let mut snapshot = None;
    let mut notes = Vec::new();

    for card in cards {
        card.validate()?;
        let denom = Denomination::parse(&card.denomination);
        let (decimals, rate) = match &denom {
            Denomination::Fiat(f) => {
                let snap = fx.rate(&asset.symbol, f).await?;
                let p = snap.price_micro as u128;
                snapshot = Some(snap);
                (FIAT_DECIMALS, Some(p))
            }
            Denomination::Crypto(s) => {
                if !s.eq_ignore_ascii_case(&asset.symbol) {
                    bail!("this hardware is priced in {s} and cannot be paid in {}", asset.symbol);
                }
                (asset.decimals, None)
            }
        };
        // Fiat millionths to atomic units of the asset; crypto prices pass through.
        let convert = |v: u128| -> Result<u128> {
            match rate {
                Some(price) => mul_div_ceil(v, unit, price),
                None => Ok(v),
            }
        };
        let percent = {
            let mut p: u64 = 100;
            for r in &card.schedule {
                if r.covers(ctx.at)? {
                    p = r.percent as u64;
                    notes.push(format!("scheduled rate {}%", r.percent));
                    break;
                }
            }
            if let Some(d) = &card.demand {
                let extra = d.max_percent.saturating_sub(100) as u64 * ctx.utilisation_percent.min(100) as u64 / 100;
                if extra > 0 {
                    p = p * (100 + extra) / 100;
                    notes.push(format!("demand +{extra}%"));
                }
            }
            p
        };
        if let Some(m) = &card.min_payment {
            min_amount = min_amount.saturating_add(convert(parse_fixed(m, decimals)?)?);
        }
        if fixed {
            let v = parse_fixed(card.fixed_job.as_ref().context("fixed price")?, decimals)?;
            let v = mul_div_ceil(v, percent as u128, 100)?;
            total_fixed = total_fixed.checked_add(convert(v)?).context("price overflows")?;
            notes.push(format!("{} {} per job", card.fixed_job.as_deref().unwrap_or(""), denom.code()));
            continue;
        }
        let (base, per_secs, basis_min) = card.base(ctx.duration_secs, decimals)?;
        let mut hour = mul_div_ceil(base, 3600, per_secs as u128)?;
        hour = mul_div_ceil(hour, percent as u128, 100)?;
        let mut floor = basis_min;
        if let Some(d) = &card.min_duration {
            floor = floor.max(parse_duration(d)?);
        }
        let best = card
            .discounts
            .iter()
            .filter_map(|d| parse_duration(&d.min_duration).ok().map(|s| (s, d.percent)))
            .filter(|(s, _)| ctx.duration_secs >= *s)
            .max_by_key(|(_, p)| *p);
        if let Some((s, p)) = best {
            hour = mul_div_ceil(hour, (100 - p) as u128, 100)?;
            floor = floor.max(s);
            notes.push(format!("{p}% off for {} or more", format_duration(s)));
        }
        min_secs = min_secs.max(floor);
        let shown = fract_core::money::format_fixed(mul_div_ceil(base, 3600, per_secs as u128)?, decimals);
        notes.push(format!("{shown} {}/h", denom.code()));
        total_hour = total_hour.checked_add(convert(hour)?).context("price overflows")?;
    }

    if min_secs > ctx.duration_secs {
        return Err(anyhow!("minimum rental is {}; ask for at least that long", format_duration(min_secs)));
    }
    let charge = if fixed {
        Charge::Fixed { total: Amount(total_fixed.max(min_amount)) }
    } else {
        Charge::Metered { per_hour: Amount(total_hour), min_secs, min_amount: Amount(min_amount) }
    };
    Ok(Price { charge, fx: snapshot, note: notes.join(", ") })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::FxConfig;
    use chrono::TimeZone;

    fn oracle() -> FxOracle {
        let mut cfg = FxConfig { sources: vec![], ..Default::default() };
        cfg.manual.insert("SOL/AUD".into(), "200".into());
        FxOracle::new(cfg).unwrap()
    }
    fn card(hourly: &str) -> OfferPricing {
        OfferPricing { hourly: Some(hourly.into()), ..Default::default() }
    }
    fn ctx(secs: u64) -> QuoteContext {
        // A Wednesday at noon.
        let at = Local.with_ymd_and_hms(2026, 1, 7, 12, 0, 0).unwrap();
        QuoteContext { duration_secs: secs, at, utilisation_percent: 0, prefer_fixed: false }
    }
    fn sol() -> Asset {
        Asset::new("SOL", "devnet", 9)
    }
    fn hourly(p: &Price) -> u128 {
        match p.charge {
            Charge::Metered { per_hour, .. } => per_hour.0,
            Charge::Fixed { total } => total.0,
        }
    }

    #[tokio::test]
    async fn fiat_pegged_rate_converts_and_sums_gpus() {
        let p = quote_price(&[&card("2"), &card("3")], &oracle(), &sol(), ctx(3600)).await.unwrap();
        assert_eq!(hourly(&p), 25_000_000); // AUD 5 at AUD 200/SOL = 0.025 SOL
        assert_eq!(p.fx.unwrap().price_micro, 200_000_000);
    }

    #[tokio::test]
    async fn discounts_schedule_demand_and_minimums() {
        let mut c = card("2");
        c.discounts = vec![Discount { min_duration: "24h".into(), percent: 10 }];
        c.schedule =
            vec![ScheduleRule { days: vec!["wed".into()], from: "09:00".into(), to: "17:00".into(), percent: 150 }];
        c.demand = Some(Demand { max_percent: 200 });
        c.min_duration = Some("10m".into());
        let o = oracle();
        let mut x = ctx(86_400);
        x.utilisation_percent = 50;
        // 2 * 1.5 (schedule) * 1.5 (demand) * 0.9 (discount) = AUD 4.05
        let p = quote_price(&[&c], &o, &sol(), x).await.unwrap();
        assert_eq!(hourly(&p), 20_250_000);
        assert!(matches!(p.charge, Charge::Metered { min_secs: 86_400, .. }));
        assert!(quote_price(&[&c], &o, &sol(), ctx(60)).await.is_err());
    }

    #[tokio::test]
    async fn fixed_crypto_price_ignores_fx_and_rejects_other_assets() {
        let c = OfferPricing { denomination: "SOL".into(), fixed_job: Some("0.5".into()), ..Default::default() };
        let p = quote_price(&[&c], &oracle(), &sol(), ctx(60)).await.unwrap();
        assert_eq!(p.charge, Charge::Fixed { total: Amount(500_000_000) });
        assert!(p.fx.is_none());
        assert!(quote_price(&[&c], &oracle(), &Asset::new("ETH", "anvil", 18), ctx(60)).await.is_err());
    }

    #[tokio::test]
    async fn daily_only_cards_require_a_day() {
        let c = OfferPricing { daily: Some("24".into()), ..Default::default() };
        assert!(quote_price(&[&c], &oracle(), &sol(), ctx(3600)).await.is_err());
        let p = quote_price(&[&c], &oracle(), &sol(), ctx(86_400)).await.unwrap();
        assert_eq!(hourly(&p), 5_000_000); // AUD 1/h
        assert_eq!(c.summary().hourly.as_deref(), Some("1"));
    }
}
