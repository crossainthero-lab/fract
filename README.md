<img src="brand/banner.svg" alt="FRACT" width="100%">

Rent out the computer you own, or rent time on someone else's. FRACT is a peer-to-peer compute marketplace: hosts set their own prices, clients pay them directly in cryptocurrency, and no server, account or platform fee sits in between.

**This is early software, at 0.2.0 development pre-release.** It passes its tests against local development chains. It has not been run on any public testnet or mainnet, nothing in it has been independently audited, and there is no public network to join yet. Do not use real money, and do not rent a machine that matters to strangers.

## How it works

```mermaid
sequenceDiagram
    participant C as Client
    participant N as Peers (DHT and gossip)
    participant H as Host
    participant B as Blockchain
    H->>N: signed, expiring advertisement
    C->>N: who can run this?
    C->>H: what would this job cost?
    H-->>C: signed quote with a fixed price
    C->>H: signed agreement
    C->>B: open a channel (or prepay)
    C->>H: files, over an encrypted link
    loop while the job runs
        C->>H: payment voucher, a little ahead of use
    end
    H-->>C: results and a signed usage receipt
    H->>B: collect what is owed
```

Payment goes from the client's wallet to the host's. FRACT holds no funds and needs no private keys: without one stored, it prints the transaction for you to send from your own wallet.

## Install

Linux, with a current Rust toolchain (tested with 1.97). To host, you also need [bubblewrap](https://github.com/containers/bubblewrap) (`apt install bubblewrap`), rootless Docker or Podman, or QEMU with KVM.

```sh
git clone https://github.com/crossainthero-lab/fract
cd fract
cargo install --path crates/fract-cli
```

Or take a static x86_64 or aarch64 binary from [Releases](https://github.com/crossainthero-lab/fract/releases).

## Try it on one machine

This runs a host and a client against a mock chain. No real money or network is involved. Use three terminals.

```sh
# terminal 1: the mock chain
fract --home /tmp/demo/chain dev mockchain
```

```sh
# terminal 2: a host
export FRACT_PASSPHRASE=demo-passphrase
fract --home /tmp/demo/host init --name demo-host
fract --home /tmp/demo/host dev mock-wallet --rpc tcp://127.0.0.1:4700 --fund 1
fract --home /tmp/demo/host host configure --hourly 3.6 --cpu-hourly 3.6 --denomination MOCK
fract --home /tmp/demo/host host start
```

```sh
# terminal 3: a client (finds the host over the local network)
export FRACT_PASSPHRASE=demo-passphrase
fract --home /tmp/demo/client init
fract --home /tmp/demo/client dev mock-wallet --rpc tcp://127.0.0.1:4700
fract --home /tmp/demo/client search
echo 'print(sum(range(10**6)))' > /tmp/demo/job.py
fract --home /tmp/demo/client run python /tmp/demo/job.py
```

`run` shows the quote and asks before anything is spent.

## Rent out your hardware

```sh
fract init --name my-rig
fract wallet connect SOL --network devnet --address <your address>
fract host configure        # asks questions
fract host hardware
fract host start --detach
```

You decide which GPUs are offered, what they cost, which currencies you take, when they are available, what may run and who may rent. See [docs/hosting.md](docs/hosting.md).

## How jobs are kept apart

A host picks a profile: `trusted` (people you know), `restricted` (the default: an unprivileged sandbox or rootless container with no network) or `isolated` (one virtual machine per job, without a GPU). If the machine cannot meet the profile, the host takes no work. GPU jobs share the NVIDIA driver with the host, so a GPU is offered only to clients you list unless you say otherwise. See [docs/security.md](docs/security.md).

## Running your own network

There is no FRACT server. Point nodes at any bootstrap node you or someone else runs, run a relay for hosts behind NAT, or keep a private network with a shared key.

```sh
fract relay start                          # a bootstrap node and relay, with limits
fract network bootstrap add <address>      # join through it
fract network diagnostics                  # how this machine is reached
```

See [docs/networking.md](docs/networking.md) and [docs/relays.md](docs/relays.md).

## Rent compute

```sh
fract search --gpu RTX-4090 --sort cheapest
fract run blender scene.blend --frames 1-48 --split 4
fract run ollama --model llama3.2 --prompt "..."
fract run batch --input ./data -- sh -c 'wc -l data/* > $FRACT_OUTPUT_DIR/counts.txt'
```

See [docs/renting.md](docs/renting.md) and the [command reference](docs/cli.md).

## Currencies

| Currency | How it settles | Escrow | Tested against |
|---|---|---|---|
| BTC | Payment channel (P2WSH) | Script, refund after expiry | Bitcoin Core regtest |
| LTC | Payment channel (P2WSH) | Script, refund after expiry | Litecoin Core regtest |
| ETH | Payment channel contract | Contract, refund after expiry | anvil |
| ERC-20 (USDC and others) | Payment channel contract | Contract, refund after expiry | anvil, with a test token |
| SOL | Prepaid instalments | None | solana-test-validator |
| XMR | Prepaid instalments | None | Monero regtest |

Escrow and prepaid are not equally safe. [docs/payments.md](docs/payments.md) sets out what each one can and cannot protect you from.

## Status

**Works, and covered by tests**
- Discovery without a central server: Kademlia, gossip, local network, peer exchange, remembered peers
- Relays and hole punching, in a lab of network namespaces; relayed jobs between two real networks
- Signed quotes, metered and fixed prices, discounts, schedules, fiat pricing from several rate sources
- Python, batch, Blender and inference jobs; frames split across hosts
- Jobs in bubblewrap, rootless Docker or Podman, or a QEMU/KVM virtual machine
- CUDA jobs on an RTX 4060 Ti and on a [DGX Spark](docs/spark.md)
- Payment, cancellation, refunds, resumed transfers, and recovery after a client or host restarts
- Private hosts, allow and block lists, manual approval

**Written but not proven**
- Hole punching across real routers: it has not yet succeeded outside the lab
- Relaying through someone else's relay across the internet
- Virtual machines on ARM64 hardware (tested under emulation only)
- Hosts with more than one real GPU
- Public testnets (sepolia, signet, devnet, stagenet): no transaction has been sent on any of them
- GPU power limits and temperature suspension

**Not built**
- Renting a fraction of a GPU
- Payment channels for SOL and XMR; multisignature and milestone escrow
- Proof that a result is correct, or that a host cannot read your data
- Reputation that resists fake identities (ratings are shown, never scored)
- A graphical interface, and hosting on Windows or macOS

## Documentation

- [Hosting](docs/hosting.md)
- [Renting](docs/renting.md)
- [Command reference](docs/cli.md)
- [Security architecture](docs/security.md)
- [Networking](docs/networking.md) and [running relays](docs/relays.md)
- [DGX Spark](docs/spark.md)
- [GPU isolation options](docs/virtualisation.md)
- [Pricing](docs/pricing.md)
- [Payments](docs/payments.md)
- [Architecture](docs/architecture.md)
- [Protocol](docs/protocol.md)
- [Test results](docs/testing.md)
- [Security](SECURITY.md)
- [Contributing](CONTRIBUTING.md)

## Licence

[MIT](LICENSE-MIT) or [Apache 2.0](LICENSE-APACHE), at your option.
