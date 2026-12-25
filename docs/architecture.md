# Architecture

## Parts

```mermaid
flowchart TB
    cli["fract-cli<br/>commands"]
    host["fract-host<br/>quoting, jobs, metering, settlement"]
    client["fract-client<br/>search, sessions, payment"]
    core["fract-core<br/>identities, signatures, money, protocol"]
    net["fract-net<br/>libp2p, discovery, files"]
    price["fract-pricing<br/>rate cards, exchange rates"]
    exec["fract-exec<br/>hardware, sandbox, workloads"]
    pay["fract-pay<br/>adapter contract, keystore, mock chain"]
    chains["fract-pay-evm / -utxo / -solana / -monero"]

    cli --> host & client
    cli --> chains
    host --> exec & price & net & pay
    client --> price & net & pay
    chains --> pay
    pay --> core
    net --> core
    price --> core
    exec --> core
```

## Who talks to whom

```mermaid
flowchart LR
    C[Client] <-->|encrypted, direct or relayed| H[Host]
    C <--> B[Bootstrap or relay node<br/>run by anyone, optional]
    H <--> B
    C <--> W[Your wallet or chain node]
    H <--> R[Host's chain node or RPC]
    C -. exchange rates .-> X[Public rate APIs]
    H -. exchange rates .-> X
```

FRACT operates none of these. A bootstrap node introduces peers, can relay traffic, and keeps ratings. Once a client and host know each other they need no third party except the chain. Each node remembers peers it has seen, so losing the bootstrap node does not cut off a known network.

Outside services you may still rely on: your blockchain RPC endpoint and, for fiat prices, the public rate APIs. Both can be replaced in configuration.

## Decisions

- **Signed bytes travel verbatim.** Verification never re-serialises a message. Each message type has its own signing domain, so a signature cannot be reused as another kind.
- **Money is integer.** Amounts are whole atomic units, serialised as strings. Release builds keep overflow checks on.
- **The host bills, the client checks.** The client never pays for more seconds than have passed on its own clock.
- **State is files.** Configuration is TOML, job records are JSON, and there is no database or daemon.
- **One process per role.** `host start` runs in the foreground, or detached as an ordinary process.
