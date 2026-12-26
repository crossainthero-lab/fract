//! What this machine has: CPU, memory, disk and NVIDIA GPUs.

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::process::Command;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Gpu {
    pub index: u32,
    pub uuid: String,
    pub model: String,
    pub vram_mb: u64,
    /// GPU memory is the system's memory (Grace Blackwell and similar).
    pub unified: bool,
    pub utilisation_percent: Option<u32>,
    pub memory_used_mb: Option<u64>,
    pub temperature_c: Option<u32>,
    pub power_w: Option<f32>,
    pub power_limit_w: Option<f32>,
    /// Created by `FRACT_SIMULATE_GPUS` for testing; no hardware behind it.
    pub simulated: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Hardware {
    pub cpu_model: String,
    pub cpu_cores: u32,
    pub ram_mb: u64,
    pub ram_available_mb: u64,
    pub disk_free_mb: u64,
    pub arch: String,
    pub gpus: Vec<Gpu>,
}

fn meminfo(key: &str) -> u64 {
    std::fs::read_to_string("/proc/meminfo")
        .unwrap_or_default()
        .lines()
        .find_map(|l| l.strip_prefix(key)?.trim_start_matches(':').split_whitespace().next()?.parse::<u64>().ok())
        .map(|kb| kb / 1024)
        .unwrap_or(0)
}

/// The machine's memory right now.
#[derive(Debug, Clone, Copy)]
pub struct Memory {
    pub available_mb: u64,
    pub swap_total_mb: u64,
    pub swap_free_mb: u64,
}

impl Memory {
    pub fn swap_used_percent(&self) -> u64 {
        if self.swap_total_mb == 0 {
            return 0;
        }
        (self.swap_total_mb - self.swap_free_mb.min(self.swap_total_mb)) * 100 / self.swap_total_mb
    }
}

pub fn memory() -> Memory {
    Memory {
        available_mb: meminfo("MemAvailable"),
        swap_total_mb: meminfo("SwapTotal"),
        swap_free_mb: meminfo("SwapFree"),
    }
}

pub fn disk_free_mb(path: &Path) -> u64 {
    use std::os::unix::ffi::OsStrExt;
    let mut p = path;
    while !p.exists() {
        match p.parent() {
            Some(parent) => p = parent,
            None => return 0,
        }
    }
    let Ok(c) = std::ffi::CString::new(p.as_os_str().as_bytes()) else { return 0 };
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: `c` is a valid C string and `st` a valid out-pointer.
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
        return 0;
    }
    (st.f_bavail as u128 * st.f_frsize as u128 / (1024 * 1024)) as u64
}

const QUERY: &str = "index,uuid,name,memory.total,memory.used,utilization.gpu,temperature.gpu,power.draw,power.limit";

/// Parse `nvidia-smi --format=csv,noheader,nounits`. Unsupported values read as
/// `[N/A]`; on unified-memory parts that includes memory, so system RAM is used.
pub fn parse_nvidia_smi(csv: &str, system_ram_mb: u64) -> Vec<Gpu> {
    csv.lines()
        .filter_map(|line| {
            let f: Vec<&str> = line.split(',').map(str::trim).collect();
            if f.len() < 9 {
                return None;
            }
            let total: Option<u64> = f[3].parse().ok();
            Some(Gpu {
                index: f[0].parse().ok()?,
                uuid: f[1].into(),
                model: f[2].into(),
                vram_mb: total.unwrap_or(system_ram_mb),
                unified: total.is_none(),
                memory_used_mb: f[4].parse().ok(),
                utilisation_percent: f[5].parse().ok(),
                temperature_c: f[6].parse().ok(),
                power_w: f[7].parse().ok(),
                power_limit_w: f[8].parse().ok(),
                simulated: false,
            })
        })
        .collect()
}

/// `RTX 5090:32768x4` or a comma-separated list of such entries.
fn simulated(spec: &str) -> Vec<Gpu> {
    let mut out = Vec::new();
    for part in spec.split(',') {
        let (part, count) = part.rsplit_once('x').unwrap_or((part, "1"));
        let Some((model, mb)) = part.split_once(':') else { continue };
        let Ok(mb) = mb.trim().parse::<u64>() else { continue };
        for _ in 0..count.trim().parse::<u32>().unwrap_or(1) {
            let i = out.len() as u32;
            out.push(Gpu {
                index: i,
                uuid: format!("SIM-{i}"),
                model: format!("Simulated {}", model.trim()),
                vram_mb: mb,
                unified: false,
                utilisation_percent: Some(0),
                memory_used_mb: Some(0),
                temperature_c: Some(30),
                power_w: None,
                power_limit_w: None,
                simulated: true,
            });
        }
    }
    out
}

pub fn gpus() -> Vec<Gpu> {
    if let Ok(spec) = std::env::var("FRACT_SIMULATE_GPUS") {
        return simulated(&spec);
    }
    let out =
        Command::new("nvidia-smi").args([&format!("--query-gpu={QUERY}"), "--format=csv,noheader,nounits"]).output();
    match out {
        Ok(o) if o.status.success() => parse_nvidia_smi(&String::from_utf8_lossy(&o.stdout), meminfo("MemTotal")),
        _ => Vec::new(),
    }
}

/// Processes computing on a GPU: `(gpu uuid, pid, memory MiB)`.
pub fn compute_apps() -> Vec<(String, u32, u64)> {
    if std::env::var_os("FRACT_SIMULATE_GPUS").is_some() {
        return Vec::new();
    }
    let out = Command::new("nvidia-smi")
        .args(["--query-compute-apps=gpu_uuid,pid,used_memory", "--format=csv,noheader,nounits"])
        .output();
    let Ok(o) = out else { return Vec::new() };
    String::from_utf8_lossy(&o.stdout)
        .lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split(',').map(str::trim).collect();
            Some((f.first()?.to_string(), f.get(1)?.parse().ok()?, f.get(2)?.parse().unwrap_or(0)))
        })
        .collect()
}

/// Set a GPU power limit. The driver requires root, so this usually reports why
/// it could not; the host then relies on temperature suspension instead.
pub fn set_power_limit(index: u32, watts: u32) -> Result<()> {
    let o = Command::new("nvidia-smi").args(["-i", &index.to_string(), "-pl", &watts.to_string()]).output()?;
    if !o.status.success() {
        anyhow::bail!("{}", String::from_utf8_lossy(&o.stdout).trim());
    }
    Ok(())
}

pub fn discover(data_dir: &Path) -> Hardware {
    let cpuinfo = std::fs::read_to_string("/proc/cpuinfo").unwrap_or_default();
    let cpu_model = cpuinfo
        .lines()
        .find_map(|l| l.strip_prefix("model name")?.split_once(':').map(|x| x.1.trim().to_string()))
        .unwrap_or_else(|| std::env::consts::ARCH.to_string());
    Hardware {
        cpu_model,
        cpu_cores: std::thread::available_parallelism().map(|n| n.get() as u32).unwrap_or(1),
        ram_mb: meminfo("MemTotal"),
        ram_available_mb: meminfo("MemAvailable"),
        disk_free_mb: disk_free_mb(data_dir),
        arch: std::env::consts::ARCH.into(),
        gpus: gpus(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parses_discrete_and_unified_gpus() {
        let g = parse_nvidia_smi(
            "0, GPU-a, NVIDIA GeForce RTX 4060 Ti, 16380, 1123, 100, 54, 18.75, 165.00\n1, GPU-b, NVIDIA GB10, [N/A], [N/A], 0, 40, 10.29, [N/A]\n",
            124_000,
        );
        assert_eq!(g[0].vram_mb, 16380);
        assert!(!g[0].unified);
        assert!(g[1].unified);
        assert_eq!(g[1].vram_mb, 124_000);
        assert_eq!(g[1].power_limit_w, None);
    }
    #[test]
    fn simulated_gpus_are_labelled() {
        let g = simulated("RTX 5090:32768x4");
        assert_eq!(g.len(), 4);
        assert!(g.iter().all(|g| g.simulated && g.model.starts_with("Simulated")));
    }
}
