# Protocol, version 1

Peers are libp2p nodes identified by an Ed25519 key. Transports are TCP with Noise and yamux, and QUIC. Messages are JSON.

## Protocols

| Name | Carries |
|---|---|
| `/fract/kad/1.0.0` | Kademlia; hosts are providers of the key `/fract/providers/1` |
| `fract/ads/1` | gossipsub topic for advertisements |
| `/fract/rpc/1` | request and response |
| `/fract/files/1` | one file upload or download per stream |

Also used: identify, ping, mDNS, circuit relay v2 and DCUtR.

## Signed envelope

```json
{ "body": "<JSON text>", "key": "<base64 public key>", "sig": "<base64 signature>" }
```

The signature covers `"fract/1/" + domain + 0x00 + body`. Domains: `ad`, `quote`, `agreement`, `receipt`, `attestation`. The signer's peer id is derived from `key`; a receiver must check it is the peer it expects.

## Advertisement

Signed by the host. Holds name, region, addresses, GPUs with prices and accepted assets, CPU price, workloads, images, models, limits and free job slots. Receivers drop advertisements that are expired, live longer than an hour, exceed 32 KB, or are not signed by the peer they name. An advertisement is a hint; only a quote binds.

## A job

| Step | Request | Reply | Notes |
|---|---|---|---|
| 1 | `quote` | `quote` (signed) | Workload, resources, asset. The quote names the client, fixes price and ceiling, and expires. |
| 2 | `accept` | `accepted` | Signed agreement: quote id and digest, workload, input hashes. |
| 3 | `open_channel`, then `voucher`; or `prepay` | `status` | The host reads the chain before counting anything. |
| 4 | file streams | | Accepted only once paid; sizes and SHA-256 must match the agreement. |
| 5 | `status`, `logs`, `voucher`/`prepay`, `infer`, `cancel` | | |
| 6 | `finish` | `status` | The client has sent its final or release voucher. |
| 7 | file streams | | Released once what is due is covered. |
| 8 | `receipt` | `receipt` (signed) | Time, amounts, outcome, output hashes. |

Every request about a job must come from the client that made it.

## Job states

`pending_approval` → `awaiting_payment` → `awaiting_inputs` → `queued` → `running` ⇄ `paused` → `succeeded`, `failed` or `cancelled`.

A job the host cancels, or loses to its own fault or restart, costs the client nothing.

## Files

A stream opens with one JSON line, `put` or `get` with job, path and size, followed by the bytes. Paths are relative, without `..`, backslashes, colons or control characters.

## Ratings

`rate` stores an attestation: the client's signature over a host-signed receipt and a positive or negative mark. `attestations` returns them. A reader verifies both signatures and that the receipt names the rater as its client.

## Settlement data

- **EVM**: vouchers are EIP-712 signatures over channel id and cumulative amount.
- **BTC and LTC**: a voucher is the client's signature over the settlement transaction. Script:
  `IF <host_key> CHECKSIGVERIFY <client_key> CHECKSIG ELSE <expiry> CHECKLOCKTIMEVERIFY DROP <client_key> CHECKSIG ENDIF`
- **SOL**: the reference is an SPL memo on the transfer.
- **XMR**: the proof is `get_tx_proof` output with the reference as its message.
