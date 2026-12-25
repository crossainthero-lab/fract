//! Terminal output. One accent colour (brand/cli.md), none when piped or when
//! `NO_COLOR` is set.

use anyhow::Result;
use std::io::{IsTerminal, Write};

fn colour() -> bool {
    std::env::var_os("NO_COLOR").is_none() && std::io::stdout().is_terminal()
}

/// A failure whose details are already in the output.
#[derive(Debug)]
pub struct Reported(pub String);

impl std::fmt::Display for Reported {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Reported {}

/// The single value worth drawing the eye to.
pub fn accent(s: &str) -> String {
    if colour() {
        format!("\x1b[38;5;166m{s}\x1b[0m")
    } else {
        s.to_string()
    }
}

/// The symbol: the owner's block, a block held back, and the rented fraction.
pub fn mark() -> String {
    let rent = accent("███");
    format!("█████ ███\n█████ ███\n█████\n█████ {rent}\n█████ {rent}")
}

/// Strip control characters from text another machine chose, so it cannot drive
/// the terminal.
pub fn clean(s: &str) -> String {
    s.chars().filter(|c| !c.is_control() || matches!(c, '\n' | '\t')).collect()
}

pub fn table(headers: &[&str], rows: &[Vec<String>]) {
    let cells: Vec<Vec<String>> =
        rows.iter().map(|r| r.iter().map(|c| clean(c).replace(['\n', '\t'], " ")).collect()).collect();
    let mut width: Vec<usize> = headers.iter().map(|h| h.chars().count()).collect();
    for r in &cells {
        for (i, c) in r.iter().enumerate() {
            width[i] = width[i].max(c.chars().count());
        }
    }
    let line = |items: &[String]| {
        let mut out = String::new();
        for (i, c) in items.iter().enumerate() {
            out.push_str(c);
            if i + 1 < items.len() {
                out.push_str(&" ".repeat(width[i] - c.chars().count() + 2));
            }
        }
        println!("{out}");
    };
    line(&headers.iter().map(|h| h.to_string()).collect::<Vec<_>>());
    for r in &cells {
        line(r);
    }
}

pub fn fields(rows: &[(&str, String)]) {
    let w = rows.iter().map(|r| r.0.len()).max().unwrap_or(0);
    for (k, v) in rows {
        println!("{k:w$}  {}", clean(v));
    }
}

pub fn print_json<T: serde::Serialize>(v: &T) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(v)?);
    Ok(())
}

pub fn interactive() -> bool {
    std::io::stdin().is_terminal() && std::io::stderr().is_terminal()
}

/// Ask on stderr, read a line from stdin. Empty input takes the default.
pub fn ask(question: &str, default: &str) -> Result<String> {
    if default.is_empty() {
        eprint!("{question}: ");
    } else {
        eprint!("{question} [{default}]: ");
    }
    std::io::stderr().flush()?;
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    let line = line.trim();
    Ok(if line.is_empty() { default.to_string() } else { line.to_string() })
}

pub fn confirm(question: &str) -> Result<bool> {
    Ok(matches!(ask(&format!("{question} (y/N)"), "")?.to_ascii_lowercase().as_str(), "y" | "yes"))
}

pub fn short(peer: &str) -> String {
    let n = peer.len();
    if n > 12 {
        format!("…{}", &peer[n - 8..])
    } else {
        peer.to_string()
    }
}
