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

/// Whether Ollama reports the loaded model as using no video memory at all.
/// Other servers cannot be asked, so they are never reported.
pub async fn on_cpu(engine: InferenceEngine, base_url: &str, model: &str) -> bool {
    if engine != InferenceEngine::Ollama {
        return false;
    }
    let url = format!("{}/api/ps", base_url.trim_end_matches('/'));
    let Ok(client) = client() else { return false };
    let Ok(r) = client.get(url).send().await else { return false };
    let Ok(v) = r.json::<Value>().await else { return false };
    video_memory(&v, model) == Some(0)
}

/// `size_vram` of a model in an `/api/ps` reply, if it is listed.
fn video_memory(ps: &Value, model: &str) -> Option<u64> {
    let tagged = format!("{model}:latest");
    ps["models"].as_array()?.iter().find(|m| m["name"].as_str().is_some_and(|n| n == model || n == tagged))?
        ["size_vram"]
        .as_u64()
}

/// Ask Ollama to drop a model from memory now.
pub async fn unload(base_url: &str, model: &str) -> Result<()> {
    let url = format!("{}/api/generate", base_url.trim_end_matches('/'));
    let r = client()?.post(url).json(&json!({"model":model,"keep_alive":0})).send().await?;
    ensure!(r.status().is_success(), "inference server returned {}", r.status());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_video_memory_of_the_named_model() {
        let ps = json!({"models":[{"name":"tiny:latest","size_vram":0},{"name":"big:7b","size_vram":42}]});
        assert_eq!(video_memory(&ps, "tiny"), Some(0));
        assert_eq!(video_memory(&ps, "big:7b"), Some(42));
        assert_eq!(video_memory(&ps, "absent"), None);
    }
}
