//! Two isolation backends: bubblewrap namespaces and OCI containers.
//!
//! Both deny network by default, expose only the job's own directory for
//! writing, drop all capabilities and cap memory, CPU and process count. Both
//! share the host kernel, so a kernel vulnerability can escape either; see
//! SECURITY.md.

use anyhow::{bail, ensure, Context, Result};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Backend {
    /// `cgroups` is true when a transient user scope can enforce limits.
    Bubblewrap { cgroups: bool },
    /// `docker` or `podman`.
    Oci { bin: String },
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
    pub log: PathBuf,
    pub log_limit: u64,
}

fn works(program: &str, args: &[&str]) -> bool {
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

impl Backend {
    /// `auto`, `bwrap`, `docker` or `podman`. Only returns a backend that has
    /// just demonstrated it works on this machine.
    pub fn detect(preference: &str) -> Result<Backend> {
        let bwrap = || {
            works("bwrap", BWRAP_PROBE).then(|| Backend::Bubblewrap {
                cgroups: works("systemd-run", &["--user", "--scope", "--quiet", "-p", "MemoryMax=64M", "true"]),
            })
        };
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
        }
    }

    pub fn has_image(&self, image: &str) -> bool {
        match self {
            Backend::Oci { bin } => works(bin, &["image", "inspect", image]),
            _ => false,
        }
    }

    pub async fn spawn(&self, spec: &SandboxSpec) -> Result<Running> {
        ensure!(!spec.argv.is_empty(), "empty command");
        ensure!(spec.work.is_absolute(), "work directory must be absolute");
        std::fs::create_dir_all(spec.work.join("home"))?;
        std::fs::create_dir_all(spec.work.join("out"))?;
        let mut keep: Option<OwnedFd> = None;
        let (mut cmd, container) = match self {
            Backend::Bubblewrap { cgroups } => {
                ensure!(!spec.network, "network access is only available with a container sandbox");
                let fd = seccomp_fd()?;
                let cmd = bwrap_command(spec, *cgroups, fd.as_raw_fd());
                keep = Some(fd);
                (cmd, None)
            }
            Backend::Oci { bin } => {
                let image = spec.image.as_deref().context("container sandbox needs an image")?;
                ensure!(!image.starts_with('-'), "invalid image name");
                let name = format!("fract-{}", spec.id);
                (oci_command(bin, &name, image, spec), Some((bin.clone(), name)))
            }
        };
        cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).process_group(0).kill_on_drop(true);
        let mut child = cmd.spawn().context("cannot start the sandbox")?;
        drop(keep);

        let (tx, rx) = tokio::sync::mpsc::channel::<Vec<u8>>(64);
        if let Some(out) = child.stdout.take() {
            tokio::spawn(pump(out, tx.clone()));
        }
        if let Some(err) = child.stderr.take() {
            tokio::spawn(pump(err, tx));
        }
        let writer = tokio::spawn(write_log(spec.log.clone(), spec.log_limit, rx));
        Ok(Running { child, container, writer: Some(writer) })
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
    ]
}

/// The filter as a memory file bwrap can read through an inherited descriptor.
fn seccomp_fd() -> Result<OwnedFd> {
    use seccompiler::{BpfProgram, SeccompAction, SeccompFilter, TargetArch};
    let rules = denied_syscalls().into_iter().map(|s| (s, vec![])).collect();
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
    cmd.args(["--proc", "/proc", "--dev", "/dev", "--tmpfs", "/tmp", "--tmpfs", "/run"]);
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
    cmd.arg("--").args(&spec.argv);
    cmd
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

fn oci_command(bin: &str, name: &str, image: &str, spec: &SandboxSpec) -> Command {
    // SAFETY: getuid/getgid cannot fail.
    let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
    let mut c = Command::new(bin);
    c.args(["run", "--rm", "--name", name, "--pull", "never", "--cap-drop", "ALL"])
        .args(["--security-opt", "no-new-privileges", "--tmpfs", "/tmp:rw,nosuid,size=512m"])
        .args(["--network", if spec.network { "bridge" } else { "none" }])
        .args(["--memory", &format!("{}m", spec.mem_mb), "--memory-swap", &format!("{}m", spec.mem_mb)])
        .args(["--cpus", &spec.cpu_cores.max(1).to_string()])
        .args(["--pids-limit", &spec.pids.to_string()])
        .args(["--user", &format!("{uid}:{gid}")]);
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
        if bin == "podman" {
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
        };
        let name = format!("fract-gpu-check-{}", std::process::id());
        let mut command = oci_command(bin, &name, image, &spec);
        command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped()).kill_on_drop(true);
        let out = tokio::time::timeout(std::time::Duration::from_secs(60), command.output()).await;
        let _ = std::fs::remove_dir_all(scratch);
        let out = out.context("the test container did not start in time")??;
        let error = String::from_utf8_lossy(&out.stderr);
        anyhow::ensure!(out.status.success(), "{}", error.lines().next().unwrap_or("the test container failed"));
        Ok(())
    }
}

pub struct Running {
    child: Child,
    container: Option<(String, String)>,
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

    pub async fn try_wait(&mut self) -> Result<Option<ExitStatus>> {
        let status = self.child.try_wait()?;
        if status.is_some() {
            self.finish_log().await;
        }
        Ok(status)
    }

    async fn finish_log(&mut self) {
        if let Some(w) = self.writer.take() {
            let _ = tokio::time::timeout(std::time::Duration::from_secs(5), w).await;
        }
    }

    /// Resident memory of the whole tree, in MiB (0 for containers, which the
    /// runtime limits itself).
    pub fn rss_mb(&self) -> u64 {
        if self.container.is_some() {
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
}

/// Bytes used under `dir`, never following symlinks.
pub fn dir_size(dir: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else { return 0 };
    entries
        .flatten()
        .map(|e| match std::fs::symlink_metadata(e.path()) {
            Ok(m) if m.is_dir() => dir_size(&e.path()),
            Ok(m) => m.len(),
            Err(_) => 0,
        })
        .sum()
}
