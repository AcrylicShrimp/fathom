use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use fathom_protocol::ModelProfile;
use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::sync::Mutex;

use crate::agent::retry::RetryPolicy;
use crate::agent::types::{
    ActionInvocation, ModelError, ModelInvocationOutcome, ModelUsageMetrics, PromptItem,
};
use crate::util::truncate_utf8_preview;

use super::{
    CHUNK_IDLE_TIMEOUT, ERROR_BODY_LOG_MAX_BYTES, HEADER_TIMEOUT, is_context_overflow_error,
    parse_retry_after, resolve_api_key, should_retry_status, should_retry_transport,
};

const SKIP_THOUGHT_SIGNATURE: &str = "skip_thought_signature_validator";
const OAUTH_TOKEN_ENDPOINT: &str = "https://oauth2.googleapis.com/token";
const DEFAULT_GCLOUD_TOKEN_TTL: Duration = Duration::from_secs(3000);

#[derive(Debug, Clone)]
pub(super) struct CachedGcpToken {
    token: String,
    expires_at: Instant,
}

#[derive(Debug, Clone)]
enum GeminiAuth {
    ApiKey(String),
    Bearer(String),
    None,
}

pub(super) async fn invoke(
    http: &reqwest::Client,
    retry_policy: &RetryPolicy,
    token_cache: &Mutex<Option<CachedGcpToken>>,
    profile: &ModelProfile,
    prompt_items: &[PromptItem],
    tools: &[Value],
) -> Result<ModelInvocationOutcome, ModelError> {
    let endpoint = resolve_gemini_stream_url(&profile.base_url, &profile.model);
    if endpoint.is_empty() {
        return Err(ModelError::non_retryable(format!(
            "model profile `{}` has empty base_url or model",
            profile.id
        )));
    }
    let body = build_gemini_request_body(profile, prompt_items, tools);

    let mut auth = resolve_gemini_auth(http, token_cache, profile, &endpoint, false).await?;
    let mut attempts = 0usize;
    let mut refreshed_unauthorized = false;
    let max_retries = retry_policy.max_retries();
    let mut last_error: Option<ModelError> = None;

    while attempts <= max_retries {
        let mut req = http.post(&endpoint).json(&body);
        match &auth {
            GeminiAuth::ApiKey(key) => {
                req = req.header("x-goog-api-key", key);
            }
            GeminiAuth::Bearer(token) => {
                req = req.bearer_auth(token);
            }
            GeminiAuth::None => {}
        }

        let response_res = tokio::time::timeout(HEADER_TIMEOUT, req.send()).await;
        match response_res {
            Ok(Ok(response)) if response.status().is_success() => {
                match parse_gemini_sse_response(response).await {
                    Ok(outcome) => return Ok(outcome),
                    Err(err) if err.semantic || !err.retryable || attempts >= max_retries => {
                        return Err(err);
                    }
                    Err(err) => {
                        last_error = Some(err);
                        let delay = retry_policy.compute_delay(attempts, None);
                        tokio::time::sleep(delay).await;
                        attempts += 1;
                    }
                }
            }
            Ok(Ok(response)) => {
                let status = response.status();
                if status.as_u16() == 401
                    && !refreshed_unauthorized
                    && matches!(auth, GeminiAuth::Bearer(_))
                {
                    refreshed_unauthorized = true;
                    auth = resolve_gemini_auth(http, token_cache, profile, &endpoint, true).await?;
                    continue;
                }

                let retry_after = parse_retry_after(response.headers());
                let text = response.text().await.unwrap_or_default();
                let msg = format!(
                    "Gemini request to `{endpoint}` failed: status={} body={}",
                    status.as_u16(),
                    truncate_utf8_preview(&text, ERROR_BODY_LOG_MAX_BYTES)
                );
                if is_context_overflow_error(Some(status.as_u16()), &text) {
                    return Err(ModelError::context_overflow(msg));
                }
                let err = ModelError {
                    message: msg,
                    retryable: should_retry_status(status.as_u16()),
                    semantic: false,
                    context_overflow: false,
                };
                if err.retryable && attempts < max_retries {
                    last_error = Some(err);
                    let delay = retry_policy.compute_delay(attempts, retry_after);
                    tokio::time::sleep(delay).await;
                    attempts += 1;
                    continue;
                }
                return Err(err);
            }
            Ok(Err(error)) => {
                let retryable = should_retry_transport(&error);
                let err = ModelError {
                    message: format!("Gemini transport error: {error}"),
                    retryable,
                    semantic: false,
                    context_overflow: false,
                };
                if retryable && attempts < max_retries {
                    last_error = Some(err);
                    let delay = retry_policy.compute_delay(attempts, None);
                    tokio::time::sleep(delay).await;
                    attempts += 1;
                    continue;
                }
                return Err(err);
            }
            Err(_) => {
                let err = ModelError::retryable(format!(
                    "Gemini request to `{endpoint}` timed out waiting for headers"
                ));
                if attempts < max_retries {
                    last_error = Some(err);
                    let delay = retry_policy.compute_delay(attempts, None);
                    tokio::time::sleep(delay).await;
                    attempts += 1;
                    continue;
                }
                return Err(err);
            }
        }
    }

    Err(last_error.unwrap_or_else(|| {
        ModelError::non_retryable("Gemini request failed without an error payload")
    }))
}

pub fn resolve_gemini_stream_url(base_url: &str, model: &str) -> String {
    let trimmed = base_url.trim().trim_end_matches('/');
    let model_id = model.trim().strip_prefix("models/").unwrap_or(model.trim());
    if trimmed.is_empty() || model_id.is_empty() {
        return String::new();
    }
    if trimmed.contains(":streamGenerateContent") {
        if trimmed.contains("alt=sse") {
            return trimmed.to_string();
        }
        let sep = if trimmed.contains('?') { '&' } else { '?' };
        return format!("{trimmed}{sep}alt=sse");
    }
    if trimmed.ends_with("/models") {
        return format!("{trimmed}/{model_id}:streamGenerateContent?alt=sse");
    }
    if trimmed.ends_with("/publishers/google")
        || trimmed.ends_with("/v1")
        || trimmed.ends_with("/v1beta")
        || trimmed.ends_with("/v1beta1")
    {
        return format!("{trimmed}/models/{model_id}:streamGenerateContent?alt=sse");
    }
    if is_bare_vertex_host(trimmed) {
        return format!(
            "{trimmed}/v1/publishers/google/models/{model_id}:streamGenerateContent?alt=sse"
        );
    }
    format!("{trimmed}/v1beta/models/{model_id}:streamGenerateContent?alt=sse")
}

fn is_bare_vertex_host(url: &str) -> bool {
    let Some(after_scheme) = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
    else {
        return false;
    };
    let host_port = after_scheme.split('/').next().unwrap_or_default();
    let host = host_port.split(':').next().unwrap_or_default();
    !after_scheme.contains('/')
        && (host.eq_ignore_ascii_case("aiplatform.googleapis.com")
            || host
                .to_ascii_lowercase()
                .ends_with("-aiplatform.googleapis.com"))
}

fn is_loopback_http(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("http://") else {
        return false;
    };
    let authority = rest.split('/').next().unwrap_or_default();
    if let Some(bracketed) = authority.strip_prefix('[') {
        let host = bracketed.split(']').next().unwrap_or_default();
        return host == "::1";
    }
    let host = authority.split(':').next().unwrap_or_default();
    host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1"
}

async fn resolve_gemini_auth(
    http: &reqwest::Client,
    token_cache: &Mutex<Option<CachedGcpToken>>,
    profile: &ModelProfile,
    endpoint: &str,
    force_refresh: bool,
) -> Result<GeminiAuth, ModelError> {
    if let Some(key) = resolve_api_key(profile)? {
        return Ok(GeminiAuth::ApiKey(key));
    }
    if is_loopback_http(endpoint) {
        return Ok(GeminiAuth::None);
    }
    let token = get_gcp_access_token(http, token_cache, force_refresh).await?;
    Ok(GeminiAuth::Bearer(token))
}

async fn get_gcp_access_token(
    http: &reqwest::Client,
    token_cache: &Mutex<Option<CachedGcpToken>>,
    force_refresh: bool,
) -> Result<String, ModelError> {
    let mut guard = token_cache.lock().await;
    if !force_refresh
        && let Some(cached) = guard.as_ref()
        && Instant::now() < cached.expires_at
    {
        return Ok(cached.token.clone());
    }
    if force_refresh {
        *guard = None;
    }

    if let Some(cached) = try_refresh_authorized_user_adc(http).await {
        let token = cached.token.clone();
        *guard = Some(cached);
        return Ok(token);
    }

    for args in [
        ["auth", "application-default", "print-access-token"].as_slice(),
        ["auth", "print-access-token"].as_slice(),
    ] {
        if let Ok(output) = tokio::process::Command::new("gcloud")
            .args(args)
            .output()
            .await
            && output.status.success()
        {
            let token = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if !token.is_empty() {
                *guard = Some(CachedGcpToken {
                    token: token.clone(),
                    expires_at: Instant::now() + DEFAULT_GCLOUD_TOKEN_TTL,
                });
                return Ok(token);
            }
        }
    }

    Err(ModelError::non_retryable(
        "Gemini/Vertex AI authentication unavailable: set `api_key_env` (e.g. X_GOOG_API_KEY or GEMINI_API_KEY) or run `gcloud auth application-default login`",
    ))
}

#[derive(Deserialize)]
struct AuthorizedUserAdc {
    #[serde(rename = "type")]
    cred_type: Option<String>,
    client_id: Option<String>,
    client_secret: Option<String>,
    refresh_token: Option<String>,
}

#[derive(Deserialize)]
struct OAuthTokenResponse {
    access_token: Option<String>,
    expires_in: Option<u64>,
}

async fn try_refresh_authorized_user_adc(http: &reqwest::Client) -> Option<CachedGcpToken> {
    let path = std::env::var_os("GOOGLE_APPLICATION_CREDENTIALS")
        .map(PathBuf::from)
        .filter(|p| p.exists())
        .or_else(|| {
            std::env::var_os("HOME")
                .map(|home| {
                    PathBuf::from(home).join(".config/gcloud/application_default_credentials.json")
                })
                .filter(|p| p.exists())
        })?;
    let raw = tokio::fs::read_to_string(path).await.ok()?;
    let adc: AuthorizedUserAdc = serde_json::from_str(&raw).ok()?;
    if adc.cred_type.as_deref() != Some("authorized_user") {
        return None;
    }
    let client_id = adc.client_id.filter(|s| !s.trim().is_empty())?;
    let client_secret = adc.client_secret.filter(|s| !s.trim().is_empty())?;
    let refresh_token = adc.refresh_token.filter(|s| !s.trim().is_empty())?;

    let form_body = format!(
        "client_id={}&client_secret={}&refresh_token={}&grant_type=refresh_token",
        pct_encode(&client_id),
        pct_encode(&client_secret),
        pct_encode(&refresh_token),
    );
    let resp = tokio::time::timeout(
        Duration::from_secs(15),
        http.post(OAUTH_TOKEN_ENDPOINT)
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            )
            .body(form_body)
            .send(),
    )
    .await
    .ok()?
    .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let body: OAuthTokenResponse = resp.json().await.ok()?;
    let token = body
        .access_token
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())?;
    let ttl_secs = body
        .expires_in
        .unwrap_or(3600)
        .saturating_sub(300)
        .clamp(60, 3000);
    Some(CachedGcpToken {
        token,
        expires_at: Instant::now() + Duration::from_secs(ttl_secs),
    })
}

fn pct_encode(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(*byte, b'-' | b'_' | b'.' | b'~') {
            out.push(*byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

pub(crate) fn build_gemini_request_body(
    profile: &ModelProfile,
    prompt_items: &[PromptItem],
    tools: &[Value],
) -> Value {
    let mut system_texts = Vec::new();
    let mut call_names: BTreeMap<&str, &str> = BTreeMap::new();

    for item in prompt_items {
        match item {
            PromptItem::Message { role, content, .. } if role == "system" => {
                if !content.trim().is_empty() {
                    system_texts.push(content.as_str());
                }
            }
            PromptItem::FunctionCall { call_id, name, .. } if !call_id.is_empty() => {
                call_names.insert(call_id.as_str(), name.as_str());
            }
            _ => {}
        }
    }

    let mut contents = Vec::new();
    let mut idx = 0usize;
    while idx < prompt_items.len() {
        match &prompt_items[idx] {
            PromptItem::Message { role, .. } if role == "system" => {
                idx += 1;
            }
            PromptItem::FunctionCall { .. } => {
                let mut parts = Vec::new();
                let mut is_first = true;
                while idx < prompt_items.len()
                    && let PromptItem::FunctionCall {
                        call_id,
                        name,
                        arguments,
                    } = &prompt_items[idx]
                {
                    let args_val = parse_function_args_object(arguments);
                    let mut fc = Map::new();
                    fc.insert("name".to_string(), json!(name));
                    fc.insert("args".to_string(), args_val);
                    if !call_id.is_empty() {
                        fc.insert("id".to_string(), json!(call_id));
                    }

                    let mut part = Map::new();
                    part.insert("functionCall".to_string(), Value::Object(fc));
                    if is_first {
                        // Gemini 3/4 rejects persisted functionCall history unless the first
                        // functionCall part of each model turn carries thoughtSignature at Part level.
                        part.insert(
                            "thoughtSignature".to_string(),
                            json!(SKIP_THOUGHT_SIGNATURE),
                        );
                        is_first = false;
                    }
                    parts.push(Value::Object(part));
                    idx += 1;
                }
                contents.push(json!({ "role": "model", "parts": parts }));
            }
            PromptItem::FunctionCallOutput { .. } => {
                // Keep functionResponse in its own `user` Content separate from text turns;
                // mixing functionResponse and text in one `parts` array causes silent empty outputs on Gemini 3.
                let mut parts = Vec::new();
                while idx < prompt_items.len()
                    && let PromptItem::FunctionCallOutput { call_id, output } = &prompt_items[idx]
                {
                    let tool_name = call_names
                        .get(call_id.as_str())
                        .copied()
                        .unwrap_or("unknown_tool");
                    let mut fr = Map::new();
                    fr.insert("name".to_string(), json!(tool_name));
                    fr.insert("response".to_string(), json!({ "output": output }));
                    if !call_id.is_empty() {
                        fr.insert("id".to_string(), json!(call_id));
                    }
                    parts.push(json!({ "functionResponse": Value::Object(fr) }));
                    idx += 1;
                }
                contents.push(json!({ "role": "user", "parts": parts }));
            }
            PromptItem::Message { role, content, .. } => {
                let mapped_role = if role == "assistant" { "model" } else { "user" };
                contents.push(json!({
                    "role": mapped_role,
                    "parts": [{ "text": content }],
                }));
                idx += 1;
            }
        }
    }

    let mut body = Map::new();
    if !system_texts.is_empty() {
        body.insert(
            "systemInstruction".to_string(),
            json!({ "parts": [{ "text": system_texts.join("\n\n") }] }),
        );
    }
    body.insert("contents".to_string(), Value::Array(contents));

    if !tools.is_empty() {
        let decls: Vec<Value> = tools
            .iter()
            .filter_map(|tool| {
                let name = tool.get("name").and_then(Value::as_str)?.trim();
                if name.is_empty() {
                    return None;
                }
                let description = tool
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let parameters = tool
                    .get("parameters")
                    .cloned()
                    .unwrap_or_else(|| json!({ "type": "object", "properties": {} }));
                Some(json!({
                    "name": name,
                    "description": description,
                    "parametersJsonSchema": parameters,
                }))
            })
            .collect();
        if !decls.is_empty() {
            body.insert(
                "tools".to_string(),
                json!([{ "functionDeclarations": decls }]),
            );
            body.insert(
                "toolConfig".to_string(),
                json!({ "functionCallingConfig": { "mode": "AUTO" } }),
            );
        }
    }

    let mut gen_cfg = Map::new();
    if let Some(temp) = profile.temperature {
        gen_cfg.insert("temperature".to_string(), json!(temp));
    }
    if let Some(max_tokens) = profile.max_tokens {
        gen_cfg.insert("maxOutputTokens".to_string(), json!(max_tokens));
    }
    if let Some(thinking_cfg) =
        build_thinking_config(&profile.model, profile.reasoning_effort.as_deref())
    {
        gen_cfg.insert("thinkingConfig".to_string(), thinking_cfg);
    }
    if !gen_cfg.is_empty() {
        body.insert("generationConfig".to_string(), Value::Object(gen_cfg));
    }

    Value::Object(body)
}

fn parse_function_args_object(raw: &str) -> Value {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return json!({});
    }
    match serde_json::from_str::<Value>(trimmed) {
        Ok(Value::Object(obj)) => Value::Object(obj),
        _ => json!({ "raw": raw }),
    }
}

fn build_thinking_config(model: &str, raw_effort: Option<&str>) -> Option<Value> {
    let effort = raw_effort?.trim().to_ascii_lowercase();
    if effort.is_empty() {
        return None;
    }
    let model_id = model
        .trim()
        .strip_prefix("models/")
        .unwrap_or(model.trim())
        .to_ascii_lowercase();
    if model_id.starts_with("gemini-2.5") {
        let budget = match effort.as_str() {
            "none" | "off" | "minimal" => 0,
            "low" => 1024,
            "medium" => 4096,
            "high" | "xhigh" | "max" => 8192,
            _ => return None,
        };
        Some(json!({ "thinkingBudget": budget }))
    } else {
        let level = match effort.as_str() {
            "none" | "off" | "minimal" => "MINIMAL",
            "low" => "LOW",
            "medium" => "MEDIUM",
            "high" | "xhigh" | "max" => "HIGH",
            _ => return None,
        };
        Some(json!({ "thinkingLevel": level }))
    }
}

async fn parse_gemini_sse_response(
    response: reqwest::Response,
) -> Result<ModelInvocationOutcome, ModelError> {
    let mut stream = response.bytes_stream();
    let mut raw_buffer: Vec<u8> = Vec::new();
    let mut parser = GeminiStreamAccumulator::default();

    loop {
        let next_chunk = tokio::time::timeout(CHUNK_IDLE_TIMEOUT, stream.next())
            .await
            .map_err(|_| ModelError::retryable("Gemini SSE stream timed out waiting for chunk"))?;
        let Some(chunk_res) = next_chunk else {
            break;
        };
        let chunk = chunk_res.map_err(|error| {
            ModelError::retryable(format!("Gemini stream chunk error: {error}"))
        })?;
        raw_buffer.extend_from_slice(&chunk);

        while let Some(pos) = raw_buffer.iter().position(|&b| b == b'\n') {
            let mut line_bytes: Vec<u8> = raw_buffer.drain(..=pos).collect();
            if line_bytes.ends_with(b"\n") {
                line_bytes.pop();
            }
            if line_bytes.ends_with(b"\r") {
                line_bytes.pop();
            }
            let line = String::from_utf8_lossy(&line_bytes);
            if parser.process_sse_line(&line)? {
                return parser.finish();
            }
        }
    }

    if !raw_buffer.is_empty() {
        let line = String::from_utf8_lossy(&raw_buffer);
        let _ = parser.process_sse_line(&line)?;
    }

    parser.finish()
}

#[derive(Default)]
struct GeminiStreamAccumulator {
    invocations: Vec<ActionInvocation>,
    seen_call_ids: BTreeSet<String>,
    active_assistant_text: String,
    assistant_outputs: Vec<String>,
    reasoning_summary: String,
    usage: Option<ModelUsageMetrics>,
    finish_reason: Option<String>,
    diagnostics: Vec<String>,
}

impl GeminiStreamAccumulator {
    fn process_sse_line(&mut self, line: &str) -> Result<bool, ModelError> {
        let trimmed = line.trim();
        if trimmed.is_empty() || !trimmed.starts_with("data:") {
            return Ok(false);
        }
        let payload = trimmed[5..].trim();
        if payload == "[DONE]" {
            return Ok(true);
        }
        let value: Value = serde_json::from_str(payload).map_err(|error| {
            ModelError::retryable(format!("invalid Gemini stream JSON payload: {error}"))
        })?;
        self.handle_chunk(value)?;
        Ok(false)
    }

    fn handle_chunk(&mut self, value: Value) -> Result<(), ModelError> {
        if let Some(err_val) = value.get("error") {
            let code = err_val
                .get("code")
                .and_then(Value::as_u64)
                .and_then(|c| u16::try_from(c).ok());
            let message = err_val
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("unknown Gemini stream error");
            let summary = format!(
                "Gemini stream error: {}",
                truncate_utf8_preview(message, ERROR_BODY_LOG_MAX_BYTES)
            );
            if is_context_overflow_error(code, message) {
                return Err(ModelError::context_overflow(summary));
            }
            return Err(ModelError {
                message: summary,
                retryable: code.is_some_and(should_retry_status),
                semantic: false,
                context_overflow: false,
            });
        }

        if let Some(usage) = extract_gemini_usage(&value) {
            self.usage = Some(usage);
        }

        let Some(candidate) = value
            .get("candidates")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
        else {
            return Ok(());
        };

        if let Some(reason) = candidate
            .get("finishReason")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            self.finish_reason = Some(reason.to_string());
        }

        let Some(parts) = candidate
            .get("content")
            .and_then(|c| c.get("parts"))
            .and_then(Value::as_array)
        else {
            return Ok(());
        };

        for part in parts {
            let is_thought = part.get("thought").and_then(Value::as_bool) == Some(true);
            if is_thought {
                if let Some(text) = part.get("text").and_then(Value::as_str) {
                    self.reasoning_summary.push_str(text);
                }
            } else if let Some(text) = part.get("text").and_then(Value::as_str)
                && !text.is_empty()
            {
                self.active_assistant_text.push_str(text);
            }

            if let Some(fc) = part.get("functionCall").and_then(Value::as_object) {
                let Some(name) = fc
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    continue;
                };
                let call_id = fc
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                if let Some(id) = call_id.as_ref()
                    && !self.seen_call_ids.insert(id.clone())
                {
                    continue;
                }
                let args_val = fc.get("args").cloned().unwrap_or_else(|| json!({}));
                let args_json = serde_json::to_string(&args_val).map_err(|error| {
                    ModelError::non_retryable(format!(
                        "failed to serialize Gemini tool arguments: {error}"
                    ))
                })?;
                let call_key = call_id
                    .clone()
                    .unwrap_or_else(|| format!("gemini_call_{}", self.invocations.len()));
                self.invocations.push(ActionInvocation {
                    action_id: name.to_string(),
                    args_json,
                    call_key,
                    call_id,
                });
            }
        }

        Ok(())
    }

    fn finish(mut self) -> Result<ModelInvocationOutcome, ModelError> {
        if !self.active_assistant_text.trim().is_empty() {
            self.assistant_outputs
                .push(std::mem::take(&mut self.active_assistant_text));
        }

        if let Some(usage) = &self.usage {
            self.diagnostics.push(format!(
                "gemini_usage input={} cached={} output={} reasoning={} total={}",
                usage.input_tokens,
                usage.cached_input_tokens,
                usage.output_tokens,
                usage.reasoning_tokens,
                usage.total_tokens
            ));
        }

        if self.invocations.is_empty()
            && let Some(reason) = self.finish_reason.as_deref()
        {
            match reason {
                "MALFORMED_FUNCTION_CALL" => {
                    return Err(ModelError::semantic(
                        "Gemini reported MALFORMED_FUNCTION_CALL; retry with valid JSON tool arguments",
                    ));
                }
                "MAX_TOKENS" => {
                    return Err(ModelError::semantic(
                        "response truncated at max_output_tokens before producing a tool call; split large writes into smaller steps or keep reasoning/output concise",
                    ));
                }
                "SAFETY" | "RECITATION" | "PROHIBITED_CONTENT" | "BLOCKLIST" | "SPII"
                    if self.assistant_outputs.is_empty() =>
                {
                    return Err(ModelError::non_retryable(format!(
                        "Gemini response blocked (finishReason={reason})"
                    )));
                }
                _ => {}
            }
        }

        Ok(ModelInvocationOutcome {
            invocations: self.invocations,
            assistant_outputs: self.assistant_outputs,
            reasoning_summary: self.reasoning_summary,
            usage: self.usage,
            diagnostics: self.diagnostics,
        })
    }
}

fn extract_gemini_usage(value: &Value) -> Option<ModelUsageMetrics> {
    let usage = value.get("usageMetadata")?;
    let has_counts = usage.get("promptTokenCount").is_some()
        || usage.get("candidatesTokenCount").is_some()
        || usage.get("totalTokenCount").is_some();
    if !has_counts {
        return None;
    }
    let input_tokens = usage
        .get("promptTokenCount")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cached_input_tokens = usage
        .get("cachedContentTokenCount")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let output_tokens = usage
        .get("candidatesTokenCount")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let reasoning_tokens = usage
        .get("thoughtsTokenCount")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let total_tokens = usage
        .get("totalTokenCount")
        .and_then(Value::as_u64)
        .unwrap_or_else(|| {
            input_tokens
                .saturating_add(output_tokens)
                .saturating_add(reasoning_tokens)
        });

    Some(ModelUsageMetrics {
        input_tokens,
        output_tokens,
        total_tokens,
        cached_input_tokens,
        reasoning_tokens,
    })
}

#[cfg(test)]
mod tests {
    use fathom_protocol::{ModelApi, ModelProfile};
    use serde_json::json;

    use super::{GeminiStreamAccumulator, build_gemini_request_body, resolve_gemini_stream_url};
    use crate::agent::types::PromptItem;

    fn gemini_profile(model: &str, effort: Option<&str>) -> ModelProfile {
        ModelProfile {
            id: "gem".to_string(),
            api: ModelApi::Gemini,
            base_url: "https://aiplatform.googleapis.com/v1/publishers/google".to_string(),
            model: model.to_string(),
            api_key_env: Some("X_GOOG_API_KEY".to_string()),
            temperature: Some(0.2),
            max_tokens: Some(1024),
            context_window: Some(1_048_576),
            reasoning_effort: effort.map(str::to_string),
        }
    }

    #[test]
    fn resolves_gemini_and_vertex_stream_urls() {
        assert_eq!(
            resolve_gemini_stream_url(
                "https://aiplatform.googleapis.com/v1/publishers/google",
                "gemini-3-flash-preview",
            ),
            "https://aiplatform.googleapis.com/v1/publishers/google/models/gemini-3-flash-preview:streamGenerateContent?alt=sse"
        );
        assert_eq!(
            resolve_gemini_stream_url(
                "https://aiplatform.googleapis.com",
                "models/gemini-3-flash-preview",
            ),
            "https://aiplatform.googleapis.com/v1/publishers/google/models/gemini-3-flash-preview:streamGenerateContent?alt=sse"
        );
        assert_eq!(
            resolve_gemini_stream_url(
                "https://us-central1-aiplatform.googleapis.com/v1/projects/p/locations/us-central1/publishers/google",
                "gemini-2.5-flash",
            ),
            "https://us-central1-aiplatform.googleapis.com/v1/projects/p/locations/us-central1/publishers/google/models/gemini-2.5-flash:streamGenerateContent?alt=sse"
        );
        assert_eq!(
            resolve_gemini_stream_url(
                "https://generativelanguage.googleapis.com/v1beta",
                "gemini-2.5-flash",
            ),
            "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-flash:streamGenerateContent?alt=sse"
        );
        assert_eq!(
            resolve_gemini_stream_url(
                "https://generativelanguage.googleapis.com",
                "gemini-2.5-flash",
            ),
            "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-flash:streamGenerateContent?alt=sse"
        );
        assert_eq!(
            resolve_gemini_stream_url(
                "http://127.0.0.1:9999/v1/publishers/google/models/mock:streamGenerateContent",
                "mock",
            ),
            "http://127.0.0.1:9999/v1/publishers/google/models/mock:streamGenerateContent?alt=sse"
        );
    }

    #[test]
    fn builds_gemini_request_with_system_instruction_separate_function_response_turns_and_thought_signature()
     {
        let profile = gemini_profile("gemini-3-flash-preview", Some("low"));
        let tools = vec![json!({
            "type": "function",
            "name": "room__post_message",
            "description": "Post a message",
            "parameters": {
                "type": "object",
                "properties": {
                    "content": { "type": "string" },
                    "room_id": { "type": ["string", "null"] }
                },
                "required": ["content"],
                "additionalProperties": false
            }
        })];
        let items = vec![
            PromptItem::Message {
                role: "system".to_string(),
                label: "harness".to_string(),
                content: "You are an agent.".to_string(),
            },
            PromptItem::Message {
                role: "user".to_string(),
                label: "transcript".to_string(),
                content: "Start.".to_string(),
            },
            PromptItem::FunctionCall {
                call_id: "c1".to_string(),
                name: "room__post_message".to_string(),
                arguments: r#"{"content":"hi"}"#.to_string(),
            },
            PromptItem::FunctionCall {
                call_id: "c2".to_string(),
                name: "filesystem__read".to_string(),
                arguments: r#"{"path":"workspace://repo/a.txt"}"#.to_string(),
            },
            PromptItem::FunctionCallOutput {
                call_id: "c1".to_string(),
                output: "posted".to_string(),
            },
            PromptItem::FunctionCallOutput {
                call_id: "c2".to_string(),
                output: "1: ok".to_string(),
            },
            PromptItem::Message {
                role: "user".to_string(),
                label: "turn_note".to_string(),
                content: "Continue.".to_string(),
            },
        ];

        let body = build_gemini_request_body(&profile, &items, &tools);
        assert_eq!(
            body["systemInstruction"]["parts"][0]["text"],
            "You are an agent."
        );
        assert_eq!(
            body["generationConfig"]["thinkingConfig"],
            json!({ "thinkingLevel": "LOW" })
        );
        assert!(
            body["generationConfig"]["thinkingConfig"]
                .get("thinkingBudget")
                .is_none()
        );
        assert_eq!(
            body["tools"][0]["functionDeclarations"][0]["parametersJsonSchema"]["additionalProperties"],
            false
        );

        let contents = body["contents"].as_array().expect("contents array");
        assert_eq!(contents.len(), 4);
        assert_eq!(contents[0]["role"], "user");
        assert_eq!(contents[0]["parts"][0]["text"], "Start.");

        // Parallel functionCalls grouped into one model turn, thoughtSignature on first part ONLY at Part level.
        assert_eq!(contents[1]["role"], "model");
        let fc_parts = contents[1]["parts"].as_array().expect("fc parts");
        assert_eq!(fc_parts.len(), 2);
        assert_eq!(
            fc_parts[0]["thoughtSignature"],
            "skip_thought_signature_validator"
        );
        assert!(
            fc_parts[0]["functionCall"]
                .get("thoughtSignature")
                .is_none()
        );
        assert!(fc_parts[1].get("thoughtSignature").is_none());
        assert_eq!(fc_parts[0]["functionCall"]["id"], "c1");
        assert_eq!(fc_parts[1]["functionCall"]["id"], "c2");

        // FunctionCallOutputs kept strictly in their own user turn separate from text turn.
        assert_eq!(contents[2]["role"], "user");
        let fr_parts = contents[2]["parts"].as_array().expect("fr parts");
        assert_eq!(fr_parts.len(), 2);
        assert!(fr_parts.iter().all(|p| p.get("text").is_none()));
        assert_eq!(
            fr_parts[0]["functionResponse"]["name"],
            "room__post_message"
        );
        assert_eq!(fr_parts[1]["functionResponse"]["name"], "filesystem__read");

        assert_eq!(contents[3]["role"], "user");
        assert_eq!(contents[3]["parts"][0]["text"], "Continue.");

        let legacy_profile = gemini_profile("gemini-2.5-flash", Some("medium"));
        let legacy_body = build_gemini_request_body(&legacy_profile, &[], &[]);
        assert_eq!(
            legacy_body["generationConfig"]["thinkingConfig"],
            json!({ "thinkingBudget": 4096 })
        );
        assert!(
            legacy_body["generationConfig"]["thinkingConfig"]
                .get("thinkingLevel")
                .is_none()
        );
    }

    #[test]
    fn parses_gemini_sse_stream_usage_overwrite_thoughts_parallel_calls_and_errors() {
        let mut acc = GeminiStreamAccumulator::default();
        let events = [
            r#"data: {"candidates":[{"content":{"role":"model","parts":[{"thought":true,"text":"planning..."}]}}],"usageMetadata":{"trafficType":"ON_DEMAND"}}"#,
            r#"data: {"candidates":[{"content":{"role":"model","parts":[{"functionCall":{"id":"call_1","name":"filesystem__read","args":{"path":"workspace://repo/a.txt"}}},{"functionCall":{"id":"call_2","name":"room__post_message","args":{"content":"hi"}}}]}}]}"#,
            r#"data: {"candidates":[{"content":{"role":"model","parts":[{"text":"summary "}]}},{"content":{}}]}"#,
            r#"data: {"candidates":[{"content":{"role":"model","parts":[{"text":"line","thoughtSignature":"opaque"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":120,"cachedContentTokenCount":80,"candidatesTokenCount":25,"thoughtsTokenCount":14,"totalTokenCount":159}}"#,
            r#"data: [DONE]"#,
        ];

        for line in events {
            if acc.process_sse_line(line).expect("parse sse line") {
                break;
            }
        }
        let out = acc.finish().expect("finish succeeds");
        assert_eq!(out.reasoning_summary, "planning...");
        assert_eq!(out.assistant_outputs, vec!["summary line"]);
        assert_eq!(out.invocations.len(), 2);
        assert_eq!(out.invocations[0].action_id, "filesystem__read");
        assert_eq!(out.invocations[0].call_id.as_deref(), Some("call_1"));
        assert_eq!(out.invocations[1].action_id, "room__post_message");
        let usage = out.usage.expect("final usage captured");
        assert_eq!(usage.input_tokens, 120);
        assert_eq!(usage.cached_input_tokens, 80);
        assert_eq!(usage.output_tokens, 25);
        assert_eq!(usage.reasoning_tokens, 14);
        assert_eq!(usage.total_tokens, 159);

        let mut malformed = GeminiStreamAccumulator::default();
        malformed
            .process_sse_line(
                r#"data: {"candidates":[{"finishReason":"MALFORMED_FUNCTION_CALL"}]}"#,
            )
            .expect("parse malformed");
        let err = malformed.finish().expect_err("expected semantic error");
        assert!(err.semantic);
        assert!(err.message.contains("MALFORMED_FUNCTION_CALL"));

        let mut max_tokens = GeminiStreamAccumulator::default();
        max_tokens
            .process_sse_line(r#"data: {"candidates":[{"finishReason":"MAX_TOKENS"}]}"#)
            .expect("parse max_tokens");
        let err = max_tokens.finish().expect_err("expected semantic error");
        assert!(err.semantic);
        assert!(err.message.contains("max_output_tokens"));

        let mut blocked = GeminiStreamAccumulator::default();
        blocked
            .process_sse_line(r#"data: {"candidates":[{"finishReason":"SAFETY"}]}"#)
            .expect("parse safety");
        let err = blocked.finish().expect_err("expected non_retryable error");
        assert!(!err.retryable && !err.semantic);
        assert!(err.message.contains("SAFETY"));
    }
}
