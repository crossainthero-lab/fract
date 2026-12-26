<img src="brand/banner.svg" alt="FRACT" width="100%">

# Fractional Computing

**An open, peer-to-peer marketplace for computing power.**

FRACT connects people who have computing hardware with people who need it. Rent a GPU for a render, run an AI model on another machine, or offer your own hardware at a price you set.

Written in Rust, FRACT combines decentralised discovery, remote workload execution and direct cryptocurrency settlement in a single command-line application. There is no mandatory central server, account system, proprietary token or platform fee.

[Download FRACT](https://github.com/crossainthero-lab/fract/releases) · [Quick start](docs/quickstart.md) · [Documentation](#documentation)

## Compute, on your terms

| For hosts | For clients |
| --- | --- |
| Offer individual GPUs and CPU resources. | Discover and compare available computing hardware. |
| Set per-minute, hourly, daily, weekly or fixed-job prices. | Select providers by hardware, price, latency and workload. |
| Choose accepted currencies and fiat-linked or fixed cryptocurrency rates. | Set spending limits and approve quotes before execution. |
| Control availability, resource limits and permitted workloads. | Submit jobs remotely, follow progress and receive results. |
| Receive payments directly to your wallet. | Pay providers directly in an accepted cryptocurrency. |

A workstation, a GPU server or a private cluster can participate in the same network. FRACT currently rents whole GPUs; each card can be configured independently.

## How FRACT works

```mermaid
flowchart LR
    H[Host] -->|Signed hardware and pricing offers| N[Peer-to-peer network]
    C[Client] -->|Discover and compare| N
    C -->|Quote, payment and job files| H
    H -->|Results and signed usage receipt| C
    C -->|Settlement| B[Selected blockchain]
    B -->|Provider payment| H
```

1. **Advertise.** Hosts publish signed, expiring offers describing their hardware, pricing and availability.
2. **Discover.** Clients find suitable providers through the peer-to-peer network and compare offers.
3. **Agree.** The host issues a signed quote; the client approves the price and payment method.
4. **Execute.** The workload runs on the selected machine, with resource limits and the host's configured isolation profile.
5. **Settle.** The client receives its results and a signed usage receipt. Payment settles according to the selected cryptocurrency adapter.

Jobs execute on the remote host rather than exposing its GPU as a local device. Workloads include Blender rendering, AI inference, Python, batch computations and containers.

## A network without a central operator

FRACT uses libp2p, distributed peer discovery, signed advertisements and encrypted connections. Hosts and clients communicate directly where possible; relays provide an alternative route when peers are behind NAT.

Anyone can run a bootstrap node or relay, and private networks can be configured with a shared network key. The protocol does not depend on infrastructure operated by the FRACT developers.

Explore the [networking architecture](docs/networking.md) and [relay guide](docs/relays.md).

## Payments

Hosts choose which supported currencies they accept. Prices can be set in cryptocurrency or referenced to AUD, USD or EUR, with exchange-rate-based adjustments.

| Currency | Settlement |
| --- | --- |
| BTC, LTC | Script-based payment channels |
| ETH, ERC-20 tokens (including USDC) | Smart-contract payment channels |
| SOL, XMR | Prepaid instalments |

FRACT does not hold customer funds. Wallets can be connected for external signing or configured for local signing with encrypted keys. Transaction fees and settlement protections vary by currency; see the [payment guide](docs/payments.md) and [pricing guide](docs/pricing.md).

## Get started

FRACT is available for Linux on **x86_64 and ARM64**.

Install a binary from [Releases](https://github.com/crossainthero-lab/fract/releases), or build from source:

```sh
git clone https://github.com/crossainthero-lab/fract
cd fract
cargo install --path crates/fract-cli
```

Typical host workflow (connect a wallet or configure mock settlement during setup):

```sh
fract init --name my-rig
fract host configure
fract host start
```

Discover providers and submit a job from a configured client:

```sh
fract search
fract run python job.py
```

The [quick-start guide](docs/quickstart.md) walks through a complete local host/client setup using mock settlement. For wallet setup, full command options, GPU pricing and advanced workflows, see the [hosting guide](docs/hosting.md), [renting guide](docs/renting.md) and [CLI reference](docs/cli.md).

## Built for real workloads

FRACT has been tested with physical NVIDIA hardware, including an RTX 4060 Ti and NVIDIA DGX Spark. End-to-end tests cover GPU computation, Blender rendering, inference, signed quotes, metered jobs, cancellation, relayed execution across separate networks and recovery after bootstrap failure.

FRACT offers trusted, restricted and VM-backed isolation profiles. GPU jobs currently share the host's NVIDIA driver, and GPU-backed VM isolation is not implemented.

**Current release:** [v0.2.0-dev.1](https://github.com/crossainthero-lab/fract/releases/tag/v0.2.0-dev.1), a development pre-release. Public-testnet settlement, direct NAT traversal across real routers and independent security review remain outstanding. There is no default public network to join yet. See [development status](docs/status.md), [test results](docs/testing.md) and [security architecture](docs/security.md) for the full validation scope and limitations.

## Documentation

| Getting started | Technical references |
| --- | --- |
| [Quick start](docs/quickstart.md) | [Architecture](docs/architecture.md) |
| [Hosting](docs/hosting.md) | [Protocol](docs/protocol.md) |
| [Renting](docs/renting.md) | [Networking](docs/networking.md) |
| [CLI command reference](docs/cli.md) | [Running relays](docs/relays.md) |
| [Pricing](docs/pricing.md) | [Security architecture](docs/security.md) |
| [Payments](docs/payments.md) | [GPU virtualisation](docs/virtualisation.md) |
| [DGX Spark](docs/spark.md) | [Test results](docs/testing.md) |
| [Development status](docs/status.md) | [Security policy](SECURITY.md) |

## Contributing

FRACT is open source. See [CONTRIBUTING.md](CONTRIBUTING.md) for development and contribution guidelines.

Licensed under [MIT](LICENSE-MIT) or [Apache 2.0](LICENSE-APACHE), at your option.
