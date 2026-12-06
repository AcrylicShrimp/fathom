mod error;
mod http;

use fathom_capability_domain::CapabilityActionResult;
use serde::Deserialize;
use serde_json::Value;

use self::error::BraveError;
use self::http::{WebSearchRequest, run_web_search};
use crate::{BRAVE_SEARCH_DEFAULT_COUNT, BRAVE_SEARCH_DEFAULT_SAFESEARCH, BRAVE_SEARCH_MAX_COUNT};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WebSearchArgs {
    query: String,
    count: Option<u8>,
}

pub async fn execute_action(
    action_name: &str,
    args_json: &str,
    _environment_state: &Value,
    execution_timeout_ms: u64,
) -> Option<CapabilityActionResult> {
    match action_name {
        "web_search" => Some(execute_web_search(args_json, execution_timeout_ms).await),
        _ => None,
    }
}

async fn execute_web_search(args_json: &str, execution_timeout_ms: u64) -> CapabilityActionResult {
    let args = match parse_args::<WebSearchArgs>(args_json, "brave_search__web_search") {
        Ok(args) => args,
        Err(error) => return map_error(&error),
    };

    let query = args.query.trim();
    if query.is_empty() {
        let error =
            BraveError::invalid_args("brave_search__web_search.query must be a non-empty string");
        return map_error(&error);
    }

    if execution_timeout_ms == 0 {
        let error = BraveError::internal("brave_search execution timeout must be > 0");
        return map_error(&error);
    }

    let count = args
        .count
        .unwrap_or(BRAVE_SEARCH_DEFAULT_COUNT)
        .clamp(1, BRAVE_SEARCH_MAX_COUNT);
    let request = WebSearchRequest {
        query: query.to_string(),
        count,
        safesearch: BRAVE_SEARCH_DEFAULT_SAFESEARCH.to_string(),
        timeout_ms: execution_timeout_ms,
    };

    match run_web_search(request).await {
        Ok(data) => CapabilityActionResult::success(format_search_results(query, &data), 0),
        Err(error) => map_error(&error),
    }
}

fn format_search_results(query: &str, data: &Value) -> String {
    let results = data
        .get("results")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut out = format!("query: {query} | results: {}", results.len());
    if results.is_empty() {
        out.push_str("\n(no results)");
        return out;
    }

    for (idx, item) in results.iter().enumerate() {
        let rank = item
            .get("rank")
            .and_then(Value::as_u64)
            .unwrap_or((idx + 1) as u64);
        let title = item.get("title").and_then(Value::as_str).unwrap_or("");
        let url = item.get("url").and_then(Value::as_str).unwrap_or("");
        let desc = item
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("");
        let age = item.get("age").and_then(Value::as_str);
        match age {
            Some(age) if !age.is_empty() => {
                out.push_str(&format!("\n{rank}. {title} ({age})\n   {url}"));
            }
            _ => {
                out.push_str(&format!("\n{rank}. {title}\n   {url}"));
            }
        }
        if !desc.is_empty() {
            out.push_str(&format!("\n   {desc}"));
        }
    }
    out
}

fn map_error(error: &BraveError) -> CapabilityActionResult {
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
) -> Result<T, BraveError> {
    serde_json::from_str(args_json).map_err(|error| {
        BraveError::invalid_args(format!("{action_id} arguments are invalid: {error}"))
    })
}
