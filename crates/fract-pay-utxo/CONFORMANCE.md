# fract-pay-utxo conformance

Run against real `bitcoind` and `litecoind` on regtest (`-txindex=1`, `-listen=0`, a
private datadir and a random RPC port per run). Transaction ids are regtest ids from one
run; they differ on every run.

## Node binaries

Official release tarballs, checked against the published SHA256 sums, unpacked into
`~/.cache/fract-devtools/` (not installed system-wide):

| Node | Version | Tarball | SHA256 (matches published sums) |
| --- | --- | --- | --- |
| Bitcoin Core | 32.1 | `bitcoin-32.1-x86_64-linux-gnu.tar.gz` (bitcoincore.org) | verified against `SHA256SUMS` of `bitcoin-core-32.1` |
| Litecoin Core | 0.21.5.8 | `litecoin-0.21.5.8-x86_64-linux-gnu.tar.gz` (download.litecoin.org) | `43200c9f9d65ebc126ea5833ca9429e144c4b3273da6bb9f4e89fd7450ab1be9`, verified against `SHA256SUMS.asc` |

## Command

```
cargo test -p fract-pay-utxo --test regtest -- --nocapture --test-threads=2
```

Set `FRACT_BITCOIND` / `FRACT_LITECOIND` to use other binaries. Without a binary the
matching test prints `SKIP` and passes.

## Result

```
test litecoin_regtest_conformance ... ok
test bitcoin_regtest_conformance ... ok

test result: ok. 2 passed; 0 failed; 0 ignored
```

Pass lines, identical for BTC and LTC:

- addresses, balance, fee estimate
- prepaid: paid, verified, wrong reference and payee rejected
- channel: open, vouchers, forgery and overdraw rejected, settle
- channel: early refund rejected, refund after expiry
- node-wallet prepaid payment (OP_RETURN) funded, signed and broadcast by the node, verified

## Transactions (BTC, regtest)

| Step | txid |
| --- | --- |
| prepaid: pay BTC to the host with a reference | `305876ff1038177841e599fb5b549fcb722ab988693fb67f3bc0ab9611ceec59` |
| channel open: fund the BTC payment channel | `1c4755f15adbc733cc0158380f640da1a8db8abd46fb71e36e90d17f69d44f60` |
| channel settle | `b756f7a880e14c978f4c4ff8364c9735a13acb6739d2572628a1881c21c3fce0` |
| refundable channel open: fund the BTC payment channel | `8ada4701e1f4349c3f9a4b6cb32fa16df78590850d6bc47feec3f57bc898f54e` |
| channel refund | `66495025ab8cbdf64404a7bce3fd1bef627b5a1f37c3178ac9cafdc1b939b4ab` |
| node-wallet prepaid (OP_RETURN) | `04170940a8555b4599666507cf08a9cf4f831b076909fc4f487404a7d4fd83c4` |

## Transactions (LTC, regtest)

| Step | txid |
| --- | --- |
| prepaid: pay LTC to the host with a reference | `562f8a7d64c01a9d5d4bef52a2ebdbc2d2abd15d1c8e2b0b84128f741e3c54de` |
| channel open: fund the LTC payment channel | `f04b4a269af4fa5f41abccebb4f80059e64143b97f5aa2d01bc9218b6bef7234` |
| channel settle | `9fd3625eb57d8d1f8d2ccb4acf73fc2eea6eba1f846e20a5c3720e0828ce6ded` |
| refundable channel open: fund the LTC payment channel | `61616cd6475c7523ed7c10f17fa8b8da6785f63dfc60ab018acdf44ed17f64de` |
| channel refund | `3531dbc53ac89de0da8a7615283198e27b36a468ab82295dccda4d16f97b690a` |
| node-wallet prepaid (OP_RETURN) | `cdf55000fb9ce6571f2855acacf7b0a99a918d84118a3373bbece7c6d1f7ae02` |

## Not covered by the suite

- Testnet, signet, and any mainnet path (mainnet is refused by `guard_mainnet`).
- Settlement or refund through a running multi-party host/client exchange.
- Node-wallet channel settlement and refund (the code takes no wallet key for these).
- Reorgs, RBF, fee spikes, and mempool eviction.
