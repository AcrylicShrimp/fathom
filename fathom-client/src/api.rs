use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use fathom_protocol::{
    ApiErrorResponse, AppendRoomEventsRequest, AppendRoomEventsResponse, CompactRoomRequest,
    CompactRoomResponse, CreateRoomRequest, HealthResponse, ListRoomEventsResponse,
    ListRoomsResponse, Room, RoomEvent, RoomEventKind, RoomId, RoomStreamFrame,
};
use futures_util::StreamExt;
use tokio::sync::mpsc;

#[derive(Debug, Clone)]
pub struct FathomClient {
    http: reqwest::Client,
    base_url: String,
    token: String,
}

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

    pub async fn health(&self) -> Result<HealthResponse> {
        let resp = self
            .http
            .get(format!("{}/health", self.base_url))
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
    use super::SseFrameParser;
    use fathom_protocol::{ActorId, EventId, RoomEvent, RoomEventKind, RoomId, RoomStreamFrame};

    #[test]
    fn sse_parser_handles_partial_chunks_and_keepalives() {
        let frame = RoomStreamFrame::Event {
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
        let encoded = serde_json::to_string(&frame).expect("encode");
        let full = format!(": keepalive\n\nevent: room_event\ndata: {encoded}\n\n");
        let split = full.len() / 2;

        let mut parser = SseFrameParser::default();
        assert!(parser.push_chunk(&full[..split]).is_empty());
        let parsed = parser.push_chunk(&full[split..]);
        assert_eq!(parsed, vec![frame]);
    }
}
