# GPU isolation options for FRACT

Research note, 2026-12-26. Every factual claim carries a source URL. Where no primary source was reached, the claim says "not verified".

## 1. Ways to give a GPU to a VM or partition it

| Option | What it does | Works on GeForce (e.g. RTX 4060 Ti)? | Needs datacenter/pro card? | Source |
|---|---|---|---|---|
| VFIO whole-GPU passthrough | Hands one whole GPU to one VM via vfio-pci | Mechanism is generic Linux VFIO. Whether NVIDIA's driver accepts a GeForce in a VM: not verified in this run | No | [Kata GPU Operator docs](https://nvidia.github.io/cloud-native-docs/review/pr-537/gpu-operator/latest/deploy-kata-containers.html) describe VFIO binding; host NVIDIA drivers must not be loaded |
| NVIDIA vGPU | Time-sliced virtual GPUs under a host vGPU manager | No. The supported list has no GeForce cards | Yes: RTX PRO / data-centre / pro cards, plus licence | [vGPU supported GPUs](https://docs.nvidia.com/vgpu/gpus-supported-by-vgpu.html) (no GeForce listed, per search snippet); licence terms: not verified |
| MIG | Hardware partitioning into isolated instances with dedicated memory | No | Yes. Listed: GB300, B300, GB200, B200, RTX PRO Blackwell (Server, Workstation, Max-Q), RTX PRO 5000/4500, Thor iGPU, H100, H200, H20, A100, A30. No GeForce, no DGX Spark/GB10 | [MIG supported GPUs](https://docs.nvidia.com/datacenter/tesla/mig-user-guide/supported-gpus.html) |
| SR-IOV | Virtual functions of a physical GPU | Not verified for GeForce | Documented on GB10/Grace Blackwell only through vGPU for Compute (C-series) | [vGPU host setup, Grace Blackwell](https://docs.nvidia.com/rack-scale-gpu-virtualization/grace-blackwell-vera-rubin/vgpu-host-setup.html) (search-snippet level; Q/B/A-series not supported there) |
| Kata Containers GPU | Kata VM with VFIO passthrough of GPUs | Not verified for GeForce | Documented for passthrough; NVIDIA docs list no GeForce | [Kata GPU Operator docs](https://nvidia.github.io/cloud-native-docs/review/pr-537/gpu-operator/latest/deploy-kata-containers.html) |
| Firecracker GPU | MicroVM with GPU | No known path | - | [Firecracker issue 849](https://github.com/firecracker-microvm/firecracker/issues/849) (older feature request; status may have changed) |
| QEMU virtio-gpu / Venus | Vulkan forwarded to host through virtio | Vulkan only. CUDA not supported in the sources read | - | [QEMU virtio-gpu docs](https://www.qemu.org/docs/master/system/devices/virtio/virtio-gpu.html), [Mesa Venus](https://docs.mesa3d.org/drivers/venus.html) |

**Plain-English summary**

- On GeForce cards, the only realistic route to a VM is whole-card VFIO passthrough. vGPU and MIG are datacenter/pro features.
- The test desktop (i9-11900F, no integrated graphics, one RTX 4060 Ti driving the display) would lose its display if the 4060 Ti were passed through. A second GPU or a headless machine is needed for passthrough tests.
- CUDA inside Venus or Firecracker is not available according to the sources read.

## 2. NVIDIA DGX Spark (GB10, ARM64, 128 GB unified memory)

| Question | Answer | Source |
|---|---|---|
| MIG | Not listed for DGX Spark/GB10. Thor iGPU (GB10B microarchitecture) is listed, but Spark is not named | [MIG supported GPUs](https://docs.nvidia.com/datacenter/tesla/mig-user-guide/supported-gpus.html); forum thread reports MIG not supported in CDMM mode: [NVIDIA forum](https://forums.developer.nvidia.com/t/is-the-nvidia-dgx-spark-system-compatible-with-mig-technology/340089) |
| vGPU / SR-IOV | NVIDIA's Grace Blackwell vGPU page says these platforms expose vGPU for Compute through SR-IOV VFs on ARM64, with C-series only. It does not name Spark. Whether Spark is covered: not verified | [vGPU host setup](https://docs.nvidia.com/rack-scale-gpu-virtualization/grace-blackwell-vera-rubin/vgpu-host-setup.html) |
| VFIO passthrough | "GPU passthrough for virtualization environments is not supported." | [DGX Spark support](https://docs.nvidia.com/dgx/dgx-spark/support.html) |
| nvidia-smi memory | On iGPU platforms nvidia-smi shows "Memory-Usage: Not Supported" while listing per-process GPU memory, because "iGPUs do not have dedicated framebuffer memory." | [DGX Spark known issues](https://docs.nvidia.com/dgx/dgx-spark/known-issues.html) |
| Unified memory | "DGX Spark systems use a unified memory architecture (UMA), where the GPU shares system memory (DRAM)." `cudaMemGetInfo` does not count memory reclaimable from swap. | [DGX Spark known issues](https://docs.nvidia.com/dgx/dgx-spark/known-issues.html) |
| Forum: Spark memory shown as 56 GB | One report of 56 GB shown in AI Workbench instead of 128 GB, with a vGPU/SR-IOV profile in use. Not confirmed by NVIDIA | [NVIDIA forum](https://forums.developer.nvidia.com/t/dgx-spark-gb10-shows-only-56gb-vram-inside-ai-workbench-128gb-expected/351441) |

**What a FRACT scheduler should know about unified memory**

- GPU allocations come from the same DRAM as the OS and other processes. The GPU has no separate VRAM budget to read.
- Do not trust `nvidia-smi` memory totals or `cudaMemGetInfo` as free-memory figures. Read `/proc/meminfo` and apply a margin. NVIDIA's known-issues page includes a sample C function that does this.
- Whether a cgroup memory limit charges GPU allocations made through the UMA driver: not verified. Test it on the Spark before relying on it.
- Consequence for FRACT: a job on the Spark can starve the host. Enforce a memory budget in the scheduler, not only in the container.

## 3. ARM64 containers and CDI / nvidia-container-toolkit

| Point | Finding | Source |
|---|---|---|
| CDI spec generation | Generated by the `nvidia-cdi-refresh` systemd service, as of toolkit v1.18.0. Refresh does not handle driver removal or MIG reconfiguration | [CDI support](https://docs.nvidia.com/datacenter/cloud-native/container-toolkit/latest/cdi-support.html) |
| CDI runtime support | Podman 4.1.0+ accepts `--device` CDI names; Docker can use `cdi` mode | [CDI support](https://docs.nvidia.com/datacenter/cloud-native/container-toolkit/latest/cdi-support.html) |
| arm64 support of the toolkit | Install guide does not mention arm64; it links to a platform support page | [Install guide](https://docs.nvidia.com/datacenter/cloud-native/container-toolkit/latest/install-guide.html) |
| DGX OS toolkit on arm64 | Not verified in this run | - |
| arm64 images needed | Not verified from a primary source. Standard container practice is that an x86_64 image will not run on an ARM64 kernel without emulation (qemu-user/binfmt) | - |
| Emulated x86 on Spark | Would not reach the GPU; CUDA binaries must match the arch. Not verified against a source | - |

## 4. Rootless containers and the NVIDIA toolkit boundary

**Isolation boundary.** Containers, rootless or not, share the host kernel. The NVIDIA kernel driver runs on the host. A container with GPU access talks to that same driver through device nodes (`/dev/nvidia*`) and driver libraries injected by the toolkit. So a bug in the driver, the toolkit's hook, or the library-injection path can give a container host-level access. Rootless mode reduces the damage from a root escape inside the container, but it does not isolate the driver.

Sources for the general statement that the NVIDIA stack shares the host kernel driver: not directly verified. The CVEs below show that the toolkit's hook and mount logic is attack surface.

**Rootless mode.** The install guide documents a Rootless Mode for Docker that sets `nvidia-container-cli.no-cgroups`, and says nerdctl GPU use works "with or without root" ([install guide](https://docs.nvidia.com/datacenter/cloud-native/container-toolkit/latest/install-guide.html)). Rootless CDI is described as improving compatibility ([CDI support](https://docs.nvidia.com/datacenter/cloud-native/container-toolkit/latest/cdi-support.html)). Its security effect: not verified.

**Known toolkit container-escape CVEs**

| CVE | Class | Affected | Fixed in | Source |
|---|---|---|---|---|
| CVE-2024-0132 | TOCTOU race; crafted image reaches host FS under default config. CDI mode not affected (per The Register) | < 1.16.2 | 1.16.2 (GPU Operator 24.6.2) | [NVD](https://nvd.nist.gov/vuln/detail/CVE-2024-0132), [The Register](https://www.theregister.com/2024/09/26/critical_nvidia_bug_container_escape/), [GitLab advisory](https://advisories.gitlab.com/golang/github.com/nvidia/nvidia-container-toolkit/CVE-2024-0132/) |
| CVE-2024-0133 | Fixed in same release (details not verified) | < 1.16.2 | 1.16.2 | [Fedora note via search](https://nvd.nist.gov/vuln/detail/CVE-2024-0132) |
| CVE-2025-23359 | Bypass of CVE-2024-0132 fix when `allow-cuda-compat-libs-from-container` enabled | <= 1.17.3 (and 1.17.4 with that option set, per Trend Micro) | 1.17.4 (GPU Operator 24.9.2) | [NVD](https://nvd.nist.gov/vuln/detail/CVE-2025-23359), [Trend Micro](https://www.trendmicro.com/de_de/research/25/d/incomplete-nvidia-patch.html) |
| CVE-2025-23266 "NVIDIAScape" | OCI hook misconfiguration; critical (CVSS 9.0) | <= 1.17.7 | 1.17.8 (GPU Operator 25.3.1) | [NVD](https://nvd.nist.gov/vuln/detail/cve-2025-23266), [Wiz](https://wiz.io/blog/nvidia-ai-vulnerability-cve-2025-23266-nvidiascape) |
| CVE-2025-23267 | update-ldcache hook escape; CDI-only issue for versions below 1.17.5 | <= 1.17.7 | 1.17.8 | [Wiz](https://www.wiz.io/vulnerability-database/cve/cve-2025-23267), [oss-security](https://seclists.org/oss-sec/2025/q3/45) |
| CVE-2026-24260 | Race condition; privilege escalation and code execution | Not verified | Red Hat says RHEL builds of 1.19.1 include the fix. Upstream fixed version: not verified (NVIDIA advisory 5850 not read) | [Red Hat](https://access.redhat.com/security/cve/CVE-2026-24260), [SentinelOne](https://www.sentinelone.com/vulnerability-database/cve-2026-24260/) |
| Other 2026 fixes | Distro builds 1.18.2-r1 and 1.19.1-r5 list several 2026 CVEs | - | - | [CleanStart](https://osv.dev/vulnerability/CLEANSTART-2026-UV94685), [Chainguard](https://images.chainguard.dev/security/CGA-99vr-rm67-f756) |

**This machine.** `nvidia-ctk --version` reports **1.20.3**. That is above every fixed version listed above (1.16.2, 1.17.4, 1.17.8, 1.19.1). It is not verified against the 2026 advisory's exact fixed version, so treat it as "above the fixed versions listed in sources read".

**NVIDIA bulletins.** The NVIDIA security bulletin pages (nvidia.custhelp answer IDs 5616, 5659, and advisory 5850) were not opened. Their text is unverified. The NVIDIA bulletin index URL returned 404.

## What FRACT can and cannot do

- A GeForce RTX 4060 Ti can be isolated only by whole-card VFIO passthrough, and that needs a second GPU or a headless host, because the card drives the display.
- Sharing one GeForce card between strangers' jobs is not isolated by any NVIDIA-supported option. Use one job per host, or accept shared-kernel risk.
- vGPU and MIG need datacenter or RTX PRO cards. NVIDIA lists no GeForce cards for either.
- The DGX Spark does not support VFIO passthrough (NVIDIA says so) and is not on the MIG list.
- Spark memory must be budgeted from `/proc/meminfo`, not `nvidia-smi` or `cudaMemGetInfo`.
- Containers on any host share the NVIDIA kernel driver. Rootless mode lowers root-escape impact; it does not create a kernel boundary.
- Run toolkit >= 1.17.8 at minimum (1.20.3 here). Keep it patched; 2024 to 2026 escapes are recurrent.
- Running x86 images on Spark needs emulation, and emulated code does not get the GPU. Build arm64 images (arm64 image requirement: not verified).
- Kata or Firecracker per-job VMs with GPU passthrough are only documented for datacenter-class hosts in these sources.
- Cgroup charging of unified-memory allocations is unverified; test before trusting limits.
</content>
