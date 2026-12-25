# Test results

As of 25 December 2026, on Linux x86_64 (16 threads) unless stated. Everything here used local development chains or the mock chain. No testnet or mainnet transaction was made.

## Automated tests

`cargo test --workspace` covers signing, money, pricing, the sandbox, discovery across several nodes (including losing both bootstrap nodes and reaching a relay-only host), rejection of forged and expired advertisements, and each payment adapter against its development chain. One test, against the public Solana devnet, is skipped: the faucet refused requests.

CI runs less than this. It has no Bitcoin, Litecoin, Solana or Monero binaries, so for payments it tests only the mock chain, ETH and an ERC-20 token, and it skips the Blender and inference scenarios. The other chains and those two scenarios were run by hand.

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

## DGX Spark (aarch64)

The machine was busy with other work (about 9 GB of 122 GB free, swap full), so the test was kept small. It ran the client only, in a systemd user scope capped at 512 MB; the host and mock chain ran on a second machine, reached through an SSH tunnel.

- The statically linked aarch64 binary ran, and `fract host hardware` detected the GB10 with its shared memory.
- The client paid for a Python job and a batch job, received the results and saw both settle.
- Peak client memory: 36 MB. No GPU was used.
- Afterwards no `fract` process or file remained, and memory and swap use were unchanged.

Jobs have **not** been executed on the Spark. Bubblewrap is blocked there by AppArmor, and containers were not run on that machine.

## Not tested

Podman; GPUs in containers; NAT traversal between real networks; public testnets; OpenAI-compatible servers; GPU rendering or inference; power limits and temperature suspension on real hardware; large files; many simultaneous clients.

## Security review

An automated review of the source found seven issues, all fixed: a prepaid Ethereum payment could be counted twice by respelling its id; a fixed-price session could be used after paying half, or refunded after use; unpaid jobs could hold a host's slot repeatedly; one peer could occupy every file-transfer slot; a very large resource request could overflow admission; an unusual install location could expose a home directory to jobs; job logs were readable by other users. This was not an independent audit.
