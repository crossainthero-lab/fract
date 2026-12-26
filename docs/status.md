# Development status

FRACT v0.2.0 development pre-release. Payment tests use local development chains and mock settlement; public testnet and mainnet transactions have not yet been verified. No independent security audit has been completed. No default public FRACT network is operated by the project.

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

See [test results](testing.md), [security architecture](security.md), and [networking](networking.md) for evidence and technical limitations.
