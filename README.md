<img src="brand/banner.svg" alt="FRACT" width="100%">

Rent out the computer you own, or rent time on someone else's. FRACT is a peer-to-peer compute marketplace: hosts set their own prices, clients pay them directly in cryptocurrency, and no server, account or platform fee sits in between.

**This is early software.** It passes its tests against local development chains. It has not been run on any public testnet or mainnet, the Ethereum contract and the sandbox have not been audited, and there is no public network to join yet. Do not use real money.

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

Linux, with a current Rust toolchain (tested with 1.97) and [bubblewrap](https://github.com/containers/bubblewrap) (`apt install bubblewrap`), Docker or Podman to run jobs.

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
- Discovery without a central server: Kademlia, gossip, local network, cached peers
- Signed quotes, metered and fixed prices, discounts, schedules, fiat pricing from several rate sources
- Python, batch, Blender and Ollama jobs in a bubblewrap sandbox; frames split across hosts
- Python, batch and container jobs in Docker (CPU); CUDA jobs in rootless Podman
- CUDA, Blender and Ollama jobs on a real NVIDIA GPU, rented from a second machine
- Payment, cancellation, refunds, and recovery after a client or host restarts
- Private hosts, allow and block lists, manual approval

**Written but not proven**
- GPUs in Docker, renders in containers, and hosts with more than one real GPU
- Relaying and hole punching: tested on one machine, not across real NATs
- Public testnets (sepolia, signet, devnet, stagenet): no transaction has been sent on any of them
- OpenAI-compatible inference servers
- GPU power limits and temperature suspension

**Not built**
- Renting a fraction of a GPU
- Payment channels for SOL and XMR; multisignature and milestone escrow
- Reputation that resists fake identities (ratings are shown, never scored)
- A graphical interface, and hosting on Windows or macOS

## Documentation

- [Hosting](docs/hosting.md)
- [Renting](docs/renting.md)
- [Command reference](docs/cli.md)
- [Pricing](docs/pricing.md)
- [Payments](docs/payments.md)
- [Architecture](docs/architecture.md)
- [Protocol](docs/protocol.md)
- [Test results](docs/testing.md)
- [Security](SECURITY.md)
- [Contributing](CONTRIBUTING.md)

## Licence

[MIT](LICENSE-MIT) or [Apache 2.0](LICENSE-APACHE), at your option.
