mod error;
mod http;

#[cfg(test)]
mod tests;

use fathom_capability_domain::CapabilityActionResult;
use serde::Deserialize;
use serde_json::Value;

use self::error::JinaError;
use self::http::{HARD_DEFAULT_TARGET_SELECTOR, ReadRequest, ReadRequestOptions, run_reader};
use crate::validate::validate_http_url;
use crate::{JINA_ACTION_MAX_TIMEOUT_MS, JINA_MAX_CONTENT_BYTES, JINA_TOKEN_BUDGET_DEFAULT};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadUrlArgs {
    url: String,
    #[serde(default)]
    target_selector: Option<String>,
    #[serde(default)]
    remove_selector: Option<String>,
    #[serde(default)]
    wait_for_selector: Option<String>,
    #[serde(default)]
    token_budget: Option<u64>,
    #[serde(default)]
    timeout_ms: Option<u64>,
}

pub async fn execute_action(
    action_name: &str,
    args_json: &str,
    _environment_state: &Value,
    execution_timeout_ms: u64,
) -> Option<CapabilityActionResult> {
    match action_name {
        "read_url" => Some(execute_read_url(args_json, execution_timeout_ms).await),
        _ => None,
    }
}

async fn execute_read_url(args_json: &str, execution_timeout_ms: u64) -> CapabilityActionResult {
    let args = match parse_args::<ReadUrlArgs>(args_json, "jina__read_url") {
        Ok(args) => args,
        Err(error) => return map_error(&error),
    };

    let url = args.url.trim();
    if url.is_empty() {
        return map_error(&JinaError::invalid_args(
            "jina__read_url.url must be a non-empty string",
        ));
    }
    if let Err(error) = validate_http_url("jina__read_url.url", url) {
        return map_error(&JinaError::invalid_args(error));
    }
    if execution_timeout_ms == 0 {
        return map_error(&JinaError::internal(
            "jina reader execution timeout must be > 0",
        ));
    }
    let timeout_ms = match resolve_timeout_ms(args.timeout_ms, execution_timeout_ms) {
        Ok(timeout_ms) => timeout_ms,
        Err(error) => return map_error(&error),
    };

    let base_options = ReadRequestOptions {
        target_selector: args.target_selector.clone(),
        remove_selector: args.remove_selector.clone(),
        wait_for_selector: args.wait_for_selector.clone(),
        token_budget: args.token_budget.unwrap_or(JINA_TOKEN_BUDGET_DEFAULT),
        retain_images_none: true,
        with_images_summary: true,
        with_links_summary: true,
    };

    let hard_options = hard_profile_options(&base_options);
    let hard_request = ReadRequest {
        source_url: url.to_string(),
        timeout_ms,
        max_content_bytes: JINA_MAX_CONTENT_BYTES,
        options: hard_options,
    };
    match run_reader(hard_request).await {
        Ok(data) => return CapabilityActionResult::success(format_reader_output(&data), 0),
        Err(error) if !should_fallback_to_soft(&error) => return map_error(&error),
        Err(_) => {}
    }

    let soft_options = soft_profile_options(&base_options);
    let soft_request = ReadRequest {
        source_url: url.to_string(),
        timeout_ms,
        max_content_bytes: JINA_MAX_CONTENT_BYTES,
        options: soft_options,
    };
    match run_reader(soft_request).await {
        Ok(data) => CapabilityActionResult::success(format_reader_output(&data), 0),
        Err(error) => map_error(&error),
    }
}

fn format_reader_output(data: &Value) -> String {
    let url = data
        .get("resolved_url")
        .or_else(|| data.get("source_url"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let title = data.get("title").and_then(Value::as_str);
    let truncated = data
        .get("truncated")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let content = data
        .get("content_markdown")
        .and_then(Value::as_str)
        .unwrap_or("");

    let mut out = format!(
        "url: {url} | bytes: {} | truncated: {truncated}",
        content.len()
    );
    if let Some(title) = title
        && !title.is_empty()
    {
        out.push_str(&format!("\ntitle: {title}"));
    }
    out.push_str("\n---\n");
    out.push_str(content);
    out
}

fn map_error(error: &JinaError) -> CapabilityActionResult {
    let detail = error
        .details()
        .and_then(|d| d.get("response_body_preview"))
        .and_then(Value::as_str)
        .map(str::to_string);
    if error.code() == "invalid_args" {
        CapabilityActionResult::input_error(error.code(), error.message(), detail, 0)
    } else {
        CapabilityActionResult::runtime_error(error.code(), error.message(), detail, 0)
    }
}

fn parse_args<T: for<'de> Deserialize<'de>>(
    args_json: &str,
    action_id: &str,
) -> Result<T, JinaError> {
    serde_json::from_str(args_json).map_err(|error| {
        JinaError::invalid_args(format!("{action_id} arguments are invalid: {error}"))
    })
}

fn hard_profile_options(base: &ReadRequestOptions) -> ReadRequestOptions {
    let mut options = base.clone();
    if options.target_selector.is_none() {
        options.target_selector = Some(HARD_DEFAULT_TARGET_SELECTOR.to_string());
    }
    options
}

fn soft_profile_options(base: &ReadRequestOptions) -> ReadRequestOptions {
    let mut options = base.clone();
    options.target_selector = None;
    options
}

fn should_fallback_to_soft(error: &JinaError) -> bool {
    matches!(
        error.code(),
        "provider_http" | "provider_parse" | "network" | "timeout"
    )
}

fn resolve_timeout_ms(
    timeout_ms: Option<u64>,
    execution_timeout_ms: u64,
) -> Result<u64, JinaError> {
    match timeout_ms {
        None => Ok(execution_timeout_ms),
        Some(0) => Err(JinaError::invalid_args(
            "jina__read_url.timeout_ms must be a positive integer",
        )),
        Some(value) if value > JINA_ACTION_MAX_TIMEOUT_MS => Err(JinaError::invalid_args(format!(
            "jina__read_url.timeout_ms must be <= {JINA_ACTION_MAX_TIMEOUT_MS}"
        ))),
        Some(value) if value > execution_timeout_ms => Err(JinaError::invalid_args(format!(
            "jina__read_url.timeout_ms ({value}) exceeds runtime timeout ({execution_timeout_ms})"
        ))),
        Some(value) => Ok(value),
    }
}
