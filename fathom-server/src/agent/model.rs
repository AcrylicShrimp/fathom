pub mod gemini;
pub mod open_responses;

use std::sync::Arc;
use std::time::Duration;

use fathom_protocol::{
    ModelApi, ModelProfile, ModelProvider, ProbeModelRequest, ProbeModelResponse, is_loopback_http,
};
use reqwest::header::RETRY_AFTER;
use serde_json::json;
use tokio::sync::Mutex;

use crate::error::AppError;
use crate::util::truncate_utf8_preview;

use super::retry::RetryPolicy;
use super::types::{ModelError, ModelInvocationOutcome, PromptItem};

pub(crate) const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
pub(crate) const HEADER_TIMEOUT: Duration = Duration::from_secs(120);
pub(crate) const CHUNK_IDLE_TIMEOUT: Duration = Duration::from_secs(120);
pub(crate) const PROBE_TIMEOUT: Duration = Duration::from_secs(15);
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

    pub(crate) fn http(&self) -> &reqwest::Client {
        &self.http
    }

    pub(crate) fn gcp_token_cache(&self) -> &Arc<Mutex<Option<gemini::CachedGcpToken>>> {
        &self.gcp_token_cache
    }

    pub async fn invoke(
        &self,
        provider: &ModelProvider,
        profile: &ModelProfile,
        prompt_items: &[PromptItem],
        tools: &[serde_json::Value],
    ) -> Result<ModelInvocationOutcome, ModelError> {
        match provider.api {
            ModelApi::OpenResponses => {
                open_responses::invoke(
                    &self.http,
                    &self.retry_policy,
                    provider,
                    profile,
                    prompt_items,
                    tools,
                )
                .await
            }
            ModelApi::Gemini => {
                gemini::invoke(
                    &self.http,
                    &self.retry_policy,
                    &self.gcp_token_cache,
                    provider,
                    profile,
                    prompt_items,
                    tools,
                )
                .await
            }
        }
    }

    /// Probes a candidate model connection on the server without returning secrets.
    pub async fn probe(&self, req: &ProbeModelRequest) -> Result<ProbeModelResponse, AppError> {
        let model = req.model.trim();
        if model.is_empty() {
            return Err(AppError::BadRequest(
                "model name must not be empty".to_string(),
            ));
        }
        let base_url = req.base_url.trim();
        if base_url.is_empty() {
            return Err(AppError::BadRequest(
                "base URL must not be empty".to_string(),
            ));
        }

        let endpoint = req.api.resolve_probe_url(base_url, model);
        if endpoint.is_empty() {
            return Err(AppError::BadRequest(
                "base URL must not be empty".to_string(),
            ));
        }

        let resolved_key = req
            .api_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| {
                req.api_key_env
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .and_then(|env_name| {
                        std::env::var(env_name)
                            .ok()
                            .map(|val| val.trim().to_string())
                            .filter(|val| !val.is_empty())
                    })
            });

        let mut builder = match req.api {
            ModelApi::OpenResponses => {
                let mut builder = self.http.post(&endpoint).json(&json!({
                    "model": model,
                    "input": "ping",
                    "max_output_tokens": 16,
                    "stream": false,
                }));
                if let Some(key) = resolved_key.as_deref() {
                    builder = builder.bearer_auth(key);
                }
                builder
            }
            ModelApi::Gemini => {
                let mut builder = self.http.post(&endpoint).json(&json!({
                    "contents": [{ "role": "user", "parts": [{ "text": "ping" }] }],
                    "generationConfig": { "maxOutputTokens": 32 },
                }));
                if let Some(key) = resolved_key.as_deref() {
                    builder = builder.header("x-goog-api-key", key);
                } else if !is_loopback_http(&endpoint) {
                    let token =
                        gemini::get_gcp_access_token(&self.http, &self.gcp_token_cache, false)
                            .await
                            .map_err(|err| AppError::BadRequest(err.message))?;
                    builder = builder.bearer_auth(token);
                }
                builder
            }
        };
        builder = builder.timeout(PROBE_TIMEOUT);

        let resp = tokio::time::timeout(PROBE_TIMEOUT, builder.send())
            .await
            .map_err(|_| AppError::BadRequest(format!("probe request to `{endpoint}` timed out")))?
            .map_err(|err| {
                AppError::BadRequest(format!("request to `{endpoint}` failed: {err}"))
            })?;

        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            let preview = truncate_utf8_preview(&text, 240);
            return Err(AppError::BadRequest(format!(
                "model check failed ({status}): {preview}"
            )));
        }

        Ok(ProbeModelResponse { ok: true, endpoint })
    }
}

pub(crate) fn resolve_api_key(provider: &ModelProvider) -> Result<Option<String>, ModelError> {
    let Some(env_name) = provider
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
                "model provider `{}` requires non-empty `{env_name}` environment variable",
                provider.id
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
