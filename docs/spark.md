# DGX Spark

FRACT runs on the DGX Spark (GB10, ARM64 Ubuntu 24.04) as host or client. Tested on 26 December 2026 with the Spark as host and an x86 Linux desktop (RTX 4060 Ti) as client, **on the same LAN**. This says nothing about reaching a Spark from the internet.

## What is different about it

- **One memory.** The GPU uses system memory, and `nvidia-smi` does not report a memory total. FRACT budgets from `/proc/meminfo`, keeps 16 GiB free (`--memory-reserve`), refuses jobs while more than 85% of swap is used, and stops a running job if free memory falls below half the reserve. Whether a cgroup limit counts GPU allocations on this driver has not been verified, so do not rely on the container limit alone.
- **ARM64.** Container images must be ARM64. x86 images need emulation, which cannot use the GPU.
- **No GPU virtualisation.** NVIDIA states that passthrough is not supported, and the Spark is not on the MIG list.
- **bubblewrap** is blocked by Ubuntu's AppArmor policy unless you allow it. Rootless Docker or Podman meets the `restricted` profile without changes. The GPU is passed through CDI.
- **Virtual machines** (`isolated`) use the bubblewrap jail when it works and need `/dev/kvm` access. They have been tested on ARM64 only under emulation, never on a Spark, and cannot use the GPU.
- **Blender** has no official Linux ARM64 build, so GPU rendering was not tested.

## Setting up a host

With a rootless Docker daemon running and `python:3.13-slim` pulled into it:

```sh
export DOCKER_HOST=unix:///run/user/$(id -u)/docker.sock
fract init --name my-spark
fract wallet connect SOL --network devnet --address <your address>
fract host configure --sandbox docker --python-image python:3.13-slim \
  --batch-image python:3.13-slim --allow-client <client id> --ram 8GB --disk 5GB --max-jobs 1
fract host security status
fract host start
```

Do not use the system (root) Docker daemon: `restricted` refuses it. If the Spark runs other workloads, check free memory first and set `--ram` to what you can spare.

## Results

One host, rootless Docker, one job at a time, alongside models already using about 47 GB. All money is mock money.

| Test | Result | Billed |
|---|---|---|
| Discovery from the desktop through a bootstrap node on the Spark | found through the DHT | |
| `fract verify` | computation correct, model matches, 1 GiB allocated | |
| CUDA kernel, 20 s, 1 GiB | verified output; GPU up to 96% busy; job GPU memory peak 1194 MiB | 21 s, 0.21 MOCK |
| Inference, SmolLM2-135M on a temporary `llama-server` | 28 tokens returned | 1 s, 0.01 MOCK |
| ARM64 container | `aarch64`, no capabilities, no new privileges, filtered system calls, loopback only | 1 s |
| Hostile probe, with and without the GPU | reached none of the tried ports on the host or internet, saw no host files, sockets or passphrase | |
| Cancel a GPU job after about 12 s | GPU process and container gone | 12 s, 0.12 MOCK of a 6 MOCK ceiling |

Available memory fell from 51.0 GB to no lower than 49.7 GB during the tests. The existing models were not stopped or restarted.

Inference runs in the host's model server, not in a sandbox: the client's prompt goes to a program the owner chose to expose.
