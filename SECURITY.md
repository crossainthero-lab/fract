# Security

FRACT is early software that has not been independently audited. Treat it accordingly: no real money, and no strangers' code on a machine whose contents matter.

## Reporting

Use GitHub's private vulnerability reporting on this repository (Security → Report a vulnerability). Please do not open a public issue for something exploitable.

## What is assumed

Every peer, workload and host is untrusted. A host runs code it did not write; a client relies on a machine it cannot inspect.

## What protects a host

A security profile, which the host must be able to meet or it takes no work. The default, `restricted`, runs jobs unprivileged, without network, in bubblewrap or a rootless container with limits; `isolated` gives each job its own virtual machine. What each does and does not guarantee, and what testing found, is in [docs/security.md](docs/security.md).

- Inputs must match agreed sizes and hashes. Paths are validated; output collection ignores symlinks.
- Requests are rate limited, job requests are accepted only from their own client, and quotes, transfers and unpaid reservations are bounded.

## What does not

- **A sandbox is not a virtual machine.** A kernel or driver vulnerability can let a job out. GPU jobs reach the NVIDIA kernel driver directly, under every profile that allows a GPU.
- **GPU containers have a writable root**, which NVIDIA's container hooks need. The container is deleted afterwards.
- **GPU memory is not wiped** by FRACT between jobs.
- **The host process has your user's access**, including to a rootless container engine.
- **Identities are free.** Allow and block lists and reputation do not stop someone who makes new keys. Unpaid reservations are limited per identity, so many identities can still occupy a public host's slots.
- **Clients can waste a host's time** within the payment window before the host pauses the job.

## What protects a client

- Quotes are signed and checked against what was asked and your budget.
- Payment stays at most about one window ahead of use, and time is checked against your own clock.
- Channels refund after expiry. Downloads are verified against signed hashes.

## What does not

- A host can read your inputs, model prompts and outputs. There is no confidential computing here.
- A host can return wrong results. Nothing proves computation.
- A channel host can redeem the highest total you signed, even if a later, lower one was exact.
- Prepaid currencies have no escrow.
- Exchange rates come from public APIs; several are compared where available.

## Keys

The peer identity key and configuration are readable only by your user. Imported signing keys are encrypted with a passphrase. Single-channel session keys are stored unencrypted in job records. Anyone running as your user can read your files, including a job that escapes its sandbox.

## Privacy

Advertisements publish your machine's hardware, prices and network addresses to anyone. Payments are visible on their chains (less so for Monero). Ratings carry both parties' identities.
