//! Jobs in their own hardware virtual machine: QEMU with KVM, a small guest
//! kernel, no network device and three disks.
//!
//! * `vda`: the root filesystem, made from a container image, read-only.
//! * `vdb`: the job's own disk, holding its inputs. Its size is the disk limit.
//! * `vdc`: where the guest writes the exit status and `/job/out` as a tar. The
//!   host never mounts a filesystem the job has written to; it only reads this
//!   stream, and takes nothing from it but plain files.
//!
//! QEMU itself runs inside bubblewrap where that works, so a flaw in a device
//! model lands in an empty namespace rather than in the owner's session.
//!
//! GPUs are not available to these jobs.

use anyhow::{ensure, Context, Result};
use fract_core::proto::safe_relative_path;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const KERNEL_SCRIPT: &str = include_str!("../guest/build-kernel.sh");
const GUEST_INIT: &str = include_str!("../guest/init.sh");
const BUILDER_IMAGE: &str = "docker.io/library/alpine:3.22";

/// The guest prints this once it has booted; earlier console output is noise.
pub const OUTPUT_MARKER: &[u8] = b"@@fract-job-output@@\n";
/// Extra memory QEMU itself needs beyond the guest's.
const QEMU_OVERHEAD_MB: u64 = 384;
const MAX_OUTPUT_ENTRIES: usize = 20_000;

/// Root image a host uses for Python and batch jobs unless told otherwise.
pub const DEFAULT_IMAGE: &str = "docker.io/library/python:3.13-alpine";

pub fn rootfs_path(dir: &Path, image: &str) -> PathBuf {
    dir.join("rootfs").join(format!("{}.sqfs", &fract_core::sha256_hex(image.as_bytes())[..16]))
}

/// The kernel, initramfs and at least the image are present.
pub fn has_image(dir: &Path, image: &str) -> bool {
    dir.join("vmlinuz").is_file() && dir.join("initrd").is_file() && rootfs_path(dir, image).is_file()
}

pub fn kvm_usable() -> bool {
    std::fs::OpenOptions::new().read(true).write(true).open("/dev/kvm").is_ok()
}

/// Software emulation is far slower and is not a security boundary. It exists so
/// the guest can be tested on machines without KVM.
pub fn emulation_allowed() -> bool {
    std::env::var_os("FRACT_VM_EMULATE").is_some()
}

fn qemu_program() -> String {
    format!("qemu-system-{}", std::env::consts::ARCH)
}

pub fn qemu_installed() -> bool {
    Command::new(qemu_program()).arg("--version").stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok()
}

fn run(cmd: &mut Command, what: &str) -> Result<()> {
    let out = cmd.output().with_context(|| format!("cannot run {what}"))?;
    let err = String::from_utf8_lossy(&out.stderr);
    ensure!(out.status.success(), "{what} failed: {}", err.lines().last().unwrap_or("no message"));
    Ok(())
}

/// Build the guest kernel and a root image for each of `images` with the
/// operator's container runtime. This is something the owner asks for, so
/// images may be pulled here; they never are on a client's behalf.
pub fn build(engine: &str, dir: &Path, images: &[String], progress: &dyn Fn(&str)) -> Result<()> {
    ensure!(!images.is_empty(), "no image to build");
    std::fs::create_dir_all(dir.join("rootfs"))?;
    let dir = std::fs::canonicalize(dir)?;
    let init = dir.join("guest-init.sh");
    std::fs::write(&init, GUEST_INIT)?;

    // A local tag can point at another architecture's image, and a guest built
    // from it cannot boot here.
    let arch = if cfg!(target_arch = "aarch64") { "arm64" } else { "amd64" };
    let platform = format!("--platform=linux/{arch}");

    progress("guest kernel and initramfs");
    let mut child = Command::new(engine)
        .args(["run", &platform, "--rm", "-i", "--volume"])
        .arg(format!("{}:/out", dir.display()))
        .arg("--volume")
        .arg(format!("{}:/guest-init.sh:ro", init.display()))
        .args([BUILDER_IMAGE, "sh", "-s"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("cannot run {engine}"))?;
    child.stdin.take().context("no stdin")?.write_all(KERNEL_SCRIPT.as_bytes())?;
    let out = child.wait_with_output()?;
    ensure!(
        out.status.success() && dir.join("vmlinuz").is_file(),
        "building the guest kernel failed: {}",
        String::from_utf8_lossy(&out.stderr).lines().last().unwrap_or("no message")
    );

    for image in images {
        ensure!(!image.starts_with('-'), "invalid image name {image:?}");
        progress(&format!("root image from {image}"));
        let present = Command::new(engine)
            .args(["image", "inspect", "--format", "{{.Architecture}}", image])
            .stderr(Stdio::null())
            .output()
            .is_ok_and(|o| o.status.success() && String::from_utf8_lossy(&o.stdout).trim() == arch);
        if !present {
            run(Command::new(engine).args(["pull", &platform, "--quiet", image]), "pulling the image")?;
        }
        let out = Command::new(engine).args(["create", &platform, image, "true"]).output()?;
        ensure!(out.status.success(), "cannot create a container from {image}");
        let cid = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let target = rootfs_path(&dir, image);
        let partial = target.with_extension("partial");
        let _ = std::fs::remove_file(&partial);
        let result = (|| -> Result<()> {
            let mut export = Command::new(engine).args(["export", &cid]).stdout(Stdio::piped()).spawn()?;
            let tar = export.stdout.take().context("no export stream")?;
            let name = partial.file_name().context("no file name")?.to_string_lossy().into_owned();
            let script = format!(
                "apk add --no-cache squashfs-tools >/dev/null && sqfstar -quiet -no-progress /out/{name} && chmod 644 /out/{name}"
            );
            let packed = Command::new(engine)
                .args(["run", &platform, "--rm", "-i", "--volume"])
                .arg(format!("{}:/out", dir.join("rootfs").display()))
                .args([BUILDER_IMAGE, "sh", "-c", &script])
                .stdin(Stdio::from(tar))
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .output()?;
            ensure!(export.wait()?.success(), "exporting {image} failed");
            ensure!(
                packed.status.success() && partial.is_file(),
                "packing {image} failed: {}",
                String::from_utf8_lossy(&packed.stderr).lines().last().unwrap_or("no message")
            );
            Ok(())
        })();
        let _ = Command::new(engine).args(["rm", &cid]).stdout(Stdio::null()).stderr(Stdio::null()).status();
        result?;
        std::fs::rename(&partial, &target)?;
    }
    Ok(())
}

fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// The script the guest runs as the job's user.
pub(crate) fn run_script(argv: &[String], env: &[(String, String)]) -> Result<String> {
    ensure!(argv.iter().all(|a| !a.contains('\0')), "arguments may not contain NUL bytes");
    let mut s = String::from("#!/fract/busybox sh\nexec /fract/busybox env -i");
    for (k, v) in env {
        ensure!(
            !k.is_empty() && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'),
            "invalid environment name {k:?}"
        );
        s.push(' ');
        s.push_str(&shell_quote(&format!("{k}={v}")));
    }
    s.push_str(" /fract/busybox sh -c 'cd /job && exec \"$@\"' fract");
    for a in argv {
        s.push(' ');
        s.push_str(&shell_quote(a));
    }
    s.push('\n');
    Ok(s)
}

/// A one-file `newc` cpio archive, appended to the initramfs to carry the script.
fn cpio_of(name: &str, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let entry = |out: &mut Vec<u8>, ino: u32, mode: u32, name: &str, data: &[u8]| {
        let header = [ino, mode, 0, 0, 1, 0, data.len() as u32, 0, 0, 0, 0, name.len() as u32 + 1, 0];
        out.extend_from_slice(b"070701");
        for field in header {
            out.extend_from_slice(format!("{field:08x}").as_bytes());
        }
        out.extend_from_slice(name.as_bytes());
        out.push(0);
        out.resize(out.len().next_multiple_of(4), 0);
        out.extend_from_slice(data);
        out.resize(out.len().next_multiple_of(4), 0);
    };
    entry(&mut out, 1, 0o100_644, name, data);
    entry(&mut out, 0, 0, "TRAILER!!!", &[]);
    out
}

/// What one VM run needs.
pub struct VmSpec<'a> {
    pub images: &'a Path,
    pub image: &'a str,
    /// The job directory holding inputs, `home` and `out`.
    pub work: &'a Path,
    pub argv: &'a [String],
    pub env: &'a [(String, String)],
    pub mem_mb: u64,
    pub cpu_cores: u32,
    pub disk_mb: u64,
}

/// Files that belong to one VM and are deleted with it.
#[derive(Debug)]
pub struct Disks {
    pub dir: PathBuf,
    pub work: PathBuf,
    pub output_limit: u64,
}

impl Disks {
    fn output(&self) -> PathBuf {
        self.dir.join("output.img")
    }
}

impl Drop for Disks {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Make the job's disks and initramfs.
pub fn prepare(spec: &VmSpec<'_>) -> Result<Disks> {
    ensure!(has_image(spec.images, spec.image), "no VM image has been built for {:?}", spec.image);
    let parent = spec.work.parent().context("job directory has no parent")?;
    let dir = parent.join("vm");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;
    let disks = Disks { dir, work: spec.work.to_path_buf(), output_limit: spec.disk_mb.saturating_mul(1024 * 1024) };

    // Sparse: only what is written takes space, and never more than the limit.
    let scratch = disks.dir.join("job.img");
    File::create(&scratch)?.set_len(spec.disk_mb.max(64) * 1024 * 1024)?;
    run(
        Command::new("mke2fs").args(["-q", "-t", "ext4", "-F", "-m", "0", "-d"]).arg(spec.work).arg(&scratch),
        "making the job disk (e2fsprogs)",
    )?;
    File::create(disks.output())?.set_len(disks.output_limit.saturating_add(32 * 1024 * 1024))?;

    let mut initrd = std::fs::read(spec.images.join("initrd"))?;
    initrd.resize(initrd.len().next_multiple_of(4), 0);
    initrd.extend(cpio_of("run.sh", run_script(spec.argv, spec.env)?.as_bytes()));
    std::fs::write(disks.dir.join("initrd"), initrd)?;
    Ok(disks)
}

/// QEMU's arguments, without the program name.
fn qemu_args(spec: &VmSpec<'_>, disks: &Disks, kvm: bool) -> Vec<String> {
    let mut a: Vec<String> = ["-nodefaults", "-no-user-config", "-nographic", "-no-reboot"].map(String::from).to_vec();
    let mut add = |items: &[&str]| a.extend(items.iter().map(|s| s.to_string()));
    let console = match std::env::consts::ARCH {
        "x86_64" => {
            add(&["-M", "microvm,pit=off,pic=off,rtc=on,isa-serial=on"]);
            "ttyS0"
        }
        _ => {
            add(&["-M", "virt,gic-version=max"]);
            "ttyAMA0"
        }
    };
    if kvm {
        add(&["-enable-kvm", "-cpu", "host"]);
    } else {
        add(&["-accel", "tcg", "-cpu", "max"]);
    }
    add(&["-m", &spec.mem_mb.max(192).to_string(), "-smp", &spec.cpu_cores.max(1).to_string()]);
    add(&["-kernel", &spec.images.join("vmlinuz").to_string_lossy()]);
    add(&["-initrd", &disks.dir.join("initrd").to_string_lossy()]);
    add(&["-append", &format!("console={console} quiet loglevel=0 panic=-1 rdinit=/init")]);
    // No network device exists in the guest at all.
    add(&["-nic", "none", "-serial", "stdio"]);
    add(&["-sandbox", "on,obsolete=deny,elevateprivileges=deny,spawn=deny,resourcecontrol=deny"]);
    let drives = [
        ("root", rootfs_path(spec.images, spec.image), ",readonly=on"),
        ("job", disks.dir.join("job.img"), ""),
        ("out", disks.output(), ""),
    ];
    for (id, path, extra) in drives {
        // Commas separate options, so one in a path has to be doubled.
        let file = path.to_string_lossy().replace(',', ",,");
        add(&["-drive", &format!("id={id},file={file},format=raw,if=none{extra}")]);
        add(&["-device", &format!("virtio-blk-device,drive={id},serial={id}")]);
    }
    a
}

/// The full command: cgroup limits around a jail around QEMU.
pub(crate) fn command(
    spec: &VmSpec<'_>,
    disks: &Disks,
    id: &str,
    jail: bool,
    cgroups: bool,
) -> tokio::process::Command {
    let kvm = kvm_usable();
    let mut argv: Vec<String> = Vec::new();
    if cgroups {
        argv.extend(["systemd-run", "--user", "--scope", "--quiet", "--collect"].map(String::from));
        argv.push(format!("--unit=fract-job-{id}"));
        for p in [
            format!("MemoryMax={}M", spec.mem_mb.max(192) + QEMU_OVERHEAD_MB),
            "MemorySwapMax=0".into(),
            format!("CPUQuota={}%", spec.cpu_cores.max(1) * 100),
            "TasksMax=256".into(),
        ] {
            argv.push("-p".into());
            argv.push(p);
        }
        argv.push("--".into());
    }
    if jail {
        argv.extend(
            ["bwrap", "--unshare-all", "--die-with-parent", "--new-session", "--clearenv", "--cap-drop", "ALL"]
                .map(String::from),
        );
        argv.extend(["--ro-bind", "/usr", "/usr", "--proc", "/proc", "--dev", "/dev"].map(String::from));
        for (target, link) in [("usr/bin", "/bin"), ("usr/lib", "/lib"), ("usr/lib64", "/lib64")] {
            argv.extend(["--symlink", target, link].map(String::from));
        }
        for p in ["/etc/ld.so.cache", "/etc/alternatives"] {
            argv.extend(["--ro-bind-try", p, p].map(String::from));
        }
        if kvm {
            argv.extend(["--dev-bind", "/dev/kvm", "/dev/kvm"].map(String::from));
        }
        for (flag, path) in [("--ro-bind", spec.images), ("--bind", disks.dir.as_path())] {
            let p = path.to_string_lossy().into_owned();
            argv.extend([flag.to_string(), p.clone(), p]);
        }
        argv.push("--".into());
    }
    argv.push(qemu_program());
    argv.extend(qemu_args(spec, disks, kvm));
    let mut cmd = tokio::process::Command::new(&argv[0]);
    cmd.args(&argv[1..]);
    cmd
}

/// Read the guest's report: its exit status, then unpack `out/` into the job
/// directory. Only regular files and directories with plain relative names are
/// accepted, and no more bytes than the job's disk allowance.
///
/// An error means the guest never ran the job, which is the host's fault. An
/// inner error is the job's own doing.
pub fn collect(disks: &Disks) -> Result<std::result::Result<i32, String>> {
    let mut f = File::open(disks.output())?;
    let mut header = [0u8; 64];
    f.read_exact(&mut header)?;
    let text = String::from_utf8_lossy(&header);
    let mut words = text.split(['\n', '\0']).next().unwrap_or("").split(' ');
    ensure!(words.next() == Some("FRACT1"), "the job VM ended without running the job");
    let status: i32 = words.next().context("no exit status")?.parse()?;
    let packed: i32 = words.next().context("no archive status")?.parse()?;
    if packed != 0 {
        return Ok(Err("the job's results do not fit in its disk allowance".into()));
    }
    f.seek(SeekFrom::Start(4096))?;
    Ok(match unpack(&mut f, &disks.work, disks.output_limit) {
        Ok(()) => Ok(status),
        Err(e) => Err(format!("the results could not be read: {e:#}")),
    })
}

fn tar_number(field: &[u8]) -> Result<u64> {
    // GNU's base-256 form for large values.
    if field.first().is_some_and(|b| b & 0x80 != 0) {
        return Ok(field.iter().skip(1).fold(u64::from(field[0] & 0x7f), |a, b| a.saturating_mul(256) + u64::from(*b)));
    }
    let s = std::str::from_utf8(field)?.trim_matches(['\0', ' ']);
    if s.is_empty() {
        return Ok(0);
    }
    Ok(u64::from_str_radix(s, 8)?)
}

fn tar_text(field: &[u8]) -> String {
    let end = field.iter().position(|b| *b == 0).unwrap_or(field.len());
    String::from_utf8_lossy(&field[..end]).into_owned()
}

/// A deliberately small tar reader: everything that is not a file or directory
/// under `out/` is skipped.
fn unpack(r: &mut impl Read, work: &Path, limit: u64) -> Result<()> {
    let mut total = 0u64;
    let mut entries = 0usize;
    let mut long_name: Option<String> = None;
    let mut block = [0u8; 512];
    loop {
        r.read_exact(&mut block)?;
        if block.iter().all(|b| *b == 0) {
            return Ok(());
        }
        entries += 1;
        ensure!(entries <= MAX_OUTPUT_ENTRIES * 2, "the job produced too many files");
        let size = tar_number(&block[124..136])?;
        ensure!(size <= limit.saturating_add(65536), "the job's results exceed its disk allowance");
        let padded = size.next_multiple_of(512);
        let kind = block[156];
        if kind == b'L' {
            ensure!(size <= 4096, "a result has an implausibly long name");
            let mut data = vec![0u8; padded as usize];
            r.read_exact(&mut data)?;
            long_name = Some(tar_text(&data[..size as usize]));
            continue;
        }
        let name = long_name.take().unwrap_or_else(|| {
            let (prefix, name) = (tar_text(&block[345..500]), tar_text(&block[0..100]));
            if prefix.is_empty() || &block[257..262] != b"ustar" {
                name
            } else {
                format!("{prefix}/{name}")
            }
        });
        let name = name.trim_end_matches('/');
        let wanted = name.strip_prefix("out/").and_then(|_| safe_relative_path(name));
        let mut data = r.take(padded);
        match (kind, wanted) {
            (b'0' | 0, Some(rel)) => {
                total = total.saturating_add(size);
                ensure!(total <= limit, "the job's results exceed its disk allowance");
                let dest = work.join(rel);
                if let Some(parent) = dest.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                let mut file = std::fs::OpenOptions::new().write(true).create_new(true).open(&dest)?;
                ensure!(std::io::copy(&mut (&mut data).take(size), &mut file)? == size, "truncated result");
            }
            (b'5', Some(rel)) => std::fs::create_dir_all(work.join(rel))?,
            _ => {}
        }
        std::io::copy(&mut data, &mut std::io::sink())?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(name: &str, kind: u8, size: usize) -> Vec<u8> {
        let mut h = vec![0u8; 512];
        h[..name.len()].copy_from_slice(name.as_bytes());
        h[124..135].copy_from_slice(format!("{size:011o}").as_bytes());
        h[156] = kind;
        h
    }

    fn entry(name: &str, kind: u8, data: &[u8]) -> Vec<u8> {
        let mut e = header(name, kind, data.len());
        e.extend_from_slice(data);
        e.resize(e.len().next_multiple_of(512), 0);
        e
    }

    #[test]
    fn unpacking_takes_only_plain_files_under_out() {
        let dir = std::env::temp_dir().join(format!("fract-untar-{}", std::process::id()));
        let work = dir.join("work");
        std::fs::create_dir_all(work.join("out")).unwrap();
        let mut tar = Vec::new();
        tar.extend(entry("out/", b'5', b""));
        tar.extend(entry("out/good.txt", b'0', b"yes"));
        tar.extend(entry("out/../../escape", b'0', b"no"));
        tar.extend(entry("/abs", b'0', b"no"));
        tar.extend(entry("notout", b'0', b"no"));
        tar.extend(entry("out/link", b'2', b""));
        tar.extend(entry("out/dev", b'3', b""));
        tar.extend(vec![0u8; 1024]);
        unpack(&mut tar.as_slice(), &work, 1000).unwrap();
        let names: Vec<_> = std::fs::read_dir(work.join("out")).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(names, ["good.txt"]);
        assert!(!dir.join("escape").exists());
        assert!(!work.join("notout").exists());

        let mut big = entry("out/big", b'0', &[1u8; 2000]);
        big.extend(vec![0u8; 1024]);
        assert!(unpack(&mut big.as_slice(), &work, 1000).is_err());
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn script_quotes_arguments_and_rejects_bad_names() {
        let s = run_script(&["a b".into(), "it's; $(x)".into()], &[("K".into(), "v w".into())]).unwrap();
        assert!(s.ends_with("fract 'a b' 'it'\\''s; $(x)'\n"), "{s}");
        assert!(run_script(&["x".into()], &[("A;B".into(), "v".into())]).is_err());
    }

    #[test]
    fn cpio_is_aligned() {
        let c = cpio_of("run.sh", b"hello");
        assert_eq!(c.len() % 4, 0);
        assert!(c.starts_with(b"070701"));
    }
}
