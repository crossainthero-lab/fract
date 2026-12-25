# EVM adapter conformance

Verified against a local anvil chain (chain id 31337). Development networks only.

## Command

```
cargo test -p fract-pay-evm --test anvil -- --nocapture --test-threads=1
```

anvil binary: `~/.cache/fract-devtools/foundry/anvil` (Foundry 1.5.1-stable, from the official
`foundry_stable_linux_amd64.tar.gz` release asset; sha256 `9cb14a30fa95c1af1cbeb035272baec0e85298dc18e6a45ca7236eca5ce95474`).
Override with `FRACT_ANVIL=/path/to/anvil`. If anvil is missing the test prints a SKIP line and passes.

## Output

```
CONFORMANCE-TX FTT | prepaid: Send 1 FTT to the host: token transfer to the token contract, send 0 ETH | 0x30b590b21ac39ed434b247f947bcd0442f88a4c987aa45cf4e32a8717d25ea56
CONFORMANCE-TX FTT | channel open: Approve the channel contract to take 1 FTT | 0x3fb5a97673a9aca68e4bdc593777ddccc0cf7701770010897c7701ecdc188988
CONFORMANCE-TX FTT | channel open: Deposit 1 FTT into the channel | 0x8880a9d2c76393e45ce9cbe6f20993aae7bfdcf6fa5313c69b7eda469344265d
CONFORMANCE-TX FTT | channel settle | 0xbda75891e729f419edf6b72ff2d2b08eb50831703625610755ecfeca6286eba2
CONFORMANCE-TX FTT | refundable channel open: Approve the channel contract to take 1 FTT | 0x7c06235a4c19e18fb6bb61dc4b3b67c198f9b42e2b327002bf3cde612e2274a6
CONFORMANCE-TX FTT | refundable channel open: Deposit 1 FTT into the channel | 0x0866bdc9743ce3c86707e8ff3ccbbef4d1e6bb9534379ab9b80558eafa95c965
CONFORMANCE-TX FTT | channel refund | 0x86caca5ad82172d8658416014834ce22b151c3e7faf5643edc533086d95b8a8a
CONFORMANCE-PASS FTT | addresses, balance, fee estimate
CONFORMANCE-PASS FTT | prepaid: paid, verified, wrong reference and payee rejected
CONFORMANCE-PASS FTT | channel: open, vouchers, forgery and overdraw rejected, settle
CONFORMANCE-PASS FTT | channel: early refund rejected, refund after expiry
CONFORMANCE-CONTRACT FTT | FractChannel 0xe7f1725e7734ce288f8367e1bb143e90bb3f0512
CONFORMANCE-TX ETH | channel open: Deposit 0.001 ETH into the channel | 0xd403320fef2b1ea0c75069493e3ca46bd995a861d8e7339f5745ac793fdfc2da
CONFORMANCE-TX ETH | channel settle | 0x5f6f3cdfaa8a0f0b78466cfee2a6d906842dd4b44697c76a3ffeb52ed9b1e2cb
CONFORMANCE-TX ETH | refundable channel open: Deposit 0.001 ETH into the channel | 0x4c11358b5e24a2c202a70462960fdad169dcb463999c8c245786ea82ee9689d4
CONFORMANCE-TX ETH | channel refund | 0xdd4ff0382026d7e8e81682c0bdb1af2134c461f3f06abd57d25a49ef07684e20
CONFORMANCE-PASS ETH | addresses, balance, fee estimate
CONFORMANCE-PASS ETH | prepaid: paid, verified, wrong reference and payee rejected
CONFORMANCE-PASS ETH | channel: open, vouchers, forgery and overdraw rejected, settle
CONFORMANCE-PASS ETH | channel: early refund rejected, refund after expiry
CONFORMANCE-CONTRACT ETH | FractChannel 0x5fbdb2315678afecb367f032d93f642f64180aa3
test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.47s
```

Transaction hashes are the ones anvil returned in that run. Contract addresses are deterministic on a
fresh anvil, so they repeat across runs. Hashes change with every run.

## Contract build

`contracts/evm/FractChannel.sol` and `contracts/evm/TestToken.sol` compiled with solc 0.8.28,
optimizer on, 200 runs, `bytecode_hash = "none"`, `cbor_metadata = false`, via `forge build` 1.5.1.
Creation bytecode is committed as `crates/fract-pay-evm/src/FractChannel.bin` and `TestToken.bin`.
