//! Turns a requested workload into the command to run inside the sandbox.

use anyhow::{bail, ensure, Context, Result};
use fract_core::proto::{safe_relative_path, FileMeta, Workload, WorkloadKind};
use std::path::{Path, PathBuf};

/// Images the operator designated for workloads that need one under a container
/// sandbox.
#[derive(Debug, Clone, Default)]
pub struct Images {
    pub blender: Option<String>,
    /// Blender binary to use outside containers, instead of the one on PATH.
    pub blender_program: Option<PathBuf>,
    pub python: Option<String>,
    pub batch: Option<String>,
    /// Images clients may name for `container` jobs.
    pub allowed: Vec<String>,
}

/// Exit status of a render that was sold a GPU and could not use it. Client
/// code cannot run inside a render, so only our setup script produces it.
pub const NO_GPU_EXIT: i32 = 88;

#[derive(Debug, Clone)]
pub struct Plan {
    pub argv: Vec<String>,
    pub image: Option<String>,
    pub read_only: Vec<PathBuf>,
}

fn on_path(program: &str) -> Option<PathBuf> {
    std::env::var_os("PATH")?
        .to_str()?
        .split(':')
        .map(|d| Path::new(d).join(program))
        .find(|p| p.is_file())
        .and_then(|p| std::fs::canonicalize(p).ok())
}

fn blender_program(images: &Images) -> Option<PathBuf> {
    match &images.blender_program {
        Some(p) => std::fs::canonicalize(p).ok().filter(|p| p.is_file()),
        None => on_path("blender"),
    }
}

/// Picks a Cycles GPU, or for the other engines checks which renderer drew the
/// frame. Either way a render never quietly falls back to the CPU.
const USE_GPU: &str = "
def fract_no_gpu(why):
 import os
 print('FRACT: refusing to render on the CPU:', why, flush=True)
 os._exit(88)
if s.render.engine=='CYCLES':
 p=bpy.context.preferences.addons['cycles'].preferences
 for t in ('OPTIX','CUDA'):
  try:
   p.compute_device_type=t; p.get_devices()
  except TypeError: continue
  d=[x for x in p.devices if x.type==t]
  if d:
   for x in p.devices: x.use = x.type==t
   s.cycles.device='GPU'; print('FRACT: rendering on',t,[x.name for x in d],flush=True); break
 else: fract_no_gpu('Cycles found no usable device')
else:
 def fract_check(*_):
  import gpu
  r=gpu.platform.renderer_get()
  if 'NVIDIA' not in gpu.platform.vendor_get(): fract_no_gpu('the renderer is '+r)
  print('FRACT: rendering on',r,flush=True)
 bpy.app.handlers.render_post.append(fract_check)
";

/// Workload kinds this machine can actually run with the given backend.
pub fn supported(backend: &crate::Backend, images: &Images) -> Vec<WorkloadKind> {
    let mut v = Vec::new();
    match backend {
        crate::Backend::Bubblewrap { .. } => {
            if blender_program(images).is_some() {
                v.push(WorkloadKind::Blender);
            }
            if on_path("python3").is_some_and(|p| p.starts_with("/usr")) {
                v.push(WorkloadKind::Python);
            }
            v.push(WorkloadKind::Batch);
        }
        crate::Backend::Oci { .. } | crate::Backend::Vm { .. } => {
            let have = |i: &Option<String>| i.as_deref().is_some_and(|i| backend.has_image(i));
            if have(&images.blender) {
                v.push(WorkloadKind::Blender);
            }
            if have(&images.python) {
                v.push(WorkloadKind::Python);
            }
            if have(&images.batch) {
                v.push(WorkloadKind::Batch);
            }
            if images.allowed.iter().any(|i| backend.has_image(i)) {
                v.push(WorkloadKind::Container);
            }
        }
    }
    v
}

fn input<'a>(path: &'a str, inputs: &[FileMeta]) -> Result<&'a str> {
    ensure!(safe_relative_path(path).is_some(), "unsafe path {path:?}");
    ensure!(inputs.iter().any(|f| f.path == path), "{path} was not among the uploaded files");
    Ok(path)
}

/// Settings applied by our own script. The .blend's embedded scripts stay disabled.
fn blender_setup(samples: Option<u32>, resolution_pct: Option<u32>, engine: Option<&str>, gpu: bool) -> Result<String> {
    let mut s = String::from("import bpy\ns=bpy.context.scene\n");
    if let Some(e) = engine {
        let e = match e.to_ascii_lowercase().as_str() {
            "cycles" => "CYCLES",
            "eevee" => "BLENDER_EEVEE",
            "workbench" => "BLENDER_WORKBENCH",
            _ => bail!("unknown render engine {e:?}"),
        };
        s.push_str(&format!("s.render.engine='{e}'\n"));
    }
    if let Some(p) = resolution_pct {
        ensure!((1..=400).contains(&p), "resolution must be 1 to 400 percent");
        s.push_str(&format!("s.render.resolution_percentage={p}\n"));
    }
    if let Some(n) = samples {
        ensure!(n >= 1, "samples must be positive");
        s.push_str(&format!("s.render.engine=='CYCLES' and setattr(s.cycles,'samples',{n})\n"));
    }
    if gpu {
        s.push_str(USE_GPU);
    }
    Ok(s)
}

pub fn plan(
    workload: &Workload,
    inputs: &[FileMeta],
    backend: &crate::Backend,
    images: &Images,
    gpu: bool,
) -> Result<Plan> {
    let oci = backend.uses_images();
    let mut read_only = Vec::new();
    let mut program = |name: &str, found: Option<PathBuf>| -> Result<String> {
        if oci {
            return Ok(name.to_string());
        }
        let p = found.with_context(|| format!("{name} is not installed on this host"))?;
        if !p.starts_with("/usr") {
            // An application unpacked elsewhere: expose its directory, read-only.
            let dir = p.parent().context("program has no directory")?;
            let holds_home = std::env::var_os("HOME").is_some_and(|h| std::path::Path::new(&h).starts_with(dir));
            ensure!(dir.components().count() > 2 && !holds_home, "refusing to expose {}", dir.display());
            read_only.push(dir.to_path_buf());
        }
        Ok(p.to_string_lossy().into_owned())
    };
    let image = |i: &Option<String>, what: &str| -> Result<Option<String>> {
        if oci {
            Ok(Some(i.clone().with_context(|| format!("this host has no image for {what} jobs"))?))
        } else {
            Ok(None)
        }
    };
    let (argv, image) = match workload {
        Workload::Blender { scene, frames, samples, resolution_pct, engine } => {
            let scene = input(scene, inputs)?;
            ensure!(scene.ends_with(".blend"), "scene must be a .blend file");
            ensure!(!frames.is_empty() && frames.len() <= 10_000, "give between 1 and 10000 frames");
            let list = frames.iter().map(u32::to_string).collect::<Vec<_>>().join(",");
            let argv = vec![
                program("blender", blender_program(images))?,
                "--background".into(),
                "--factory-startup".into(),
                "--disable-autoexec".into(),
                format!("/job/{scene}"),
                "--python-exit-code".into(),
                "1".into(),
                "--python-expr".into(),
                blender_setup(*samples, *resolution_pct, engine.as_deref(), gpu)?,
                "--render-output".into(),
                "/job/out/frame_####".into(),
                "--render-format".into(),
                "PNG".into(),
                "--render-frame".into(),
                list,
            ];
            (argv, image(&images.blender, "Blender")?)
        }
        Workload::Python { script, args } => {
            let script = input(script, inputs)?;
            let mut argv = vec![program("python3", on_path("python3"))?, "-u".into(), format!("/job/{script}")];
            argv.extend(args.clone());
            (argv, image(&images.python, "Python")?)
        }
        Workload::Batch { command } => {
            ensure!(!command.is_empty(), "empty command");
            (command.clone(), image(&images.batch, "batch")?)
        }
        Workload::Container { image: wanted, command } => {
            ensure!(oci, "this host has no container runtime");
            ensure!(!gpu || !matches!(backend, crate::Backend::Vm { .. }), "virtual machine jobs cannot use a GPU");
            ensure!(images.allowed.iter().any(|i| i == wanted), "this host does not allow image {wanted:?}");
            ensure!(!command.is_empty(), "give the command to run in the container");
            (command.clone(), Some(wanted.clone()))
        }
        Workload::Inference { .. } => bail!("inference jobs do not run in the sandbox"),
    };
    Ok(Plan { argv, image, read_only })
}

/// Result files in `work/out`. Symlinks are ignored, so a job cannot make the
/// host send back a file from outside its sandbox.
pub fn collect_outputs(work: &Path, max_bytes: u64) -> Result<Vec<(String, PathBuf, u64)>> {
    let root = work.join("out");
    ensure!(
        std::fs::symlink_metadata(&root).map(|m| m.is_dir()).unwrap_or(false),
        "the job replaced its output directory"
    );
    let mut found = Vec::new();
    let mut total = 0u64;
    let mut stack = vec![(root, String::new())];
    while let Some((dir, prefix)) = stack.pop() {
        for e in std::fs::read_dir(&dir)? {
            let e = e?;
            let Some(name) = e.file_name().to_str().map(str::to_string) else { continue };
            let rel = if prefix.is_empty() { name } else { format!("{prefix}/{name}") };
            if safe_relative_path(&rel).is_none() {
                continue;
            }
            let meta = std::fs::symlink_metadata(e.path())?;
            if meta.is_dir() {
                stack.push((e.path(), rel));
            } else if meta.is_file() {
                total = total.saturating_add(meta.len());
                ensure!(total <= max_bytes && found.len() < 20_000, "job output exceeds its disk allowance");
                found.push((rel, e.path(), meta.len()));
            }
        }
    }
    found.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta(p: &str) -> FileMeta {
        FileMeta { path: p.into(), size: 1, sha256: String::new() }
    }

    #[test]
    fn plans_reject_unlisted_and_traversing_inputs() {
        let b = crate::Backend::Bubblewrap { cgroups: false };
        let w = |s: &str| Workload::Python { script: s.into(), args: vec![] };
        assert!(plan(&w("../x.py"), &[meta("../x.py")], &b, &Images::default(), false).is_err());
        assert!(plan(&w("x.py"), &[], &b, &Images::default(), false).is_err());
    }

    #[test]
    fn container_images_must_be_allowed() {
        let b = crate::Backend::Oci { bin: "docker".into() };
        let images = Images { allowed: vec!["alpine:3".into()], ..Default::default() };
        let w = |i: &str| Workload::Container { image: i.into(), command: vec!["true".into()] };
        assert!(plan(&w("alpine:3"), &[], &b, &images, false).is_ok());
        assert!(plan(&w("evil:latest"), &[], &b, &images, false).is_err());
    }

    #[test]
    fn a_rented_gpu_is_required_not_preferred() {
        let gpu = blender_setup(None, None, Some("cycles"), true).unwrap();
        assert!(gpu.contains("fract_no_gpu('Cycles found no usable device')"), "{gpu}");
        assert!(gpu.contains(&format!("os._exit({NO_GPU_EXIT})")), "{gpu}");
        assert!(!blender_setup(None, None, None, false).unwrap().contains("fract_no_gpu"));
    }

    #[test]
    fn outputs_ignore_symlinks() {
        let dir = std::env::temp_dir().join(format!("fract-out-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("out/sub")).unwrap();
        std::fs::write(dir.join("out/sub/a.txt"), "a").unwrap();
        std::os::unix::fs::symlink("/etc/passwd", dir.join("out/leak")).unwrap();
        let got = collect_outputs(&dir, 1000).unwrap();
        assert_eq!(got.iter().map(|g| g.0.as_str()).collect::<Vec<_>>(), ["sub/a.txt"]);
        std::fs::remove_dir_all(dir.join("out")).unwrap();
        std::os::unix::fs::symlink("/etc", dir.join("out")).unwrap();
        assert!(collect_outputs(&dir, 1000).is_err());
        std::fs::remove_dir_all(dir).ok();
    }
}
