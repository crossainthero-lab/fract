//! Every adapter must pass this against a development network. It moves (test)
//! money and checks balances, so it proves settlement rather than call shapes.

use crate::*;
use anyhow::{ensure, Context, Result};
use async_trait::async_trait;
use std::time::Duration;

/// Controls of a local development chain.
#[async_trait]
pub trait DevChain: Send + Sync {
    /// Produce blocks so pending transactions confirm.
    async fn mine(&self, blocks: u32) -> Result<()>;
    /// Move the chain's clock to at least `unix` (for refund expiry).
    async fn advance_to(&self, unix: u64) -> Result<()>;
}

pub struct Setup<'a> {
    pub adapter: &'a dyn PaymentAdapter,
    pub chain: &'a dyn DevChain,
    /// Local-signing secret of a funded client wallet (also pays gas).
    pub client_secret: String,
    /// Two fresh, distinct addresses.
    pub host_address: String,
    pub refund_address: String,
    /// Secret that pays the host's settlement gas, if the chain needs one.
    pub host_wallet_secret: Option<String>,
    /// Amount to use per test, in atomic units.
    pub amount: Amount,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Report {
    /// `(label, txid)` for every transaction broadcast.
    pub transactions: Vec<(String, String)>,
    pub passed: Vec<String>,
}

async fn run_steps(s: &Setup<'_>, label: &str, steps: &[PayStep], r: &mut Report) -> Result<String> {
    let mut last = String::new();
    for (i, step) in steps.iter().enumerate() {
        last = s.adapter.execute(&s.client_secret, step).await.with_context(|| format!("{label}: step {i}"))?;
        r.transactions.push((format!("{label}: {}", step.description), last.clone()));
        s.chain.mine(1).await?;
        wait_confirmations(s.adapter, &last, 1, Duration::from_secs(90)).await?;
    }
    Ok(last)
}

pub async fn run(s: Setup<'_>) -> Result<Report> {
    let mut r = Report::default();
    let a = s.adapter;
    let caps = a.capabilities();
    a.validate_address(&s.host_address).context("host address")?;
    a.validate_address(&s.refund_address).context("refund address")?;
    ensure!(a.validate_address("not-an-address").is_err(), "junk address accepted");
    let client = a.address_of(&s.client_secret)?;
    ensure!(a.balance(&client).await? > s.amount, "client wallet {client} is not funded");
    a.fees().await?;
    r.passed.push("addresses, balance, fee estimate".into());

    if caps.modes.contains(&SettlementMode::Prepaid) {
        let reference = random_hex(16);
        let before = a.balance(&s.host_address).await?;
        let steps = a.prepaid_steps(&s.host_address, s.amount, &reference)?;
        let txid = run_steps(&s, "prepaid", &steps, &mut r).await?;
        let proof = a.prove_payment(&txid, &s.host_address, &reference).await?;
        let c = a.verify_prepaid(&proof, &s.host_address, &reference).await?;
        ensure!(c.amount >= s.amount && c.confirmations >= 1, "prepaid not credited: {c:?}");
        ensure!(a.verify_prepaid(&proof, &s.host_address, &random_hex(16)).await.is_err(), "wrong reference accepted");
        ensure!(a.verify_prepaid(&proof, &s.refund_address, &reference).await.is_err(), "wrong payee accepted");
        ensure!(
            a.balance(&s.host_address).await? == before.saturating_add(s.amount),
            "host balance did not rise by the payment"
        );
        r.passed.push("prepaid: paid, verified, wrong reference and payee rejected".into());
    }

    if caps.modes.contains(&SettlementMode::Channel) {
        // Settlement path: client signs running totals, host takes the last one.
        let key = a.host_channel_key()?;
        let params = ChannelParams {
            payee: s.host_address.clone(),
            payee_key: key.as_ref().map(|k| k.public.clone()),
            deposit: s.amount,
            expiry: fract_core::now_unix() + 3600,
            refund_to: s.refund_address.clone(),
        };
        let draft = a.channel_prepare(&params).await?;
        let txid = run_steps(&s, "channel open", &draft.funding, &mut r).await?;
        let channel = a.channel_opened(&draft.state, &txid).await?;
        let st = a.channel_status(&channel).await?;
        ensure!(!st.closed, "new channel reads as closed");
        ensure!(a.same_address(&st.payee, &params.payee) && st.payee_key == params.payee_key, "payee mismatch");
        ensure!(st.deposit >= s.amount && st.expiry == params.expiry, "deposit/expiry mismatch");
        ensure!(st.confirmations >= 1, "unconfirmed");

        let quarter = Amount(s.amount.0 / 4);
        let half = Amount(s.amount.0 / 2);
        let v1 = a.channel_sign(&draft.state, &channel, quarter)?;
        a.channel_check(&channel, &v1)?;
        let v2 = a.channel_sign(&draft.state, &channel, half)?;
        a.channel_check(&channel, &v2)?;
        let mut forged = v1.clone();
        forged.cumulative = half;
        ensure!(a.channel_check(&channel, &forged).is_err(), "altered voucher amount accepted");
        let over = a.channel_sign(&draft.state, &channel, Amount(s.amount.0 * 2));
        ensure!(over.and_then(|v| a.channel_check(&channel, &v)).is_err(), "voucher above deposit accepted");

        let before = a.balance(&s.host_address).await?;
        let sent = a
            .channel_settle(&channel, &v2, key.as_ref().map(|k| k.secret.as_str()), s.host_wallet_secret.as_deref())
            .await?;
        let Submission::Sent(txid) = sent else { anyhow::bail!("settle returned manual steps despite a wallet") };
        r.transactions.push(("channel settle".into(), txid.clone()));
        s.chain.mine(1).await?;
        wait_confirmations(a, &txid, 1, Duration::from_secs(90)).await?;
        ensure!(
            a.balance(&s.host_address).await? == before.saturating_add(half),
            "host did not receive the voucher amount"
        );
        ensure!(a.channel_status(&channel).await?.closed, "settled channel still reads as open");
        r.passed.push("channel: open, vouchers, forgery and overdraw rejected, settle".into());

        // Refund path: nobody settles; the client takes the deposit back after expiry.
        let key = a.host_channel_key()?;
        let params = ChannelParams {
            payee_key: key.as_ref().map(|k| k.public.clone()),
            expiry: fract_core::now_unix() + 120,
            ..params
        };
        let draft = a.channel_prepare(&params).await?;
        let txid = run_steps(&s, "refundable channel open", &draft.funding, &mut r).await?;
        let channel = a.channel_opened(&draft.state, &txid).await?;
        let early = a.channel_refund(&draft.state, &channel, Some(&s.client_secret)).await;
        ensure!(early.is_err(), "refund before expiry was accepted");
        let before = a.balance(&s.refund_address).await?;
        s.chain.advance_to(params.expiry + 60).await?;
        let Submission::Sent(txid) = a.channel_refund(&draft.state, &channel, Some(&s.client_secret)).await? else {
            anyhow::bail!("refund returned manual steps despite a wallet")
        };
        r.transactions.push(("channel refund".into(), txid.clone()));
        s.chain.mine(1).await?;
        wait_confirmations(a, &txid, 1, Duration::from_secs(90)).await?;
        ensure!(a.balance(&s.refund_address).await? >= before.saturating_add(s.amount), "deposit not returned");
        r.passed.push("channel: early refund rejected, refund after expiry".into());
    }
    Ok(r)
}
