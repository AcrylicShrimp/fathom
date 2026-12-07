use std::collections::BTreeSet;

use fathom_protocol::{ActorId, CompactionTrigger, ExecutionId, ModelProfile, RoomId};

use crate::store::checkpoints::PromptCheckpoint;
use crate::util::truncate_utf8_head_tail;

use super::model::ModelClient;
use super::prompt::{TimelineEntry, TimelineEntryKind};
use super::types::{ModelError, PromptItem};

pub const DEFAULT_CONTEXT_WINDOW_TOKENS: u32 = 32_768;
pub const DEFAULT_RESERVED_OUTPUT_TOKENS: u32 = 4_096;
pub const SOFT_TRIGGER_PERCENT: u64 = 72;
pub const HARD_TRIGGER_PERCENT: u64 = 85;
pub const TAIL_BUDGET_PERCENT: u64 = 18;
pub const SUMMARIZER_CHUNK_BUDGET_PERCENT: u64 = 50;
pub const BYTES_PER_TOKEN_CONSERVATIVE: u64 = 3;
const FALLBACK_PREV_SUMMARY_MAX_BYTES: usize = 2_048;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactionBudget {
    pub context_window_tokens: u64,
    pub usable_input_tokens: u64,
    pub soft_trigger_tokens: u64,
    pub hard_trigger_tokens: u64,
    pub tail_budget_tokens: u64,
    pub chunk_budget_tokens: u64,
}

impl CompactionBudget {
    pub fn from_profile(profile: &ModelProfile) -> Self {
        let window = u64::from(
            profile
                .context_window
                .unwrap_or(DEFAULT_CONTEXT_WINDOW_TOKENS),
        )
        .max(1024);
        let reserved =
            u64::from(profile.max_tokens.unwrap_or(DEFAULT_RESERVED_OUTPUT_TOKENS)).min(window / 2);
        let usable = window.saturating_sub(reserved).max(256);

        let percent_of = |pct: u64| usable.saturating_mul(pct).div_ceil(100).max(1);

        Self {
            context_window_tokens: window,
            usable_input_tokens: usable,
            soft_trigger_tokens: percent_of(SOFT_TRIGGER_PERCENT),
            hard_trigger_tokens: percent_of(HARD_TRIGGER_PERCENT),
            tail_budget_tokens: percent_of(TAIL_BUDGET_PERCENT),
            chunk_budget_tokens: percent_of(SUMMARIZER_CHUNK_BUDGET_PERCENT),
        }
    }
}

pub fn estimate_tokens_from_bytes(bytes: usize) -> u64 {
    (bytes as u64).div_ceil(BYTES_PER_TOKEN_CONSERVATIVE)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactionPlan {
    pub cut_idx: usize,
    pub compacted_through_seq: u64,
    pub dropped_entries: u64,
    pub previous_summary: Option<String>,
    pub summarizable_lines: Vec<String>,
}

pub(crate) fn plan_compaction(
    timeline: &[TimelineEntry],
    existing_checkpoint: Option<&PromptCheckpoint>,
    budget: &CompactionBudget,
    trigger: CompactionTrigger,
) -> Option<CompactionPlan> {
    if timeline.is_empty() {
        return None;
    }

    let tail_budget_bytes = usize::try_from(
        budget
            .tail_budget_tokens
            .saturating_mul(BYTES_PER_TOKEN_CONSERVATIVE),
    )
    .unwrap_or(usize::MAX);

    let mut tail_bytes = 0usize;
    let mut cut_idx = timeline.len();
    for idx in (0..timeline.len()).rev() {
        let entry_bytes = timeline[idx].byte_len();
        if tail_bytes > 0 && tail_bytes.saturating_add(entry_bytes) > tail_budget_bytes {
            break;
        }
        tail_bytes = tail_bytes.saturating_add(entry_bytes);
        cut_idx = idx;
    }

    if cut_idx == 0 {
        match trigger {
            CompactionTrigger::Manual | CompactionTrigger::SelfRequested => {
                cut_idx = timeline.len();
            }
            CompactionTrigger::HardBudget | CompactionTrigger::Overflow => {
                cut_idx = if timeline.len() == 1 {
                    1
                } else {
                    timeline.len() / 2
                };
            }
            CompactionTrigger::SoftIdle => {
                return None;
            }
        }
    }

    let original_cut = cut_idx;
    if cut_idx > 0 && cut_idx < timeline.len() {
        // Align backward so execution progress/finish entries in the tail never lose their start.
        loop {
            let tail_execs: BTreeSet<&ExecutionId> = timeline[cut_idx..]
                .iter()
                .filter(|entry| {
                    matches!(
                        entry.kind,
                        TimelineEntryKind::ExecutionProgress | TimelineEntryKind::ExecutionEnd
                    )
                })
                .filter_map(|entry| entry.execution_id.as_ref())
                .collect();

            let mut new_cut = cut_idx;
            for (idx, entry) in timeline[..cut_idx].iter().enumerate() {
                if let Some(exec_id) = &entry.execution_id
                    && tail_execs.contains(exec_id)
                {
                    new_cut = new_cut.min(idx);
                    break;
                }
            }
            if new_cut == cut_idx {
                break;
            }
            cut_idx = new_cut;
            if cut_idx == 0 {
                break;
            }
        }

        // If moving backward collapsed to 0, advance forward past dangling completions instead
        // so forced/manual compaction summarizes the complete execution pair cleanly.
        if cut_idx == 0 {
            if matches!(trigger, CompactionTrigger::SoftIdle) {
                return None;
            }
            let mut forward_cut = original_cut.max(1).min(timeline.len());
            loop {
                let prefix_starts: BTreeSet<&ExecutionId> = timeline[..forward_cut]
                    .iter()
                    .filter(|entry| matches!(entry.kind, TimelineEntryKind::ExecutionStart))
                    .filter_map(|entry| entry.execution_id.as_ref())
                    .collect();
                let mut next_forward = forward_cut;
                for (offset, entry) in timeline[forward_cut..].iter().enumerate() {
                    if let Some(exec_id) = &entry.execution_id
                        && prefix_starts.contains(exec_id)
                    {
                        next_forward = forward_cut + offset + 1;
                    }
                }
                if next_forward == forward_cut {
                    break;
                }
                forward_cut = next_forward.min(timeline.len());
                if forward_cut == timeline.len() {
                    break;
                }
            }
            cut_idx = forward_cut;
        }
    }

    if cut_idx == 0 {
        return None;
    }

    let compacted_through_seq = timeline[..cut_idx]
        .iter()
        .map(|entry| entry.seq)
        .max()
        .unwrap_or(0)
        .max(existing_checkpoint.map_or(0, |cp| cp.compacted_through_seq));

    let dropped_entries = cut_idx as u64;
    let previous_summary = existing_checkpoint.map(|cp| cp.summary_text.clone());
    let summarizable_lines = timeline[..cut_idx]
        .iter()
        .filter(|entry| entry.kind.is_summarizable())
        .map(TimelineEntry::render_for_summary)
        .collect();

    Some(CompactionPlan {
        cut_idx,
        compacted_through_seq,
        dropped_entries,
        previous_summary,
        summarizable_lines,
    })
}

pub async fn summarize_compaction_plan(
    responses: &ModelClient,
    profile: &ModelProfile,
    actor_id: &ActorId,
    room_id: &RoomId,
    plan: &CompactionPlan,
    budget: &CompactionBudget,
    focus: Option<&str>,
) -> Result<String, ModelError> {
    if plan.summarizable_lines.is_empty() {
        return Ok(plan.previous_summary.clone().unwrap_or_else(|| {
            format!(
                "Compacted {} structural room events through seq={}; authoritative room state is reflected in the baseline.",
                plan.dropped_entries, plan.compacted_through_seq
            )
        }));
    }

    let chunk_max_bytes = usize::try_from(
        budget
            .chunk_budget_tokens
            .saturating_mul(BYTES_PER_TOKEN_CONSERVATIVE),
    )
    .unwrap_or(usize::MAX)
    .max(1_024);

    let chunks = partition_summarizable_chunks(&plan.summarizable_lines, chunk_max_bytes);
    let mut rolling_summary = plan.previous_summary.clone();
    let prev_cap_bytes = (chunk_max_bytes / 2).max(1_024);
    let trimmed_focus = focus.map(str::trim).filter(|s| !s.is_empty());

    let system_prompt = format!(
        "You compact working context for managed agent `{actor_id}` in Fathom room `{room_id}`.\n\
         Produce concise Markdown with these exact sections:\n\
         ### Goals & Decisions\n\
         ### Work Completed & Artifacts\n\
         ### Active Tasks & Handoffs\n\
         ### Open Questions & Key References\n\n\
         Strict rules:\n\
         - Preserve exact `workspace://` URIs, `execution_id`s, `actor_id`s, `message_id`s, and `seq` numbers so earlier outputs can be re-inspected via `history__get_execution`, `history__read_events`, or `filesystem__read`.\n\
         - Merge any Previous Summary cleanly with the New Transcript Chunk so nothing important is lost.\n\
         - Do NOT repeat room participants, attached workspaces, schedules, capability definitions, soul instructions, or curated memories — the harness rebuilds those authoritatively in the baseline.\n\
         - Output Markdown summary text only (no tool syntax, no preamble)."
    );

    for (idx, chunk) in chunks.iter().enumerate() {
        let mut input_sections = Vec::new();
        if let Some(focus_text) = trimmed_focus {
            input_sections.push(format!("## Compaction Focus\n{focus_text}"));
        }
        if let Some(prev) = rolling_summary.as_deref() {
            let bounded_prev =
                truncate_utf8_head_tail(prev, prev_cap_bytes * 2 / 3, prev_cap_bytes / 3);
            input_sections.push(format!("## Previous Summary\n{bounded_prev}"));
        }
        input_sections.push(format!(
            "## New Transcript Chunk ({}/{})\n{}",
            idx + 1,
            chunks.len(),
            chunk.join("\n")
        ));

        let messages = vec![
            PromptItem::Message {
                role: "system".to_string(),
                label: "compaction_system".to_string(),
                content: system_prompt.clone(),
            },
            PromptItem::Message {
                role: "user".to_string(),
                label: "compaction_input".to_string(),
                content: input_sections.join("\n\n"),
            },
        ];

        let outcome = responses.invoke(profile, &messages, &[]).await?;
        let summary = outcome
            .assistant_outputs
            .into_iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n");
        if summary.trim().is_empty() {
            return Err(ModelError::non_retryable(
                "compaction model returned empty summary",
            ));
        }
        rolling_summary = Some(summary);
    }

    rolling_summary
        .ok_or_else(|| ModelError::non_retryable("compaction produced no summary chunks"))
}

pub fn build_fallback_drop_summary(plan: &CompactionPlan) -> String {
    let note = format!(
        "[fallback_compaction_drop] Dropped {} entries through seq={} after summary failure; inspect earlier room history via history__search_messages / history__read_events / history__list_executions if needed.",
        plan.dropped_entries, plan.compacted_through_seq
    );
    match plan.previous_summary.as_deref().map(str::trim) {
        Some(prev) if !prev.is_empty() => {
            let capped = truncate_utf8_head_tail(
                prev,
                FALLBACK_PREV_SUMMARY_MAX_BYTES * 2 / 3,
                FALLBACK_PREV_SUMMARY_MAX_BYTES / 3,
            );
            format!("{capped}\n\n{note}")
        }
        _ => note,
    }
}

fn partition_summarizable_chunks(lines: &[String], max_chunk_bytes: usize) -> Vec<Vec<String>> {
    let mut chunks = Vec::new();
    let mut current = Vec::new();
    let mut current_bytes = 0usize;

    for raw_line in lines {
        let line = if raw_line.len() > max_chunk_bytes {
            truncate_utf8_head_tail(raw_line, max_chunk_bytes / 2, max_chunk_bytes / 4)
        } else {
            raw_line.clone()
        };
        let line_bytes = line.len().saturating_add(1);
        if !current.is_empty() && current_bytes.saturating_add(line_bytes) > max_chunk_bytes {
            chunks.push(std::mem::take(&mut current));
            current_bytes = 0;
        }
        current_bytes = current_bytes.saturating_add(line_bytes);
        current.push(line);
    }

    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

#[cfg(test)]
mod tests {
    use fathom_protocol::{CompactionTrigger, ExecutionId, ModelApi, ModelProfile};

    use super::{
        CompactionBudget, DEFAULT_CONTEXT_WINDOW_TOKENS, estimate_tokens_from_bytes,
        plan_compaction,
    };
    use crate::agent::prompt::{TimelineEntry, TimelineEntryKind, TimelinePayload};

    fn test_profile(context_window: Option<u32>, max_tokens: Option<u32>) -> ModelProfile {
        ModelProfile {
            id: "test".to_string(),
            api: ModelApi::OpenResponses,
            base_url: "http://example.invalid/v1/responses".to_string(),
            model: "test-model".to_string(),
            api_key_env: None,
            temperature: None,
            max_tokens,
            context_window,
            reasoning_effort: None,
        }
    }

    #[test]
    fn budget_thresholds_derive_from_model_profile() {
        let default_budget = CompactionBudget::from_profile(&test_profile(None, None));
        assert_eq!(
            default_budget.context_window_tokens,
            u64::from(DEFAULT_CONTEXT_WINDOW_TOKENS)
        );
        assert_eq!(default_budget.usable_input_tokens, 28_672);
        assert!(default_budget.soft_trigger_tokens < default_budget.hard_trigger_tokens);
        assert!(default_budget.hard_trigger_tokens < default_budget.usable_input_tokens);

        let small_budget = CompactionBudget::from_profile(&test_profile(Some(2_000), Some(500)));
        assert_eq!(small_budget.usable_input_tokens, 1_500);
        assert_eq!(small_budget.soft_trigger_tokens, 1_080);
        assert_eq!(small_budget.hard_trigger_tokens, 1_275);
        assert_eq!(small_budget.tail_budget_tokens, 270);
        assert_eq!(estimate_tokens_from_bytes(7), 3);
    }

    #[test]
    fn plan_compaction_preserves_tail_and_never_splits_execution_pairs() {
        let budget = CompactionBudget::from_profile(&test_profile(Some(1_500), Some(300)));
        // usable=1200 -> tail_budget=216 tokens -> ~648 bytes.
        let exec_id = ExecutionId::new("exec_pair");
        let timeline = vec![
            TimelineEntry {
                seq: 1,
                kind: TimelineEntryKind::Conversation,
                execution_id: None,
                payload: TimelinePayload::UserLine("msg 1: ".to_string() + &"a".repeat(300)),
            },
            TimelineEntry {
                seq: 2,
                kind: TimelineEntryKind::ExecutionStart,
                execution_id: Some(exec_id.clone()),
                payload: TimelinePayload::UserLine(
                    "start exec_pair: ".to_string() + &"b".repeat(450),
                ),
            },
            TimelineEntry {
                seq: 3,
                kind: TimelineEntryKind::ExecutionEnd,
                execution_id: Some(exec_id),
                payload: TimelinePayload::UserLine(
                    "finish exec_pair: ".to_string() + &"c".repeat(250),
                ),
            },
            TimelineEntry {
                seq: 4,
                kind: TimelineEntryKind::Conversation,
                execution_id: None,
                payload: TimelinePayload::UserLine("msg 4 recent tail".to_string()),
            },
        ];

        // Tail budget (~648 bytes) keeps entry 3+4 cleanly if not split, or cuts right before entry 2
        // because moving entry 2 into the tail preserves ExecutionStart + ExecutionEnd together!
        let plan = plan_compaction(&timeline, None, &budget, CompactionTrigger::HardBudget)
            .expect("compaction plan");
        assert_eq!(plan.cut_idx, 1);
        assert_eq!(plan.compacted_through_seq, 1);
        assert_eq!(plan.dropped_entries, 1);
    }

    #[test]
    fn plan_compaction_filters_structural_and_memory_deltas_from_summarizer_input() {
        let budget = CompactionBudget::from_profile(&test_profile(Some(1_500), Some(300)));
        let timeline = vec![
            TimelineEntry {
                seq: 1,
                kind: TimelineEntryKind::StructuralDelta,
                execution_id: None,
                payload: TimelinePayload::UserLine(
                    "[contract_delta: participant_added] actor=`bob`".to_string(),
                ),
            },
            TimelineEntry {
                seq: 2,
                kind: TimelineEntryKind::MemoryDelta,
                execution_id: None,
                payload: TimelinePayload::UserLine(
                    "[contract_delta: memory_store_updated] SECRET_SHOULD_NOT_COMPACT".to_string(),
                ),
            },
            TimelineEntry {
                seq: 3,
                kind: TimelineEntryKind::Conversation,
                execution_id: None,
                payload: TimelinePayload::OwnToolExchange {
                    call_id: "exec_1".to_string(),
                    action_id: "filesystem__read".to_string(),
                    arguments: "{\"path\":\"workspace://repo/README.md\"}".to_string(),
                    output: "implement pong game".to_string(),
                },
            },
            TimelineEntry {
                seq: 4,
                kind: TimelineEntryKind::Conversation,
                execution_id: None,
                payload: TimelinePayload::UserLine("tail ".to_string() + &"z".repeat(700)),
            },
        ];

        let plan = plan_compaction(&timeline, None, &budget, CompactionTrigger::Manual)
            .expect("manual compaction plan");
        assert_eq!(plan.cut_idx, 3);
        assert_eq!(plan.dropped_entries, 3);
        assert_eq!(plan.summarizable_lines.len(), 1);
        assert!(plan.summarizable_lines[0].contains("implement pong game"));
        assert!(
            plan.summarizable_lines
                .iter()
                .all(|line| !line.contains("SECRET_SHOULD_NOT_COMPACT")
                    && !line.contains("participant_added"))
        );
    }
}
