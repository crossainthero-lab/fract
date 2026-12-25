//! Integer money. Floating point never touches an amount.

use anyhow::{anyhow, bail, Result};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;

/// A quantity in an asset's smallest unit (satoshi, wei, lamport, piconero, ...).
/// Serialised as a string so no JSON implementation can round it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Amount(pub u128);

impl Amount {
    pub const ZERO: Amount = Amount(0);

    pub fn saturating_add(self, o: Amount) -> Amount {
        Amount(self.0.saturating_add(o.0))
    }
    pub fn saturating_sub(self, o: Amount) -> Amount {
        Amount(self.0.saturating_sub(o.0))
    }
    /// Render with `decimals` fractional digits, trimming trailing zeros.
    pub fn display(self, decimals: u8) -> String {
        format_fixed(self.0, decimals)
    }
    pub fn parse(s: &str, decimals: u8) -> Result<Amount> {
        parse_fixed(s, decimals).map(Amount)
    }
}

impl Serialize for Amount {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.0.to_string())
    }
}
impl<'de> Deserialize<'de> for Amount {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        s.parse().map(Amount).map_err(serde::de::Error::custom)
    }
}
impl fmt::Display for Amount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

pub fn format_fixed(v: u128, decimals: u8) -> String {
    if decimals == 0 {
        return v.to_string();
    }
    let scale = 10u128.pow(decimals as u32);
    let frac = v % scale;
    if frac == 0 {
        return (v / scale).to_string();
    }
    let frac = format!("{frac:0width$}", width = decimals as usize);
    format!("{}.{}", v / scale, frac.trim_end_matches('0'))
}

pub fn parse_fixed(s: &str, decimals: u8) -> Result<u128> {
    let s = s.trim();
    let (int, frac) = s.split_once('.').unwrap_or((s, ""));
    if (int.is_empty() && frac.is_empty()) || !int.bytes().chain(frac.bytes()).all(|b| b.is_ascii_digit()) {
        bail!("not a non-negative decimal number: {s:?}");
    }
    if frac.len() > decimals as usize {
        bail!("{s} has more than {decimals} decimal places");
    }
    let scale = 10u128.pow(decimals as u32);
    let int: u128 = if int.is_empty() { 0 } else { int.parse()? };
    let frac: u128 = if decimals == 0 { 0 } else { format!("{frac:0<width$}", width = decimals as usize).parse()? };
    int.checked_mul(scale).and_then(|x| x.checked_add(frac)).ok_or_else(|| anyhow!("amount out of range"))
}

/// A currency on a particular network, e.g. `USDC` on `sepolia`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, PartialOrd, Ord)]
pub struct Asset {
    pub symbol: String,
    pub network: String,
    pub decimals: u8,
}

impl Asset {
    pub fn new(symbol: &str, network: &str, decimals: u8) -> Self {
        Self { symbol: symbol.to_ascii_uppercase(), network: network.to_ascii_lowercase(), decimals }
    }
    /// `SYMBOL@network`, the form used in configuration and on the command line.
    pub fn id(&self) -> String {
        format!("{}@{}", self.symbol, self.network)
    }
    /// `spec` is `SOL` (any network) or `SOL@devnet`.
    pub fn matches(&self, spec: &str) -> bool {
        match spec.split_once('@') {
            Some((s, n)) => self.symbol.eq_ignore_ascii_case(s) && self.network.eq_ignore_ascii_case(n),
            None => self.symbol.eq_ignore_ascii_case(spec),
        }
    }
    pub fn fmt_amount(&self, a: Amount) -> String {
        format!("{} {}", a.display(self.decimals), self.symbol)
    }
}

impl fmt::Display for Asset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.id())
    }
}

/// Fiat amounts and fiat-per-coin prices are held in millionths of one unit.
pub const FIAT_DECIMALS: u8 = 6;

/// What a host's price is written in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Denomination {
    /// Fiat reference currency (ISO code); converted at quote time.
    Fiat(String),
    /// Fixed price in this asset symbol; no conversion.
    Crypto(String),
}

impl Denomination {
    pub fn parse(s: &str) -> Denomination {
        let u = s.trim().to_ascii_uppercase();
        const FIAT: &[&str] = &["AUD", "USD", "EUR", "GBP", "NZD", "CAD", "JPY", "CHF", "SGD"];
        if FIAT.contains(&u.as_str()) {
            Denomination::Fiat(u)
        } else {
            Denomination::Crypto(u)
        }
    }
    pub fn code(&self) -> &str {
        match self {
            Denomination::Fiat(c) | Denomination::Crypto(c) => c,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_and_format_round_trip() {
        assert_eq!(parse_fixed("1.5", 8).unwrap(), 150_000_000);
        assert_eq!(parse_fixed(".000001", 6).unwrap(), 1);
        assert_eq!(format_fixed(150_000_000, 8), "1.5");
        assert_eq!(format_fixed(1, 18), "0.000000000000000001");
        assert!(parse_fixed("-1", 8).is_err());
        assert!(parse_fixed("1e3", 8).is_err());
        assert!(parse_fixed("0.000000001", 8).is_err());
        assert!(parse_fixed("", 8).is_err());
        let j = serde_json::to_string(&Amount(u128::MAX)).unwrap();
        assert_eq!(serde_json::from_str::<Amount>(&j).unwrap(), Amount(u128::MAX));
    }
}
