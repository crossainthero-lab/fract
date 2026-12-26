//! The FRACT protocol messages. See docs/protocol.md for the flows.

use crate::billing::Charge;
use crate::money::{Amount, Asset};
use crate::signed::{Domain, Signed};
use serde::{Deserialize, Serialize};

/// Protocol version carried in advertisements and quotes.
pub const PROTOCOL_VERSION: u16 = 1;
/// libp2p protocol name of the request/response channel.
pub const RPC_PROTOCOL: &str = "/fract/rpc/1";
/// libp2p protocol name of the file transfer stream.
pub const FILES_PROTOCOL: &str = "/fract/files/1";
/// Gossip topic carrying signed advertisements.
pub const ADS_TOPIC: &str = "fract/ads/1";
/// DHT key under which hosts announce themselves.
pub const PROVIDER_KEY: &str = "/fract/providers/1";

// ---------------------------------------------------------------- workloads

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord, Copy)]
#[serde(rename_all = "lowercase")]
pub enum WorkloadKind {
    Blender,
    Python,
    Container,
    Batch,
    Inference,
}

impl WorkloadKind {
    pub const ALL: [WorkloadKind; 5] = [
        WorkloadKind::Blender,
        WorkloadKind::Python,
        WorkloadKind::Container,
        WorkloadKind::Batch,
        WorkloadKind::Inference,
    ];
    pub fn name(self) -> &'static str {
        match self {
            WorkloadKind::Blender => "blender",
            WorkloadKind::Python => "python",
            WorkloadKind::Container => "container",
            WorkloadKind::Batch => "batch",
            WorkloadKind::Inference => "inference",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.name() == s.to_ascii_lowercase())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Copy)]
#[serde(rename_all = "lowercase")]
pub enum InferenceEngine {
    /// A local Ollama server on the host.
    Ollama,
    /// Any local OpenAI-compatible server (llama.cpp, vLLM, ...).
    OpenAi,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Workload {
    /// Render frames of an uploaded .blend file.
    Blender {
        scene: String,
        frames: Vec<u32>,
        samples: Option<u32>,
        /// Percentage of the scene's own resolution.
        resolution_pct: Option<u32>,
        engine: Option<String>,
    },
    /// Run an uploaded Python script with the host's interpreter.
    Python { script: String, args: Vec<String> },
    /// Run an OCI image the host permits.
    Container { image: String, command: Vec<String> },
    /// Run a command over the uploaded files.
    Batch { command: Vec<String> },
    /// Prompt a model the host already serves. With `session` the job stays open
    /// and accepts `Infer` requests until closed or out of time.
    Inference { engine: InferenceEngine, model: String, prompt: Option<String>, max_tokens: Option<u32>, session: bool },
}

impl Workload {
    /// An interactive session delivers its results while it runs.
    pub fn is_session(&self) -> bool {
        matches!(self, Workload::Inference { session: true, .. })
    }

    pub fn kind(&self) -> WorkloadKind {
        match self {
            Workload::Blender { .. } => WorkloadKind::Blender,
            Workload::Python { .. } => WorkloadKind::Python,
            Workload::Container { .. } => WorkloadKind::Container,
            Workload::Batch { .. } => WorkloadKind::Batch,
            Workload::Inference { .. } => WorkloadKind::Inference,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct ResourceRequest {
    pub gpus: u32,
    pub min_vram_mb: u64,
    /// Case-insensitive substring of the GPU model, ignoring spaces and dashes.
    pub gpu_model: Option<String>,
    pub cpu_cores: u32,
    pub ram_mb: u64,
    pub disk_mb: u64,
    /// Outbound network inside the sandbox. Hosts refuse this unless they opted in.
    pub network: bool,
    pub max_duration_secs: u64,
}

/// `RTX-5090`, `rtx 5090` and `NVIDIA GeForce RTX 5090` all match.
pub fn gpu_model_matches(model: &str, wanted: &str) -> bool {
    let norm = |s: &str| s.chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>().to_ascii_lowercase();
    norm(model).contains(&norm(wanted))
}

// ---------------------------------------------------------------- isolation

/// How strongly a host keeps a job away from everything else, weakest first.
/// It is the host's own claim: a client cannot check it.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "lowercase")]
pub enum Security {
    /// Only clients the owner listed. Network access may be allowed.
    Trusted,
    /// An unprivileged, networkless sandbox or container sharing the host kernel.
    #[default]
    Restricted,
    /// A hardware virtual machine per job.
    Isolated,
}

impl Security {
    pub fn name(self) -> &'static str {
        match self {
            Security::Trusted => "trusted",
            Security::Restricted => "restricted",
            Security::Isolated => "isolated",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        [Security::Trusted, Security::Restricted, Security::Isolated]
            .into_iter()
            .find(|p| p.name() == s.to_ascii_lowercase())
    }
}

// ---------------------------------------------------------------- advertisements

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RateSummary {
    /// Currency the price is written in: a fiat code or an asset symbol.
    pub denomination: String,
    /// Price per hour, as a decimal string in that denomination.
    pub hourly: Option<String>,
    /// Price for a whole job, if the host sells fixed-price jobs.
    pub fixed_job: Option<String>,
    pub min_secs: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GpuAd {
    pub index: u32,
    pub model: String,
    pub vram_mb: u64,
    /// Memory is shared with the CPU (e.g. Grace Blackwell).
    pub unified: bool,
    pub busy: bool,
    pub rate: RateSummary,
    pub assets: Vec<Asset>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Advertisement {
    pub version: u16,
    pub peer: String,
    /// Increases with every change; newer replaces older.
    pub seq: u64,
    pub issued: u64,
    pub expires: u64,
    pub name: String,
    pub region: Option<String>,
    /// Multiaddrs the host believes it can be dialled on.
    pub addrs: Vec<String>,
    pub gpus: Vec<GpuAd>,
    pub cpu_cores: u32,
    pub ram_mb: u64,
    pub disk_mb: u64,
    /// Rate for jobs that use no GPU.
    pub cpu_rate: Option<RateSummary>,
    pub cpu_assets: Vec<Asset>,
    pub workloads: Vec<WorkloadKind>,
    /// Container images the host allows; empty means containers are unavailable.
    pub images: Vec<String>,
    pub models: Vec<String>,
    pub max_job_secs: u64,
    pub upload_mbps: Option<u32>,
    pub open_slots: u32,
    /// Absent in advertisements from before version 0.2.
    #[serde(default)]
    pub security: Option<Security>,
}

impl Domain for Advertisement {
    const DOMAIN: &'static str = "ad";
}

pub type SignedAd = Signed<Advertisement>;

// ---------------------------------------------------------------- payment data

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum SettlementMode {
    /// Deposit locked on chain; signed vouchers release it as work is delivered;
    /// the remainder returns to the client.
    Channel,
    /// Push payments ahead of use. No automatic refund.
    Prepaid,
}

/// Evidence of a push payment.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PaymentProof {
    pub txid: String,
    /// Adapter-specific (e.g. Monero transaction proof).
    #[serde(default)]
    pub data: serde_json::Value,
}

/// Public description of a funded channel, sent by the client to the host.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChannelRef {
    pub funding_txid: String,
    #[serde(default)]
    pub data: serde_json::Value,
}

/// An off-chain, client-signed statement that the host may take `cumulative`
/// from the channel. Each one supersedes the last.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Voucher {
    pub cumulative: Amount,
    pub signature: String,
    #[serde(default)]
    pub data: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "mode", rename_all = "lowercase")]
pub enum PaymentTerms {
    Channel {
        /// Host's own receiving address. Funds go straight here.
        payee: String,
        /// Per-quote host key for script-based channels.
        payee_key: Option<String>,
        deposit: Amount,
        /// The channel must not be refundable before this long after the job ends.
        min_expiry_secs: u64,
        confirmations: u32,
        /// The client keeps vouchers this many seconds ahead of usage.
        window_secs: u64,
    },
    Prepaid {
        payee: String,
        /// Must be embedded in the payment so it cannot be claimed twice.
        reference: String,
        /// Size of each instalment; equals the ceiling for a single up-front payment.
        increment: Amount,
        confirmations: u32,
        window_secs: u64,
    },
}

// ---------------------------------------------------------------- quoting

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuoteRequest {
    pub workload: Workload,
    pub resources: ResourceRequest,
    /// `SYMBOL` or `SYMBOL@network`.
    pub asset: String,
    pub mode: Option<SettlementMode>,
    pub input_bytes: u64,
    /// Ask for the host's fixed whole-job price instead of metering.
    #[serde(default)]
    pub prefer_fixed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FxSnapshot {
    pub fiat: String,
    /// Millionths of `fiat` per one whole coin.
    pub price_micro: u64,
    pub sources: Vec<String>,
    pub observed_at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Quote {
    pub version: u16,
    pub id: String,
    pub host: String,
    pub client: String,
    pub issued: u64,
    /// After this the host will not accept it. The price is locked until then.
    pub expires: u64,
    /// SHA-256 of the JSON of the workload and resources quoted.
    pub job_digest: String,
    pub resources: ResourceRequest,
    pub gpu_indices: Vec<u32>,
    pub gpu_models: Vec<String>,
    pub asset: Asset,
    pub charge: Charge,
    /// The most the client can be charged.
    pub ceiling: Amount,
    /// Human-readable derivation: host rate, discounts, demand, schedule.
    pub rate_note: String,
    pub fx: Option<FxSnapshot>,
    pub payment: PaymentTerms,
    /// Estimated chain fees to the client, in the chain's fee asset.
    pub network_fee_note: String,
    /// Refund, finality and dispute conditions in plain words.
    pub conditions: Vec<String>,
    #[serde(default)]
    pub security: Option<Security>,
}

impl Domain for Quote {
    const DOMAIN: &'static str = "quote";
}

pub fn job_digest(workload: &Workload, resources: &ResourceRequest) -> String {
    let body = serde_json::to_vec(&(workload, resources)).unwrap_or_default();
    crate::sha256_hex(&body)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileMeta {
    /// Relative, forward-slash path. Validated by both ends.
    pub path: String,
    pub size: u64,
    pub sha256: String,
}

/// The client's signature over exactly what it is buying.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Agreement {
    pub quote_id: String,
    pub quote_digest: String,
    pub client: String,
    pub accepted_at: u64,
    pub workload: Workload,
    pub inputs: Vec<FileMeta>,
}

impl Domain for Agreement {
    const DOMAIN: &'static str = "agreement";
}

// ---------------------------------------------------------------- jobs

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "state", content = "reason", rename_all = "snake_case")]
pub enum JobState {
    /// Waiting for the host operator to approve.
    PendingApproval,
    AwaitingPayment,
    AwaitingInputs,
    Queued,
    Running,
    Paused(String),
    Succeeded,
    Failed(String),
    Cancelled(String),
}

impl JobState {
    pub fn is_terminal(&self) -> bool {
        matches!(self, JobState::Succeeded | JobState::Failed(_) | JobState::Cancelled(_))
    }
    pub fn label(&self) -> String {
        match self {
            JobState::PendingApproval => "pending approval".into(),
            JobState::AwaitingPayment => "awaiting payment".into(),
            JobState::AwaitingInputs => "awaiting inputs".into(),
            JobState::Queued => "queued".into(),
            JobState::Running => "running".into(),
            JobState::Paused(r) => format!("paused: {r}"),
            JobState::Succeeded => "succeeded".into(),
            JobState::Failed(r) => format!("failed: {r}"),
            JobState::Cancelled(r) => format!("cancelled: {r}"),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobStatus {
    pub job: String,
    pub state: JobState,
    pub billable_secs: u64,
    /// Owed for usage so far.
    pub due: Amount,
    /// Covered by verified payments and vouchers.
    pub paid: Amount,
    pub progress: Option<String>,
    pub outputs: Vec<FileMeta>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UsageReceipt {
    pub job: String,
    pub quote_digest: String,
    pub host: String,
    pub client: String,
    pub asset: Asset,
    pub started: u64,
    pub ended: u64,
    pub billable_secs: u64,
    pub due: Amount,
    pub paid: Amount,
    pub outcome: JobState,
    pub outputs: Vec<FileMeta>,
}

impl Domain for UsageReceipt {
    const DOMAIN: &'static str = "receipt";
}

/// A client's signed opinion of a host, tied to a host-signed receipt.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Attestation {
    pub receipt: Signed<UsageReceipt>,
    pub rater: String,
    pub positive: bool,
    pub at: u64,
}

impl Domain for Attestation {
    const DOMAIN: &'static str = "attestation";
}

// ---------------------------------------------------------------- rpc

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InferenceReply {
    pub text: String,
    pub prompt_tokens: u64,
    pub output_tokens: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Request {
    GetAd,
    Quote(QuoteRequest),
    Accept {
        agreement: Signed<Agreement>,
    },
    OpenChannel {
        job: String,
        channel: ChannelRef,
    },
    Voucher {
        job: String,
        voucher: Voucher,
    },
    Prepay {
        job: String,
        proof: PaymentProof,
    },
    /// Inputs are uploaded and hashes should verify; start when ready.
    Start {
        job: String,
    },
    Status {
        job: String,
    },
    Logs {
        job: String,
        offset: u64,
    },
    Cancel {
        job: String,
    },
    Infer {
        job: String,
        prompt: String,
        max_tokens: Option<u32>,
    },
    /// Close an inference session.
    Finish {
        job: String,
    },
    Receipt {
        job: String,
    },
    Rate {
        attestation: Signed<Attestation>,
    },
    /// Ratings this node has heard about a host. Unverified hearsay.
    Attestations {
        subject: String,
    },
    /// Addresses of other nodes, so the network survives losing any one of them.
    Peers,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "re", rename_all = "snake_case")]
pub enum Response {
    Ad { ad: Option<SignedAd> },
    Quote { quote: Signed<Quote> },
    Accepted { job: String, status: JobStatus },
    Status { status: JobStatus },
    Logs { data: String, next_offset: u64, eof: bool },
    Infer { reply: InferenceReply, status: JobStatus },
    Receipt { receipt: Signed<UsageReceipt> },
    Attestations { items: Vec<Signed<Attestation>> },
    Peers { addrs: Vec<String> },
    Ok,
    Error { code: String, message: String },
}

impl Response {
    pub fn error(code: &str, message: impl std::fmt::Display) -> Self {
        Response::Error { code: code.into(), message: message.to_string() }
    }
}

// ---------------------------------------------------------------- paths

/// Accept only plain relative paths: no roots, no `..`, no empty or dot segments,
/// no backslashes or control characters.
pub fn safe_relative_path(p: &str) -> Option<std::path::PathBuf> {
    if p.is_empty() || p.len() > 512 || p.starts_with('/') || p.contains('\\') || p.contains(':') {
        return None;
    }
    if p.chars().any(|c| c.is_control()) {
        return None;
    }
    let mut out = std::path::PathBuf::new();
    for seg in p.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." || seg.len() > 255 {
            return None;
        }
        out.push(seg);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_traversal() {
        for bad in ["", "/etc/passwd", "../x", "a/../../x", "a//b", "./a", "a\\b", "c:x", "a\0b"] {
            assert!(safe_relative_path(bad).is_none(), "{bad:?}");
        }
        assert!(safe_relative_path("frames/0001.png").is_some());
    }

    #[test]
    fn gpu_model_matching() {
        assert!(gpu_model_matches("NVIDIA GeForce RTX 5090", "RTX-5090"));
        assert!(!gpu_model_matches("NVIDIA GeForce RTX 4090", "rtx 5090"));
    }
}
