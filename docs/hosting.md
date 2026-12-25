# Hosting

A host is one machine you own, offering some or all of its GPUs and CPU. Nothing is offered until you run `fract host start`, and nothing keeps running after `fract host stop`. FRACT installs no system service.

## Set up

```sh
fract init --name my-rig
fract wallet connect <currency> --network <network> --address <your receiving address>
fract host configure
```

`configure` with no options asks questions. With options it changes only what you name, which suits scripts. Settings live in `$FRACT_HOME/host.toml` (default `~/.fract`), which you can also edit by hand.

A currency is offered only if a wallet with an address is connected for it.

## GPUs

```sh
fract host hardware
fract host gpu 0 enable
fract host gpu 1 disable                     # keep this one for yourself
fract host gpu 0 price --hourly 2 --denomination AUD
fract host gpu 0 accept SOL,BTC,ETH
fract host gpu 0 max-job-duration 6h
```

Each GPU has its own price, currencies and limits. Changes apply to a running host. GPUs are rented whole.

GPU jobs and CPU-only jobs are priced separately. A host sells time without a GPU only when `--cpu-hourly` is set.

### Renders

Some distributions, Ubuntu and Debian among them, ship a Blender that cannot use the GPU in Cycles. Point the host at an official build from blender.org:

```sh
fract host configure --blender-path ~/blender-5.0.1-linux-x64/blender
```

A render that was sold a GPU and cannot use it fails and costs the client nothing. FRACT never lets it fall back to the CPU.

## Limits

| What | Option | Notes |
|---|---|---|
| Jobs at once | `--max-jobs` | Default 1 |
| Longest job | `--max-job-duration` | Default 6h |
| CPU threads, memory, disk | `--cpu-cores`, `--ram`, `--disk` | What jobs may use in total |
| Upload speed | `--upload-mbps` | For results |
| Temperature | `--max-temperature` | Jobs pause above it, default 85 C |
| Other use of a GPU | `safety.max_foreign_gpu_memory_mb` | Stops offering a GPU while your own programs use more than this |
| Power | `safety.power_limit_w` | Uses `nvidia-smi`, which normally needs root |
| Availability | `--available "sat,sun 00:00-23:59"` | `--available always` clears |

## What may run, and who may rent

- `--workloads blender,python,batch,container,inference` limits job types.
- `--public false` stops advertising and serves only clients on the allow list (`--allow-client <client id>`).
- `--block-client` refuses a client. `--min-completed-jobs` asks for a history with you.
- `--manual-approval true` holds each job until `fract host approve <job>` or `reject`.

A client identity costs nothing to create, so limits on identities do not stop a determined person. For a host that must not be abused, use `--public false`.

## Sandbox

`--sandbox auto` picks bubblewrap, then Docker, then Podman.

- **bubblewrap**: no network, no access to your home directory, a seccomp filter, and CPU, memory and process limits through systemd user scopes. Jobs use the programs installed on your machine.
- **Docker or Podman**: jobs run in images you name with `--python-image`, `--batch-image`, `--blender-image` and `--allow-image`. Images are never pulled for a client. CI runs CPU jobs through Docker. GPU jobs have been tested with rootless Podman.

For GPUs in containers, install the NVIDIA Container Toolkit and, for Podman, generate its device list (`nvidia-ctk cdi generate --output=/var/run/cdi/nvidia.yaml`; recent packages do this themselves). The host tries the GPU in a container when it starts and refuses GPU jobs if that fails.

Read [SECURITY.md](../SECURITY.md) before accepting strangers' code.

## Inference

```sh
fract host configure --model llama3.2 --ollama-url http://127.0.0.1:11434
```

Clients may only use the models you list. Your inference server is not exposed to them; the host forwards prompts.

For a job that rented a GPU, the host asks Ollama whether the model is in video memory and ends the job at no charge if it is not. The model is unloaded when the job ends. OpenAI-compatible servers cannot be asked, so nothing is checked for them.

## Running and money

```sh
fract host start --detach      # logs to $FRACT_HOME/host/host.log
fract host status
fract host jobs
fract host earnings
fract host payments            # includes anything you must send yourself
fract host stop
```

Collecting from a channel costs a transaction. If you stored a signing key, the host submits it. If not, `fract host payments` prints what to send from your own wallet. Do this before the channel expires, or the client can take the deposit back.

## Network

The host listens on TCP and UDP 4610. Behind a router, forward that port, or give `--relay <relay address>`. `--bootstrap <address>` names a peer to join through; on a local network, hosts and clients also find each other by mDNS. There are no built-in bootstrap servers. Anyone can run one:

```sh
fract node run --relay --external /ip4/<public address>/tcp/4600
```
