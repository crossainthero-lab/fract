# Payments

Money goes from the client's wallet to the host's address, or into a contract or script that only those two can spend from. FRACT holds nothing, takes no fee and runs no payment server.

Every test so far used a local development chain. Real-money networks are refused unless a wallet is connected with `--allow-mainnet`, which you should not do yet.

## Two ways to settle

### Payment channel (BTC, LTC, ETH, ERC-20)

The client locks a deposit, equal to the quote's ceiling, in a script or contract. While the job runs it signs running totals ("vouchers"), about 30 seconds ahead of use. The host redeems one voucher on chain; the rest returns to the client. When nothing is owed, the client signs a zero voucher so the host can return the whole deposit.

| Risk | Outcome |
|---|---|
| Client stops paying | The job pauses, then ends. The host keeps the last voucher. |
| Host takes more than was used | Possible up to the highest total the client signed, about one payment window beyond use. Never more. |
| Host disappears | The client reclaims the deposit after expiry with `fract refund`. |
| Host does not return an unused deposit | The same: it returns at expiry. |
| Host never collects | It loses the money at expiry. `fract host payments` shows what to send. |

The channel expires at the job's longest duration plus `settle_margin` (6 hours).

### Prepaid instalments (SOL, XMR)

The client sends ordinary transfers to the host, each carrying the job's reference, about 30 seconds ahead of use. The host verifies each one on chain.

There is no escrow. A host that takes money and does nothing keeps it, and unused prepayment (up to about one window) comes back only if the host sends it. Use prepaid with hosts you have reason to trust, or with small amounts.

### What no method can do

A blockchain cannot tell whether a render or a computation is correct. Nothing here resolves disputes about the quality of work; there is no arbitrator. Check results, and stop paying if they are wrong.

## Currencies

Connect each with `fract wallet connect <currency> --network <network> --rpc <url>`.

| Currency | Networks | You run | Options (`--option key=value`) | Signing key |
|---|---|---|---|---|
| BTC | regtest, signet, testnet | Bitcoin Core with `txindex=1` | `cookie_file`, or `rpc_user` and `rpc_password`; `fee_reserve` | WIF, or `node-wallet:<name>` |
| LTC | regtest, testnet | Litecoin Core with `txindex=1` | as BTC | as BTC |
| ETH | anvil, sepolia, holesky | an RPC endpoint | `contract` (a deployed FractChannel), `confirmations` | hex private key |
| USDC and other ERC-20 | as ETH | as ETH | `contract`, `token`, `decimals` | hex private key |
| SOL | localnet, devnet, testnet | an RPC endpoint | | keypair file contents |
| XMR | regtest, stagenet, testnet | `monero-wallet-rpc` and `monerod` | `daemon_url` | account number in your wallet-rpc, e.g. `0` |

A host needs only a receiving address. To collect from an Ethereum channel it also needs gas: either import a key, or send the printed transaction from any wallet. A Bitcoin or Litecoin host settles with a key made for that one channel.

`fract wallet currencies` shows each connected currency's settlement methods, refunds, confirmations and finality. Fees are shown in every quote.

Signing keys, if you import one, are encrypted with Argon2id and ChaCha20-Poly1305. Keys made for a single channel are stored unencrypted in the job record, readable only by your user; they can spend nothing but that channel.

## Known limits

- Payment windows are about 30 seconds. On a chain with slow confirmations, a host should raise `payments.window`, or jobs will pause waiting.
- Bitcoin and Litecoin settlement fees are fixed when the channel opens (`fee_reserve`). There is no fee bumping.
- Monero wallet RPC authentication is not supported; bind it to 127.0.0.1.
- Monero has only worked on regtest. On a short chain in stagenet mode, `get_tx_proof` failed with `Failed to calculate transaction hash`; the cause is not known.
- The Ethereum contract (`contracts/evm/FractChannel.sol`) is unaudited.
- A contract must be deployed on a network before ETH or ERC-20 channels work there. `fract dev deploy-evm` deploys to a development chain.
- No public testnet has been exercised. The Solana devnet faucet refused requests when tried.

## Writing an adapter

One adapter serves one asset on one network and implements `PaymentAdapter` in `crates/fract-pay/src/lib.rs`: addresses, balances, fees, confirmations, and either prepaid verification or the channel operations. It declares what it can do in `capabilities()`.

The rules: never take custody, keep long-lived keys in the user's wallet, verify by reading the chain, and count no transaction twice.

An adapter is accepted when the shared suite in `crates/fract-pay/src/conformance.rs` passes against a real development chain, not a mock of one. See `crates/fract-pay-evm/tests/anvil.rs` for an example. Add it to `build()` in `crates/fract-cli/src/wallet.rs`.
