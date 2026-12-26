# Networking

This describes how FRACT nodes find each other and move data. It covers the protocol as implemented in `crates/fract-net`, with the message types in `crates/fract-core/src/proto.rs`. For how to run a relay or bootstrap node, see [relays.md](relays.md).

No node is special. A bootstrap node is any node whose address you were given. A relay is any node run with relaying turned on. Peers you have seen before are remembered, so later starts need neither.

## Identities

Each node has one Ed25519 key. Its peer id is derived from the public key. There are no accounts.

The key is created on first use and stored at `$FRACT_HOME/<role>/identity.key` (default `FRACT_HOME` is `~/.fract`), with mode 0600. The roles are `node` (`fract node run`, `fract relay start`), `host` and `client`. Deleting the key gives the node a new peer id.

Signed messages carry a domain tag, so a signature made for one kind of message does not verify as another.

## Transports

- **TCP, Noise and Yamux.** TCP with `nodelay` set, encrypted with Noise and multiplexed with Yamux.
- **QUIC.** UDP, with `/quic-v1` addresses.
- **DNS names.** `dns4`, `dns6` and `dns` addresses are resolved.
- **Relay circuits.** Described under Relays below.
- **Other libp2p nodes.** Peers with RSA identities are accepted, so a public libp2p node that offers circuit relay, such as an IPFS bootstrap node, can be used as a relay. Such a node does not take part in FRACT's DHT, and usually cuts a relayed connection after a small amount of data.
- **IPv4 and IPv6.** The default listen addresses cover both. An IPv6 listener that fails is logged and skipped (`crates/fract-net/src/lib.rs:349`). An IPv4 failure stops the node.

Default listen ports are 4600 for `fract node run` and `fract relay start`, and 4610 for a host (`crates/fract-cli/src/netcmd.rs:53`, `crates/fract-host/src/config.rs:198`). A client listens on random ports. Idle connections are kept for 60 seconds, so a relayed peer can be hole punched.

A node in a private network uses TCP only. See Private networks below.

## Protocol names

| Name | Used for |
| --- | --- |
| `/fract/kad/1.0.0` | Kademlia DHT |
| `/fract/id/1` | Identify. The agent string is `fract/<version>` |
| `/fract/rpc/1` | Request and response, JSON, 60 second timeout |
| `/fract/files/1` | File transfer stream |
| `fract/ads/1` | Gossip topic for advertisements |
| `/fract/providers/1` | DHT key under which hosts announce themselves |
| `/libp2p/circuit/relay/0.2.0/hop` | Relay hop, from libp2p |

AutoNAT, DCUtR, ping and relay come from libp2p.

## DHT

The DHT is Kademlia, with the protocol name above. A node serves the DHT (server mode) unless it is client-only. A node with no listen addresses and no relays is client-only. A node that AutoNAT finds private stops serving the DHT, unless it is a relay or has external addresses configured (see NAT detection below).

Two kinds of record are stored:

- **Advertisement records.** Each host stores its signed advertisement under the key `/fract/ad/` followed by its peer id bytes. The value is the advertisement as JSON.
- **Provider records.** Each host announces itself under `/fract/providers/1`, so a search can list the hosts.

Records are kept for at most 3600 seconds. A record is stored only if it validates. An advertisement record must be signed by the peer its key names.

## Signed advertisements

A host describes itself in an advertisement: name, region, addresses it can be dialled on, GPUs and their rates, CPU cores, RAM, disk, the workload kinds and container images it allows, models, maximum job length, upload limit, open slots and security level. It is signed with the host's key under the domain `ad`.

A received advertisement is accepted only if all of these hold (`check_ad`, `crates/fract-net/src/lib.rs:184`):

- It is at most 32 KiB.
- The signature is valid.
- Its `peer` field names the signer.
- It has not expired, and its `issued` time is at most 120 seconds in the future.
- Its lifetime (`expires` minus `issued`) is at most 3600 seconds.
- It lists at most 32 addresses and at most 64 GPUs.
- Each GPU has at most 4,194,304 MB of VRAM and a model name of at most 128 characters. CPU cores are at most 4096.

A newer advertisement replaces an older one from the same host. Newer means a higher `seq`. Nodes keep at most 4096 advertisements.

Advertisements expire, and the network does not renew them. The host re-signs when its details change, and again when its current advertisement is more than a third of its lifetime old (`crates/fract-host/src/engine.rs:385`).

Withdrawing an advertisement only removes it from the withdrawing node's own DHT record and stops its provider announcement. No message tells other nodes. Copies they hold stay until they expire.

## Gossip

Each node subscribes to `fract/ads/1`. Its own advertisement is published there when it is set, and when a new peer subscribes.

A gossip message is accepted if it parses and passes `check_ad`. It is then stored, and the addresses it lists are added to the peer store. A message that fails validation is rejected. A message from a peer over its gossip rate limit is ignored, not rejected. Messages are at most 64 KiB.

## Peer exchange

When a node identifies a server (a node that serves the DHT), it asks for that server's peers, if its address book holds fewer than 200 entries. The reply carries up to 32 addresses. These come from up to three listen addresses of each known server, and from the server's own address book, limited to addresses that have worked. The receiver notes them in its address book. It does not dial them.

## Address book

Each role keeps its addresses in `peers.json` under its own directory. For a relay or node, this is `~/.fract/node/peers.json`.

- It holds at most 500 addresses. Each entry records when a connection last worked, how many failures it has had in a row, and when it may next be tried.
- Each peer may have at most four addresses. A working address takes the place of the peer's least recently seen one when the peer is already at four.
- The book is saved about every 30 seconds and on shutdown, so the backoff times survive a restart.

**Backoff.** After each failure the address waits 5 × 2^failures seconds, capped at 1800 seconds. A successful connection clears the count. An address is dropped after more than 30 failures in a row.

**Reconnecting.** While a node has fewer than two connected peers, it tries up to eight addresses from the book every five seconds. Only addresses whose backoff has passed are tried, most recently good first (`crates/fract-net/src/lib.rs`, `reconnect`).

**Bootstrap independence.** Configured bootstrap addresses are noted in the book and dialled on start, along with up to 16 remembered addresses that are due. Once a node has remembered peers, it no longer needs a bootstrap node to start.

## Dialling

A node dials each peer once per attempt, with all of that peer's known addresses together. It does not dial the same peer again while a dial is in progress.

Addresses from the address book, bootstrap configuration and peer exchange are dialled but are not added to the Kademlia routing table. Identify adds the listen addresses of a server, and mDNS adds the addresses it finds, to the routing table. Addresses learned from advertisements are kept with the swarm's peer addresses, not in the routing table.

## Discovery

`discover` collects current advertisements in three steps:

1. It waits, up to its time limit, until the node has a connection, then asks the DHT for the hosts that provide.
2. Provider results are streamed as they arrive. If the DHT query times out, the hosts found so far are kept. While none has been found and time remains, the question is asked again, since the first peer to connect may not be part of FRACT's DHT.
3. Up to 200 providers are asked, 32 at a time, for their advertisement. A host is asked directly first. If it does not answer, its advertisement is read from the DHT, and up to 12 addresses from that record are added to the peer's addresses. An advertisement is used only if it is signed by the provider that returned it.

Advertisements that pass are stored in the node's cache.

**Dead connections.** A connection whose ping fails (every 15 seconds, with a 20 second timeout) is closed. A peer that changed address would otherwise leave a connection that a relay keeps using.

**Partition recovery.** A node cut off from everyone uses the reconnect loop above. The DHT bootstraps again every 30 seconds. The node republishes its advertisement on the same 30 second cycle.

## NAT detection

AutoNAT asks peers it has identified whether they can dial it back. The first check runs three seconds after start, and retries every 30 seconds. The result is `public`, `private` or `unknown`, and `fract network status` shows it.

## Relays

**Reservations.** A node behind NAT listens on `<relay address>/p2p-circuit`. Peers that want to reach it dial it through the relay. A node holds one reservation per relay peer.

**Configured relays.** Each address in `relays` gets a reservation once its peer identifies. Configured relays are kept connected every 30 seconds.

**Automatic selection.** A node behind NAT, with auto-relay on and no relays configured, picks relays itself. It takes up to two relays from the addresses in its address book that have worked, whose peer offers relay hops, and that are not already in use. A pending reservation counts towards the two. It looks when AutoNAT says private, when a peer offering relay hops identifies, and every 30 seconds. A reservation that closes is replaced at the next of those checks.

**Hole punching.** Once a relayed connection exists, DCUtR tries to upgrade it to a direct connection. The number of successes and failures is reported in `fract network status`. There is no setting for it.

**Relay fallback.** If hole punching fails, traffic stays on the relay. This is usual when both ends are behind a symmetric NAT. The connection is then listed as relayed.

**Relay limits.** A relay enforces the limits below. The first five can be set by the operator with `fract relay start` (see [relays.md](relays.md)). The rest are libp2p defaults that FRACT does not change.

| Limit | Default | Bounds |
| --- | --- | --- |
| `max_reservations` | 64 | Peers that may hold a reservation at once |
| `max_circuits` | 64 | Relayed connections carried at once, in total |
| `max_circuit_secs` | 3600 | Lifetime of one relayed connection |
| `max_circuit_mb` | 64 | Data moved on one relayed connection, in MiB |
| `max_circuits_per_peer` | 16 | Relayed connections carried at once, for each peer (`--max-circuits-per-peer`) |
| reservation length | 1 hour | How long a reservation lasts (libp2p default) |
| reservations per peer | 4 | Reservations one peer may hold (libp2p default) |
| circuit rate | per peer: 120 at once, then one every 2 s; per IP: 240, then one a second | Relayed connections requested |
| reservation rate | libp2p defaults: per peer 30, then one every 2 minutes; per IP 60, then one a minute | Reservation requests |

Every node, relay or not, applies these connection limits: 64 pending incoming connections, 256 established incoming, and 8 per peer.

## Private networks

A private network is joined with a 64-hex-character pre-shared key (`fract network key` makes one). Every TCP connection is first encrypted with that key, using libp2p's pnet, so a node without the key cannot complete a connection or send a message. QUIC is not used. Addresses that include UDP are skipped.

Relays in the network must have the key too, via `--network-key` or `FRACT_NETWORK_KEY`. Members all trust each other with the key.

## Rate limits

- **Requests from a peer.** Each peer has a bucket of 50 requests, refilled at 20 per second. A request over the limit gets an error with code `rate_limited`.
- **Gossip and stored DHT records from a peer.** Each peer has a bucket of 100 messages, refilled at 20 per second. A message over the limit is ignored.
- **Connections.** As above, in the relay limits.
- **Buckets are per identity.** A new identity gets a new bucket. These limits guard against careless or buggy peers, not against Sybil attacks.

A host can cap its file transfer speed with `upload_limit_mbps`. One megabit per second is 125,000 bytes per second. The cap applies to both directions of a transfer.

## File transfer

A transfer uses its own stream, `/fract/files/1`, and carries one file per stream. The stream opens with one JSON header line of at most 4096 bytes, and then the raw bytes follow.

- **Upload (`Put`).** The client names the job, the path and the size. The host checks the file belongs to the job's agreement and that the size matches. It replies with how many bytes it already holds, and the client sends only the rest. The host stores the bytes in a partial file. It moves the file into the job only after the SHA-256 matches the agreed hash.
- **Download (`Get`).** The client names the job, the path and the byte offset it already has. The host replies with the full size and sends the bytes from the offset. The client verifies the SHA-256 of the whole file against the job record. Only then does it replace any existing file.
- **Resumption.** A partial file is kept when a stream fails, so the next attempt continues from it. A partial file that is larger than the expected size is discarded. A file that fails its hash check is deleted.
- **Stalls.** A transfer with no progress for 60 seconds is abandoned. The same limit applies to waiting for a header.
- **Paths.** Paths must be relative, use forward slashes, and contain no `..`, empty or `.` segments, backslashes or control characters.

## Limitations

- **Discovery needs a way in.** A node finds others through a configured bootstrap address, a remembered address, or a LAN with mDNS on. Without one of these it finds nobody.
- **Sybil and eclipse attacks.** The DHT and gossip are open. Anyone can run many nodes, and a node can be surrounded by peers that hide the rest of the network. Rate limits and connection limits make this harder but do not prevent it. Nothing here defends strongly against it.
- **Advertisements prove authorship, not hardware.** A valid signature shows which key signed an advertisement. It does not show that the GPUs, RAM or other claimed hardware exist, or that the host is honest about them.
- **Relays see metadata.** A relay sees which peers connect to which, and how much they send. It cannot read the content, which is encrypted end to end.
- **Symmetric NAT at both ends.** Hole punching fails, so traffic stays on the relay. It is then subject to the relay's limits: the connection is cut after `max_circuit_secs` or `max_circuit_mb`, and the number of circuits is capped.
- **Private network members are all trusted.** Anyone with the key can join, and every member can reach every other member. The key cannot be revoked for one member. Changing it means a new network.
- **Withdrawn hosts linger.** Other nodes keep a withdrawn host's advertisement until it expires, up to an hour.
