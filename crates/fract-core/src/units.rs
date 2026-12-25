//! Human durations and sizes as typed on the command line.

use anyhow::{anyhow, bail, Result};

/// `90`, `90s`, `15m`, `6h`, `2d`, `1w`, or a sum such as `1h30m`.
pub fn parse_duration(s: &str) -> Result<u64> {
    let s = s.trim();
    if let Ok(v) = s.parse::<u64>() {
        return Ok(v);
    }
    let mut total = 0u64;
    let mut num = String::new();
    for c in s.chars() {
        if c.is_ascii_digit() {
            num.push(c);
            continue;
        }
        let mult = match c {
            's' => 1,
            'm' => 60,
            'h' => 3600,
            'd' => 86_400,
            'w' => 604_800,
            _ => bail!("unknown duration unit {c:?} in {s:?}"),
        };
        let n: u64 = num.parse().map_err(|_| anyhow!("bad duration {s:?}"))?;
        total = total.saturating_add(n.saturating_mul(mult));
        num.clear();
    }
    if !num.is_empty() || total == 0 && !s.starts_with('0') {
        bail!("bad duration {s:?}");
    }
    Ok(total)
}

pub fn format_duration(mut s: u64) -> String {
    if s == 0 {
        return "0s".into();
    }
    let mut out = String::new();
    for (u, n) in [("d", 86_400), ("h", 3600), ("m", 60), ("s", 1)] {
        if s >= n {
            out.push_str(&format!("{}{u}", s / n));
            s %= n;
        }
    }
    out
}

/// `24GB`, `512MB`, `1TB`; a bare number is MiB. Returns MiB.
pub fn parse_size_mb(s: &str) -> Result<u64> {
    let u = s.trim().to_ascii_uppercase();
    let (num, mult) = if let Some(n) = u.strip_suffix("TB") {
        (n, 1024 * 1024)
    } else if let Some(n) = u.strip_suffix("GB") {
        (n, 1024)
    } else if let Some(n) = u.strip_suffix("MB") {
        (n, 1)
    } else {
        (u.as_str(), 1)
    };
    let n: u64 = num.trim().parse().map_err(|_| anyhow!("bad size {s:?}"))?;
    n.checked_mul(mult).ok_or_else(|| anyhow!("size too large"))
}

pub fn format_mb(mb: u64) -> String {
    if mb >= 1024 {
        let tenths = (mb * 10 + 512) / 1024;
        if tenths.is_multiple_of(10) {
            format!("{} GB", tenths / 10)
        } else {
            format!("{}.{} GB", tenths / 10, tenths % 10)
        }
    } else {
        format!("{mb} MB")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn durations_and_sizes() {
        assert_eq!(parse_duration("6h").unwrap(), 21_600);
        assert_eq!(parse_duration("1h30m").unwrap(), 5400);
        assert_eq!(parse_duration("45").unwrap(), 45);
        assert!(parse_duration("6x").is_err());
        assert!(parse_duration("h").is_err());
        assert_eq!(parse_size_mb("24GB").unwrap(), 24_576);
        assert_eq!(format_duration(90_061), "1d1h1m1s");
    }
}
