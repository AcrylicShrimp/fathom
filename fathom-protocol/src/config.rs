use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::{Actor, ActorId, ManagedAgent};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfigGenerationStatus {
    PendingVerify,
    KnownGood,
    RolledBack,
}

impl ConfigGenerationStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PendingVerify => "pending_verify",
            Self::KnownGood => "known_good",
            Self::RolledBack => "rolled_back",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "pending_verify" => Some(Self::PendingVerify),
            "known_good" => Some(Self::KnownGood),
            "rolled_back" => Some(Self::RolledBack),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelApi {
    #[default]
    OpenResponses,
    Gemini,
}

impl ModelApi {
    /// Resolves the runtime invocation endpoint URL for this protocol given a provider `base_url` and `model`.
    pub fn resolve_invoke_url(self, base_url: &str, model: &str) -> String {
        let trimmed = base_url.trim().trim_end_matches('/');
        if trimmed.is_empty() {
            return String::new();
        }
        match self {
            Self::OpenResponses => {
                if trimmed.ends_with("/responses") {
                    trimmed.to_string()
                } else if trimmed.ends_with("/v1") {
                    format!("{trimmed}/responses")
                } else {
                    format!("{trimmed}/v1/responses")
                }
            }
            Self::Gemini => {
                let model_id = strip_models_prefix(model);
                if model_id.is_empty() {
                    return String::new();
                }
                if trimmed.contains(":streamGenerateContent") {
                    if trimmed.contains("alt=sse") {
                        return trimmed.to_string();
                    }
                    let sep = if trimmed.contains('?') { '&' } else { '?' };
                    return format!("{trimmed}{sep}alt=sse");
                }
                let root = resolve_gemini_models_root(trimmed);
                format!("{root}/{model_id}:streamGenerateContent?alt=sse")
            }
        }
    }

    /// Resolves a lightweight non-streaming probe endpoint URL for validating provider credentials and model reachability.
    pub fn resolve_probe_url(self, base_url: &str, model: &str) -> String {
        match self {
            Self::OpenResponses => self.resolve_invoke_url(base_url, model),
            Self::Gemini => {
                let trimmed = base_url.trim().trim_end_matches('/');
                let model_id = strip_models_prefix(model);
                if trimmed.is_empty() || model_id.is_empty() {
                    return String::new();
                }
                if trimmed.contains(":generateContent") {
                    return trimmed.to_string();
                }
                let path_only = trimmed.split('?').next().unwrap_or(trimmed);
                if let Some(prefix) = path_only.strip_suffix(":streamGenerateContent") {
                    return format!("{prefix}:generateContent");
                }
                let root = resolve_gemini_models_root(trimmed);
                format!("{root}/{model_id}:generateContent")
            }
        }
    }

    /// Resolves the provider `/models` listing endpoint URL used for dynamic catalog discovery.
    pub fn resolve_models_list_url(self, base_url: &str) -> String {
        let trimmed = base_url.trim().trim_end_matches('/');
        if trimmed.is_empty() {
            return String::new();
        }
        match self {
            Self::OpenResponses => {
                let path_only = trimmed
                    .split('?')
                    .next()
                    .unwrap_or(trimmed)
                    .trim_end_matches('/');
                let base = path_only
                    .strip_suffix("/responses")
                    .unwrap_or(path_only)
                    .trim_end_matches('/');
                if base.is_empty() {
                    return String::new();
                }
                if base.ends_with("/models") {
                    base.to_string()
                } else if base.ends_with("/v1") {
                    format!("{base}/models")
                } else {
                    format!("{base}/v1/models")
                }
            }
            Self::Gemini => {
                let path_only = trimmed
                    .split('?')
                    .next()
                    .unwrap_or(trimmed)
                    .trim_end_matches('/');
                let had_action = path_only.ends_with(":streamGenerateContent")
                    || path_only.ends_with(":generateContent");
                let cleaned = path_only
                    .strip_suffix(":streamGenerateContent")
                    .or_else(|| path_only.strip_suffix(":generateContent"))
                    .unwrap_or(path_only)
                    .trim_end_matches('/');
                if cleaned.is_empty() {
                    return String::new();
                }
                if had_action
                    && let Some((prefix, tail)) = cleaned.rsplit_once("/models/")
                    && !tail.contains('/')
                {
                    return format!("{prefix}/models");
                }
                resolve_gemini_models_root(cleaned)
            }
        }
    }
}

/// Returns `true` when `url` is plain `http://` targeting a loopback host (`localhost`, `127.0.0.1`, `[::1]`).
pub fn is_loopback_http(url: &str) -> bool {
    let Some(rest) = url.trim().strip_prefix("http://") else {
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

fn strip_models_prefix(model: &str) -> &str {
    let trimmed = model.trim();
    trimmed.strip_prefix("models/").unwrap_or(trimmed)
}

fn resolve_gemini_models_root(trimmed: &str) -> String {
    if trimmed.ends_with("/models") {
        trimmed.to_string()
    } else if trimmed.ends_with("/publishers/google")
        || trimmed.ends_with("/v1")
        || trimmed.ends_with("/v1beta")
        || trimmed.ends_with("/v1beta1")
    {
        format!("{trimmed}/models")
    } else if is_bare_vertex_host(trimmed) {
        format!("{trimmed}/v1/publishers/google/models")
    } else {
        format!("{trimmed}/v1beta/models")
    }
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelProvider {
    pub id: String,
    #[serde(default)]
    pub api: ModelApi,
    pub base_url: String,
    #[serde(default)]
    pub api_key_env: Option<String>,
    #[serde(default)]
    pub catalog_provider: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelProfile {
    pub id: String,
    pub provider_id: String,
    pub model: String,
    #[serde(default)]
    pub temperature: Option<f32>,
    #[serde(default)]
    pub max_tokens: Option<u32>,
    #[serde(default)]
    pub context_window: Option<u32>,
    #[serde(default)]
    pub reasoning_effort: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PolicyEffect {
    Allow,
    Deny,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyRule {
    pub id: String,
    pub actor_id: Option<ActorId>,
    pub action: String,
    pub resource: Option<String>,
    pub effect: PolicyEffect,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GlobalConfig {
    pub instructions: String,
    pub default_model_profile_id: String,
    #[serde(default)]
    pub router_model_profile_id: Option<String>,
    pub model_providers: BTreeMap<String, ModelProvider>,
    pub model_profiles: BTreeMap<String, ModelProfile>,
    pub policy_rules: Vec<PolicyRule>,
    pub max_boot_attempts: u32,
}

impl GlobalConfig {
    /// Resolves `(provider, profile)` for `profile_id`, returning `None` if either is missing.
    pub fn resolve_model_profile(
        &self,
        profile_id: &str,
    ) -> Option<(&ModelProvider, &ModelProfile)> {
        let profile = self.model_profiles.get(profile_id)?;
        let provider = self.model_providers.get(&profile.provider_id)?;
        Some((provider, profile))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BootConfig {
    pub listen_addr: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConfigPayload {
    pub global: GlobalConfig,
    pub boot: BootConfig,
    pub actors: BTreeMap<ActorId, Actor>,
    pub managed_agents: BTreeMap<ActorId, ManagedAgent>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConfigGeneration {
    pub gen_id: u64,
    pub parent_gen_id: u64,
    pub author_actor_id: ActorId,
    pub reason: String,
    pub status: ConfigGenerationStatus,
    pub boot_attempts: u32,
    pub payload: ConfigPayload,
    pub created_at_unix_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CommitConfigGenerationRequest {
    pub parent_gen_id: u64,
    #[serde(default)]
    pub reason: String,
    pub payload: ConfigPayload,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CommitConfigGenerationResponse {
    pub generation: ConfigGeneration,
    pub requires_restart: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RollbackConfigRequest {
    pub parent_gen_id: u64,
    pub target_gen_id: u64,
    #[serde(default)]
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ListConfigGenerationsResponse {
    pub active_gen_id: u64,
    pub generations: Vec<ConfigGeneration>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExportConfigResponse {
    pub generation: ConfigGeneration,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ApplyConfigRequest {
    pub parent_gen_id: u64,
    #[serde(default)]
    pub reason: String,
    pub payload: ConfigPayload,
}
