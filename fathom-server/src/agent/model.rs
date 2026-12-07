pub mod gemini;
pub mod open_responses;

use std::sync::Arc;
use std::time::Duration;

use fathom_protocol::{ModelApi, ModelProfile};
use reqwest::header::RETRY_AFTER;
use tokio::sync::Mutex;

use super::retry::RetryPolicy;
use super::types::{ModelError, ModelInvocationOutcome, PromptItem};

pub(crate) const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
pub(crate) const HEADER_TIMEOUT: Duration = Duration::from_secs(120);
pub(crate) const CHUNK_IDLE_TIMEOUT: Duration = Duration::from_secs(120);
pub(crate) const ERROR_BODY_LOG_MAX_BYTES: usize = 512;

#[derive(Clone)]
pub struct ModelClient {
    http: reqwest::Client,
    retry_policy: RetryPolicy,
    gcp_token_cache: Arc<Mutex<Option<gemini::CachedGcpToken>>>,
}

impl ModelClient {
    /// Constructs a model HTTP client supporting OpenResponses and native Gemini/Vertex APIs.
    pub fn new() -> Result<Self, String> {
        let http = reqwest::Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .build()
            .map_err(|error| format!("failed to construct reqwest client: {error}"))?;
        Ok(Self {
            http,
            retry_policy: RetryPolicy::conservative(),
            gcp_token_cache: Arc::new(Mutex::new(None)),
        })
    }

    pub async fn invoke(
        &self,
        profile: &ModelProfile,
        prompt_items: &[PromptItem],
        tools: &[serde_json::Value],
    ) -> Result<ModelInvocationOutcome, ModelError> {
        match profile.api {
            ModelApi::OpenResponses => {
                open_responses::invoke(&self.http, &self.retry_policy, profile, prompt_items, tools)
                    .await
            }
            ModelApi::Gemini => {
                gemini::invoke(
                    &self.http,
                    &self.retry_policy,
                    &self.gcp_token_cache,
                    profile,
                    prompt_items,
                    tools,
                )
                .await
            }
        }
    }
}

pub(crate) fn resolve_api_key(profile: &ModelProfile) -> Result<Option<String>, ModelError> {
    let Some(env_name) = profile
        .api_key_env
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Ok(None);
    };
    let val = std::env::var(env_name)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            ModelError::non_retryable(format!(
                "model profile `{}` requires non-empty `{env_name}` environment variable",
                profile.id
            ))
        })?;
    Ok(Some(val))
}

pub(crate) fn parse_retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    let raw = headers.get(RETRY_AFTER)?.to_str().ok()?;
    let seconds = raw.trim().parse::<u64>().ok()?;
    Some(Duration::from_secs(seconds))
}

pub(crate) fn should_retry_status(status: u16) -> bool {
    status == 408 || status == 409 || status == 429 || status >= 500
}

pub(crate) fn should_retry_transport(error: &reqwest::Error) -> bool {
    error.is_timeout() || error.is_connect() || error.is_request() || error.is_body()
}

pub(crate) fn is_context_overflow_error(status: Option<u16>, body: &str) -> bool {
    if let Some(code) = status
        && !matches!(code, 400 | 413 | 422)
    {
        return false;
    }
    let lower = body.to_ascii_lowercase();
    [
        "context_length_exceeded",
        "maximum context length",
        "context window",
        "too many tokens",
        "prompt is too long",
        "input is too long",
        "exceeds the context",
        "exceeds maximum input",
        "context_length",
        "exceeds the maximum number of tokens",
        "token count exceeds",
        "input token count",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}
