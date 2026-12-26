//! Choosing a sandbox that meets a security profile, and refusing to run at all
//! when none does.

use crate::sandbox::{bubblewrap_works, user_cgroups, works, Backend};
use crate::vm;
use anyhow::{bail, Result};
use fract_core::proto::Security;
use std::path::Path;

/// One thing a profile needs, and whether this machine has it.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Check {
    pub name: String,
    pub ok: bool,
    pub detail: String,
}

fn check(name: &str, ok: bool, detail: impl Into<String>) -> Check {
    Check { name: name.into(), ok, detail: detail.into() }
}

/// The runtime confines containers with the user's own privileges, not root's.
pub fn rootless(bin: &str) -> bool {
    let (format, wanted) = match bin {
        "podman" => ("{{.Host.Security.Rootless}}", "true"),
        _ => ("{{json .SecurityOptions}}", "name=rootless"),
    };
    std::process::Command::new(bin)
        .args(["info", "--format", format])
        .output()
        .is_ok_and(|o| o.status.success() && String::from_utf8_lossy(&o.stdout).contains(wanted))
}

#[derive(Debug, Clone)]
pub struct Choice {
    /// The backend to use, if the profile can be met.
    pub backend: Option<Backend>,
    pub checks: Vec<Check>,
}

impl Choice {
    pub fn require(self) -> Result<Backend> {
        if let Some(b) = self.backend {
            return Ok(b);
        }
        let missing: Vec<String> =
            self.checks.iter().filter(|c| !c.ok).map(|c| format!("{}: {}", c.name, c.detail)).collect();
        bail!("the security requirements cannot be met, so no work will be accepted. {}", missing.join("; "))
    }
}

/// Which backend satisfies `profile`, honouring the owner's `preference`
/// (`auto`, `bwrap`, `docker`, `podman` or `vm`). `public` means strangers may
/// send work, which tightens what counts.
pub fn assess(profile: Security, preference: &str, public: bool, vm_dir: &Path, images: &[String]) -> Choice {
    let mut checks = Vec::new();
    match profile {
        Security::Trusted => {
            let found = if preference == "vm" {
                return assess(Security::Isolated, "vm", false, vm_dir, images);
            } else {
                Backend::detect(preference)
            };
            match found {
                Ok(b) => {
                    checks.push(check("sandbox", true, b.name()));
                    Choice { backend: Some(b), checks }
                }
                Err(e) => {
                    checks.push(check("sandbox", false, format!("{e:#}")));
                    Choice { backend: None, checks }
                }
            }
        }
        Security::Restricted => restricted(preference, public, vm_dir, images),
        Security::Isolated => isolated(public, vm_dir, images),
    }
}

fn restricted(preference: &str, public: bool, vm_dir: &Path, images: &[String]) -> Choice {
    if preference == "vm" {
        return isolated(public, vm_dir, images);
    }
    let mut checks = Vec::new();
    let cgroups = user_cgroups();
    let wants = |name: &str| matches!(preference, "auto" | "") || preference == name;
    if wants("bwrap") {
        let works = bubblewrap_works();
        checks.push(check(
            "bubblewrap",
            works,
            if works { "usable" } else { "not installed, or unprivileged user namespaces are blocked" },
        ));
        if works {
            checks.push(check(
                "resource limits",
                cgroups,
                if cgroups { "systemd user scopes" } else { "no systemd user scopes, so limits cannot be enforced" },
            ));
            if cgroups {
                return Choice { backend: Some(Backend::Bubblewrap { cgroups }), checks };
            }
        }
    }
    for bin in ["podman", "docker"] {
        if !wants(bin) {
            continue;
        }
        if !works(bin, &["version", "--format", "{{.Server.Version}}"]) {
            checks.push(check(bin, false, "not installed or not reachable"));
            continue;
        }
        let ok = rootless(bin);
        checks.push(check(
            bin,
            ok,
            if ok { "rootless" } else { "runs as root: a container escape would own the machine" },
        ));
        if ok {
            return Choice { backend: Some(Backend::Oci { bin: bin.into() }), checks };
        }
    }
    Choice { backend: None, checks }
}

fn isolated(public: bool, vm_dir: &Path, images: &[String]) -> Choice {
    let mut checks = Vec::new();
    let kvm = vm::kvm_usable();
    let emulate = !kvm && vm::emulation_allowed() && !public;
    checks.push(check(
        "hardware virtualisation",
        kvm || emulate,
        if kvm {
            "/dev/kvm"
        } else if emulate {
            "EMULATED, for testing only: this is not a security boundary"
        } else {
            "/dev/kvm is missing or not readable by you (add yourself to the kvm group)"
        },
    ));
    let qemu = vm::qemu_installed();
    checks.push(check("QEMU", qemu, if qemu { "installed" } else { "install qemu-system for this architecture" }));
    let mke2fs = works("mke2fs", &["-V"]);
    checks.push(check("mke2fs", mke2fs, if mke2fs { "installed" } else { "install e2fsprogs" }));
    let built = images.iter().any(|i| vm::has_image(vm_dir, i));
    checks.push(check(
        "guest images",
        built,
        if built { "built" } else { "not built: run `fract host security configure --profile isolated`" },
    ));
    let cgroups = user_cgroups();
    checks.push(check(
        "resource limits",
        cgroups,
        if cgroups { "systemd user scopes" } else { "no systemd user scopes, so limits cannot be enforced" },
    ));
    // Not required: the VM is the boundary. A jail around QEMU is a second one.
    let jail = bubblewrap_works();
    checks.push(Check {
        name: "jail around QEMU".into(),
        ok: true,
        detail: if jail { "bubblewrap".into() } else { "none: bubblewrap does not work here".into() },
    });
    let ok = (kvm || emulate) && qemu && mke2fs && built && cgroups;
    Choice { backend: ok.then(|| Backend::Vm { images: vm_dir.to_path_buf(), jail, cgroups }), checks }
}
