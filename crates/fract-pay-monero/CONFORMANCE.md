# Monero adapter conformance

Status: **passing** on a private regtest chain (`fract_pay::conformance::run`, prepaid mode).

## Environment

- monerod and monero-wallet-rpc: `Monero 'Fluorine Fermi' (v0.18.5.5-release)`
- Source: `https://downloads.getmonero.org/cli/monero-linux-x64-v0.18.5.5.tar.bz2`
- SHA256 `143522112e46ff2a878e96986302da732fa51a34411e4a3a75e75c3775f82978`, checked against `https://www.getmonero.org/downloads/hashes.txt`
- Extracted to `~/.cache/fract-devtools/monero-0.18.5.5/`; the archive was deleted after extraction.

## Command

```
cargo test -p fract-pay-monero -- --nocapture
```

The test is `tests/regtest.rs::monero_regtest_conformance`. It skips with a message if the binaries are missing. Override them with `FRACT_MONEROD` and `FRACT_MONERO_WALLET_RPC`.

## Chain setup

- `monerod --regtest --offline --fixed-difficulty 1`, random ports, temporary data dir
- `monero-wallet-rpc --disable-rpc-login --allow-mismatched-daemon-version`, no network flag (regtest uses mainnet-format addresses), fresh wallet
- Blocks from `generateblocks`; 200 blocks mined, then the wallet refreshed until funds unlocked
- Host and refund are two fresh subaddresses of the test wallet
- Both processes are stopped by child handle on exit

## Output of the passing run

```
test tests::base58_round_trip_block_sizes ... ok
test tests::mainnet_style_guard ... ok
test tests::rejects_junk_and_bad_checksum ... ok
test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s
wallet primary address: 47Sfkz374Px5Wd185wfpBvDGqvgijypVpYAafYswwATBJAqB1NMg7GDgUB691ZfWuKUQjnHadzQQShKGH4PpupJNCeee6Zk
TX prepaid: Send 0.5 XMR to the host = db83c527221adadd077085d1ab358ed9bd18c395aba6e798f0cbcf060b742844
PASS addresses, balance, fee estimate
PASS prepaid: paid, verified, wrong reference and payee rejected
test monero_regtest_conformance ... ok
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 18.66s
```

Transaction `db83c527221adadd077085d1ab358ed9bd18c395aba6e798f0cbcf060b742844` is the 0.5 XMR prepaid transfer from the test wallet to the host subaddress. It was proved with `get_tx_proof` (message = job reference) and verified with `check_tx_proof`, which rejected a wrong reference and a wrong payee.

## Notes from getting here

- On stagenet at low height, `get_tx_proof` failed with `Failed to calculate transaction hash`. Regtest with `--allow-mismatched-daemon-version` does not hit that error.
- `get_balance` with `address_indices` returns the whole account total at the top level. The adapter reads the matching `per_subaddress` entry.
- The first attempt on regtest failed with `not enough outputs to use`; mining 200 blocks gave the ring enough decoys.

## Not covered

- Channel mode: the adapter is prepaid only, so the suite skips the channel branch.
- Refund-after-expiry: no refund path exists for prepaid.
- The offline run only proves the path on regtest, not stagenet or testnet.
