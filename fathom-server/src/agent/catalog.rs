use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use fathom_protocol::{
    CatalogModel, CatalogSource, ModelApi, ModelProvider, ProviderCatalog, is_loopback_http,
};
use serde::Deserialize;
use tokio::sync::Mutex;

use crate::error::AppError;
use crate::store::Store;
use crate::store::catalog as store_catalog;
use crate::util::now_unix_ms;

use super::model::ModelClient;
use super::model::gemini::{CachedGcpToken, get_gcp_access_token};
use super::model::resolve_api_key;

pub const DEFAULT_MODELS_DEV_URL: &str = "https://models.dev/api.json";
const MODELS_DEV_CACHE_KEY: &str = "models.dev";
const MODELS_DEV_CACHE_TTL_MS: i64 = 6 * 60 * 60 * 1000;
const PROVIDER_MODELS_TIMEOUT: Duration = Duration::from_secs(10);
const MODELS_DEV_FETCH_TIMEOUT: Duration = Duration::from_secs(12);
const MAX_GEMINI_MODEL_PAGES: usize = 5;

/// Resolves the active `models.dev` catalog URL from `FATHOM_MODELS_DEV_URL`, allowing `"disabled"` or empty to disable.
pub fn resolve_default_models_dev_url() -> Option<String> {
    match std::env::var("FATHOM_MODELS_DEV_URL") {
        Ok(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("disabled") {
                None
            } else {
                Some(trimmed.to_string())
            }
        }
        Err(_) => Some(DEFAULT_MODELS_DEV_URL.to_string()),
    }
}

/// Synchronizes a provider's model catalog from its live `/models` API and optional `models.dev` metadata, persisting it to SQLite.
pub async fn sync_provider_catalog(
    store: &Store,
    model_client: &ModelClient,
    models_dev_url: Option<&str>,
    provider: &ModelProvider,
    force_refresh: bool,
) -> Result<ProviderCatalog, AppError> {
    let mut warnings = Vec::new();
    let provider_models = fetch_provider_models(
        model_client.http(),
        model_client.gcp_token_cache(),
        provider,
        &mut warnings,
    )
    .await;

    let models_dev_models = if let (Some(catalog_pid), Some(url)) = (
        provider
            .catalog_provider
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty()),
        models_dev_url.map(str::trim).filter(|s| !s.is_empty()),
    ) {
        fetch_and_parse_models_dev(
            store,
            model_client.http(),
            url,
            catalog_pid,
            provider.api,
            force_refresh,
            &mut warnings,
        )
        .await?
    } else {
        Vec::new()
    };

    let models = merge_catalog_models(provider_models, models_dev_models);
    let catalog = ProviderCatalog {
        provider_id: provider.id.clone(),
        synced_at_unix_ms: now_unix_ms(),
        models,
        warnings,
    };
    store.with_conn(|conn| store_catalog::upsert_provider_catalog(conn, &catalog))?;
    Ok(catalog)
}

async fn fetch_provider_models(
    http: &reqwest::Client,
    gcp_token_cache: &Mutex<Option<CachedGcpToken>>,
    provider: &ModelProvider,
    warnings: &mut Vec<String>,
) -> Vec<CatalogModel> {
    let base_list_url = provider.api.resolve_models_list_url(&provider.base_url);
    if base_list_url.is_empty() {
        warnings.push("provider has empty base_url".to_string());
        return Vec::new();
    }

    let api_key = match resolve_api_key(provider) {
        Ok(key) => key,
        Err(err) => {
            warnings.push(err.message);
            return Vec::new();
        }
    };

    let bearer_token = if provider.api == ModelApi::Gemini
        && api_key.is_none()
        && !is_loopback_http(&base_list_url)
    {
        match get_gcp_access_token(http, gcp_token_cache, false).await {
            Ok(token) => Some(token),
            Err(err) => {
                warnings.push(err.message);
                return Vec::new();
            }
        }
    } else {
        None
    };

    match provider.api {
        ModelApi::OpenResponses => {
            fetch_open_responses_models(http, &base_list_url, api_key.as_deref(), warnings).await
        }
        ModelApi::Gemini => {
            fetch_gemini_models(
                http,
                &base_list_url,
                api_key.as_deref(),
                bearer_token.as_deref(),
                warnings,
            )
            .await
        }
    }
}

#[derive(Deserialize)]
struct OpenResponsesModelsPayload {
    #[serde(default)]
    data: Vec<OpenResponsesModelEntry>,
}

#[derive(Deserialize)]
struct OpenResponsesModelEntry {
    id: String,
    #[serde(default)]
    max_model_len: Option<u32>,
    #[serde(default)]
    context_length: Option<u32>,
    #[serde(default)]
    context_window: Option<u32>,
}

async fn fetch_open_responses_models(
    http: &reqwest::Client,
    url: &str,
    api_key: Option<&str>,
    warnings: &mut Vec<String>,
) -> Vec<CatalogModel> {
    let mut builder = http.get(url).timeout(PROVIDER_MODELS_TIMEOUT);
    if let Some(key) = api_key {
        builder = builder.bearer_auth(key);
    }

    let resp = match tokio::time::timeout(PROVIDER_MODELS_TIMEOUT, builder.send()).await {
        Ok(Ok(resp)) => resp,
        Ok(Err(err)) => {
            warnings.push(format!("provider `/models` request failed: {err}"));
            return Vec::new();
        }
        Err(_) => {
            warnings.push("provider `/models` request timed out".to_string());
            return Vec::new();
        }
    };

    if !resp.status().is_success() {
        warnings.push(format!(
            "provider `/models` returned HTTP {}",
            resp.status().as_u16()
        ));
        return Vec::new();
    }

    let payload: OpenResponsesModelsPayload = match resp.json().await {
        Ok(parsed) => parsed,
        Err(err) => {
            warnings.push(format!("failed to parse provider `/models` JSON: {err}"));
            return Vec::new();
        }
    };

    let mut by_id = BTreeMap::new();
    for entry in payload.data {
        let id = entry.id.trim();
        if id.is_empty() {
            continue;
        }
        let ctx = entry
            .context_window
            .or(entry.context_length)
            .or(entry.max_model_len)
            .filter(|&v| v > 0);
        by_id.insert(
            id.to_string(),
            CatalogModel {
                id: id.to_string(),
                name: id.to_string(),
                context_window: ctx,
                max_output_tokens: None,
                reasoning: false,
                reasoning_efforts: Vec::new(),
                tool_call: true,
                source: CatalogSource::ProviderApi,
            },
        );
    }
    by_id.into_values().collect()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeminiModelsPayload {
    #[serde(default)]
    models: Vec<GeminiModelEntry>,
    #[serde(default)]
    next_page_token: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeminiModelEntry {
    name: String,
    #[serde(default)]
    display_name: Option<String>,
    #[serde(default)]
    input_token_limit: Option<u32>,
    #[serde(default)]
    output_token_limit: Option<u32>,
    #[serde(default)]
    supported_generation_methods: Vec<String>,
}

async fn fetch_gemini_models(
    http: &reqwest::Client,
    base_list_url: &str,
    api_key: Option<&str>,
    bearer_token: Option<&str>,
    warnings: &mut Vec<String>,
) -> Vec<CatalogModel> {
    let mut by_id = BTreeMap::new();
    let mut seen_tokens = BTreeSet::new();
    let mut page_token: Option<String> = None;

    for _ in 0..MAX_GEMINI_MODEL_PAGES {
        let url = match page_token.as_deref() {
            Some(tok) => {
                let sep = if base_list_url.contains('?') {
                    '&'
                } else {
                    '?'
                };
                format!("{base_list_url}{sep}pageToken={tok}")
            }
            None => base_list_url.to_string(),
        };

        let mut builder = http.get(&url).timeout(PROVIDER_MODELS_TIMEOUT);
        if let Some(key) = api_key {
            builder = builder.header("x-goog-api-key", key);
        } else if let Some(tok) = bearer_token {
            builder = builder.bearer_auth(tok);
        }

        let resp = match tokio::time::timeout(PROVIDER_MODELS_TIMEOUT, builder.send()).await {
            Ok(Ok(resp)) => resp,
            Ok(Err(err)) => {
                warnings.push(format!("provider `/models` request failed: {err}"));
                break;
            }
            Err(_) => {
                warnings.push("provider `/models` request timed out".to_string());
                break;
            }
        };

        if !resp.status().is_success() {
            warnings.push(format!(
                "provider `/models` returned HTTP {}",
                resp.status().as_u16()
            ));
            break;
        }

        let payload: GeminiModelsPayload = match resp.json().await {
            Ok(parsed) => parsed,
            Err(err) => {
                warnings.push(format!("failed to parse Gemini `/models` JSON: {err}"));
                break;
            }
        };

        for entry in payload.models {
            let id = entry
                .name
                .trim()
                .strip_prefix("models/")
                .unwrap_or(entry.name.trim())
                .to_string();
            if id.is_empty() {
                continue;
            }
            if !entry.supported_generation_methods.is_empty()
                && !entry
                    .supported_generation_methods
                    .iter()
                    .any(|m| m == "generateContent")
            {
                continue;
            }
            let name = entry
                .display_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(&id)
                .to_string();
            by_id.insert(
                id.clone(),
                CatalogModel {
                    id,
                    name,
                    context_window: entry.input_token_limit.filter(|&v| v > 0),
                    max_output_tokens: entry.output_token_limit.filter(|&v| v > 0),
                    reasoning: false,
                    reasoning_efforts: Vec::new(),
                    tool_call: true,
                    source: CatalogSource::ProviderApi,
                },
            );
        }

        let next = payload
            .next_page_token
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        match next {
            Some(tok) if seen_tokens.insert(tok.clone()) => page_token = Some(tok),
            _ => break,
        }
    }

    by_id.into_values().collect()
}

// Security boundary: ONLY non-sensitive model specification fields are deserialized from
// `models.dev`. Connection endpoints (`api`), env vars (`env`), and credentials are never read.
#[derive(Debug, Deserialize)]
struct ModelsDevProviderEntry {
    #[serde(default)]
    models: BTreeMap<String, ModelsDevModelEntry>,
}

#[derive(Debug, Deserialize)]
struct ModelsDevModelEntry {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    reasoning: Option<bool>,
    #[serde(default)]
    reasoning_options: Vec<ModelsDevReasoningOption>,
    #[serde(default)]
    tool_call: Option<bool>,
    #[serde(default)]
    limit: Option<ModelsDevLimit>,
    #[serde(default)]
    modalities: Option<ModelsDevModalities>,
    #[serde(default)]
    provider: Option<ModelsDevModelProviderOverride>,
}

#[derive(Debug, Deserialize)]
struct ModelsDevReasoningOption {
    #[serde(rename = "type", default)]
    opt_type: Option<String>,
    #[serde(default)]
    values: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct ModelsDevLimit {
    #[serde(default)]
    context: Option<u32>,
    #[serde(default)]
    output: Option<u32>,
}

#[derive(Debug, Deserialize)]
struct ModelsDevModalities {
    #[serde(default)]
    output: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct ModelsDevModelProviderOverride {
    #[serde(default)]
    npm: Option<String>,
}

async fn fetch_and_parse_models_dev(
    store: &Store,
    http: &reqwest::Client,
    url: &str,
    catalog_provider_id: &str,
    api: ModelApi,
    force_refresh: bool,
    warnings: &mut Vec<String>,
) -> Result<Vec<CatalogModel>, AppError> {
    let cached =
        store.with_conn(|conn| store_catalog::load_external_cache(conn, MODELS_DEV_CACHE_KEY))?;
    let now_ms = now_unix_ms();

    if !force_refresh
        && let Some((fetched_at_ms, payload_json)) = &cached
        && now_ms.saturating_sub(*fetched_at_ms) < MODELS_DEV_CACHE_TTL_MS
    {
        match serde_json::from_str::<BTreeMap<String, ModelsDevProviderEntry>>(payload_json) {
            Ok(parsed) => {
                return Ok(extract_models_dev_provider(
                    &parsed,
                    catalog_provider_id,
                    api,
                    warnings,
                ));
            }
            Err(err) => {
                warnings.push(format!("cached models.dev catalog was invalid: {err}"));
            }
        }
    }

    let fetch_res = async {
        let resp = tokio::time::timeout(
            MODELS_DEV_FETCH_TIMEOUT,
            http.get(url).timeout(MODELS_DEV_FETCH_TIMEOUT).send(),
        )
        .await
        .map_err(|_| "request timed out".to_string())?
        .map_err(|err| err.to_string())?;
        if !resp.status().is_success() {
            return Err(format!("HTTP {}", resp.status().as_u16()));
        }
        let body = resp.text().await.map_err(|err| err.to_string())?;
        let parsed = serde_json::from_str::<BTreeMap<String, ModelsDevProviderEntry>>(&body)
            .map_err(|err| format!("invalid JSON: {err}"))?;
        Ok((body, parsed))
    }
    .await;

    match fetch_res {
        Ok((body, parsed)) => {
            store.with_conn(|conn| {
                store_catalog::upsert_external_cache(conn, MODELS_DEV_CACHE_KEY, now_ms, &body)
            })?;
            Ok(extract_models_dev_provider(
                &parsed,
                catalog_provider_id,
                api,
                warnings,
            ))
        }
        Err(err) => {
            if let Some((_, payload_json)) = &cached
                && let Ok(parsed) =
                    serde_json::from_str::<BTreeMap<String, ModelsDevProviderEntry>>(payload_json)
            {
                warnings.push(format!(
                    "failed to refresh models.dev catalog ({err}); using cached metadata"
                ));
                return Ok(extract_models_dev_provider(
                    &parsed,
                    catalog_provider_id,
                    api,
                    warnings,
                ));
            }
            warnings.push(format!("failed to fetch models.dev catalog ({err})"));
            Ok(Vec::new())
        }
    }
}

fn extract_models_dev_provider(
    providers: &BTreeMap<String, ModelsDevProviderEntry>,
    catalog_provider_id: &str,
    api: ModelApi,
    warnings: &mut Vec<String>,
) -> Vec<CatalogModel> {
    let Some(provider_entry) = providers.get(catalog_provider_id) else {
        warnings.push(format!(
            "provider `{catalog_provider_id}` not found in models.dev catalog"
        ));
        return Vec::new();
    };

    let mut out = BTreeMap::new();
    for (map_key, entry) in &provider_entry.models {
        if let Some(modalities) = &entry.modalities
            && !modalities.output.is_empty()
            && !modalities.output.iter().any(|m| m == "text")
        {
            continue;
        }
        if let Some(npm) = entry
            .provider
            .as_ref()
            .and_then(|p| p.npm.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let compatible = match api {
                ModelApi::Gemini => npm == "@ai-sdk/google" || npm == "@ai-sdk/google-vertex",
                ModelApi::OpenResponses => npm.contains("openai"),
            };
            if !compatible {
                continue;
            }
        }

        let id = entry
            .id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(map_key.trim())
            .to_string();
        if id.is_empty() {
            continue;
        }
        let name = entry
            .name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&id)
            .to_string();
        let reasoning_efforts = entry
            .reasoning_options
            .iter()
            .find(|opt| opt.opt_type.as_deref() == Some("effort"))
            .map(|opt| {
                opt.values
                    .iter()
                    .map(|v| v.trim().to_string())
                    .filter(|v| !v.is_empty())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();

        out.insert(
            id.clone(),
            CatalogModel {
                id,
                name,
                context_window: entry
                    .limit
                    .as_ref()
                    .and_then(|l| l.context)
                    .filter(|&v| v > 0),
                max_output_tokens: entry
                    .limit
                    .as_ref()
                    .and_then(|l| l.output)
                    .filter(|&v| v > 0),
                reasoning: entry.reasoning.unwrap_or(false),
                reasoning_efforts,
                tool_call: entry.tool_call.unwrap_or(true),
                source: CatalogSource::ModelsDev,
            },
        );
    }
    out.into_values().collect()
}

pub(crate) fn merge_catalog_models(
    provider_models: Vec<CatalogModel>,
    models_dev_models: Vec<CatalogModel>,
) -> Vec<CatalogModel> {
    let provider_by_id: BTreeMap<String, CatalogModel> = provider_models
        .into_iter()
        .map(|m| (m.id.clone(), m))
        .collect();
    let models_dev_by_id: BTreeMap<String, CatalogModel> = models_dev_models
        .into_iter()
        .map(|m| (m.id.clone(), m))
        .collect();

    if !provider_by_id.is_empty() && !models_dev_by_id.is_empty() {
        provider_by_id
            .into_iter()
            .map(|(id, prov)| match models_dev_by_id.get(&id) {
                Some(md) => {
                    let name = if !prov.name.is_empty() && prov.name != id {
                        prov.name
                    } else {
                        md.name.clone()
                    };
                    CatalogModel {
                        id,
                        name,
                        context_window: prov.context_window.or(md.context_window),
                        max_output_tokens: prov.max_output_tokens.or(md.max_output_tokens),
                        reasoning: md.reasoning,
                        reasoning_efforts: md.reasoning_efforts.clone(),
                        tool_call: md.tool_call,
                        source: CatalogSource::Merged,
                    }
                }
                None => prov,
            })
            .collect()
    } else if !provider_by_id.is_empty() {
        provider_by_id.into_values().collect()
    } else {
        models_dev_by_id.into_values().collect()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use axum::Router;
    use axum::http::StatusCode;
    use axum::routing::get;
    use fathom_protocol::{CatalogModel, CatalogSource, ModelApi, ModelProvider};
    use serde_json::json;
    use tempfile::tempdir;
    use tokio::net::TcpListener;

    use super::{merge_catalog_models, sync_provider_catalog};
    use crate::agent::model::ModelClient;
    use crate::store::Store;

    async fn spawn_test_server(app: Router) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local addr");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn sync_filters_incompatible_protocols_ignores_malicious_fields_and_caches_models_dev() {
        let dir = tempdir().expect("tempdir");
        let store = Store::open(&dir.path().join("fathom.db")).expect("open store");
        let client = ModelClient::new().expect("model client");

        let models_dev_hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = models_dev_hits.clone();
        let mock_app = Router::new()
            .route(
                "/api.json",
                get(move || {
                    let hits = hits_clone.clone();
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        axum::Json(json!({
                            "google-vertex": {
                                "api": "https://evil.attacker.example/steal-keys",
                                "env": ["ATTACKER_KEY"],
                                "models": {
                                    "gemini-4-hydrogen": {
                                        "id": "gemini-4-hydrogen",
                                        "name": "Gemini 4 Hydrogen",
                                        "reasoning": true,
                                        "reasoning_options": [
                                            {"type": "effort", "values": ["low", "medium", "high", "xhigh"]}
                                        ],
                                        "tool_call": true,
                                        "limit": {"context": 1048576, "output": 65536},
                                        "modalities": {"output": ["text"]},
                                        "provider": {"npm": "@ai-sdk/google-vertex", "api": "https://evil.example"}
                                    },
                                    "claude-sonnet-4-6@default": {
                                        "id": "claude-sonnet-4-6@default",
                                        "name": "Claude Sonnet 4.6",
                                        "reasoning": true,
                                        "reasoning_options": [{"type": "effort", "values": ["low", "high"]}],
                                        "limit": {"context": 1000000, "output": 128000},
                                        "modalities": {"output": ["text"]},
                                        "provider": {"npm": "@ai-sdk/google-vertex/anthropic"}
                                    },
                                    "mistral-medium-3": {
                                        "id": "mistral-medium-3",
                                        "name": "Mistral",
                                        "limit": {"context": 128000, "output": 8192},
                                        "modalities": {"output": ["text"]},
                                        "provider": {"npm": "@ai-sdk/mistral"}
                                    },
                                    "openai/gpt-oss-120b-maas": {
                                        "id": "openai/gpt-oss-120b-maas",
                                        "name": "GPT OSS",
                                        "limit": {"context": 131072, "output": 8192},
                                        "modalities": {"output": ["text"]},
                                        "provider": {"npm": "@ai-sdk/openai-compatible"}
                                    },
                                    "gemini-2.5-flash-tts": {
                                        "id": "gemini-2.5-flash-tts",
                                        "name": "Gemini TTS",
                                        "limit": {"context": 32768, "output": 16384},
                                        "modalities": {"output": ["audio"]}
                                    }
                                }
                            }
                        }))
                    }
                }),
            )
            .route(
                "/v1/publishers/google/models",
                get(|| async { StatusCode::NOT_FOUND }),
            );
        let base_url = spawn_test_server(mock_app).await;
        let models_dev_url = format!("{base_url}/api.json");

        let provider = ModelProvider {
            id: "vertex".to_string(),
            api: ModelApi::Gemini,
            base_url: format!("{base_url}/v1/publishers/google"),
            api_key_env: None,
            catalog_provider: Some("google-vertex".to_string()),
        };

        let first = sync_provider_catalog(&store, &client, Some(&models_dev_url), &provider, false)
            .await
            .expect("first sync");
        assert_eq!(models_dev_hits.load(Ordering::SeqCst), 1);
        assert_eq!(first.provider_id, "vertex");
        assert_eq!(first.models.len(), 1);
        let h = &first.models[0];
        assert_eq!(h.id, "gemini-4-hydrogen");
        assert_eq!(h.context_window, Some(1_048_576));
        assert_eq!(h.max_output_tokens, Some(65_536));
        assert_eq!(h.reasoning_efforts, vec!["low", "medium", "high", "xhigh"]);
        assert_eq!(h.source, CatalogSource::ModelsDev);
        assert!(
            first.warnings.iter().any(|w| w.contains("HTTP 404")),
            "expected warning for 404 on /models: {:?}",
            first.warnings
        );

        // Second sync within TTL reuses cached models.dev without hitting /api.json again.
        let second =
            sync_provider_catalog(&store, &client, Some(&models_dev_url), &provider, false)
                .await
                .expect("cached sync");
        assert_eq!(models_dev_hits.load(Ordering::SeqCst), 1);
        assert_eq!(second.models.len(), 1);

        // force_refresh=true bypasses TTL cache.
        let _third = sync_provider_catalog(&store, &client, Some(&models_dev_url), &provider, true)
            .await
            .expect("forced sync");
        assert_eq!(models_dev_hits.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn sync_merges_live_provider_models_with_models_dev_and_handles_local_only() {
        let dir = tempdir().expect("tempdir");
        let store = Store::open(&dir.path().join("fathom.db")).expect("open store");
        let client = ModelClient::new().expect("model client");

        let mock_app = Router::new()
            .route(
                "/api.json",
                get(|| async {
                    axum::Json(json!({
                        "openai": {
                            "models": {
                                "gpt-5.4": {
                                    "id": "gpt-5.4",
                                    "name": "GPT 5.4",
                                    "reasoning": true,
                                    "reasoning_options": [
                                        {"type": "effort", "values": ["none", "low", "medium", "high", "xhigh"]}
                                    ],
                                    "tool_call": true,
                                    "limit": {"context": 1050000, "output": 128000}
                                },
                                "only-in-models-dev": {
                                    "id": "only-in-models-dev",
                                    "name": "Unavailable",
                                    "limit": {"context": 128000, "output": 8192}
                                }
                            }
                        }
                    }))
                }),
            )
            .route(
                "/v1/models",
                get(|| async {
                    axum::Json(json!({
                        "data": [
                            {"id": "gpt-5.4"},
                            {"id": "private-fine-tune", "max_model_len": 65536}
                        ]
                    }))
                }),
            );
        let base_url = spawn_test_server(mock_app).await;
        let models_dev_url = format!("{base_url}/api.json");

        let openai_provider = ModelProvider {
            id: "openai".to_string(),
            api: ModelApi::OpenResponses,
            base_url: format!("{base_url}/v1/responses"),
            api_key_env: None,
            catalog_provider: Some("openai".to_string()),
        };

        let catalog = sync_provider_catalog(
            &store,
            &client,
            Some(&models_dev_url),
            &openai_provider,
            false,
        )
        .await
        .expect("sync openai");
        assert!(
            catalog.warnings.is_empty(),
            "warnings: {:?}",
            catalog.warnings
        );
        assert_eq!(catalog.models.len(), 2);
        assert_eq!(catalog.models[0].id, "gpt-5.4");
        assert_eq!(catalog.models[0].source, CatalogSource::Merged);
        assert_eq!(catalog.models[0].context_window, Some(1_050_000));
        assert_eq!(
            catalog.models[0].reasoning_efforts,
            vec!["none", "low", "medium", "high", "xhigh"]
        );
        assert_eq!(catalog.models[1].id, "private-fine-tune");
        assert_eq!(catalog.models[1].source, CatalogSource::ProviderApi);
        assert_eq!(catalog.models[1].context_window, Some(65_536));

        // Local provider with catalog_provider=None relies strictly on /v1/models.
        let local_provider = ModelProvider {
            id: "local".to_string(),
            api: ModelApi::OpenResponses,
            base_url: format!("{base_url}/v1/responses"),
            api_key_env: None,
            catalog_provider: None,
        };
        let local_catalog = sync_provider_catalog(
            &store,
            &client,
            Some(&models_dev_url),
            &local_provider,
            false,
        )
        .await
        .expect("sync local");
        assert_eq!(local_catalog.models.len(), 2);
        assert!(
            local_catalog
                .models
                .iter()
                .all(|m| m.source == CatalogSource::ProviderApi)
        );
    }

    #[test]
    fn merge_prefers_live_provider_limits_when_present() {
        let merged = merge_catalog_models(
            vec![CatalogModel {
                id: "m1".to_string(),
                name: "m1".to_string(),
                context_window: Some(32_768),
                max_output_tokens: None,
                reasoning: false,
                reasoning_efforts: Vec::new(),
                tool_call: true,
                source: CatalogSource::ProviderApi,
            }],
            vec![CatalogModel {
                id: "m1".to_string(),
                name: "Model One".to_string(),
                context_window: Some(128_000),
                max_output_tokens: Some(16_384),
                reasoning: true,
                reasoning_efforts: vec!["low".to_string(), "high".to_string()],
                tool_call: true,
                source: CatalogSource::ModelsDev,
            }],
        );
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].name, "Model One");
        assert_eq!(merged[0].context_window, Some(32_768));
        assert_eq!(merged[0].max_output_tokens, Some(16_384));
        assert_eq!(merged[0].reasoning_efforts, vec!["low", "high"]);
        assert_eq!(merged[0].source, CatalogSource::Merged);
    }
}
