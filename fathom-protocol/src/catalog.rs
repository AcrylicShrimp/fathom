use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::{ModelApi, ModelProfile};

/// Built-in onboarding connection template describing endpoint/auth conventions for a provider family.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProviderTemplate {
    pub id: &'static str,
    pub label: &'static str,
    pub api: ModelApi,
    pub default_base_url: &'static str,
    pub default_api_key_env: &'static str,
    pub catalog_provider: Option<&'static str>,
    pub supports_gcp_adc: bool,
}

pub const BUILTIN_PROVIDER_TEMPLATES: &[ProviderTemplate] = &[
    ProviderTemplate {
        id: "local",
        label: "Local oMLX / vLLM",
        api: ModelApi::OpenResponses,
        default_base_url: "http://127.0.0.1:8000/v1/responses",
        default_api_key_env: "OMLX_API_KEY",
        catalog_provider: None,
        supports_gcp_adc: false,
    },
    ProviderTemplate {
        id: "openai",
        label: "OpenAI",
        api: ModelApi::OpenResponses,
        default_base_url: "https://api.openai.com/v1/responses",
        default_api_key_env: "OPENAI_API_KEY",
        catalog_provider: Some("openai"),
        supports_gcp_adc: false,
    },
    ProviderTemplate {
        id: "vertex",
        label: "Vertex AI (Gemini)",
        api: ModelApi::Gemini,
        default_base_url: "https://aiplatform.googleapis.com/v1/publishers/google",
        default_api_key_env: "X_GOOG_API_KEY",
        catalog_provider: Some("google-vertex"),
        supports_gcp_adc: true,
    },
    ProviderTemplate {
        id: "google",
        label: "Google AI Studio (Gemini)",
        api: ModelApi::Gemini,
        default_base_url: "https://generativelanguage.googleapis.com/v1beta",
        default_api_key_env: "GEMINI_API_KEY",
        catalog_provider: Some("google"),
        supports_gcp_adc: true,
    },
    ProviderTemplate {
        id: "custom",
        label: "Custom OpenResponses",
        api: ModelApi::OpenResponses,
        default_base_url: "http://127.0.0.1:8000/v1/responses",
        default_api_key_env: "",
        catalog_provider: None,
        supports_gcp_adc: false,
    },
];

/// Finds a built-in onboarding provider template by ID.
pub fn find_provider_template(id: &str) -> Option<&'static ProviderTemplate> {
    BUILTIN_PROVIDER_TEMPLATES.iter().find(|t| t.id == id)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CatalogSource {
    ProviderApi,
    ModelsDev,
    Merged,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogModel {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub context_window: Option<u32>,
    #[serde(default)]
    pub max_output_tokens: Option<u32>,
    #[serde(default)]
    pub reasoning: bool,
    #[serde(default)]
    pub reasoning_efforts: Vec<String>,
    #[serde(default)]
    pub tool_call: bool,
    pub source: CatalogSource,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderCatalog {
    pub provider_id: String,
    pub synced_at_unix_ms: i64,
    #[serde(default)]
    pub models: Vec<CatalogModel>,
    #[serde(default)]
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListModelCatalogResponse {
    pub providers: BTreeMap<String, ProviderCatalog>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncProviderCatalogRequest {
    #[serde(default)]
    pub force_refresh: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncProviderCatalogResponse {
    pub catalog: ProviderCatalog,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeModelRequest {
    #[serde(default)]
    pub api: ModelApi,
    pub base_url: String,
    pub model: String,
    #[serde(default)]
    pub api_key_env: Option<String>,
    #[serde(default)]
    pub api_key: Option<String>,
}

impl fmt::Debug for ProbeModelRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProbeModelRequest")
            .field("api", &self.api)
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .field("api_key_env", &self.api_key_env)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeModelResponse {
    pub ok: bool,
    pub endpoint: String,
}

/// Generates `default`, `router`, and per-effort tier `ModelProfile` entries from synced catalog specs.
pub fn build_profiles_from_catalog(
    provider_id: &str,
    model_id: &str,
    spec: Option<&CatalogModel>,
    default_effort_override: Option<&str>,
    router_model_override: Option<&str>,
    router_effort_override: Option<&str>,
    context_window_override: Option<u32>,
) -> BTreeMap<String, ModelProfile> {
    let provider_id = provider_id.trim().to_string();
    let model_id = model_id.trim().to_string();
    let ctx = context_window_override.or_else(|| spec.and_then(|s| s.context_window));
    let efforts: &[String] = spec.map(|s| s.reasoning_efforts.as_slice()).unwrap_or(&[]);

    let clean = |v: Option<&str>| {
        v.map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let default_effort = clean(default_effort_override).or_else(|| {
        if efforts.iter().any(|e| e == "high") {
            Some("high".to_string())
        } else {
            efforts.last().cloned()
        }
    });
    let router_effort = clean(router_effort_override).or_else(|| efforts.first().cloned());
    let router_model = clean(router_model_override).unwrap_or_else(|| model_id.clone());

    let mut profiles = BTreeMap::new();
    profiles.insert(
        "default".to_string(),
        ModelProfile {
            id: "default".to_string(),
            provider_id: provider_id.clone(),
            model: model_id.clone(),
            temperature: Some(0.2),
            max_tokens: None,
            context_window: ctx,
            reasoning_effort: default_effort.clone(),
        },
    );
    profiles.insert(
        "router".to_string(),
        ModelProfile {
            id: "router".to_string(),
            provider_id: provider_id.clone(),
            model: router_model,
            temperature: Some(0.0),
            max_tokens: Some(512),
            context_window: ctx,
            reasoning_effort: router_effort,
        },
    );

    for effort in efforts {
        if default_effort.as_deref() == Some(effort.as_str()) {
            continue;
        }
        let tier_id = format!("{model_id}-{effort}");
        profiles.insert(
            tier_id.clone(),
            ModelProfile {
                id: tier_id,
                provider_id: provider_id.clone(),
                model: model_id.clone(),
                temperature: Some(0.2),
                max_tokens: None,
                context_window: ctx,
                reasoning_effort: Some(effort.clone()),
            },
        );
    }

    profiles
}
