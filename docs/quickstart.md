# Quick start

Get FRACT running locally, then configure a host or connect to a provider on your own network.

## Install

Linux, with a current Rust toolchain (tested with 1.97). To host, you also need [bubblewrap](https://github.com/containers/bubblewrap) (`apt install bubblewrap`), rootless Docker or Podman, or QEMU with KVM.

```sh
git clone https://github.com/crossainthero-lab/fract
cd fract
cargo install --path crates/fract-cli
```

Or take a static x86_64 or aarch64 binary from [Releases](https://github.com/crossainthero-lab/fract/releases).

## Run a local host and client

This runs a host and a client against a local mock chain using separate state directories. No real cryptocurrency is needed. Use three terminals.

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

## Next steps

- [Configure your host](hosting.md) — hardware, pricing, wallets, availability and resource limits.
- [Rent compute](renting.md) — discover providers, approve quotes and submit jobs.
- [Run a network](networking.md) — bootstrap peers, private networks and connectivity.
- [Operate a relay](relays.md) — connect peers that cannot reach each other directly.
- [Command reference](cli.md) — full commands and options.
- [Payment methods](payments.md) and [security profiles](security.md) — review the settlement and isolation model before configuring a host.
