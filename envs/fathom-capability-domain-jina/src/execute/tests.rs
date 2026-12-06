use fathom_capability_domain::{ActionError, CapabilityActionResult};
use serde_json::json;

use super::execute_action;

fn expect_error(outcome: CapabilityActionResult) -> (String, String) {
    match outcome.outcome {
        Err(ActionError::InputError(err) | ActionError::RuntimeError(err)) => {
            (err.code, err.message)
        }
        Ok(success) => panic!("expected error outcome, got success: {}", success.output),
    }
}

#[tokio::test]
async fn jina_read_url_rejects_invalid_url() {
    let args = json!({
        "url": "file:///tmp/nope"
    });
    let outcome = execute_action("read_url", args.to_string().as_str(), &json!({}), 10_000)
        .await
        .expect("jina__read_url should dispatch");
    let (code, _) = expect_error(outcome);
    assert_eq!(code, "invalid_args");
}

#[tokio::test]
async fn jina_read_url_requires_auth_key() {
    let args = json!({
        "url": "https://example.com"
    });

    if std::env::var("JINA_API_KEY")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .is_some()
    {
        return;
    }

    let outcome = execute_action("read_url", args.to_string().as_str(), &json!({}), 10_000)
        .await
        .expect("jina__read_url should dispatch");
    let (code, _) = expect_error(outcome);
    assert_eq!(code, "auth_missing");
}

#[tokio::test]
async fn jina_read_url_rejects_removed_cache_and_cookie_fields() {
    let args = json!({
        "url": "https://example.com",
        "no_cache": true
    });
    let outcome = execute_action("read_url", args.to_string().as_str(), &json!({}), 10_000)
        .await
        .expect("jina__read_url should dispatch");
    let (code, msg) = expect_error(outcome);
    assert_eq!(code, "invalid_args");
    assert!(msg.contains("unknown field `no_cache`"));

    let args = json!({
        "url": "https://example.com",
        "set_cookie": "Consent=1"
    });
    let outcome = execute_action("read_url", args.to_string().as_str(), &json!({}), 10_000)
        .await
        .expect("jina__read_url should dispatch");
    let (code, msg) = expect_error(outcome);
    assert_eq!(code, "invalid_args");
    assert!(msg.contains("unknown field `set_cookie`"));
}
