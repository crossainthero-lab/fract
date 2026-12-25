# fract-pay-solana conformance record

Adapter: native SOL (9 decimals), prepaid mode only. Channels are not supported.

## Localnet (PASS)

Environment: Agave `v4.5.2` `solana-test-validator`, fetched from
`https://github.com/anza-xyz/agave/releases/download/v4.5.2/solana-release-x86_64-unknown-linux-gnu.tar.bz2`
(sha256 `57705a1dc97306cdf5c43026c0b4baaa99c3b4601fc07c40dd42abc0f38a3933`, matching the GitHub asset digest),
extracted to `~/.cache/fract-devtools/agave-v4.5.2/`. The archive was deleted after extraction.

Command:

```
cargo test -p fract-pay-solana --test localnet -- --nocapture
```

Run output (localnet, the run that passed):

```
validator healthy after 501.472199ms at http://127.0.0.1:42221
airdrop 3R49iwrMDcTU2Fem86sThAoAP7YTikrB1QzS6C3fMFTjgpN9vZfEF3USgeJSchwFHdgnZqpw2jNKfdo36S8oE1uy
CONFORMANCE_REPORT {"transactions":[["prepaid: Send 0.01 SOL to the host","61ZL4za4Fq9V17ZqKfTTDjc7RuQWjJeefnQo6stmDcm2mCxBz56WrGfogTeVZfu2e77Ee97gXq2eHX9GZKyZVZxq"]],"passed":["addresses, balance, fee estimate","prepaid: paid, verified, wrong reference and payee rejected"]}
test prepaid_conformance_on_localnet ... ok
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 1.44s
```

Also checked by the same test: a localnet endpoint labelled `devnet` is refused by the genesis-hash check.

## Devnet (FAIL, faucet closed)

Command (ignored by default):

```
cargo test -p fract-pay-solana --test devnet -- --ignored --nocapture
```

Endpoint: `https://api.devnet.solana.com`. Fresh throwaway client key, `requestAirdrop` of 1 SOL.
Three attempts, each refused with the same error:

```
DEVNET airdrop attempt 1: requestAirdrop: RPC error {"code":410,"message":"The RPC faucet is closed on this cluster. Request test SOL at https://faucet.solana.com"}
DEVNET airdrop attempt 2: requestAirdrop: RPC error {"code":410,"message":"The RPC faucet is closed on this cluster. Request test SOL at https://faucet.solana.com"}
DEVNET airdrop attempt 3: requestAirdrop: RPC error {"code":410,"message":"The RPC faucet is closed on this cluster. Request test SOL at https://faucet.solana.com"}
test prepaid_conformance_on_public_devnet ... FAILED
```

No devnet transaction was sent, so no devnet signature exists. The devnet flow is unverified.
Re-run it with a funded client key (or once the faucet is open) before relying on devnet.

## Unit tests (PASS)

```
cargo test -p fract-pay-solana --lib
test result: ok. 6 passed; 0 failed
```

Covers compact-u16 lengths, a hand-assembled 187-byte transfer+memo message, signature verification,
keypair formats (JSON array and base58), mainnet refusal, and the Solana Pay URI.

## Limitations

- Devnet is not verified (faucet closed, see above).
- Mainnet is refused by `guard_mainnet` and the genesis check; it was never contacted.
- Only top-level instructions are read in `verify_prepaid`; a transfer made by an inner instruction is not counted.
- Fee and rent figures are constants (5000 lamports per signature, 890880 lamports rent-exempt minimum); they are not queried.
- The adapter builds legacy transactions only, with one signer.
