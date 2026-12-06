use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use fathom_protocol::ModelProfile;
use futures_util::StreamExt;
use reqwest::header::RETRY_AFTER;
use serde_json::{Map, Value, json};

use crate::util::truncate_utf8_preview;

use super::retry::RetryPolicy;
use super::types::{
    ActionInvocation, ModelError, ModelInvocationOutcome, ModelUsageMetrics, PromptItem,
};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const HEADER_TIMEOUT: Duration = Duration::from_secs(120);
const CHUNK_IDLE_TIMEOUT: Duration = Duration::from_secs(120);
const ERROR_BODY_LOG_MAX_BYTES: usize = 512;

#[derive(Debug, Clone)]
struct PartialActionCall {
    call_id: Option<String>,
    name: Option<String>,
    arguments: String,
    completed: bool,
}

#[derive(Clone)]
pub struct OpenResponsesClient {
    http: reqwest::Client,
    retry_policy: RetryPolicy,
}

impl OpenResponsesClient {
    pub fn new() -> Result<Self, String> {
        let http = reqwest::Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .build()
            .map_err(|error| format!("failed to construct reqwest client: {error}"))?;
        Ok(Self {
            http,
            retry_policy: RetryPolicy::conservative(),
        })
    }

    pub async fn invoke(
        &self,
        profile: &ModelProfile,
        prompt_items: &[PromptItem],
        tools: &[Value],
    ) -> Result<ModelInvocationOutcome, ModelError> {
        let api_key = resolve_api_key(profile)?;
        let endpoint = resolve_responses_url(&profile.base_url);
        let body = build_request_body(profile, prompt_items, tools);

        let mut attempts = 0usize;
        let max_retries = self.retry_policy.max_retries();
        let mut last_error: Option<ModelError> = None;

        while attempts <= max_retries {
            let mut req = self.http.post(&endpoint).json(&body);
            if let Some(key) = api_key.as_deref() {
                req = req.bearer_auth(key);
            }

            let response_res = tokio::time::timeout(HEADER_TIMEOUT, req.send()).await;
            match response_res {
                Ok(Ok(response)) if response.status().is_success() => {
                    match parse_sse_response(response).await {
                        Ok(outcome) => return Ok(outcome),
                        Err(err) if err.semantic || !err.retryable || attempts >= max_retries => {
                            return Err(err);
                        }
                        Err(err) => {
                            last_error = Some(err);
                            let delay = self.retry_policy.compute_delay(attempts, None);
                            tokio::time::sleep(delay).await;
                            attempts += 1;
                        }
                    }
                }
                Ok(Ok(response)) => {
                    let status = response.status();
                    let retry_after = parse_retry_after(response.headers());
                    let text = response.text().await.unwrap_or_default();
                    let msg = format!(
                        "OpenResponses request to `{endpoint}` failed: status={} body={}",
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
                        let delay = self.retry_policy.compute_delay(attempts, retry_after);
                        tokio::time::sleep(delay).await;
                        attempts += 1;
                        continue;
                    }
                    return Err(err);
                }
                Ok(Err(error)) => {
                    let retryable = should_retry_transport(&error);
                    let err = ModelError {
                        message: format!("OpenResponses transport error: {error}"),
                        retryable,
                        semantic: false,
                        context_overflow: false,
                    };
                    if retryable && attempts < max_retries {
                        last_error = Some(err);
                        let delay = self.retry_policy.compute_delay(attempts, None);
                        tokio::time::sleep(delay).await;
                        attempts += 1;
                        continue;
                    }
                    return Err(err);
                }
                Err(_) => {
                    let err = ModelError::retryable(format!(
                        "OpenResponses request to `{endpoint}` timed out waiting for headers"
                    ));
                    if attempts < max_retries {
                        last_error = Some(err);
                        let delay = self.retry_policy.compute_delay(attempts, None);
                        tokio::time::sleep(delay).await;
                        attempts += 1;
                        continue;
                    }
                    return Err(err);
                }
            }
        }

        Err(last_error.unwrap_or_else(|| {
            ModelError::non_retryable("OpenResponses request failed without an error payload")
        }))
    }
}

pub fn resolve_responses_url(base_url: &str) -> String {
    let trimmed = base_url.trim().trim_end_matches('/');
    if trimmed.ends_with("/responses") {
        trimmed.to_string()
    } else if trimmed.ends_with("/v1") {
        format!("{trimmed}/responses")
    } else {
        format!("{trimmed}/v1/responses")
    }
}

fn resolve_api_key(profile: &ModelProfile) -> Result<Option<String>, ModelError> {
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

fn build_request_body(
    profile: &ModelProfile,
    prompt_items: &[PromptItem],
    tools: &[Value],
) -> Value {
    let input_items: Vec<Value> = prompt_items
        .iter()
        .map(|item| match item {
            PromptItem::Message { role, content, .. } => json!({
                "role": role,
                "content": [{
                    "type": "input_text",
                    "text": content,
                }]
            }),
            PromptItem::FunctionCall {
                call_id,
                name,
                arguments,
            } => json!({
                "type": "function_call",
                "call_id": call_id,
                "name": name,
                "arguments": arguments,
            }),
            PromptItem::FunctionCallOutput { call_id, output } => json!({
                "type": "function_call_output",
                "call_id": call_id,
                "output": output,
            }),
        })
        .collect();

    let mut body = Map::new();
    body.insert("model".to_string(), json!(profile.model));
    body.insert("stream".to_string(), json!(true));
    body.insert("input".to_string(), Value::Array(input_items));
    if !tools.is_empty() {
        body.insert("tools".to_string(), Value::Array(tools.to_vec()));
        body.insert("tool_choice".to_string(), json!("auto"));
    }

    if let Some(effort) = profile
        .reasoning_effort
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        body.insert("reasoning".to_string(), json!({ "effort": effort }));
    }
    if let Some(temp) = profile.temperature {
        body.insert("temperature".to_string(), json!(temp));
    }
    if let Some(max_tokens) = profile.max_tokens {
        body.insert("max_output_tokens".to_string(), json!(max_tokens));
    }

    Value::Object(body)
}

async fn parse_sse_response(
    response: reqwest::Response,
) -> Result<ModelInvocationOutcome, ModelError> {
    let mut stream = response.bytes_stream();
    let mut raw_buffer: Vec<u8> = Vec::new();
    let mut parser = StreamAccumulator::default();

    loop {
        let next_chunk = tokio::time::timeout(CHUNK_IDLE_TIMEOUT, stream.next())
            .await
            .map_err(|_| {
                ModelError::retryable("OpenResponses SSE stream timed out waiting for chunk")
            })?;
        let Some(chunk_res) = next_chunk else {
            break;
        };
        let chunk = chunk_res.map_err(|error| {
            ModelError::retryable(format!("OpenResponses stream chunk error: {error}"))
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
struct StreamAccumulator {
    partial_calls: BTreeMap<String, PartialActionCall>,
    call_order: Vec<String>,
    active_assistant_text: String,
    assistant_outputs: Vec<String>,
    reasoning_summary: String,
    usage: Option<ModelUsageMetrics>,
    incomplete_reason: Option<String>,
    diagnostics: Vec<String>,
}

impl StreamAccumulator {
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
            ModelError::retryable(format!(
                "invalid OpenResponses stream JSON payload: {error}"
            ))
        })?;
        self.handle_event(value)?;
        Ok(false)
    }

    fn handle_event(&mut self, value: Value) -> Result<(), ModelError> {
        let event_type = value
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("unknown");

        if self.usage.is_none()
            && let Some(usage) = extract_usage_metrics(&value)
        {
            self.diagnostics.push(format!(
                "responses_usage input={} cached={} output={} reasoning={} total={}",
                usage.input_tokens,
                usage.cached_input_tokens,
                usage.output_tokens,
                usage.reasoning_tokens,
                usage.total_tokens
            ));
            self.usage = Some(usage);
        }

        match event_type {
            "response.output_text.delta" => {
                if let Some(delta) = value.get("delta").and_then(Value::as_str)
                    && !delta.is_empty()
                {
                    self.active_assistant_text.push_str(delta);
                }
            }
            "response.output_text.done" => {
                let text = value
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if text.is_empty() {
                    self.flush_assistant_text();
                } else {
                    self.finalize_assistant_text(text.to_string());
                }
            }
            "response.reasoning_summary_text.delta" => {
                if let Some(delta) = value.get("delta").and_then(Value::as_str) {
                    self.reasoning_summary.push_str(delta);
                }
            }
            "response.function_call_arguments.delta" => {
                let key = extract_call_key(&value).unwrap_or_else(|| "unknown_call".to_string());
                let delta = value
                    .get("delta")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let entry = self.ensure_partial_call(&key);
                if let Some(call_id) = value.get("call_id").and_then(Value::as_str) {
                    entry.call_id = Some(call_id.to_string());
                }
                if let Some(name) = value.get("name").and_then(Value::as_str) {
                    entry.name = Some(name.to_string());
                }
                entry.arguments.push_str(delta);
            }
            "response.function_call_arguments.done" => {
                let key = extract_call_key(&value).unwrap_or_else(|| "unknown_call".to_string());
                let arguments = value.get("arguments").and_then(Value::as_str);
                let entry = self.ensure_partial_call(&key);
                if let Some(call_id) = value.get("call_id").and_then(Value::as_str) {
                    entry.call_id = Some(call_id.to_string());
                }
                if let Some(name) = value.get("name").and_then(Value::as_str) {
                    entry.name = Some(name.to_string());
                }
                if let Some(args) = arguments
                    && !args.is_empty()
                {
                    entry.arguments = args.to_string();
                }
                entry.completed = true;
            }
            "response.output_item.added" | "response.output_item.done" => {
                if let Some(item) = value.get("item") {
                    self.capture_output_item(item, event_type == "response.output_item.done");
                }
            }
            "response.completed" | "response.done" => {
                if let Some(resp) = value.get("response") {
                    if resp.get("status").and_then(Value::as_str) == Some("incomplete")
                        && self.incomplete_reason.is_none()
                    {
                        self.incomplete_reason = Some(
                            resp.get("incomplete_details")
                                .and_then(|d| d.get("reason"))
                                .and_then(Value::as_str)
                                .unwrap_or("unknown")
                                .to_string(),
                        );
                    }
                    if let Some(outputs) = resp.get("output").and_then(Value::as_array) {
                        for item in outputs {
                            self.capture_output_item(item, true);
                        }
                    }
                }
            }
            "response.incomplete" => {
                let resp = value.get("response");
                let reason = resp
                    .and_then(|r| r.get("incomplete_details"))
                    .and_then(|d| d.get("reason"))
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                self.incomplete_reason = Some(reason.to_string());
                if let Some(outputs) = resp.and_then(|r| r.get("output")).and_then(Value::as_array)
                {
                    for item in outputs {
                        self.capture_output_item(item, false);
                    }
                }
            }
            "response.error" | "response.failed" => {
                let summary = extract_concise_stream_error(&value);
                let msg = format!("OpenResponses stream reported failure: {summary}");
                if is_context_overflow_error(None, &summary) {
                    return Err(ModelError::context_overflow(msg));
                }
                return Err(ModelError::non_retryable(msg));
            }
            _ => {}
        }

        Ok(())
    }

    fn ensure_partial_call(&mut self, key: &str) -> &mut PartialActionCall {
        if !self.partial_calls.contains_key(key) {
            self.call_order.push(key.to_string());
            self.partial_calls.insert(
                key.to_string(),
                PartialActionCall {
                    call_id: None,
                    name: None,
                    arguments: String::new(),
                    completed: false,
                },
            );
        }
        self.partial_calls
            .get_mut(key)
            .expect("partial call inserted just above")
    }

    fn capture_output_item(&mut self, item: &Value, is_done: bool) {
        match item.get("type").and_then(Value::as_str) {
            Some("function_call") => {
                let key = item
                    .get("id")
                    .and_then(Value::as_str)
                    .or_else(|| item.get("call_id").and_then(Value::as_str))
                    .unwrap_or("unknown_call")
                    .to_string();
                let entry = self.ensure_partial_call(&key);
                if let Some(call_id) = item.get("call_id").and_then(Value::as_str) {
                    entry.call_id = Some(call_id.to_string());
                }
                if let Some(name) = item.get("name").and_then(Value::as_str) {
                    entry.name = Some(name.to_string());
                }
                if let Some(arguments) = item.get("arguments").and_then(Value::as_str)
                    && !arguments.is_empty()
                {
                    entry.arguments = arguments.to_string();
                }
                if is_done {
                    entry.completed = true;
                }
            }
            Some("message") => {
                let text = extract_message_text(item);
                if !text.trim().is_empty() {
                    self.finalize_assistant_text(text);
                }
            }
            _ => {}
        }
    }

    fn finalize_assistant_text(&mut self, text: String) {
        if text == self.active_assistant_text {
            self.flush_assistant_text();
            return;
        }
        if !text.starts_with(&self.active_assistant_text) {
            self.flush_assistant_text();
        }
        self.active_assistant_text = text;
        self.flush_assistant_text();
    }

    fn flush_assistant_text(&mut self) {
        if self.active_assistant_text.trim().is_empty() {
            self.active_assistant_text.clear();
            return;
        }
        let text = std::mem::take(&mut self.active_assistant_text);
        if self.assistant_outputs.last() != Some(&text) {
            self.assistant_outputs.push(text);
        }
    }

    fn finish(mut self) -> Result<ModelInvocationOutcome, ModelError> {
        self.flush_assistant_text();

        let mut invocations = Vec::new();
        let mut seen_dispatch_keys = BTreeSet::new();

        for key in &self.call_order {
            let Some(call) = self.partial_calls.get(key) else {
                continue;
            };
            let Some(name) = call
                .name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let dispatch_key = call.call_id.clone().unwrap_or_else(|| key.clone());
            if !seen_dispatch_keys.insert(dispatch_key) {
                continue;
            }
            let raw_args = if call.arguments.trim().is_empty() {
                "{}".to_string()
            } else {
                call.arguments.clone()
            };
            let args_value: Value = serde_json::from_str(&raw_args).map_err(|error| {
                if self.incomplete_reason.as_deref() == Some("max_output_tokens") {
                    ModelError::semantic(format!(
                        "tool `{name}` arguments truncated at max_output_tokens; split large writes into smaller steps or keep output concise"
                    ))
                } else {
                    ModelError::semantic(format!(
                        "invalid arguments JSON for tool `{name}`: {error}; payload={}",
                        truncate_utf8_preview(&raw_args, 256)
                    ))
                }
            })?;
            let args_json = serde_json::to_string(&args_value).map_err(|error| {
                ModelError::non_retryable(format!("failed to serialize tool arguments: {error}"))
            })?;

            invocations.push(ActionInvocation {
                action_id: name.to_string(),
                args_json,
                call_key: key.clone(),
                call_id: call.call_id.clone(),
            });
        }

        if invocations.is_empty()
            && let Some(reason) = &self.incomplete_reason
        {
            let msg = if reason == "max_output_tokens" {
                "response truncated at max_output_tokens before producing a tool call; split large writes into smaller steps or keep reasoning/output concise".to_string()
            } else {
                format!(
                    "OpenResponses stream ended incomplete (reason={reason}) without a tool call"
                )
            };
            return Err(ModelError::semantic(msg));
        }

        Ok(ModelInvocationOutcome {
            invocations,
            assistant_outputs: self.assistant_outputs,
            reasoning_summary: self.reasoning_summary,
            usage: self.usage,
            diagnostics: self.diagnostics,
        })
    }
}

fn extract_call_key(value: &Value) -> Option<String> {
    value
        .get("item_id")
        .and_then(Value::as_str)
        .or_else(|| value.get("call_id").and_then(Value::as_str))
        .map(str::to_string)
}

fn extract_message_text(item: &Value) -> String {
    let Some(contents) = item.get("content").and_then(Value::as_array) else {
        return String::new();
    };
    contents
        .iter()
        .filter_map(|content| {
            if content.get("type").and_then(Value::as_str) == Some("output_text") {
                content
                    .get("text")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            } else {
                None
            }
        })
        .collect::<Vec<_>>()
        .join("")
}

fn extract_usage_metrics(value: &Value) -> Option<ModelUsageMetrics> {
    let usage = value
        .get("response")
        .and_then(|resp| resp.get("usage"))
        .or_else(|| value.get("usage"))?;

    let input_tokens = usage
        .get("input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let output_tokens = usage
        .get("output_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let total_tokens = usage
        .get("total_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(input_tokens.saturating_add(output_tokens));
    let cached_input_tokens = usage
        .get("input_tokens_details")
        .and_then(|d| d.get("cached_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let reasoning_tokens = usage
        .get("output_tokens_details")
        .and_then(|d| d.get("reasoning_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);

    Some(ModelUsageMetrics {
        input_tokens,
        output_tokens,
        total_tokens,
        cached_input_tokens,
        reasoning_tokens,
    })
}

fn parse_retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    let raw = headers.get(RETRY_AFTER)?.to_str().ok()?;
    let seconds = raw.trim().parse::<u64>().ok()?;
    Some(Duration::from_secs(seconds))
}

fn should_retry_status(status: u16) -> bool {
    status == 408 || status == 409 || status == 429 || status >= 500
}

fn should_retry_transport(error: &reqwest::Error) -> bool {
    error.is_timeout() || error.is_connect() || error.is_request() || error.is_body()
}

pub(crate) fn extract_concise_stream_error(value: &Value) -> String {
    let event_type = value
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("response.error");
    let response_id = value
        .get("response")
        .and_then(|resp| resp.get("id"))
        .and_then(Value::as_str)
        .or_else(|| value.get("id").and_then(Value::as_str));
    let err_val = value
        .get("error")
        .or_else(|| value.get("response").and_then(|resp| resp.get("error")));

    let mut parts = vec![format!("event={event_type}")];
    if let Some(id) = response_id {
        parts.push(format!("response_id={id}"));
    }

    match err_val {
        Some(Value::Object(map)) => {
            if let Some(code) = map.get("code").and_then(Value::as_str)
                && !code.is_empty()
            {
                parts.push(format!("code={code}"));
            }
            if let Some(message) = map.get("message").and_then(Value::as_str)
                && !message.is_empty()
            {
                parts.push(format!(
                    "message={}",
                    truncate_utf8_preview(message, ERROR_BODY_LOG_MAX_BYTES)
                ));
            }
        }
        Some(Value::String(text)) if !text.is_empty() => {
            parts.push(format!(
                "message={}",
                truncate_utf8_preview(text, ERROR_BODY_LOG_MAX_BYTES)
            ));
        }
        _ => {
            parts.push(format!(
                "payload={}",
                truncate_utf8_preview(&value.to_string(), ERROR_BODY_LOG_MAX_BYTES)
            ));
        }
    }

    truncate_utf8_preview(&parts.join(" "), ERROR_BODY_LOG_MAX_BYTES)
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
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

#[cfg(test)]
mod tests {
    use fathom_protocol::ModelProfile;

    use super::{
        StreamAccumulator, build_request_body, extract_concise_stream_error,
        is_context_overflow_error, resolve_responses_url,
    };
    use crate::agent::types::PromptItem;

    #[test]
    fn resolves_endpoint_variants_cleanly() {
        assert_eq!(
            resolve_responses_url("http://ashrimp-mbp:8000/v1/responses"),
            "http://ashrimp-mbp:8000/v1/responses"
        );
        assert_eq!(
            resolve_responses_url("http://ashrimp-mbp:8000/v1/"),
            "http://ashrimp-mbp:8000/v1/responses"
        );
        assert_eq!(
            resolve_responses_url("http://ashrimp-mbp:8000"),
            "http://ashrimp-mbp:8000/v1/responses"
        );
    }

    #[test]
    fn request_body_uses_profile_parameters_without_hardcoded_constants() {
        let profile = ModelProfile {
            id: "custom".to_string(),
            base_url: "http://example.invalid/v1/responses".to_string(),
            model: "test-model".to_string(),
            api_key_env: None,
            temperature: Some(0.25),
            max_tokens: Some(1024),
            context_window: Some(16_384),
            reasoning_effort: Some("low".to_string()),
        };
        let body = build_request_body(
            &profile,
            &[
                PromptItem::Message {
                    role: "system".to_string(),
                    label: "harness".to_string(),
                    content: "rules".to_string(),
                },
                PromptItem::FunctionCall {
                    call_id: "fc_1".to_string(),
                    name: "filesystem__read".to_string(),
                    arguments: "{\"path\":\"workspace://repo/a.txt\"}".to_string(),
                },
                PromptItem::FunctionCallOutput {
                    call_id: "fc_1".to_string(),
                    output: "1: hello".to_string(),
                },
            ],
            &[],
        );
        assert_eq!(body["model"], "test-model");
        assert_eq!(body["reasoning"]["effort"], "low");
        assert_eq!(body["temperature"], 0.25);
        assert_eq!(body["max_output_tokens"], 1024);
        assert!(body.get("tools").is_none());
        assert!(body.get("tool_choice").is_none());
        assert_eq!(body["input"][0]["role"], "system");
        assert_eq!(body["input"][1]["type"], "function_call");
        assert_eq!(body["input"][1]["call_id"], "fc_1");
        assert_eq!(body["input"][2]["type"], "function_call_output");
        assert_eq!(body["input"][2]["output"], "1: hello");

        let mut uncapped_profile = profile;
        uncapped_profile.max_tokens = None;
        let uncapped_body = build_request_body(&uncapped_profile, &[], &[]);
        assert!(uncapped_body.get("max_output_tokens").is_none());
    }

    #[test]
    fn concise_stream_error_strips_huge_tool_schema_dump() {
        let bloated = serde_json::json!({
            "type": "response.failed",
            "response": {
                "id": "resp_123",
                "status": "failed",
                "error": { "code": "server_error", "message": "engine overload" },
                "tools": [{"name": "huge", "description": "x".repeat(4000)}]
            }
        });
        let summary = extract_concise_stream_error(&bloated);
        assert!(summary.contains("response_id=resp_123"));
        assert!(summary.contains("code=server_error"));
        assert!(summary.contains("message=engine overload"));
        assert!(!summary.contains("xxxx"));
        assert!(summary.len() <= 512);
    }

    #[test]
    fn context_overflow_classifier_distinguishes_overflow_from_ordinary_bad_request() {
        assert!(is_context_overflow_error(
            Some(400),
            r#"{"error":{"code":"context_length_exceeded","message":"maximum context length exceeded"}}"#
        ));
        assert!(is_context_overflow_error(
            None,
            r#"{"type":"response.failed","error":"Prompt is too long for context window"}"#
        ));
        assert!(!is_context_overflow_error(
            Some(400),
            r#"{"error":{"code":"invalid_request_error","message":"unknown parameter foo"}}"#
        ));
        assert!(!is_context_overflow_error(
            Some(500),
            "context_length_exceeded"
        ));
    }

    #[test]
    fn sse_accumulator_handles_parallel_calls_reasoning_and_usage() {
        let mut acc = StreamAccumulator::default();
        let events = [
            r#"data: {"type":"response.reasoning_summary_text.delta","delta":"thinking..."}"#,
            r#"data: {"type":"response.output_item.added","item":{"type":"function_call","id":"fc_1","call_id":"call_1","name":"filesystem__read"}}"#,
            r#"data: {"type":"response.function_call_arguments.delta","item_id":"fc_1","delta":"{\"path\":\"workspace://repo/a.txt\"}"}"#,
            r#"data: {"type":"response.function_call_arguments.done","item_id":"fc_1","call_id":"call_1","name":"filesystem__read","arguments":"{\"path\":\"workspace://repo/a.txt\"}"}"#,
            r#"data: {"type":"response.output_item.added","item":{"type":"function_call","id":"fc_2","call_id":"call_2","name":"room__post_message"}}"#,
            r#"data: {"type":"response.function_call_arguments.done","item_id":"fc_2","call_id":"call_2","name":"room__post_message","arguments":"{\"content\":\"hi\"}"}"#,
            r#"data: {"type":"response.completed","response":{"usage":{"input_tokens":500,"output_tokens":40,"total_tokens":540,"input_tokens_details":{"cached_tokens":450},"output_tokens_details":{"reasoning_tokens":12}}}}"#,
            r#"data: [DONE]"#,
        ];

        for line in events {
            let done = acc.process_sse_line(line).expect("sse line parses");
            if done {
                break;
            }
        }
        let out = acc.finish().expect("finish succeeds");
        assert_eq!(out.reasoning_summary, "thinking...");
        assert_eq!(out.invocations.len(), 2);
        assert_eq!(out.invocations[0].action_id, "filesystem__read");
        assert_eq!(out.invocations[1].action_id, "room__post_message");
        let usage = out.usage.expect("usage recorded");
        assert_eq!(usage.cached_input_tokens, 450);
        assert_eq!(usage.reasoning_tokens, 12);
    }

    #[test]
    fn sse_accumulator_reports_semantic_error_on_incomplete_max_output_tokens() {
        let mut no_call = StreamAccumulator::default();
        no_call
            .process_sse_line(
                r#"data: {"type":"response.incomplete","response":{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},"usage":{"input_tokens":100,"output_tokens":4096,"total_tokens":4196,"output_tokens_details":{"reasoning_tokens":4000}}}}"#,
            )
            .expect("parse incomplete");
        let err = no_call.finish().expect_err("expected semantic error");
        assert!(err.semantic);
        assert!(err.message.contains("max_output_tokens"));

        let mut truncated_call = StreamAccumulator::default();
        truncated_call
            .process_sse_line(
                r#"data: {"type":"response.output_item.added","item":{"type":"function_call","id":"fc_trunc","call_id":"call_trunc","name":"filesystem__write"}}"#,
            )
            .expect("parse added");
        truncated_call
            .process_sse_line(
                r#"data: {"type":"response.function_call_arguments.delta","item_id":"fc_trunc","delta":"{\"path\":\"workspace://code/index.html\",\"content\":\"<html>"}"#,
            )
            .expect("parse delta");
        truncated_call
            .process_sse_line(
                r#"data: {"type":"response.incomplete","response":{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"}}}"#,
            )
            .expect("parse incomplete");
        let err2 = truncated_call
            .finish()
            .expect_err("expected semantic truncation error");
        assert!(err2.semantic);
        assert!(err2.message.contains("filesystem__write"));
        assert!(err2.message.contains("max_output_tokens"));
    }
}
