# Test results

As of 26 December 2026, on Linux x86_64 (i9-11900F, 32 GB, RTX 4060 Ti) unless stated. Everything here used local development chains or the mock chain. No testnet or mainnet transaction was made.

## Automated tests

`cargo test --workspace` covers signing, money, pricing, the sandbox, discovery across several nodes (including losing both bootstrap nodes and reaching a relay-only host), rejection of forged and expired advertisements, and each payment adapter against its development chain. One test, against the public Solana devnet, is skipped: the faucet refused requests.

CI runs on x86_64 and ARM64. It runs less than this: it has no Bitcoin, Litecoin, Solana or Monero binaries, so for payments it tests only the mock chain, ETH and an ERC-20 token, it skips the Blender and inference scenarios, and it has no GPU. The other chains, those scenarios and everything on the GPU were run by hand.

## Test programs

Run these from the repository root. Each starts its own hosts, clients and mock chain in a scratch directory, and stops them at the end. All use mock money. `--bin` selects the `fract` binary. The defaults are `target/debug/fract`, except `internet_test.py` and `e2e_gpu.py`, which default to `target/release/fract`. CI runs `e2e.py`, `e2e_container.py`, `natlab.py`, `adversarial.py` (bwrap, podman and vm) and `e2e_chains.py` (ETH and USDC only).

| Script | Usage | What it does |
|---|---|---|
| `scripts/e2e.py` | `[--only NAME] [--keep] [--ollama-url URL] [--model NAME]` | Scenarios on simulated GPUs. `--only` matches a substring of the scenario name. `--keep` keeps the scratch directory. The inference scenario needs `--ollama-url`. |
| `scripts/e2e_container.py` | `[--engine docker\|podman]` | Paid jobs through a container runtime. FRACT never pulls images, so pull `alpine:3.22` and `python:3.13-alpine` first. A rootless runtime is tested as a public `restricted` host. A root runtime is accepted only under `trusted`, so there the host is private. |
| `scripts/e2e_gpu.py` | `[--sandbox bwrap\|podman] [--blender-path PATH] [--ollama-url URL] [--model NAME] [--only a,b] [--report FILE]` | Paid jobs on a real NVIDIA GPU. Each job must appear on the card as its own process. `--report` writes the measurements as JSON. Remote client: `--client-ssh "ssh HOST" --client-bin PATH --listen-ip ADDRESS`. |
| `scripts/adversarial.py` | `--backend bwrap\|podman\|vm [--only a,b]` | Hostile jobs against a throwaway host on this machine. `podman` needs rootless Podman and `python:3.13-alpine`. `vm` needs KVM, QEMU, Podman or Docker, and the same image. Passing shows that these attacks fail, not that no attack works. |
| `scripts/natlab.py` | `[--only a,b]` | A small internet in network namespaces: two public relays, and a host and a client, each behind its own NAT router. "cone" and "symmetric" NAT are modelled. Needs Linux, iproute2, iptables, bubblewrap, systemd user scopes, and rootless Podman or unprivileged user namespaces. It is a model, not evidence about any real router. |
| `scripts/internet_test.py` | `id`, `host-start --client ID`, `host-wait`, `client --net FILE` | Two machines on separate networks, neither opening a port. The host is a temporary CI runner, and the client is yours. `--cloudflared` names the `cloudflared` binary used to reach the runner's nodes (empty on one machine), `--public-relay` names an independently run node (empty for none), and `--report` names the output. Addresses are never printed. |

The internet test runs from `.github/workflows/internet-test.yml`. It starts only from the Actions tab, with the client id as input, or on a push to the `internet-test` branch. The run is temporary: the first relay stops after `FRACT_FIRST_RELAY_SECS` (default 600), and the host after `FRACT_HOST_SECS` (default 1080). For a run, the client first runs `internet_test.py id`, then `client --net net.json` with the file the runner produced.

### Checking a host's GPU

`fract verify` buys one short job from a host and compares the GPU it runs with the advertisement. It spends money, so it asks before paying unless `--yes` is given. Use `--quote-only` to see the price first. Run it after changing a host's GPU settings, and before offering the host to strangers. The main options are `--provider` (the host's name, or the end of its id), `--peer` (a host address to dial directly), `--max-duration` (default 1h, which also caps the charge), `--alloc-mib` (GPU memory the probe takes, default 1024) and `--budget`.

```sh
fract verify --provider my-rig --quote-only
fract verify --provider my-rig --yes
```

## End to end (`scripts/e2e.py`)

A bootstrap node, a mock chain, several hosts and clients as separate processes. 21 scenarios passed.

| Area | Scenarios |
|---|---|
| Discovery | Through one bootstrap node; still working after it is stopped; private and unlisted hosts |
| Hosting | Four simulated GPUs configured independently; allow list; manual approve and reject; auto-adjust |
| Workloads | Python; batch with inputs; Blender frames split across two hosts; an inference session and a local HTTP endpoint (smollm:135m on CPU) |
| Money | Paid amount matches received; cancel pays only for time used; budget refusal; fiat conversion; fixed-price session paid in full |
| Failure | Host drops a job and another takes it; client killed and reattached; host killed and restarted, deposit returned |
| Isolation | A job could not see the host's keystore, home directory, Docker socket, network or passphrase |

## Docker sandbox (`scripts/e2e_container.py`)

Runs in CI. Five checks passed: a paid Python job; a batch job with input files; a container running as an ordinary user with no capabilities, no network, a read-only root and a memory limit; refusal of an image the host does not allow; and removal of the container on cancel. CPU only.

## Real GPU (`scripts/e2e_gpu.py`)

Re-run on 26 December with the 0.2.0 sandbox rules on the desktop alone: `fract verify`, the CUDA job in bubblewrap and in rootless Podman, cancellation, the time limit and stopping the host all passed. The table below is from the earlier run with a second machine.

The host ran on the desktop's RTX 4060 Ti (driver 595.112.07). The client ran on a DGX Spark, which found it by local network discovery; the mock chain was reached through an SSH tunnel. GPU memory and utilisation were read from `nvidia-smi` and attributed to the job's own processes.

| Workload | Sandbox | Time on GPU | Billed | Job GPU memory | GPU utilisation, mean / peak |
|---|---|---|---|---|---|
| CUDA kernel, result checked against the CPU | bubblewrap | 19.9 s | 21 s | 3120 MiB | 97% / 100% |
| The same | Podman, rootless | 20.1 s | 21 s | 3120 MiB | 98% / 100% |
| Blender Cycles (OptiX), 960x540, 1024 samples | bubblewrap | 6.6 s | 8 s | 858 MiB | 79% / 99% |
| Blender EEVEE, 1920x1080, 512 samples, 4 frames | bubblewrap | 19.1 s | 20 s | 1393 MiB | 32% / 100% |
| Inference, qwen2.5:1.5b on Ollama, 386 words | host's Ollama | 2.9 s | 4 s | 1204 MiB | 62% / 95% |

The first inference after installing the model billed 53 s, most of it Ollama preparing its GPU code on first use. The figures above are with that done.

Also checked: cancelling freed the GPU memory within about 2 s of the command and charged 6 s; the time limit stopped a job; stopping the host freed the card, told the client and returned its deposit; a host whose Blender cannot use the GPU failed the render without charging; a host whose containers cannot reach the GPU refused the job at quote time. The card ended at about the memory it started with.

Only Python jobs were run in Podman. Blender was not run in a container.

## Payments on development chains (`scripts/e2e_chains.py`)

One paid job per currency through the `fract` command. The client was killed while the job ran and resumed with `fract attach`. The chains were private and have since been deleted, so these ids cannot be looked up.

| Asset | Settlement | Owed | Host received | Transactions |
|---|---|---|---|---|
| ETH@anvil | escrow channel | 0.008 | 0.008 | `0xe2fa9d4ecd8799fc62…`<br>`0x7b5ef90c95501a5ae7…` |
| USDC@anvil | escrow channel | 0.8 | 0.8 | `0x572a2aefe5c6e43fa4…`<br>`0xc2e47367ad5f0a0566…` |
| BTC@regtest | escrow channel | 0.0008 | 0.0008 | `c84eb592429ff7e1710b…`<br>`4b39fc95600fc1361ca4…` |
| LTC@regtest | escrow channel | 0.0008 | 0.0008 | `2c328e3c920e9a27ddd8…`<br>`aafc2ebad49fbd387e4b…` |
| SOL@localnet | prepaid | 0.08 | 0.3 | `5piSMwVDEmsNuz576WNC…` |
| XMR@regtest | prepaid | 0.008 | 0.03 | `e6c89cc26780fc61907a…` |

The prepaid hosts received more than was owed: that is the instalment paid ahead, which is not returned automatically.

## Sandboxes under attack (`scripts/adversarial.py`)

Thirteen hostile-job scenarios per sandbox, all passing on the desktop and in CI:

| Sandbox | x86_64 | ARM64 |
|---|---|---|
| bubblewrap | 13 | 13 (CI runner) |
| rootless Podman | 13 | 13 (CI runner) |
| QEMU/KVM virtual machine | 13 | 4, emulated: the runner has no KVM |

What they try and what they found is in [security.md](security.md).

## NAT lab (`scripts/natlab.py`)

Eight scenarios, passing on x86_64 and ARM64: detection of NAT, hole punching between two cone NATs, a paid job, relaying between two symmetric NATs, a 90 MiB transfer resumed across 64 MiB relay circuits, loss of the only configured bootstrap node, a 75 second partition and a relay restart. This is a model of routers, not evidence about real ones.

## DGX Spark (aarch64)

The Spark served paid jobs to the desktop over the LAN. See [spark.md](spark.md).

## Across the internet (`scripts/internet_test.py`)

26 December 2026. The host was a GitHub-hosted runner behind its provider's NAT; the client was the desktop behind a home router. Neither opened a port. The mock chain and two FRACT bootstrap and relay nodes ran on the runner and were reached through Cloudflare quick tunnels, so the relays were not independently operated. All money was mock money.

| Step | Result | Time |
|---|---|---|
| Discover the host | found, about 420 ms away | 6.5 s |
| Connect through a relay | relayed path, about 440 ms | |
| Quote, pay, run a Python job, collect | succeeded | 22 s |
| The same with an 8 MiB input | succeeded, contents verified | 16 s |
| Kill the client mid-job, then `attach` | result collected | 42 s |
| Stop the first bootstrap and relay node, then search | found | 13 s |
| Run another job | succeeded | 14 s |

**No direct connection was made.** The host recorded one hole punch attempt, which failed, and none that succeeded, so all traffic stayed on the relay.

A public IPFS node was also configured, to report each side's address and to act as a third relay. The four public IPFS bootstrap nodes refused relay reservations when tried, so do not count on public libp2p nodes to relay for you.

## Not tested

A hole punched through real routers; reaching a DGX Spark from another network; virtual machines on ARM64 hardware; more than one real GPU; public testnets; OpenAI-compatible servers beyond a small local `llama-server`; power limits and temperature suspension on real hardware; very large files; many simultaneous clients; denial of service under load.

## Security review

An automated review of the source found seven issues, all fixed: a prepaid Ethereum payment could be counted twice by respelling its id; a fixed-price session could be used after paying half, or refunded after use; unpaid jobs could hold a host's slot repeatedly; one peer could occupy every file-transfer slot; a very large resource request could overflow admission; an unusual install location could expose a home directory to jobs; job logs were readable by other users. This was not an independent audit.
