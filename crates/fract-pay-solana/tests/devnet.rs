//! Same prepaid flow on public devnet. Ignored by default because it needs
//! the internet and the public faucet: `cargo test -p fract-pay-solana --test devnet -- --ignored --nocapture`.
//! Up to 3 airdrop attempts; the exact error is printed and the test fails if all three are refused.

mod common;

use common::{airdrop, fresh_keypair, RpcChain};
use fract_pay::conformance::{self, Setup};
use fract_pay::{AdapterConfig, Amount, PaymentAdapter};
use std::time::Duration;

const DEVNET: &str = "https://api.devnet.solana.com";

#[tokio::test]
#[ignore = "public devnet and faucet; run explicitly"]
async fn prepaid_conformance_on_public_devnet() {
    let http = reqwest::Client::builder().timeout(Duration::from_secs(30)).build().unwrap();
    let (client_secret, client_addr) = fresh_keypair();
    let (_, host) = fresh_keypair();
    let (_, refund) = fresh_keypair();

    let mut last_err = String::new();
    let mut funded = false;
    for attempt in 1..=3 {
        match airdrop(&http, DEVNET, &client_addr, 1_000_000_000).await {
            Ok(sig) => {
                println!("DEVNET airdrop attempt {attempt}: ok {sig}");
                funded = true;
                break;
            }
            Err(e) => {
                last_err = format!("{e:#}");
                println!("DEVNET airdrop attempt {attempt}: {last_err}");
            }
        }
    }
    assert!(funded, "devnet faucet refused 3 times; last error: {last_err}");

    let cfg =
        AdapterConfig { symbol: "SOL".into(), network: "devnet".into(), rpc_url: DEVNET.into(), ..Default::default() };
    let adapter = fract_pay_solana::new(&cfg).unwrap();
    let chain = RpcChain { http: http.clone(), url: DEVNET.into() };
    let report = conformance::run(Setup {
        adapter: &adapter,
        chain: &chain,
        client_secret,
        host_address: host.clone(),
        refund_address: refund,
        host_wallet_secret: None,
        amount: Amount(10_000_000),
    })
    .await
    .expect("devnet conformance run");
    println!("CONFORMANCE_REPORT {}", serde_json::to_string(&report).unwrap());
    assert_eq!(report.passed.len(), 2, "addresses and prepaid groups");
    assert_eq!(adapter.balance(&host).await.unwrap(), Amount(10_000_000));
}
