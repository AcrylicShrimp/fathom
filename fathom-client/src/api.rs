use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use fathom_protocol::{
    ApiErrorResponse, AppendRoomEventsRequest, AppendRoomEventsResponse, CancelExecutionResponse,
    CommitConfigGenerationRequest, CommitConfigGenerationResponse, CompactRoomRequest,
    CompactRoomResponse, CreateRoomRequest, Execution, ExecutionId, ExecutionPayloadSlice,
    ExportConfigResponse, HealthResponse, ListActorsResponse, ListExecutionsResponse,
    ListRoomEventsResponse, ListRoomsResponse, MeResponse, ModelApi, Room, RoomEvent,
    RoomEventKind, RoomId, RoomStreamFrame, SearchRoomEventsResponse,
};
use futures_util::StreamExt;
use serde_json::json;
use tokio::sync::mpsc;

#[derive(Debug, Clone)]
pub struct FathomClient {
    http: reqwest::Client,
    base_url: String,
    token: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamUpdate {
    Frame(RoomStreamFrame),
    Notice(String),
}

impl FathomClient {
    pub fn new(server_url: &str, token: impl Into<String>) -> Self {
        Self {
            http: reqwest::Client::new(),
            base_url: server_url.trim_end_matches('/').to_string(),
            token: token.into(),
        }
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub async fn health(&self) -> Result<HealthResponse> {
        let resp = self
            .http
            .get(format!("{}/health", self.base_url))
            .send()
            .await?;
        parse_json_response(resp).await
    }

    pub async fn me(&self) -> Result<MeResponse> {
        let resp = self
            .http
            .get(format!("{}/v1/me", self.base_url))
            .bearer_auth(&self.token)
            .send()
            .await?;
        parse_json_response(resp).await
    }

    pub async fn list_actors(&self) -> Result<ListActorsResponse> {
        let resp = self
            .http
            .get(format!("{}/v1/actors", self.base_url))
            .bearer_auth(&self.token)
            .send()
            .await?;
        parse_json_response(resp).await
    }

    pub async fn export_config(&self) -> Result<ExportConfigResponse> {
        let resp = self
            .http
            .get(format!("{}/v1/config/export", self.base_url))
            .bearer_auth(&self.token)
            .send()
            .await?;
        parse_json_response(resp).await
    }

    pub async fn commit_config_generation(
        &self,
        req: &CommitConfigGenerationRequest,
    ) -> Result<CommitConfigGenerationResponse> {
        let resp = self
            .http
            .post(format!("{}/v1/config/generations", self.base_url))
            .bearer_auth(&self.token)
            .json(req)
            .send()
            .await?;
        parse_json_response(resp).await
    }

    pub async fn list_rooms(&self) -> Result<Vec<Room>> {
        let resp = self
            .http
            .get(format!("{}/v1/rooms", self.base_url))
            .bearer_auth(&self.token)
            .send()
            .await?;
        let parsed: ListRoomsResponse = parse_json_response(resp).await?;
        Ok(parsed.rooms)
    }

    pub async fn create_room(&self, id: Option<RoomId>, title: &str) -> Result<Room> {
        let resp = self
            .http
            .post(format!("{}/v1/rooms", self.base_url))
            .bearer_auth(&self.token)
            .json(&CreateRoomRequest {
                id,
                title: title.to_string(),
            })
            .send()
            .await?;
        parse_json_response(resp).await
    }

    pub async fn get_room(&self, room_id: &RoomId) -> Result<Option<Room>> {
        let resp = self
            .http
            .get(format!("{}/v1/rooms/{}", self.base_url, room_id))
            .bearer_auth(&self.token)
            .send()
            .await?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        parse_json_response(resp).await.map(Some)
    }

    pub async fn list_room_events(
        &self,
        room_id: &RoomId,
        after_seq: u64,
        limit: usize,
    ) -> Result<Vec<RoomEvent>> {
        let resp = self
            .http
            .get(format!(
                "{}/v1/rooms/{}/events?after_seq={after_seq}&limit={limit}",
                self.base_url, room_id
            ))
            .bearer_auth(&self.token)
            .send()
            .await?;
        let parsed: ListRoomEventsResponse = parse_json_response(resp).await?;
        Ok(parsed.events)
    }

    pub async fn search_room_events(
        &self,
        room_id: &RoomId,
        query: &str,
        limit: usize,
    ) -> Result<SearchRoomEventsResponse> {
        let encoded_q = encode_query_component(query);
        let resp = self
            .http
            .get(format!(
                "{}/v1/rooms/{}/events/search?q={encoded_q}&limit={limit}",
                self.base_url, room_id
            ))
            .bearer_auth(&self.token)
            .send()
            .await?;
        parse_json_response(resp).await
    }

    pub async fn append_room_events(
        &self,
        room_id: &RoomId,
        events: Vec<RoomEventKind>,
    ) -> Result<Vec<RoomEvent>> {
        let resp = self
            .http
            .post(format!("{}/v1/rooms/{}/events", self.base_url, room_id))
            .bearer_auth(&self.token)
            .json(&AppendRoomEventsRequest { events })
            .send()
            .await?;
        let parsed: AppendRoomEventsResponse = parse_json_response(resp).await?;
        Ok(parsed.events)
    }

    pub async fn compact_room(
        &self,
        room_id: &RoomId,
        req: CompactRoomRequest,
    ) -> Result<CompactRoomResponse> {
        let resp = self
            .http
            .post(format!("{}/v1/rooms/{}/compact", self.base_url, room_id))
            .bearer_auth(&self.token)
            .json(&req)
            .send()
            .await?;
        parse_json_response(resp).await
    }

    pub async fn list_executions(&self, room_id: Option<&RoomId>) -> Result<Vec<Execution>> {
        let url = match room_id {
            Some(id) => format!(
                "{}/v1/executions?room_id={}",
                self.base_url,
                encode_query_component(id.as_str())
            ),
            None => format!("{}/v1/executions", self.base_url),
        };
        let resp = self.http.get(url).bearer_auth(&self.token).send().await?;
        let parsed: ListExecutionsResponse = parse_json_response(resp).await?;
        Ok(parsed.executions)
    }

    pub async fn get_execution(&self, execution_id: &ExecutionId) -> Result<Execution> {
        let resp = self
            .http
            .get(format!("{}/v1/executions/{execution_id}", self.base_url))
            .bearer_auth(&self.token)
            .send()
            .await?;
        parse_json_response(resp).await
    }

    pub async fn read_execution_input(
        &self,
        execution_id: &ExecutionId,
        offset: usize,
        limit: usize,
    ) -> Result<ExecutionPayloadSlice> {
        let resp = self
            .http
            .get(format!(
                "{}/v1/executions/{execution_id}/input?offset={offset}&limit={limit}",
                self.base_url
            ))
            .bearer_auth(&self.token)
            .send()
            .await?;
        parse_json_response(resp).await
    }

    pub async fn read_execution_result(
        &self,
        execution_id: &ExecutionId,
        offset: usize,
        limit: usize,
    ) -> Result<ExecutionPayloadSlice> {
        let resp = self
            .http
            .get(format!(
                "{}/v1/executions/{execution_id}/result?offset={offset}&limit={limit}",
                self.base_url
            ))
            .bearer_auth(&self.token)
            .send()
            .await?;
        parse_json_response(resp).await
    }

    pub async fn cancel_execution(
        &self,
        execution_id: &ExecutionId,
    ) -> Result<CancelExecutionResponse> {
        let resp = self
            .http
            .post(format!(
                "{}/v1/executions/{execution_id}/cancel",
                self.base_url
            ))
            .bearer_auth(&self.token)
            .send()
            .await?;
        parse_json_response(resp).await
    }

    pub async fn stream_room_events(
        &self,
        room_id: &RoomId,
        tx: mpsc::UnboundedSender<StreamUpdate>,
    ) -> Result<()> {
        let resp = self
            .http
            .get(format!(
                "{}/v1/rooms/{}/events/stream",
                self.base_url, room_id
            ))
            .bearer_auth(&self.token)
            .send()
            .await?;

        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            return Err(anyhow!("SSE stream failed ({status}): {text}"));
        }

        let mut bytes_stream = resp.bytes_stream();
        let mut parser = SseFrameParser::default();

        while let Some(chunk) = bytes_stream.next().await {
            let chunk = chunk?;
            let text = String::from_utf8_lossy(&chunk);
            for frame in parser.push_chunk(&text) {
                if tx.send(StreamUpdate::Frame(frame)).is_err() {
                    return Ok(());
                }
            }
        }
        let _ = tx.send(StreamUpdate::Notice(
            "[stream] room event stream closed".to_string(),
        ));
        Ok(())
    }
}

pub async fn wait_for_server(server_url: &str, timeout: Duration) -> Result<HealthResponse> {
    let client = FathomClient::new(server_url, "");
    let deadline = Instant::now() + timeout;
    loop {
        match client.health().await {
            Ok(health) => return Ok(health),
            Err(_) if Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(120)).await;
            }
            Err(error) => {
                return Err(anyhow!(
                    "server at {server_url} was not ready in time: {error}"
                ));
            }
        }
    }
}

pub async fn probe_model(
    api: ModelApi,
    base_url: &str,
    model: &str,
    api_key: Option<&str>,
) -> Result<()> {
    if model.trim().is_empty() {
        return Err(anyhow!("model name must not be empty"));
    }

    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(6))
        .timeout(Duration::from_secs(12))
        .build()?;
    let cleaned_key = api_key.map(str::trim).filter(|s| !s.is_empty());

    let (endpoint, req) = match api {
        ModelApi::OpenResponses => {
            let endpoint = resolve_responses_url(base_url);
            if endpoint.is_empty() {
                return Err(anyhow!("base URL must not be empty"));
            }
            let mut req = client.post(&endpoint).json(&json!({
                "model": model.trim(),
                "input": "ping",
                "max_output_tokens": 16,
                "stream": false,
            }));
            if let Some(key) = cleaned_key {
                req = req.bearer_auth(key);
            }
            (endpoint, req)
        }
        ModelApi::Gemini => {
            let endpoint = resolve_gemini_generate_url(base_url, model);
            if endpoint.is_empty() {
                return Err(anyhow!("base URL must not be empty"));
            }
            let mut req = client.post(&endpoint).json(&json!({
                "contents": [{ "role": "user", "parts": [{ "text": "ping" }] }],
                "generationConfig": { "maxOutputTokens": 32 },
            }));
            if let Some(key) = cleaned_key {
                req = req.header("x-goog-api-key", key);
            } else if !is_loopback_http(&endpoint) {
                let token = fetch_gcp_probe_token(&client).await?;
                req = req.bearer_auth(token);
            }
            (endpoint, req)
        }
    };

    let resp = req
        .send()
        .await
        .map_err(|err| anyhow!("request to `{endpoint}` failed: {err}"))?;
    if !resp.status().is_success() {
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        let preview: String = text.chars().take(240).collect();
        return Err(anyhow!("model check failed ({status}): {preview}"));
    }
    Ok(())
}

async fn fetch_gcp_probe_token(client: &reqwest::Client) -> Result<String> {
    let adc_path = std::env::var_os("GOOGLE_APPLICATION_CREDENTIALS")
        .map(PathBuf::from)
        .filter(|p| p.exists())
        .or_else(|| {
            std::env::var_os("HOME")
                .map(|home| {
                    PathBuf::from(home).join(".config/gcloud/application_default_credentials.json")
                })
                .filter(|p| p.exists())
        });
    if let Some(path) = adc_path
        && let Ok(raw) = std::fs::read_to_string(path)
        && let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw)
        && val.get("type").and_then(serde_json::Value::as_str) == Some("authorized_user")
        && let (Some(cid), Some(csec), Some(rtok)) = (
            val.get("client_id").and_then(serde_json::Value::as_str),
            val.get("client_secret").and_then(serde_json::Value::as_str),
            val.get("refresh_token").and_then(serde_json::Value::as_str),
        )
        && let Ok(resp) = client
            .post("https://oauth2.googleapis.com/token")
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            )
            .body(format!(
                "client_id={}&client_secret={}&refresh_token={}&grant_type=refresh_token",
                encode_query_component(cid),
                encode_query_component(csec),
                encode_query_component(rtok),
            ))
            .send()
            .await
        && resp.status().is_success()
        && let Ok(body) = resp.json::<serde_json::Value>().await
        && let Some(token) = body
            .get("access_token")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        return Ok(token.to_string());
    }

    for args in [
        ["auth", "application-default", "print-access-token"].as_slice(),
        ["auth", "print-access-token"].as_slice(),
    ] {
        if let Ok(out) = Command::new("gcloud").args(args).output()
            && out.status.success()
        {
            let token = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !token.is_empty() {
                return Ok(token);
            }
        }
    }

    Err(anyhow!(
        "no Gemini API key or GCP ADC token found (set API Key Env or run `gcloud auth application-default login`)"
    ))
}

pub fn resolve_gemini_generate_url(base_url: &str, model: &str) -> String {
    let trimmed = base_url.trim().trim_end_matches('/');
    let model_id = model.trim().strip_prefix("models/").unwrap_or(model.trim());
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
    if trimmed.ends_with("/models") {
        return format!("{trimmed}/{model_id}:generateContent");
    }
    if trimmed.ends_with("/publishers/google")
        || trimmed.ends_with("/v1")
        || trimmed.ends_with("/v1beta")
        || trimmed.ends_with("/v1beta1")
    {
        return format!("{trimmed}/models/{model_id}:generateContent");
    }
    if is_bare_vertex_host(trimmed) {
        return format!("{trimmed}/v1/publishers/google/models/{model_id}:generateContent");
    }
    format!("{trimmed}/v1beta/models/{model_id}:generateContent")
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

pub fn resolve_responses_url(base_url: &str) -> String {
    let trimmed = base_url.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.ends_with("/responses") {
        trimmed.to_string()
    } else if trimmed.ends_with("/v1") {
        format!("{trimmed}/responses")
    } else {
        format!("{trimmed}/v1/responses")
    }
}

fn encode_query_component(raw: &str) -> String {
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

async fn parse_json_response<T: serde::de::DeserializeOwned>(resp: reqwest::Response) -> Result<T> {
    let status = resp.status();
    let bytes = resp.bytes().await?;
    if !status.is_success() {
        if let Ok(err) = serde_json::from_slice::<ApiErrorResponse>(&bytes) {
            return Err(anyhow!("{} ({status}): {}", err.code, err.message));
        }
        let text = String::from_utf8_lossy(&bytes);
        return Err(anyhow!("HTTP {status}: {text}"));
    }
    Ok(serde_json::from_slice(&bytes)?)
}

#[derive(Default)]
struct SseFrameParser {
    buffer: String,
    data_lines: Vec<String>,
}

impl SseFrameParser {
    fn push_chunk(&mut self, chunk: &str) -> Vec<RoomStreamFrame> {
        self.buffer.push_str(chunk);
        let mut frames = Vec::new();

        while let Some(newline_pos) = self.buffer.find('\n') {
            let raw_line = self.buffer[..newline_pos]
                .trim_end_matches('\r')
                .to_string();
            self.buffer.drain(..=newline_pos);

            if raw_line.is_empty() {
                if !self.data_lines.is_empty() {
                    let payload = self.data_lines.join("\n");
                    self.data_lines.clear();
                    if let Ok(frame) = serde_json::from_str::<RoomStreamFrame>(&payload) {
                        frames.push(frame);
                    }
                }
                continue;
            }

            if let Some(data) = raw_line.strip_prefix("data:") {
                self.data_lines.push(data.trim_start().to_string());
            }
        }

        frames
    }
}

#[cfg(test)]
mod tests {
    use super::{SseFrameParser, resolve_gemini_generate_url, resolve_responses_url};
    use fathom_protocol::{
        ActorId, AgentActivity, AgentActivityPhase, EventId, RoomEvent, RoomEventKind, RoomId,
        RoomStreamFrame,
    };

    #[test]
    fn sse_parser_handles_partial_chunks_and_keepalives() {
        let event_frame = RoomStreamFrame::Event {
            event: RoomEvent {
                room_id: RoomId::new("lobby"),
                seq: 1,
                event_id: EventId::new("evt_1"),
                actor_id: ActorId::new("admin"),
                created_at_unix_ms: 100,
                kind: RoomEventKind::MessagePosted {
                    message_id: "msg_1".into(),
                    content: "hello".to_string(),
                    in_reply_to: None,
                },
            },
        };
        let activity_frame = RoomStreamFrame::Activity {
            activity: AgentActivity {
                room_id: RoomId::new("lobby"),
                actor_id: ActorId::new("fathom"),
                phase: AgentActivityPhase::Thinking,
                detail: None,
                started_at_unix_ms: 1234,
            },
        };
        let encoded_event = serde_json::to_string(&event_frame).expect("encode event");
        let encoded_activity = serde_json::to_string(&activity_frame).expect("encode activity");
        let full = format!(
            ": keepalive\n\nevent: room_event\ndata: {encoded_activity}\n\nevent: room_event\ndata: {encoded_event}\n\n"
        );
        let split = full.len() / 2;

        let mut parser = SseFrameParser::default();
        let mut parsed = parser.push_chunk(&full[..split]);
        parsed.extend(parser.push_chunk(&full[split..]));
        assert_eq!(parsed, vec![activity_frame, event_frame]);
    }

    #[test]
    fn resolves_openresponses_urls() {
        assert_eq!(
            resolve_responses_url("http://127.0.0.1:8000"),
            "http://127.0.0.1:8000/v1/responses"
        );
        assert_eq!(
            resolve_responses_url("https://api.openai.com/v1/"),
            "https://api.openai.com/v1/responses"
        );
        assert_eq!(
            resolve_responses_url("http://host/v1/responses"),
            "http://host/v1/responses"
        );
    }

    #[test]
    fn resolves_gemini_urls() {
        assert_eq!(
            resolve_gemini_generate_url(
                "https://aiplatform.googleapis.com/v1/publishers/google",
                "gemini-3-flash-preview",
            ),
            "https://aiplatform.googleapis.com/v1/publishers/google/models/gemini-3-flash-preview:generateContent"
        );
        assert_eq!(
            resolve_gemini_generate_url(
                "https://us-central1-aiplatform.googleapis.com/v1/projects/p/locations/us-central1/publishers/google",
                "gemini-2.5-flash",
            ),
            "https://us-central1-aiplatform.googleapis.com/v1/projects/p/locations/us-central1/publishers/google/models/gemini-2.5-flash:generateContent"
        );
        assert_eq!(
            resolve_gemini_generate_url(
                "https://generativelanguage.googleapis.com/v1beta",
                "gemini-2.5-flash",
            ),
            "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-flash:generateContent"
        );
        assert_eq!(
            resolve_gemini_generate_url(
                "https://aiplatform.googleapis.com/v1/publishers/google/models/gemini-3-flash-preview:generateContent",
                "gemini-3-flash-preview",
            ),
            "https://aiplatform.googleapis.com/v1/publishers/google/models/gemini-3-flash-preview:generateContent"
        );
    }
}
