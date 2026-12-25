# Renting

## Set up

```sh
fract init --bootstrap <address of any peer>     # not needed on the same local network
fract wallet connect <currency> --network <network> --import-key
```

`--import-key` reads a signing key from standard input and stores it encrypted, so payments are automatic. Leave it off and FRACT prints each transaction for you to send from your own wallet. A passphrase comes from `FRACT_PASSPHRASE` or a prompt.

## Find a host

```sh
fract search
fract search --gpu RTX-4090 --min-vram 24GB --currency BTC --sort cheapest
fract search --workload blender --max-hourly 5 --region au --json
```

Sort by `cheapest`, `fastest`, `best-value` (default), `latency` or `reputation`. "Fastest" is an estimate from the GPU model, not a benchmark. Prices are converted into your `reference_currency` for comparison.

"Your record" is your own history with a host. "Other clients" counts ratings held by your bootstrap nodes. Those ratings can be faked and do not affect sorting.

## Run

```sh
fract run python train.py --input ./data --gpus 1 --max-duration 2h -- --epochs 3
fract run blender scene.blend --frames 1-48 --split 4
fract run ollama --model llama3.2 --prompt "..."
fract run ollama --model llama3.2                          # interactive
fract run ollama --model llama3.2 --serve 127.0.0.1:11500  # local /api/generate
fract run batch --input ./in -- ./process.sh
fract run container my-image -- ./entry.sh
```

A job reads its files from the working directory and writes results into `$FRACT_OUTPUT_DIR`. Results are checked against the hashes the host signed and saved to `--out` (default `fract-results`).

Before anything is spent you see the host, the hardware, the rate, the most you can pay, how it settles and what protection you have. `--quote-only` stops there. `--budget` refuses quotes above a figure. `--yes` accepts without asking.

`--max-duration` sets the ceiling: the job stops there, and a channel deposit equals its price.

`--provider <name>` picks a host, `--peer <address>` reaches one directly (needed for private hosts). If a host fails or drops the job, another is tried (`--retry`, once by default). With a prepaid currency, what you already sent the first host is not returned automatically.

## Afterwards

```sh
fract jobs
fract logs <job> -f
fract cancel <job>
fract attach <job>      # after closing your terminal: keep paying, fetch results
fract download <job>
fract refund <job>      # take back an unsettled channel deposit after expiry
fract rate <job> good
fract wallet history
```

Keep the client running, or `attach` soon: a host stops work when payments stop.

Ctrl-C cancels the job and settles. Press it twice to leave without settling.

## A remote GPU is not a local one

Your files are copied to the host and your program runs there. FRACT does not make a remote GPU appear as a device on your computer.
