# Security architecture

FRACT has not been independently audited. Passing its own tests shows that the attacks in them fail, not that no attack works. Nothing here makes it safe to rent a machine that holds anything you cannot lose to strangers.

## What is being defended

A host runs code written by someone it does not know. That code must not reach the host's files, wallets, keys or credentials, container sockets, other people's jobs, services already running on the machine, network destinations nobody allowed, or hardware nobody rented.

A client relies on a machine it cannot see. What protects it is described in [SECURITY.md](../SECURITY.md); in short, it can limit what it loses, but it cannot prove a result is right or keep its data from the host.

## Profiles

A profile is a minimum. If the machine cannot meet it, the host does not start and accepts no work. It never falls back to something weaker.

| Profile | Boundary | Who may be served | Network | GPU |
|---|---|---|---|---|
| `trusted` | bubblewrap, or any container engine, rootful included | allow list only (`public = false`) | may be granted | yes |
| `restricted` (default) | bubblewrap with systemd limits, or a rootless container engine, sharing the host kernel | anyone, if public | none | allow list only, unless `public_gpu` |
| `isolated` | one QEMU/KVM virtual machine per job, itself jailed in bubblewrap | anyone, if public | none: the guest has no network device | no |

`fract host security status` shows which requirements this machine meets.

### Guarantees under `restricted`

Each of these is what the code configures, and each is exercised by `scripts/adversarial.py`:

- The job sees its own directory and, read-only, the system's programs or its container image. Home directories, service data kept under `/usr`, and `/run` are not there.
- No network interface but loopback. Sockets of families that ignore network namespaces (vsock and others) are refused.
- No capabilities, no new privileges, no new user namespaces, and a system call filter that removes mounting, namespaces, `bpf`, `io_uring`, `userfaultfd`, `perf_event_open`, kernel keyrings and reading other processes' descriptors.
- Memory, CPU and process limits through cgroups. Disk use is measured, including deleted files still held open, and a job that exceeds it is stopped.
- The whole process tree ends with the job, on time out, on cancel, and when the host stops.
- The job's environment is built from nothing. The host's own environment, which may hold a wallet passphrase, is not inherited.

What it does **not** give: a kernel or GPU driver flaw is a way out. Jobs on one host share the kernel and, when a GPU is rented, the NVIDIA driver.

### Guarantees under `isolated`

The job runs under its own Linux kernel with no network device, a read-only root image, and a disk of exactly the rented size. Results come back as an archive on a raw disk which the host parses itself; only plain files and directories with safe names are unpacked. Getting out needs a flaw in KVM or QEMU. Virtual machine jobs cannot use a GPU.

## GPUs

A GPU is handed to a job as a whole. FRACT does not partition GPUs and does not wipe GPU memory between jobs.

| Hardware | Ways to isolate a GPU | What FRACT does |
|---|---|---|
| GeForce (x86) | whole-card VFIO passthrough only; no vGPU or MIG | shared kernel driver, allow-listed clients by default |
| Data-centre and RTX PRO cards (x86) | VFIO, vGPU, MIG, depending on the card | the same; none of those is implemented |
| DGX Spark (ARM64) | NVIDIA states passthrough is not supported; not on the MIG list | the same |

Sources and detail: [virtualisation.md](virtualisation.md).

## Keys, money and the host process

- Wallet keys, identity keys and configuration are owner-only files. None is mounted into a job.
- A job never talks to the chain, the host's control socket, Docker or Podman.
- The host signs a usage receipt with its identity key; a client pays at most about one window ahead and checks time against its own clock.
- The host process itself runs as your user. Anything that compromises it has your user's access. Running a public host as a dedicated user, or on a dedicated machine, limits that.

## Network

Peers are authenticated by their key and connections are encrypted (Noise over TCP, TLS 1.3 in QUIC). Advertisements and quotes are signed. A relay sees who talks to whom and how much, not what. A private network (`--network-key`) admits only nodes holding the key.

Identities cost nothing, so allow lists, block lists and rate limits per identity do not stop someone who keeps making new ones.

## Hardware claims

An advertisement is signed, which proves who made the claim, not that it is true. `fract verify` buys a short job and checks a computation, the reported GPU model and an allocation against the advertisement. This catches a careless fake, such as a host with no GPU. A host that controls its machine can lie to the probe, so it cannot rule out a deliberate one.

## Adversarial testing

`scripts/adversarial.py` runs hostile jobs against a throwaway host: reading host files, keys, sockets and environment; reaching local, LAN and internet addresses; gaining privileges; exceeding memory, process, disk and time limits; hiding disk use; returning hostile output files; watching a neighbouring job; and leaving processes or disks behind.

Problems it and review found during 0.2.0 development, all fixed:

| Problem | Effect |
|---|---|
| bubblewrap's first process kept the host's environment, readable at `/proc/1/environ` | a job could read the wallet passphrase |
| A second upload stream could reach into a job directory the job had filled with symlinks | files outside the job could be deleted |
| An unreadable directory, or a deleted file held open, was not counted | disk limit evaded |
| Service directories under `/usr` were visible, and `/` was writable | keys of other services readable |
| Rootless Podman's default filter allowed vsock and nested user namespaces | wider kernel and hypervisor surface |

## Blocking production use

- No independent audit of the sandboxes, the protocol, the payment contract or the channel logic. Each needs one.
- GPU jobs share the NVIDIA kernel driver with the host. There is no VM boundary for GPU work.
- No confidential computing: a host can read a client's inputs and results.
- No proof of computation: a host can return wrong results.
- No defence against many fake identities.
- No public testnet or mainnet payment has ever been made.
- Denial of service against a public host or relay has had only basic limits and no load testing.
