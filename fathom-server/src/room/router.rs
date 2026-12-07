use std::collections::BTreeSet;

use fathom_protocol::{ActorId, ModelProfile, ModelProvider, RoomEvent, RoomEventKind, RoomId};
use serde::Deserialize;

use crate::agent::model::ModelClient;
use crate::agent::types::PromptItem;
use crate::control::ControlPlane;
use crate::util::truncate_utf8_preview;

const ROUTER_RECENT_MESSAGES_MAX_COUNT: usize = 5;
const ROUTER_RECENT_MESSAGES_MAX_BYTES: usize = 2_048;
const ROUTER_SINGLE_MESSAGE_MAX_BYTES: usize = 600;
const ROUTER_EVENT_FETCH_LIMIT: usize = 100;

#[derive(Debug, Deserialize)]
struct RouterDecision {
    #[serde(default)]
    wake: Vec<String>,
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn route_message_wake(
    control: ControlPlane,
    responses: ModelClient,
    room_id: RoomId,
    router_provider: ModelProvider,
    router_profile: ModelProfile,
    sender_id: ActorId,
    trigger_seq: u64,
    candidates: Vec<ActorId>,
    candidate_descriptions: Vec<(ActorId, String)>,
) -> Vec<ActorId> {
    let after_seq = trigger_seq.saturating_sub(ROUTER_EVENT_FETCH_LIMIT as u64);
    let recent_lines =
        match control.list_room_events_internal(&room_id, after_seq, ROUTER_EVENT_FETCH_LIMIT) {
            Ok(events) => collect_recent_message_lines(&events, trigger_seq),
            Err(err) => {
                let detail = format!("failed to load recent messages for router: {err}");
                tracing::warn!(
                    room_id = %room_id,
                    trigger_seq,
                    error = %detail,
                    "room router falling back to all candidates"
                );
                control.record_router_failure_friction(&room_id, trigger_seq, &detail);
                return candidates;
            }
        };

    let candidates_block = candidate_descriptions
        .iter()
        .map(|(id, desc)| format!("- {id}: {desc}"))
        .collect::<Vec<_>>()
        .join("\n");
    let recent_block = if recent_lines.is_empty() {
        "(none)".to_string()
    } else {
        recent_lines.join("\n")
    };

    let items = vec![
        PromptItem::Message {
            role: "system".to_string(),
            label: "router_system".to_string(),
            content: concat!(
                "You are a fast group-chat attention router.\n",
                "Given Candidate Agents (with display names and role descriptions) and the Recent Messages window (oldest to newest), decide which candidate agents should wake up to consider acting or responding.\n",
                "Output ONLY compact JSON with shape `{\"wake\":[\"actor_id\",...]}` (use `{\"wake\":[]}` if nobody needs to act).\n",
                "Rules:\n",
                "- Include ONLY IDs from Candidate Agents; never invent IDs and never include the sender.\n",
                "- Order the `wake` array from HIGHEST to LOWEST speaking/action priority: put the most directly addressed or most relevant respondent first.\n",
                "- If specific peer(s) are addressed by `@actor_id`, name, or replying to their proposal/question, wake ONLY those relevant agent(s).\n",
                "- Omit agents whose role is clearly unrelated, or when the latest message is simple social acknowledgment, thanks, or closing chatter needing no action.\n",
                "- When genuinely ambiguous or the scope broadly involves multiple roles, conservatively INCLUDE plausible candidates so work is not dropped."
            )
            .to_string(),
        },
        PromptItem::Message {
            role: "user".to_string(),
            label: "router_input".to_string(),
            content: format!(
                "Sender: {sender_id}\n\
                 Trigger seq: {trigger_seq}\n\n\
                 Candidate Agents:\n\
                 {candidates_block}\n\n\
                 Recent Messages (oldest to newest):\n\
                 {recent_block}"
            ),
        },
    ];

    let outcome = match responses
        .invoke(&router_provider, &router_profile, &items, &[])
        .await
    {
        Ok(outcome) => outcome,
        Err(err) => {
            let detail = format!("router model invocation failed: {}", err.message);
            tracing::warn!(
                room_id = %room_id,
                trigger_seq,
                sender_id = %sender_id,
                error = %detail,
                "room router failed open"
            );
            control.record_router_failure_friction(&room_id, trigger_seq, &detail);
            return candidates;
        }
    };

    let raw_text = outcome
        .assistant_outputs
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n");

    match parse_router_wake_list(&raw_text, &candidates) {
        Ok(woken) => {
            let candidate_labels: Vec<&str> = candidates.iter().map(ActorId::as_str).collect();
            let woken_labels: Vec<&str> = woken.iter().map(ActorId::as_str).collect();
            tracing::info!(
                room_id = %room_id,
                trigger_seq,
                sender_id = %sender_id,
                candidates = %candidate_labels.join(","),
                woken = %woken_labels.join(","),
                input_tokens = outcome.usage.as_ref().map_or(0, |u| u.input_tokens),
                cached_input_tokens = outcome.usage.as_ref().map_or(0, |u| u.cached_input_tokens),
                output_tokens = outcome.usage.as_ref().map_or(0, |u| u.output_tokens),
                reasoning_tokens = outcome.usage.as_ref().map_or(0, |u| u.reasoning_tokens),
                "room attention router decided"
            );
            woken
        }
        Err(err) => {
            let detail = format!(
                "router returned unparseable output ({err}): {}",
                truncate_utf8_preview(&raw_text, 256)
            );
            tracing::warn!(
                room_id = %room_id,
                trigger_seq,
                sender_id = %sender_id,
                error = %detail,
                "room router failed open"
            );
            control.record_router_failure_friction(&room_id, trigger_seq, &detail);
            candidates
        }
    }
}

pub(crate) fn collect_recent_message_lines(events: &[RoomEvent], trigger_seq: u64) -> Vec<String> {
    let mut selected = Vec::new();
    let mut total_bytes = 0usize;

    for event in events.iter().rev() {
        if event.seq > trigger_seq {
            continue;
        }
        let RoomEventKind::MessagePosted {
            content,
            in_reply_to,
            ..
        } = &event.kind
        else {
            continue;
        };
        let preview = truncate_utf8_preview(content.trim(), ROUTER_SINGLE_MESSAGE_MAX_BYTES);
        let reply = in_reply_to
            .as_ref()
            .map(|id| format!(" (reply_to={id})"))
            .unwrap_or_default();
        let line = format!("[seq={} {}]{reply}: {preview}", event.seq, event.actor_id);
        let line_bytes = line.len().saturating_add(1);
        if !selected.is_empty()
            && total_bytes.saturating_add(line_bytes) > ROUTER_RECENT_MESSAGES_MAX_BYTES
        {
            break;
        }
        total_bytes = total_bytes.saturating_add(line_bytes);
        selected.push(line);
        if selected.len() >= ROUTER_RECENT_MESSAGES_MAX_COUNT {
            break;
        }
    }

    selected.reverse();
    selected
}

pub(crate) fn parse_router_wake_list(
    raw: &str,
    candidates: &[ActorId],
) -> Result<Vec<ActorId>, String> {
    let trimmed = strip_code_fence(raw.trim());
    let start = trimmed
        .find('{')
        .ok_or_else(|| "missing JSON object start `{`".to_string())?;
    let end = trimmed
        .rfind('}')
        .ok_or_else(|| "missing JSON object end `}`".to_string())?;
    if end < start {
        return Err("invalid JSON object bounds".to_string());
    }
    let decision: RouterDecision = serde_json::from_str(&trimmed[start..=end])
        .map_err(|err| format!("JSON decode error: {err}"))?;

    let valid_candidates: BTreeSet<&str> = candidates.iter().map(ActorId::as_str).collect();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut ordered = Vec::new();
    for raw_id in decision.wake {
        let trimmed = raw_id.trim();
        if trimmed.is_empty() || !valid_candidates.contains(trimmed) {
            continue;
        }
        if seen.insert(trimmed.to_string()) {
            ordered.push(ActorId::new(trimmed));
        }
    }

    Ok(ordered)
}

fn strip_code_fence(raw: &str) -> &str {
    let without_open = if let Some(rest) = raw.strip_prefix("```") {
        rest.find('\n').map_or(rest, |idx| &rest[idx + 1..])
    } else {
        raw
    };
    without_open
        .strip_suffix("```")
        .unwrap_or(without_open)
        .trim()
}

#[cfg(test)]
mod tests {
    use fathom_protocol::{ActorId, EventId, MessageId, RoomEvent, RoomEventKind, RoomId};

    use super::{
        ROUTER_RECENT_MESSAGES_MAX_COUNT, collect_recent_message_lines, parse_router_wake_list,
    };

    #[test]
    fn parse_router_wake_list_filters_unknown_dedups_and_handles_fences() {
        let candidates = vec![
            ActorId::new("architect"),
            ActorId::new("builder"),
            ActorId::new("reviewer"),
        ];
        let raw =
            "```json\n{\"wake\": [\"reviewer\", \"unknown\", \"architect\", \"reviewer\"]}\n```";
        let woken = parse_router_wake_list(raw, &candidates).expect("parse fenced json");
        // Preserves router priority order while filtering unknown IDs and deduplicating.
        assert_eq!(
            woken,
            vec![ActorId::new("reviewer"), ActorId::new("architect")]
        );

        let empty = parse_router_wake_list(r#"{"wake":[]}"#, &candidates).expect("parse empty");
        assert!(empty.is_empty());
    }

    #[test]
    fn parse_router_wake_list_rejects_invalid_json() {
        let candidates = vec![ActorId::new("architect")];
        assert!(parse_router_wake_list("not json", &candidates).is_err());
        assert!(parse_router_wake_list("{\"wake\": \"architect\"}", &candidates).is_err());
    }

    #[test]
    fn collect_recent_message_lines_respects_count_and_byte_budget() {
        let mut events = Vec::new();
        for seq in 1..=8 {
            events.push(RoomEvent {
                room_id: RoomId::new("r1"),
                seq,
                event_id: EventId::new(format!("e{seq}")),
                actor_id: ActorId::new("alice"),
                created_at_unix_ms: seq as i64,
                kind: RoomEventKind::MessagePosted {
                    message_id: MessageId::new(format!("m{seq}")),
                    content: format!("msg {seq} {}", "x".repeat(480)),
                    in_reply_to: None,
                },
            });
        }
        // Trigger at seq=7 -> seq 8 excluded; total bytes keeps at most ~4 messages <= 2048 bytes (<= 5).
        let lines = collect_recent_message_lines(&events, 7);
        assert!(!lines.is_empty());
        assert!(lines.len() <= ROUTER_RECENT_MESSAGES_MAX_COUNT);
        let total_bytes: usize = lines.iter().map(|l| l.len() + 1).sum();
        assert!(total_bytes <= 2_048);
        assert!(lines.last().unwrap().contains("msg 7"));
        assert!(!lines.iter().any(|l| l.contains("msg 8")));
    }
}
