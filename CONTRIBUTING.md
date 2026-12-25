# Contributing

## Build and test

```sh
cargo build
cargo test
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings -A clippy::large_enum_variant -A clippy::too_many_arguments -A clippy::type_complexity
python3 scripts/e2e.py          # needs bubblewrap; Blender and Ollama parts are optional
python3 scripts/e2e_chains.py   # needs development chain binaries; missing ones are skipped
python3 scripts/e2e_container.py  # needs Docker or Podman, with alpine:3.22 and python:3.13-alpine pulled
python3 scripts/e2e_gpu.py        # needs an NVIDIA GPU; see --help
```

The chain tests look for anvil, bitcoind, litecoind, solana-test-validator and Monero under `~/.cache/fract-devtools` (set `FRACT_DEVTOOLS` to move it).

`FRACT_SIMULATE_GPUS="RTX 5090:32768x4"` lets you test multi-GPU behaviour without the hardware. Simulated GPUs are labelled as such in advertisements.

## Rules

- Development networks and mock money only, in code, tests and examples.
- Never commit keys, seed phrases, credentials, or your machines' names and addresses.
- A change in behaviour comes with a test that fails without it.
- No service that FRACT's developers must run for it to work.
- State plainly in documentation what is untested.

Payment adapters have their own acceptance rule; see [docs/payments.md](docs/payments.md).

Contributions are accepted under the repository's licences, MIT and Apache 2.0.
