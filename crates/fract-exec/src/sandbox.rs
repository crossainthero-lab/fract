//! Three isolation backends: bubblewrap namespaces, OCI containers and virtual
//! machines (see `vm`).
//!
//! All deny network by default, expose only the job's own files for writing and
//! cap memory, CPU and process count. The first two share the host kernel, so a
//! kernel vulnerability can escape either; see SECURITY.md.

use crate::vm;
use anyhow::{bail, ensure, Context, Result};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Backend {
    /// `cgroups` is true when a transient user scope can enforce limits.
    Bubblewrap { cgroups: bool },
    /// `docker` or `podman`.
    Oci { bin: String },
    /// A hardware virtual machine per job, using the guest built in `images`.
    Vm { images: PathBuf, jail: bool, cgroups: bool },
}

#[derive(Debug, Clone)]
pub struct SandboxSpec {
    /// Unique per job; names the scope or container.
    pub id: String,
    /// Host directory that appears as `/job`, the only writable persistent path.
    pub work: PathBuf,
    pub argv: Vec<String>,
    /// OCI image; ignored by bubblewrap.
    pub image: Option<String>,
    pub env: Vec<(String, String)>,
    pub gpu_indices: Vec<u32>,
    pub network: bool,
    pub mem_mb: u64,
    pub cpu_cores: u32,
    pub pids: u32,
    /// Extra read-only host paths (bubblewrap), e.g. an application installed in /opt.
    pub read_only: Vec<PathBuf>,
    /// Most the job may write.
    pub disk_mb: u64,
    /// Who the job belongs to, so leftovers can be found after a crash.
    pub owner: String,
    pub log: PathBuf,
    pub log_limit: u64,
}

pub(crate) fn works(program: &str, args: &[&str]) -> bool {
    std::process::Command::new(program)
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .stdin(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

const BWRAP_PROBE: &[&str] = &[
    "--unshare-all",
    "--unshare-user",
    "--ro-bind",
    "/usr",
    "/usr",
    "--symlink",
    "usr/bin",
    "/bin",
    "--symlink",
    "usr/lib",
    "/lib",
    "--symlink",
    "usr/lib64",
    "/lib64",
    "--proc",
    "/proc",
    "--dev",
    "/dev",
    "/usr/bin/true",
];

/// A transient user scope can be created, so limits can be enforced.
pub(crate) fn user_cgroups() -> bool {
    works("systemd-run", &["--user", "--scope", "--quiet", "-p", "MemoryMax=64M", "true"])
}

pub(crate) fn bubblewrap_works() -> bool {
    works("bwrap", BWRAP_PROBE)
}

impl Backend {
    /// `auto`, `bwrap`, `docker` or `podman`. Only returns a backend that has
    /// just demonstrated it works on this machine.
    pub fn detect(preference: &str) -> Result<Backend> {
        let bwrap = || bubblewrap_works().then(|| Backend::Bubblewrap { cgroups: user_cgroups() });
        let oci = |bin: &str| {
            works(bin, &["version", "--format", "{{.Server.Version}}"]).then(|| Backend::Oci { bin: bin.into() })
        };
        let found = match preference {
            "auto" | "" => bwrap().or_else(|| oci("podman")).or_else(|| oci("docker")),
            "bwrap" => bwrap(),
            "docker" => oci("docker"),
            "podman" => oci("podman"),
            other => bail!("unknown sandbox {other:?}: use auto, bwrap, docker or podman"),
        };
        found.context("no working sandbox (bubblewrap, podman or docker); refusing to run workloads")
    }

    pub fn name(&self) -> String {
        match self {
            Backend::Bubblewrap { cgroups: true } => "bubblewrap + cgroups".into(),
            Backend::Bubblewrap { cgroups: false } => "bubblewrap (no cgroup limits)".into(),
            Backend::Oci { bin } => bin.clone(),
            Backend::Vm { jail: true, .. } => "virtual machine (QEMU in bubblewrap)".into(),
            Backend::Vm { jail: false, .. } => "virtual machine (QEMU)".into(),
        }
    }

    /// Jobs run in images rather than with the programs installed on the host.
    pub fn uses_images(&self) -> bool {
        !matches!(self, Backend::Bubblewrap { .. })
    }

    pub fn has_image(&self, image: &str) -> bool {
        match self {
            Backend::Oci { bin } => works(bin, &["image", "inspect", image]),
            Backend::Vm { images, .. } => vm::has_image(images, image),
            Backend::Bubblewrap { .. } => false,
        }
    }

    pub async fn spawn(&self, spec: &SandboxSpec) -> Result<Running> {
        ensure!(!spec.argv.is_empty(), "empty command");
        ensure!(spec.work.is_absolute(), "work directory must be absolute");
        std::fs::create_dir_all(spec.work.join("home"))?;
        std::fs::create_dir_all(spec.work.join("out"))?;
        let mut keep: Option<OwnedFd> = None;
        let mut container = None;
        let mut disks = None;
        let mut marker = None;
        let mut cmd = match self {
            Backend::Bubblewrap { cgroups } => {
                ensure!(!spec.network, "network access is only available with a container sandbox");
                let fd = seccomp_fd()?;
                let mut cmd = bwrap_command(spec, *cgroups, fd.as_raw_fd());
                keep = Some(fd);
                minimal_environment(&mut cmd);
                limit_files(&mut cmd, spec.disk_mb);
                cmd
            }
            Backend::Oci { bin } => {
                let image = spec.image.as_deref().context("container sandbox needs an image")?;
                ensure!(!image.starts_with('-'), "invalid image name");
                let name = format!("fract-{}", spec.id);
                let profile = oci_seccomp(&spec.work)?;
                let cmd = oci_command(bin, &name, image, spec, Some(&profile));
                container = Some((bin.clone(), name));
                cmd
            }
            Backend::Vm { images, jail, cgroups } => {
                ensure!(!spec.network, "virtual machine jobs have no network");
                ensure!(spec.gpu_indices.is_empty(), "virtual machine jobs cannot use a GPU");
                let env: Vec<(String, String)> =
                    base_env(spec).into_iter().filter(|(k, _)| !k.starts_with("CUDA_")).collect();
                let v = vm::VmSpec {
                    images,
                    image: spec.image.as_deref().context("a virtual machine needs an image")?,
                    work: &spec.work,
                    argv: &spec.argv,
                    env: &env,
                    mem_mb: spec.mem_mb,
                    cpu_cores: spec.cpu_cores,
                    disk_mb: spec.disk_mb,
                };
                let d = vm::prepare(&v)?;
                let mut cmd = vm::command(&v, &d, &spec.id, *jail, *cgroups);
                minimal_environment(&mut cmd);
                disks = Some(d);
                marker = Some(vm::OUTPUT_MARKER);
                cmd
            }
        };
        cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).process_group(0).kill_on_drop(true);
        die_with_parent(&mut cmd);
        let mut child = cmd.spawn().context("cannot start the sandbox")?;
        drop(keep);

        let (tx, rx) = tokio::sync::mpsc::channel::<Vec<u8>>(64);
        if let Some(out) = child.stdout.take() {
            tokio::spawn(pump_after(out, tx.clone(), marker));
        }
        if let Some(err) = child.stderr.take() {
            tokio::spawn(pump(err, tx));
        }
        let writer = tokio::spawn(write_log(spec.log.clone(), spec.log_limit, rx));
        Ok(Running { child, container, disks, writer: Some(writer) })
    }
}

async fn pump<R: tokio::io::AsyncRead + Unpin>(mut r: R, tx: tokio::sync::mpsc::Sender<Vec<u8>>) {
    let mut buf = vec![0u8; 8192];
    while let Ok(n) = r.read(&mut buf).await {
        if n == 0 || tx.send(buf[..n].to_vec()).await.is_err() {
            break;
        }
    }
}

/// Like `pump`, but drop everything up to and including `marker`.
async fn pump_after<R: tokio::io::AsyncRead + Unpin>(
    mut r: R,
    tx: tokio::sync::mpsc::Sender<Vec<u8>>,
    marker: Option<&'static [u8]>,
) {
    let Some(marker) = marker else { return pump(r, tx).await };
    let mut seen: Vec<u8> = Vec::new();
    let mut buf = vec![0u8; 8192];
    while let Ok(n) = r.read(&mut buf).await {
        if n == 0 {
            // The job never started. The end of the console says why.
            let tail = seen.split_off(seen.len().saturating_sub(2048));
            let _ = tx.send(tail).await;
            return;
        }
        seen.extend_from_slice(&buf[..n]);
        if let Some(at) = seen.windows(marker.len()).position(|w| w == marker) {
            let rest = seen.split_off(at + marker.len());
            if !rest.is_empty() && tx.send(rest).await.is_err() {
                return;
            }
            return pump(r, tx).await;
        }
        // Boot output is small; keep only enough to match across reads.
        if seen.len() > 64 * 1024 {
            seen.drain(..seen.len() - marker.len());
        }
    }
}

/// The host's environment holds secrets such as the wallet passphrase, and
/// bubblewrap's own process (PID 1 inside the sandbox) would keep a copy that
/// the job could read. Pass on only what is needed to reach the user's systemd.
fn minimal_environment(cmd: &mut Command) {
    cmd.env_clear().env("PATH", std::env::var_os("PATH").unwrap_or_else(|| "/usr/bin:/bin".into()));
    for k in ["XDG_RUNTIME_DIR", "DBUS_SESSION_BUS_ADDRESS"] {
        if let Some(v) = std::env::var_os(k) {
            cmd.env(k, v);
        }
    }
}

/// No single file larger than the disk allowance, and no core dumps.
fn limit_files(cmd: &mut Command, disk_mb: u64) {
    let bytes = disk_mb.max(1).saturating_mul(1024 * 1024);
    // SAFETY: setrlimit is async-signal-safe and the closure allocates nothing.
    unsafe {
        cmd.pre_exec(move || {
            let size = libc::rlimit { rlim_cur: bytes, rlim_max: bytes };
            let none = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
            if libc::setrlimit(libc::RLIMIT_FSIZE, &size) != 0 || libc::setrlimit(libc::RLIMIT_CORE, &none) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

/// A host that is killed outright takes its sandboxes with it.
fn die_with_parent(cmd: &mut Command) {
    // SAFETY: prctl with these arguments only sets a flag on the child.
    unsafe {
        cmd.pre_exec(|| {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
            Ok(())
        });
    }
}

async fn write_log(path: PathBuf, limit: u64, mut rx: tokio::sync::mpsc::Receiver<Vec<u8>>) {
    let Ok(mut f) = tokio::fs::OpenOptions::new().create(true).append(true).mode(0o600).open(&path).await else {
        return;
    };
    let mut written = f.metadata().await.map(|m| m.len()).unwrap_or(0);
    // Keep draining after the limit so the workload never blocks on a full pipe.
    while let Some(chunk) = rx.recv().await {
        if written >= limit {
            continue;
        }
        let take = chunk.len().min((limit - written) as usize);
        if f.write_all(&chunk[..take]).await.is_ok() {
            written += take as u64;
            if written >= limit {
                let _ = f.write_all(b"\n[fract: log limit reached]\n").await;
            }
            let _ = f.flush().await;
        }
    }
}

/// Syscalls no batch workload needs and that widen the kernel attack surface.
fn denied_syscalls() -> Vec<i64> {
    vec![
        libc::SYS_mount,
        libc::SYS_umount2,
        libc::SYS_pivot_root,
        libc::SYS_ptrace,
        libc::SYS_kexec_load,
        libc::SYS_bpf,
        libc::SYS_perf_event_open,
        libc::SYS_keyctl,
        libc::SYS_add_key,
        libc::SYS_request_key,
        libc::SYS_init_module,
        libc::SYS_finit_module,
        libc::SYS_delete_module,
        libc::SYS_reboot,
        libc::SYS_swapon,
        libc::SYS_swapoff,
        libc::SYS_setns,
        libc::SYS_userfaultfd,
        libc::SYS_process_vm_readv,
        libc::SYS_process_vm_writev,
        libc::SYS_open_by_handle_at,
        libc::SYS_name_to_handle_at,
        libc::SYS_acct,
        libc::SYS_quotactl,
        libc::SYS_syslog,
        libc::SYS_clock_settime,
        libc::SYS_settimeofday,
        // Large, young kernel interfaces that batch work does not need.
        libc::SYS_io_uring_setup,
        libc::SYS_io_uring_enter,
        libc::SYS_io_uring_register,
        libc::SYS_fsopen,
        libc::SYS_fsconfig,
        libc::SYS_fsmount,
        libc::SYS_fspick,
        libc::SYS_move_mount,
        libc::SYS_open_tree,
        libc::SYS_mount_setattr,
        SYS_KEXEC_FILE_LOAD,
        libc::SYS_pidfd_getfd,
        libc::SYS_kcmp,
    ]
}

/// Socket families that are either not confined by the network namespace
/// (vsock reaches a hypervisor or other VMs) or only widen the kernel surface.
const DENIED_FAMILIES: &[i32] = &[
    libc::AF_VSOCK,
    libc::AF_ALG,
    libc::AF_PACKET,
    libc::AF_BLUETOOTH,
    libc::AF_CAN,
    libc::AF_TIPC,
    libc::AF_RDS,
    41, // AF_KCM
    libc::AF_XDP,
];

// The libc crate has no constant for this one on every target we build.
#[cfg(target_arch = "x86_64")]
const SYS_KEXEC_FILE_LOAD: libc::c_long = 320;
#[cfg(not(target_arch = "x86_64"))]
const SYS_KEXEC_FILE_LOAD: libc::c_long = 294;

/// The filter as a memory file bwrap can read through an inherited descriptor.
fn seccomp_fd() -> Result<OwnedFd> {
    use seccompiler::{BpfProgram, SeccompAction, SeccompFilter, TargetArch};
    use seccompiler::{SeccompCmpArgLen, SeccompCmpOp, SeccompCondition, SeccompRule};
    let mut rules: std::collections::BTreeMap<i64, Vec<SeccompRule>> =
        denied_syscalls().into_iter().map(|s| (s, vec![])).collect();
    let families = DENIED_FAMILIES
        .iter()
        .map(|f| {
            let is = SeccompCondition::new(0, SeccompCmpArgLen::Dword, SeccompCmpOp::Eq, *f as u64)?;
            SeccompRule::new(vec![is])
        })
        .collect::<std::result::Result<Vec<_>, _>>()?;
    rules.insert(libc::SYS_socket, families);
    let filter = SeccompFilter::new(
        rules,
        SeccompAction::Allow,
        SeccompAction::Errno(libc::EPERM as u32),
        TargetArch::try_from(std::env::consts::ARCH)?,
    )?;
    let program: BpfProgram = filter.try_into()?;
    let mut bytes = Vec::with_capacity(program.len() * 8);
    for i in &program {
        bytes.extend_from_slice(&i.code.to_ne_bytes());
        bytes.push(i.jt);
        bytes.push(i.jf);
        bytes.extend_from_slice(&i.k.to_ne_bytes());
    }
    // SAFETY: valid name; flags 0 so the descriptor survives exec into bwrap.
    let fd = unsafe { libc::memfd_create(c"fract-seccomp".as_ptr(), 0) };
    ensure!(fd >= 0, "memfd_create failed: {}", std::io::Error::last_os_error());
    // SAFETY: `fd` was just returned by memfd_create and is owned by nobody else.
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    let mut f = std::fs::File::from(owned);
    std::io::Write::write_all(&mut f, &bytes)?;
    std::io::Seek::seek(&mut f, std::io::SeekFrom::Start(0))?;
    Ok(f.into())
}

fn bwrap_command(spec: &SandboxSpec, cgroups: bool, seccomp: i32) -> Command {
    let mut cmd = if cgroups {
        let mut c = Command::new("systemd-run");
        c.args(["--user", "--scope", "--quiet", "--collect"])
            .arg(format!("--unit=fract-job-{}", spec.id))
            .args(["-p", &format!("MemoryMax={}M", spec.mem_mb)])
            .args(["-p", "MemorySwapMax=0"])
            .args(["-p", &format!("CPUQuota={}%", spec.cpu_cores.max(1) * 100)])
            .args(["-p", &format!("TasksMax={}", spec.pids)])
            .args(["--", "bwrap"]);
        c
    } else {
        Command::new("bwrap")
    };
    cmd.args([
        "--unshare-all",
        "--unshare-user",
        "--disable-userns",
        "--die-with-parent",
        "--new-session",
        "--clearenv",
    ])
    .args(["--cap-drop", "ALL", "--seccomp", &seccomp.to_string()])
    .args(["--ro-bind", "/usr", "/usr"]);
    for (target, link) in [("usr/bin", "/bin"), ("usr/sbin", "/sbin"), ("usr/lib", "/lib"), ("usr/lib64", "/lib64")] {
        cmd.args(["--symlink", target, link]);
    }
    for p in ["/etc/ld.so.cache", "/etc/ld.so.conf", "/etc/ld.so.conf.d", "/etc/alternatives", "/etc/fonts"] {
        cmd.args(["--ro-bind-try", p, p]);
    }
    // /usr also holds other services' data and local configuration.
    for p in private_dirs_under_usr(&std::fs::read_to_string("/etc/passwd").unwrap_or_default()) {
        if p.is_dir() {
            cmd.arg("--tmpfs").arg(p);
        }
    }
    // Memory-backed, so also inside the cgroup's limit; capped for hosts without one.
    let half = (spec.mem_mb.max(64) * 1024 * 1024 / 2).to_string();
    cmd.args(["--proc", "/proc", "--dev", "/dev", "--size", &half, "--tmpfs", "/tmp"]);
    cmd.args(["--size", "16777216", "--tmpfs", "/run"]);
    for p in &spec.read_only {
        cmd.arg("--ro-bind").arg(p).arg(p);
    }
    if !spec.gpu_indices.is_empty() {
        // The driver needs /sys and the device nodes of the assigned GPUs only.
        cmd.args(["--ro-bind", "/sys", "/sys"]);
        let shared = ["nvidiactl", "nvidia-uvm", "nvidia-uvm-tools", "nvidia-modeset", "nvidia-caps"];
        for n in shared.iter().map(|s| s.to_string()).chain(spec.gpu_indices.iter().map(|i| format!("nvidia{i}"))) {
            let p = format!("/dev/{n}");
            cmd.args(["--dev-bind-try", &p, &p]);
        }
        // Without this, graphics work can end up on Mesa's software renderer.
        let egl = "/usr/share/glvnd/egl_vendor.d/10_nvidia.json";
        if std::path::Path::new(egl).is_file() {
            cmd.args(["--setenv", "__EGL_VENDOR_LIBRARY_FILENAMES", egl]);
        }
    }
    cmd.arg("--bind").arg(&spec.work).arg("/job");
    cmd.args(["--chdir", "/job"]);
    for (k, v) in base_env(spec) {
        cmd.args(["--setenv", &k, &v]);
    }
    cmd.args(["--remount-ro", "/"]);
    cmd.arg("--").args(&spec.argv);
    cmd
}

/// Directories inside /usr that are not part of the operating system: home
/// directories of service accounts (Ollama keeps its key and models in one) and
/// locally written configuration.
fn private_dirs_under_usr(passwd: &str) -> Vec<PathBuf> {
    const SYSTEM: [&str; 9] =
        ["/usr", "/usr/bin", "/usr/sbin", "/usr/lib", "/usr/lib64", "/usr/share", "/usr/local", "/usr/games", "/"];
    let mut dirs: Vec<PathBuf> = passwd
        .lines()
        .filter_map(|l| l.split(':').nth(5))
        .map(|h| h.trim_end_matches('/'))
        .filter(|h| h.starts_with("/usr/") && !SYSTEM.contains(h) && !h.split('/').any(|c| c == ".."))
        .map(PathBuf::from)
        .collect();
    dirs.extend(["/usr/local/etc", "/usr/local/src"].map(PathBuf::from));
    dirs.sort();
    dirs.dedup();
    dirs
}

fn base_env(spec: &SandboxSpec) -> Vec<(String, String)> {
    let gpus = spec.gpu_indices.iter().map(u32::to_string).collect::<Vec<_>>().join(",");
    let mut env = vec![
        ("PATH".into(), "/usr/local/bin:/usr/bin:/bin".into()),
        ("HOME".into(), "/job/home".into()),
        ("LANG".into(), "C.UTF-8".into()),
        ("FRACT_OUTPUT_DIR".into(), "/job/out".into()),
        // Order devices as nvidia-smi does, and hide GPUs that were not rented.
        ("CUDA_DEVICE_ORDER".into(), "PCI_BUS_ID".into()),
        ("CUDA_VISIBLE_DEVICES".into(), gpus),
    ];
    env.extend(spec.env.clone());
    env
}

/// The containers-common seccomp profile: the system's copy, which follows the
/// installed kernel and libc, or else the one built in.
fn base_seccomp_profile() -> String {
    ["/etc/containers/seccomp.json", "/usr/share/containers/seccomp.json"]
        .iter()
        .find_map(|p| std::fs::read_to_string(p).ok())
        .unwrap_or_else(|| include_str!("../seccomp/containers-common.json").to_string())
}

/// Tighten that profile. The engines' own defaults leave AF_VSOCK (which
/// reaches the hypervisor whatever the network namespace) and AF_ALG open, and
/// let a container create further user namespaces.
fn harden_seccomp(base: &str) -> Result<String> {
    use serde_json::{json, Value};
    const DENY: [&str; 24] = [
        "unshare",
        "setns",
        "mount",
        "umount",
        "umount2",
        "pivot_root",
        "fsopen",
        "fsconfig",
        "fsmount",
        "fspick",
        "move_mount",
        "open_tree",
        "mount_setattr",
        "io_uring_setup",
        "io_uring_enter",
        "io_uring_register",
        "userfaultfd",
        "perf_event_open",
        "bpf",
        "keyctl",
        "add_key",
        "request_key",
        "pidfd_getfd",
        "kcmp",
    ];
    let mut profile: Value = serde_json::from_str(base).context("unreadable seccomp profile")?;
    ensure!(profile["defaultAction"] == "SCMP_ACT_ERRNO", "the base seccomp profile does not deny by default");
    let rules = profile["syscalls"].as_array_mut().context("the seccomp profile has no rules")?;
    for rule in rules.iter_mut() {
        if rule["action"] != "SCMP_ACT_ALLOW" {
            continue;
        }
        if let Some(names) = rule["names"].as_array_mut() {
            names.retain(|n| {
                let n = n.as_str().unwrap_or("");
                !(DENY.contains(&n) || matches!(n, "socket" | "clone" | "clone3"))
            });
        }
    }
    rules.retain(|r| r["names"].as_array().is_none_or(|n| !n.is_empty()));
    let arg = |index: u32, value: u64, op: &str| json!({"index": index, "value": value, "valueTwo": 0, "op": op});
    let allow = |name: &str, args: Vec<Value>| json!({"names": [name], "action": "SCMP_ACT_ALLOW", "args": args});
    // Unix, IPv4 and IPv6 sockets, and netlink except for the audit log.
    for family in [libc::AF_UNIX, libc::AF_INET, libc::AF_INET6] {
        rules.push(allow("socket", vec![arg(0, family as u64, "SCMP_CMP_EQ")]));
    }
    rules.push(allow("socket", vec![arg(0, libc::AF_NETLINK as u64, "SCMP_CMP_EQ"), arg(2, 9, "SCMP_CMP_NE")]));
    // Threads and processes yes, new user namespaces no. clone3 hides its
    // flags from seccomp, so it is left to fail and libc falls back to clone.
    rules.push(allow(
        "clone",
        vec![json!({"index": 0, "value": libc::CLONE_NEWUSER as u64, "valueTwo": 0, "op": "SCMP_CMP_MASKED_EQ"})],
    ));
    rules.push(json!({"names": ["clone3"], "action": "SCMP_ACT_ERRNO", "errnoRet": libc::ENOSYS, "args": []}));
    Ok(profile.to_string())
}

/// Write the tightened profile next to the job, where the job cannot see it.
fn oci_seccomp(work: &Path) -> Result<PathBuf> {
    let path = work.parent().context("work directory has no parent")?.join("seccomp.json");
    std::fs::write(&path, harden_seccomp(&base_seccomp_profile())?)?;
    Ok(path)
}

/// A Docker daemon that does not run as root. It maps the host's account to the
/// container's root, and reaches GPUs through CDI.
fn rootless_docker(bin: &str) -> bool {
    static ROOTLESS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    bin == "docker" && *ROOTLESS.get_or_init(|| crate::security::rootless(bin))
}

fn oci_command(bin: &str, name: &str, image: &str, spec: &SandboxSpec, seccomp: Option<&Path>) -> Command {
    // SAFETY: getuid/getgid cannot fail.
    let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
    let mut c = Command::new(bin);
    c.args(["run", "--rm", "--name", name, "--pull", "never", "--cap-drop", "ALL"])
        .args(["--security-opt", "no-new-privileges", "--tmpfs", "/tmp:rw,nosuid,size=512m"])
        .args(["--network", if spec.network { "bridge" } else { "none" }])
        .args(["--memory", &format!("{}m", spec.mem_mb), "--memory-swap", &format!("{}m", spec.mem_mb)])
        .args(["--cpus", &spec.cpu_cores.max(1).to_string()])
        .args(["--pids-limit", &spec.pids.to_string()])
        .args(["--label", &format!("fract.owner={}", spec.owner)])
        .args(["--ulimit", &format!("fsize={}", spec.disk_mb.max(1).saturating_mul(1024 * 1024))])
        .args(["--ulimit", "core=0"]);
    let rootless = rootless_docker(bin);
    // Under rootless Docker, container root is the unprivileged host account
    // that owns the job's files; any other id could not write its results. It
    // still has no capabilities.
    c.args(["--user", &if rootless { "0:0".into() } else { format!("{uid}:{gid}") }]);
    if let Some(p) = seccomp {
        c.arg("--security-opt").arg(format!("seccomp={}", p.display()));
    }
    if bin == "podman" {
        c.arg("--userns=keep-id");
    }
    if spec.gpu_indices.is_empty() {
        c.arg("--read-only");
    } else {
        // NVIDIA's container hooks add driver links and rebuild the library
        // cache at start, so the root cannot be read-only. The job runs as an
        // ordinary user and cannot write root's files; cap the shared scratch.
        c.args(["--tmpfs", "/var/tmp:rw,nosuid,size=512m", "--tmpfs", "/run:rw,nosuid,size=64m"]);
        if bin == "podman" || rootless {
            for i in &spec.gpu_indices {
                c.args(["--device", &format!("nvidia.com/gpu={i}")]);
            }
        } else {
            let list = spec.gpu_indices.iter().map(u32::to_string).collect::<Vec<_>>().join(",");
            c.args(["--gpus", &format!("\"device={list}\"")]);
        }
    }
    let mut volume = spec.work.as_os_str().to_owned();
    volume.push(":/job:rw");
    c.arg("--volume").arg(volume).args(["--workdir", "/job"]);
    for (k, v) in base_env(spec) {
        if k != "PATH" && k != "CUDA_VISIBLE_DEVICES" && k != "CUDA_DEVICE_ORDER" {
            c.args(["--env", &format!("{k}={v}")]);
        }
    }
    // The image's entrypoint is replaced so the client's command is what runs.
    c.args(["--entrypoint", &spec.argv[0]]).arg(image).args(&spec.argv[1..]);
    c
}

/// A process and all its descendants, from /proc.
fn process_tree(root: u32) -> Vec<u32> {
    let mut parent_of = Vec::new();
    for e in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else { continue };
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else { continue };
        // Fields after the parenthesised command name: state, then ppid.
        if let Some(ppid) = stat.rsplit_once(')').and_then(|(_, r)| r.split_whitespace().nth(1)?.parse::<u32>().ok()) {
            parent_of.push((pid, ppid));
        }
    }
    let mut tree = vec![root];
    let mut i = 0;
    while i < tree.len() {
        let p = tree[i];
        tree.extend(parent_of.iter().filter(|(_, pp)| *pp == p).map(|(c, _)| *c));
        i += 1;
    }
    tree
}

impl Backend {
    /// Start a container with the given GPUs exactly as a job would be started,
    /// so a broken passthrough is found before anyone is charged for it.
    pub async fn check_container_gpu(&self, image: &str, gpus: Vec<u32>, scratch: &std::path::Path) -> Result<()> {
        let Backend::Oci { bin } = self else { return Ok(()) };
        std::fs::create_dir_all(scratch)?;
        let spec = SandboxSpec {
            id: "gpu-check".into(),
            work: scratch.to_path_buf(),
            argv: vec!["true".into()],
            image: Some(image.to_string()),
            env: vec![],
            gpu_indices: gpus,
            network: false,
            mem_mb: 512,
            cpu_cores: 1,
            pids: 64,
            read_only: vec![],
            log: scratch.join("log"),
            log_limit: 4096,
            disk_mb: 64,
            owner: "gpu-check".into(),
        };
        let name = format!("fract-gpu-check-{}", std::process::id());
        let mut command = oci_command(bin, &name, image, &spec, None);
        command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped()).kill_on_drop(true);
        let out = tokio::time::timeout(std::time::Duration::from_secs(60), command.output()).await;
        let _ = std::fs::remove_dir_all(scratch);
        let out = out.context("the test container did not start in time")??;
        let error = String::from_utf8_lossy(&out.stderr);
        anyhow::ensure!(out.status.success(), "{}", error.lines().next().unwrap_or("the test container failed"));
        Ok(())
    }
}

/// How a job ended.
#[derive(Debug, Clone)]
pub struct Exit {
    /// The command's exit status, or `None` if it was killed.
    pub code: Option<i32>,
    pub text: String,
}

impl Exit {
    pub fn success(&self) -> bool {
        self.code == Some(0)
    }
}

pub struct Running {
    child: Child,
    container: Option<(String, String)>,
    disks: Option<vm::Disks>,
    writer: Option<tokio::task::JoinHandle<()>>,
}
impl Running {
    fn signal(&self, sig: i32) {
        if let Some(pid) = self.child.id() {
            for p in process_tree(pid) {
                // SAFETY: plain kill(2) on a descendant of our own child.
                unsafe { libc::kill(p as i32, sig) };
            }
        }
    }

    async fn container_op(&self, op: &str) {
        if let Some((bin, name)) = &self.container {
            let _ = Command::new(bin).args([op, name]).stdout(Stdio::null()).stderr(Stdio::null()).status().await;
        }
    }

    /// Process ids belonging to this job as seen by the host (empty for containers).
    pub fn pids(&self) -> Vec<u32> {
        match (&self.container, self.child.id()) {
            (None, Some(pid)) => process_tree(pid),
            _ => Vec::new(),
        }
    }

    pub async fn pause(&self) {
        match self.container {
            Some(_) => self.container_op("pause").await,
            None => self.signal(libc::SIGSTOP),
        }
    }

    pub async fn resume(&self) {
        match self.container {
            Some(_) => self.container_op("unpause").await,
            None => self.signal(libc::SIGCONT),
        }
    }

    /// Stop everything the job started.
    pub async fn kill(&mut self) {
        self.container_op("kill").await;
        // Collect the tree before the parent dies and children are reparented.
        self.signal(libc::SIGKILL);
        let _ = self.child.kill().await;
        self.finish_log().await;
    }

    /// Has the job ended? An error means the sandbox itself failed.
    pub async fn try_wait(&mut self) -> Result<Option<Exit>> {
        let Some(status) = self.child.try_wait()? else { return Ok(None) };
        self.finish_log().await;
        let Some(disks) = self.disks.take() else {
            return Ok(Some(Exit { code: status.code(), text: status.to_string() }));
        };
        // A virtual machine reports the job's status on its output disk.
        ensure!(status.success(), "the virtual machine failed ({status})");
        Ok(Some(match tokio::task::spawn_blocking(move || vm::collect(&disks)).await?? {
            Ok(code) => Exit { code: Some(code), text: format!("exit status: {code}") },
            Err(why) => Exit { code: None, text: why },
        }))
    }

    async fn finish_log(&mut self) {
        if let Some(w) = self.writer.take() {
            let _ = tokio::time::timeout(std::time::Duration::from_secs(5), w).await;
        }
    }

    /// Resident memory of the whole tree, in MiB (0 for containers and virtual
    /// machines, whose limits are enforced from outside).
    pub fn rss_mb(&self) -> u64 {
        if self.container.is_some() || self.disks.is_some() {
            return 0;
        }
        let Some(pid) = self.child.id() else { return 0 };
        process_tree(pid)
            .iter()
            .filter_map(|p| std::fs::read_to_string(format!("/proc/{p}/status")).ok())
            .filter_map(|s| {
                s.lines().find_map(|l| l.strip_prefix("VmRSS:")?.split_whitespace().next()?.parse::<u64>().ok())
            })
            .sum::<u64>()
            / 1024
    }

    /// Bytes held by files the job has deleted but still keeps open: they use
    /// the disk without appearing in any directory.
    pub fn unlinked_bytes(&self, dir: &Path) -> u64 {
        use std::os::unix::fs::MetadataExt;
        if self.disks.is_some() {
            return 0;
        }
        let pids = match &self.container {
            // Readable for a rootless engine, whose processes are ours.
            Some((bin, name)) => std::process::Command::new(bin)
                .args(["inspect", "--format", "{{.State.Pid}}", name])
                .output()
                .ok()
                .and_then(|o| String::from_utf8_lossy(&o.stdout).trim().parse::<u32>().ok())
                .filter(|p| *p > 1)
                .map(process_tree)
                .unwrap_or_default(),
            None => self.pids(),
        };
        let Ok(device) = std::fs::metadata(dir).map(|m| m.dev()) else { return 0 };
        let mut seen = std::collections::BTreeMap::new();
        for pid in pids {
            for e in std::fs::read_dir(format!("/proc/{pid}/fd")).into_iter().flatten().flatten() {
                if let Ok(m) = std::fs::metadata(e.path()) {
                    if m.is_file() && m.nlink() == 0 && m.dev() == device {
                        seen.insert(m.ino(), m.blocks() * 512);
                    }
                }
            }
        }
        seen.values().sum()
    }
}

/// Most entries a job's directory may hold before it counts as over its limit.
const MAX_ENTRIES: usize = 200_000;

/// A directory the job made unreadable is still ours to open up again.
fn open_up(dir: &Path) {
    use std::os::unix::fs::PermissionsExt;
    if let Ok(m) = std::fs::symlink_metadata(dir) {
        if m.is_dir() && m.permissions().mode() & 0o700 != 0o700 {
            let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
        }
    }
}

/// Bytes used under `dir`, never following symlinks. A tree too large or too
/// deep to measure counts as infinitely large.
pub fn dir_size(dir: &Path) -> u64 {
    let mut stack = vec![dir.to_path_buf()];
    let (mut total, mut entries) = (0u64, 0usize);
    while let Some(d) = stack.pop() {
        open_up(&d);
        let read = match std::fs::read_dir(&d) {
            Ok(r) => r,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return u64::MAX,
        };
        for e in read.flatten() {
            entries += 1;
            if entries > MAX_ENTRIES {
                return u64::MAX;
            }
            match std::fs::symlink_metadata(e.path()) {
                Ok(m) if m.is_dir() => stack.push(e.path()),
                Ok(m) => total = total.saturating_add(m.len()),
                Err(_) => {}
            }
        }
    }
    total
}

/// Delete a job's files whatever it did to them: unreadable directories, or
/// trees nested deeper than a path or the open-file limit allows. Symlinks are
/// removed, never followed.
pub fn remove_tree(root: &Path) -> std::io::Result<()> {
    match std::fs::symlink_metadata(root) {
        Ok(m) if m.is_dir() => {}
        Ok(_) => return std::fs::remove_file(root),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    }
    let mut moved = 0u64;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.last().cloned() {
        open_up(&dir);
        let mut children = Vec::new();
        for e in std::fs::read_dir(&dir)? {
            let e = e?;
            if !e.file_type()?.is_dir() {
                std::fs::remove_file(e.path())?;
            } else {
                children.push(e.path());
            }
        }
        if children.is_empty() {
            std::fs::remove_dir(&dir)?;
            stack.pop();
            continue;
        }
        for child in children {
            // Lift each subdirectory to the top, so paths never grow long.
            open_up(&child);
            let flat = root.join(format!(".fract-rm-{moved}"));
            moved += 1;
            if dir == *root {
                stack.push(child);
            } else {
                std::fs::rename(&child, &flat)?;
                stack.insert(1, flat);
            }
        }
    }
    Ok(())
}

/// Remove containers and scopes a previous host process of `owner` left behind.
pub fn clean_up_leftovers(backend: &Backend, owner: &str, job_ids: &[String]) {
    if let Backend::Oci { bin } = backend {
        let filter = format!("label=fract.owner={owner}");
        let found = std::process::Command::new(bin).args(["ps", "-aq", "--filter", &filter]).output();
        for id in String::from_utf8_lossy(&found.map(|o| o.stdout).unwrap_or_default()).split_whitespace() {
            works(bin, &["rm", "--force", id]);
        }
    }
    for id in job_ids {
        if id.bytes().all(|b| b.is_ascii_hexdigit()) {
            works("systemctl", &["--user", "stop", &format!("fract-job-{id}.scope")]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_container_profile_loses_what_jobs_must_not_call() {
        let base = r#"{"defaultAction":"SCMP_ACT_ERRNO","syscalls":[
            {"names":["read","socket","clone","unshare"],"action":"SCMP_ACT_ALLOW"},
            {"names":["mount"],"action":"SCMP_ACT_ALLOW"}]}"#;
        let p: serde_json::Value = serde_json::from_str(&harden_seccomp(base).unwrap()).unwrap();
        let rules = p["syscalls"].as_array().unwrap();
        assert_eq!(rules[0]["names"], serde_json::json!(["read"]));
        let unconditional = |name: &str| {
            rules.iter().any(|r| {
                r["action"] == "SCMP_ACT_ALLOW"
                    && r["names"].as_array().unwrap().iter().any(|n| n == name)
                    && r["args"].as_array().is_none_or(|a| a.is_empty())
            })
        };
        assert!(!["socket", "clone", "clone3", "unshare", "mount"].iter().any(|n| unconditional(n)));
        assert!(harden_seccomp(r#"{"defaultAction":"SCMP_ACT_ALLOW","syscalls":[]}"#).is_err());
    }

    #[test]
    fn service_homes_in_usr_are_hidden_but_system_directories_are_not() {
        let passwd = "daemon:x:1:1::/usr/sbin:/bin/false\nollama:x:9:9::/usr/share/ollama:/bin/false\n\
                      me:x:1000:1000::/home/me:/bin/sh\nodd:x:2:2::/usr/share/../..:/bin/false\n";
        let hidden = private_dirs_under_usr(passwd);
        let expected = ["/usr/local/etc", "/usr/local/src", "/usr/share/ollama"].map(PathBuf::from);
        assert_eq!(hidden, expected);
    }

    #[test]
    fn hostile_directory_trees_are_measured_and_removed() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("fract-tree-{}", std::process::id()));
        let hidden = root.join("hidden");
        std::fs::create_dir_all(&hidden).unwrap();
        std::fs::write(hidden.join("big"), vec![1u8; 4096]).unwrap();
        std::fs::set_permissions(&hidden, std::fs::Permissions::from_mode(0o000)).unwrap();
        assert!(dir_size(&root) >= 4096, "an unreadable directory must still count");

        // Far deeper than a single path or the descriptor limit would allow.
        let start = std::env::current_dir().unwrap();
        let outside = root.with_extension("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("keep"), "keep").unwrap();
        let mut deep = root.join("deep");
        for _ in 0..40 {
            deep.push("d");
        }
        std::fs::create_dir_all(&deep).unwrap();
        std::os::unix::fs::symlink(&outside, deep.join("link")).unwrap();
        std::fs::set_permissions(&hidden, std::fs::Permissions::from_mode(0o000)).unwrap();
        remove_tree(&root).unwrap();
        assert!(!root.exists());
        assert!(outside.join("keep").exists(), "a symlink must not be followed");
        assert_eq!(std::env::current_dir().unwrap(), start);
        std::fs::remove_dir_all(outside).unwrap();
    }
}
