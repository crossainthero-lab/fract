# Running a bootstrap node or relay

FRACT ships no default bootstrap node and no default relay. Anyone can run one. Relaying and bootstrapping are not charged for: the code has no payment on either path. The protocol these nodes take part in is described in [networking.md](networking.md).

A bootstrap node helps new nodes find the network. A relay carries traffic for peers that cannot be reached directly, because they sit behind NAT. Both are ordinary nodes. Any node can do either job.

## The two commands

```sh
fract node run     # a plain node: DHT and bootstrap, and optionally a relay
fract relay start  # a node that relays, with limits you can set
```

Both run until interrupted, and stop cleanly on `SIGINT` or `SIGTERM`. Both print the addresses they listen on, each ending in `/p2p/<peer id>`. That is the address others use to join you.

A plain node serves the DHT and answers requests about attestations. It does not host compute. `fract node run --relay` adds relaying with the built-in limits. `fract relay start` is the way to set the limits.

## Flags

These are the flags for `fract relay start`. `fract node run` takes the first four, plus `--relay`.

| Flag | Default | Meaning |
| --- | --- | --- |
| `--listen <multiaddr>` | `/ip4/0.0.0.0/tcp/4600`, `/ip4/0.0.0.0/udp/4600/quic-v1`, `/ip6/::/tcp/4600`, `/ip6/::/udp/4600/quic-v1` | Addresses to listen on. Repeatable. Passing it replaces the defaults |
| `--bootstrap <multiaddr>` | none | Other nodes to join, each ending in `/p2p/<peer id>`. Repeatable |
| `--external <multiaddr>` | none | Public address this node is reachable on, if it cannot detect it. Repeatable |
| `--network-key <hex>` | none | Key of a private network, 64 hex characters. Also read from `FRACT_NETWORK_KEY` |
| `--max-reservations <n>` | 64 | Peers that may hold a reservation through this relay at once |
| `--max-circuits <n>` | 32 | Relayed connections carried at once |
| `--max-circuits-per-peer <n>` | 4 | Relayed connections carried at once for any one peer |
| `--max-circuit-mb <n>` | 64 | Data one relayed connection may move before it is cut, in MiB |
| `--max-circuit-secs <n>` | 3600 | How long one relayed connection may last before it is cut |

`fract node run` takes `--listen`, `--bootstrap`, `--external` and `--network-key`, and `--relay`, which is off by default. With `--relay`, the four limits above take their defaults, and there are no flags to change them.

Both commands read `FRACT_HOME` (default `~/.fract`). Use `--home` to override it for one run. Their state lives in `$FRACT_HOME/node/`: the key in `identity.key`, and the remembered peers in `peers.json`.

## Ports

Open these on the machine and on any firewall or router in front of it:

- TCP 4600, for connections.
- UDP 4600, for QUIC.
- The same ports over IPv6, if the machine has IPv6 and you keep the default listen addresses.

If you change `--listen`, open the ports you named instead. A private network uses TCP only, so UDP can stay closed.

If the machine is behind NAT with port forwarding, pass `--external` with the public address, such as `/ip4/<public ip>/tcp/4600`. Otherwise peers cannot dial the address you print.

## What the relay limits bound

The limits cap how much relay work the node takes on. They do not cap bandwidth in total.

- `--max-reservations` caps how many peers may be reached through you at once. Each one holds a reservation while it is behind NAT.
- `--max-circuits` caps the relayed connections in progress at once, across all peers.
- `--max-circuit-secs` and `--max-circuit-mb` cap a single relayed connection. Once either is reached it is cut, and the peers can reconnect.

Each peer is limited to four relayed connections at once, which is not configurable from the command line. Each peer may hold four reservations, and reservations last an hour. Requests are rate limited per peer and per IP address. Every node caps incoming connections at 256 established and 64 pending, and 8 per peer. These are in [networking.md](networking.md#relays).

A relay cannot read the content of the connections it carries. It can see which peers connect to which, and how much they send.

## Running it under systemd

This is an optional example. Install it yourself, if you want the node to start on login. FRACT installs no service. Adjust the path to `fract`, and the external address.

Save this as `~/.config/systemd/user/fract-relay.service`:

```ini
[Unit]
Description=FRACT relay
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
Environment=FRACT_HOME=%h/.fract
ExecStart=/path/to/fract relay start --external /ip4/203.0.113.7/tcp/4600 --external /ip4/203.0.113.7/udp/4600/quic-v1
Restart=on-failure

[Install]
WantedBy=default.target
```

Then:

```sh
systemctl --user daemon-reload
systemctl --user enable --now fract-relay.service
journalctl --user -u fract-relay.service -f
```

To keep it running when nobody is logged in, run `loginctl enable-linger "$USER"` once. Stop it with `systemctl --user stop fract-relay.service`. Stopping sends `SIGTERM`, which saves the peers file and exits.

## Letting others use your node

Give people the address printed at startup. It has this form:

```
/ip4/<public ip>/tcp/4600/p2p/<peer id>
```

Others add it with:

```sh
fract network bootstrap add /ip4/<public ip>/tcp/4600/p2p/<peer id>
```

This saves the address to their `client.toml`, and to their `host.toml` if they have one. A running host picks it up when restarted. A host that should reach peers through your relay uses:

```sh
fract host configure --relay /ip4/<public ip>/tcp/4600/p2p/<peer id>
```

To check your node from another machine, run `fract network diagnostics --peer <address>`. It reports whether the address is reachable and which path it used.

## What is not configured for you

FRACT has no built-in bootstrap address and no built-in relay. `fract network bootstrap list` says so when nothing is configured. Each node joins through the addresses it was given, or the ones it remembers. Once others add your address, your node is one of those entry points.
