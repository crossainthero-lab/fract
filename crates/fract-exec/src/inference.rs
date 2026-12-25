//! Forwards prompts to an inference server the host already runs. Clients can
//! only generate text with models the host allowed; they cannot pull, delete or
//! otherwise administer anything.

use anyhow::{ensure, Context, Result};
use fract_core::proto::{InferenceEngine, InferenceReply};
use serde_json::{json, Value};
use std::time::Duration;

pub const MAX_PROMPT_BYTES: usize = 64 * 1024;

fn client() -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder().timeout(Duration::from_secs(300)).build()?)
}

pub async fn generate(
    engine: InferenceEngine,
    base_url: &str,
    model: &str,
    prompt: &str,
    max_tokens: u32,
) -> Result<InferenceReply> {
    ensure!(prompt.len() <= MAX_PROMPT_BYTES, "prompt is too long");
    let base = base_url.trim_end_matches('/');
    let (url, body) = match engine {
        InferenceEngine::Ollama => (
            format!("{base}/api/generate"),
            // A short keep_alive releases the memory soon after the job.
            json!({"model":model,"prompt":prompt,"stream":false,"keep_alive":"30s","options":{"num_predict":max_tokens,"num_ctx":2048}}),
        ),
        InferenceEngine::OpenAi => {
            (format!("{base}/v1/completions"), json!({"model":model,"prompt":prompt,"max_tokens":max_tokens}))
        }
    };
    let r = client()?.post(url).json(&body).send().await.context("inference server is unreachable")?;
    let status = r.status();
    ensure!(status.is_success(), "inference server returned {status}");
    let v: Value = r.json().await?;
    let n = |x: &Value| x.as_u64().unwrap_or(0);
    Ok(match engine {
        InferenceEngine::Ollama => InferenceReply {
            text: v["response"].as_str().context("no response text")?.into(),
            prompt_tokens: n(&v["prompt_eval_count"]),
            output_tokens: n(&v["eval_count"]),
        },
        InferenceEngine::OpenAi => InferenceReply {
            text: v["choices"][0]["text"].as_str().context("no response text")?.into(),
            prompt_tokens: n(&v["usage"]["prompt_tokens"]),
            output_tokens: n(&v["usage"]["completion_tokens"]),
        },
    })
}
