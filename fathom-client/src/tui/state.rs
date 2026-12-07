use std::collections::BTreeMap;
use std::path::PathBuf;

use fathom_protocol::{
    ActorId, ActorRecord, Execution, ExecutionId, ExecutionStatus, MeResponse, Room, RoomEvent,
    RoomEventKind, RoomId, RoomMessageSearchHit,
};

use crate::registry::{ServerTarget, load_client_registry};
use crate::text::TextEditor;
use crate::util::format_event_line;
use crate::wizard::WizardState;

const MAX_CONVERSATION_ITEMS: usize = 2_000;
const MAX_RAW_EVENTS: usize = 5_000;

#[derive(Debug, Clone)]
pub struct WorkbenchOptions {
    pub home: Option<PathBuf>,
    pub initial_servers: Vec<ServerTarget>,
    pub initial_room: Option<RoomId>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct RoomKey {
    pub server_id: String,
    pub room_id: RoomId,
}

impl RoomKey {
    pub fn new(server_id: impl Into<String>, room_id: RoomId) -> Self {
        Self {
            server_id: server_id.into(),
            room_id,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SidebarRow {
    Server(String),
    Room(RoomKey),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusPane {
    Input,
    Sidebar,
    Inspector,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CenterTab {
    Conversation,
    Events,
    Search,
}

impl CenterTab {
    pub fn next(self) -> Self {
        match self {
            Self::Conversation => Self::Events,
            Self::Events => Self::Search,
            Self::Search => Self::Conversation,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Conversation => "Conversation",
            Self::Events => "Events",
            Self::Search => "Search",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PayloadStream {
    Result,
    Input,
}

impl PayloadStream {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Result => "result",
            Self::Input => "input",
        }
    }
}

#[derive(Debug, Clone)]
pub struct ExecutionViewerState {
    pub server_id: String,
    pub execution_id: ExecutionId,
    pub action_id: String,
    pub status: ExecutionStatus,
    pub stream: PayloadStream,
    pub offset: usize,
    pub limit: usize,
    pub total_bytes: usize,
    pub content: String,
    pub next_offset: Option<usize>,
    pub scroll: u16,
    pub loading: bool,
}

#[derive(Debug, Clone)]
pub enum Overlay {
    QuickSwitcher { query: TextEditor, selected: usize },
    ExecutionViewer(ExecutionViewerState),
    Help,
    AddServerWizard(Box<WizardState>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConversationItem {
    Message {
        seq: u64,
        created_at_unix_ms: i64,
        actor_id: ActorId,
        content: String,
    },
    Execution {
        execution_id: ExecutionId,
        agent_id: ActorId,
        action_id: String,
        status: ExecutionStatus,
        summary: String,
        updated_at_unix_ms: i64,
    },
    Divider {
        seq: u64,
        created_at_unix_ms: i64,
        label: String,
    },
}

#[derive(Debug, Clone)]
pub struct RoomState {
    pub room: Room,
    pub last_seen_seq: u64,
    pub history_loaded: bool,
    pub unread: usize,
    pub conversation: Vec<ConversationItem>,
    pub events: Vec<String>,
    pub executions: BTreeMap<ExecutionId, Execution>,
    pub search_query: String,
    pub search_hits: Vec<RoomMessageSearchHit>,
    pub searching: bool,
    pub conv_scroll: u16,
    pub conv_follow: bool,
    pub events_scroll: u16,
    pub events_follow: bool,
    pub inspector_selected_exec: usize,
}

impl RoomState {
    pub fn new(room: Room) -> Self {
        Self {
            room,
            last_seen_seq: 0,
            history_loaded: false,
            unread: 0,
            conversation: Vec::new(),
            events: Vec::new(),
            executions: BTreeMap::new(),
            search_query: String::new(),
            search_hits: Vec::new(),
            searching: false,
            conv_scroll: 0,
            conv_follow: true,
            events_scroll: 0,
            events_follow: true,
            inspector_selected_exec: 0,
        }
    }

    pub fn active_execution_count(&self) -> usize {
        self.executions
            .values()
            .filter(|e| !e.status.is_terminal())
            .count()
    }

    pub fn executions_newest_first(&self) -> Vec<&Execution> {
        let mut items: Vec<&Execution> = self.executions.values().collect();
        items.sort_by(|a, b| {
            (b.created_at_unix_ms, b.id.as_str()).cmp(&(a.created_at_unix_ms, a.id.as_str()))
        });
        items
    }

    pub fn push_notice(&mut self, msg: String) {
        self.events.push(msg.clone());
        trim_vec(&mut self.events, MAX_RAW_EVENTS);
        self.conversation.push(ConversationItem::Divider {
            seq: self.last_seen_seq,
            created_at_unix_ms: 0,
            label: msg,
        });
        trim_vec(&mut self.conversation, MAX_CONVERSATION_ITEMS);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServerConnStatus {
    Connecting,
    Connected,
    Stopped,
    Error(String),
}

#[derive(Debug, Clone)]
pub struct ServerState {
    pub target: ServerTarget,
    pub status: ServerConnStatus,
    pub me: Option<MeResponse>,
    pub actors: BTreeMap<ActorId, ActorRecord>,
    pub rooms: BTreeMap<RoomId, RoomState>,
}

impl ServerState {
    pub fn new(target: ServerTarget) -> Self {
        Self {
            target,
            status: ServerConnStatus::Connecting,
            me: None,
            actors: BTreeMap::new(),
            rooms: BTreeMap::new(),
        }
    }

    pub fn self_actor_id(&self) -> ActorId {
        self.me
            .as_ref()
            .map(|m| m.actor.id.clone())
            .or_else(|| self.target.actor_id.clone())
            .unwrap_or_else(|| ActorId::new("admin"))
    }
}

#[derive(Debug)]
pub struct WorkbenchState {
    pub home: Option<PathBuf>,
    pub servers: BTreeMap<String, ServerState>,
    pub active: Option<RoomKey>,
    pub preferred_initial_room: Option<RoomId>,
    pub last_saved_active: Option<(String, RoomId)>,
    pub focus: FocusPane,
    pub center_tab: CenterTab,
    pub show_sidebar: bool,
    pub show_inspector: bool,
    pub sidebar_cursor: usize,
    pub input: TextEditor,
    pub status_line: String,
    pub overlay: Option<Overlay>,
}

impl WorkbenchState {
    pub fn new(options: WorkbenchOptions) -> Self {
        let mut servers = BTreeMap::new();
        for target in options.initial_servers {
            servers.insert(target.id.clone(), ServerState::new(target));
        }
        let last_saved_active = options
            .home
            .as_deref()
            .and_then(|home| load_client_registry(home).ok())
            .and_then(|reg| reg.last_active)
            .map(|a| (a.server_id, a.room_id));

        Self {
            home: options.home,
            servers,
            active: None,
            preferred_initial_room: options.initial_room,
            last_saved_active,
            focus: FocusPane::Input,
            center_tab: CenterTab::Conversation,
            show_sidebar: true,
            show_inspector: true,
            sidebar_cursor: 0,
            input: TextEditor::new(),
            status_line: "connecting...".to_string(),
            overlay: None,
        }
    }

    pub fn ordered_server_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self.servers.keys().cloned().collect();
        ids.sort_by(|a, b| (a != "local", a).cmp(&(b != "local", b)));
        ids
    }

    pub fn ordered_room_ids(&self, server_id: &str) -> Vec<RoomId> {
        let Some(server) = self.servers.get(server_id) else {
            return Vec::new();
        };
        let mut ids: Vec<RoomId> = server.rooms.keys().cloned().collect();
        ids.sort_by_key(|id| match id.as_str() {
            "lobby" => (0u8, String::new()),
            "system" => (2u8, String::new()),
            other => (1u8, other.to_string()),
        });
        ids
    }

    pub fn sidebar_rows(&self) -> Vec<SidebarRow> {
        let mut rows = Vec::new();
        for server_id in self.ordered_server_ids() {
            rows.push(SidebarRow::Server(server_id.clone()));
            for room_id in self.ordered_room_ids(&server_id) {
                rows.push(SidebarRow::Room(RoomKey::new(server_id.clone(), room_id)));
            }
        }
        rows
    }

    pub fn active_room_state(&self) -> Option<&RoomState> {
        let key = self.active.as_ref()?;
        self.servers
            .get(&key.server_id)
            .and_then(|srv| srv.rooms.get(&key.room_id))
    }

    pub fn active_room_state_mut(&mut self) -> Option<&mut RoomState> {
        let key = self.active.as_ref()?.clone();
        self.servers
            .get_mut(&key.server_id)
            .and_then(|srv| srv.rooms.get_mut(&key.room_id))
    }

    pub fn active_server_state(&self) -> Option<&ServerState> {
        let key = self.active.as_ref()?;
        self.servers.get(&key.server_id)
    }

    pub fn upsert_server(&mut self, target: ServerTarget) {
        if let Some(existing) = self.servers.get_mut(&target.id) {
            existing.target = target;
            existing.status = ServerConnStatus::Connecting;
        } else {
            self.servers
                .insert(target.id.clone(), ServerState::new(target));
        }
    }

    pub fn select_room(&mut self, key: RoomKey) {
        if let Some(room) = self
            .servers
            .get_mut(&key.server_id)
            .and_then(|srv| srv.rooms.get_mut(&key.room_id))
        {
            room.unread = 0;
        }
        let rows = self.sidebar_rows();
        if let Some(pos) = rows
            .iter()
            .position(|row| matches!(row, SidebarRow::Room(rk) if *rk == key))
        {
            self.sidebar_cursor = pos;
        }
        self.active = Some(key);
    }

    pub fn set_server_status(&mut self, server_id: &str, status: ServerConnStatus) {
        if let Some(srv) = self.servers.get_mut(server_id) {
            srv.status = status;
        }
    }

    pub fn sync_server_metadata(
        &mut self,
        server_id: &str,
        me: MeResponse,
        actors: Vec<ActorRecord>,
        rooms: Vec<Room>,
        executions: Vec<Execution>,
    ) {
        let Some(server) = self.servers.get_mut(server_id) else {
            return;
        };
        server.status = ServerConnStatus::Connected;
        server.me = Some(me);
        server.actors = actors
            .into_iter()
            .map(|rec| (rec.actor.id.clone(), rec))
            .collect();

        for room in rooms {
            match server.rooms.get_mut(&room.id) {
                Some(existing) => existing.room = room,
                None => {
                    server.rooms.insert(room.id.clone(), RoomState::new(room));
                }
            }
        }

        for exec in executions {
            if let Some(room_state) = server.rooms.get_mut(&exec.room_id) {
                room_state.executions.insert(exec.id.clone(), exec);
            }
        }

        if self.active.is_none() {
            self.pick_initial_room();
        }
    }

    fn pick_initial_room(&mut self) {
        if let Some(pref_room) = self.preferred_initial_room.as_ref() {
            for sid in self.ordered_server_ids() {
                if let Some(srv) = self.servers.get(&sid)
                    && srv.rooms.contains_key(pref_room)
                {
                    self.select_room(RoomKey::new(sid, pref_room.clone()));
                    return;
                }
            }
        }

        if let Some((saved_sid, saved_rid)) = self.last_saved_active.as_ref()
            && let Some(srv) = self.servers.get(saved_sid)
            && srv.rooms.contains_key(saved_rid)
        {
            self.select_room(RoomKey::new(saved_sid.clone(), saved_rid.clone()));
            return;
        }

        for sid in self.ordered_server_ids() {
            let room_ids = self.ordered_room_ids(&sid);
            if let Some(first) = room_ids.into_iter().next() {
                self.select_room(RoomKey::new(sid, first));
                return;
            }
        }
    }

    pub fn apply_room_event(&mut self, key: &RoomKey, event: RoomEvent, is_initial_history: bool) {
        let is_active_room = self.active.as_ref() == Some(key);
        let Some(server) = self.servers.get_mut(&key.server_id) else {
            return;
        };
        let self_actor = server.self_actor_id();
        let Some(room_state) = server.rooms.get_mut(&key.room_id) else {
            return;
        };

        if event.seq <= room_state.last_seen_seq {
            return;
        }
        room_state.last_seen_seq = event.seq;
        room_state.events.push(format_event_line(&event));
        trim_vec(&mut room_state.events, MAX_RAW_EVENTS);

        match &event.kind {
            RoomEventKind::ParticipantAdded { target_actor_id } => {
                room_state.room.participants.insert(target_actor_id.clone());
            }
            RoomEventKind::ParticipantRemoved { target_actor_id } => {
                room_state.room.participants.remove(target_actor_id);
            }
            RoomEventKind::WorkspaceAttached {
                workspace_id,
                alias,
            } => {
                room_state.room.workspaces.insert(
                    alias.clone(),
                    fathom_protocol::AttachedWorkspace {
                        alias: alias.clone(),
                        workspace_id: workspace_id.clone(),
                        attached_seq: event.seq,
                    },
                );
            }
            RoomEventKind::WorkspaceDetached { alias, .. } => {
                room_state.room.workspaces.remove(alias);
            }
            RoomEventKind::RoomMetadataUpdated { title } => {
                room_state.room.title = title.clone();
            }
            RoomEventKind::MessagePosted { content, .. } => {
                if !is_initial_history && !is_active_room && event.actor_id != self_actor {
                    room_state.unread += 1;
                }
                room_state.conversation.push(ConversationItem::Message {
                    seq: event.seq,
                    created_at_unix_ms: event.created_at_unix_ms,
                    actor_id: event.actor_id.clone(),
                    content: content.clone(),
                });
            }
            RoomEventKind::ExecutionStarted {
                execution_id,
                agent_id,
                action_id,
                ..
            } => {
                upsert_execution_card(
                    &mut room_state.conversation,
                    execution_id,
                    agent_id,
                    action_id,
                    ExecutionStatus::Pending,
                    "starting".to_string(),
                    event.created_at_unix_ms,
                );
                room_state
                    .executions
                    .entry(execution_id.clone())
                    .or_insert_with(|| Execution {
                        id: execution_id.clone(),
                        room_id: key.room_id.clone(),
                        agent_id: agent_id.clone(),
                        initiated_by_actor_id: event.actor_id.clone(),
                        action_id: action_id.clone(),
                        input_json: "{}".to_string(),
                        status: ExecutionStatus::Pending,
                        result_message: "starting".to_string(),
                        result_payload: None,
                        created_at_unix_ms: event.created_at_unix_ms,
                        updated_at_unix_ms: event.created_at_unix_ms,
                    });
            }
            RoomEventKind::ExecutionUpdated {
                execution_id,
                status,
                summary,
            } => {
                let (agent_id, action_id) =
                    lookup_exec_agent_action(room_state, execution_id, &event.actor_id);
                upsert_execution_card(
                    &mut room_state.conversation,
                    execution_id,
                    &agent_id,
                    &action_id,
                    *status,
                    summary.clone(),
                    event.created_at_unix_ms,
                );
                if let Some(exec) = room_state.executions.get_mut(execution_id) {
                    exec.status = *status;
                    exec.result_message = summary.clone();
                    exec.updated_at_unix_ms = event.created_at_unix_ms;
                }
            }
            RoomEventKind::ExecutionFinished {
                execution_id,
                status,
                summary,
            } => {
                let (agent_id, action_id) =
                    lookup_exec_agent_action(room_state, execution_id, &event.actor_id);
                upsert_execution_card(
                    &mut room_state.conversation,
                    execution_id,
                    &agent_id,
                    &action_id,
                    *status,
                    summary.clone(),
                    event.created_at_unix_ms,
                );
                if let Some(exec) = room_state.executions.get_mut(execution_id) {
                    exec.status = *status;
                    exec.result_message = summary.clone();
                    exec.updated_at_unix_ms = event.created_at_unix_ms;
                }
            }
            RoomEventKind::ExecutionCanceled {
                execution_id,
                canceled_by,
            } => {
                let (agent_id, action_id) =
                    lookup_exec_agent_action(room_state, execution_id, &event.actor_id);
                let summary = format!("canceled by `{canceled_by}`");
                upsert_execution_card(
                    &mut room_state.conversation,
                    execution_id,
                    &agent_id,
                    &action_id,
                    ExecutionStatus::Canceled,
                    summary.clone(),
                    event.created_at_unix_ms,
                );
                if let Some(exec) = room_state.executions.get_mut(execution_id) {
                    exec.status = ExecutionStatus::Canceled;
                    exec.result_message = summary;
                    exec.updated_at_unix_ms = event.created_at_unix_ms;
                }
            }
            RoomEventKind::AgentCompacted {
                agent_id,
                compacted_through_seq,
                dropped_entries,
                ..
            } => {
                room_state.conversation.push(ConversationItem::Divider {
                    seq: event.seq,
                    created_at_unix_ms: event.created_at_unix_ms,
                    label: format!(
                        "── {agent_id} compacted history through seq={compacted_through_seq} ({dropped_entries} entries) ──"
                    ),
                });
            }
            RoomEventKind::ConfigRollback {
                rolled_back_gen_id,
                restored_gen_id,
                reason,
                ..
            } => {
                room_state.conversation.push(ConversationItem::Divider {
                    seq: event.seq,
                    created_at_unix_ms: event.created_at_unix_ms,
                    label: format!(
                        "⚠ config rollback {rolled_back_gen_id} -> {restored_gen_id}: {reason}"
                    ),
                });
            }
            RoomEventKind::ScheduleCreated { .. }
            | RoomEventKind::ScheduleUpdated { .. }
            | RoomEventKind::ScheduleDeleted { .. } => {}
        }

        trim_vec(&mut room_state.conversation, MAX_CONVERSATION_ITEMS);
    }

    pub fn update_room_executions(&mut self, server_id: &str, executions: Vec<Execution>) {
        let Some(server) = self.servers.get_mut(server_id) else {
            return;
        };
        for exec in executions {
            if let Some(room_state) = server.rooms.get_mut(&exec.room_id) {
                room_state.executions.insert(exec.id.clone(), exec);
            }
        }
    }

    pub fn quick_switcher_matches(&self, query: &str) -> Vec<(RoomKey, String)> {
        let q = query.trim().to_ascii_lowercase();
        let mut out = Vec::new();
        for server_id in self.ordered_server_ids() {
            let Some(srv) = self.servers.get(&server_id) else {
                continue;
            };
            for room_id in self.ordered_room_ids(&server_id) {
                let Some(rs) = srv.rooms.get(&room_id) else {
                    continue;
                };
                let label = if rs.room.title.is_empty() || rs.room.title == room_id.as_str() {
                    format!("{server_id} / #{room_id}")
                } else {
                    format!("{server_id} / #{room_id} — {}", rs.room.title)
                };
                if q.is_empty() || label.to_ascii_lowercase().contains(&q) {
                    out.push((RoomKey::new(server_id.clone(), room_id), label));
                }
            }
        }
        out
    }
}

fn lookup_exec_agent_action(
    room_state: &RoomState,
    execution_id: &ExecutionId,
    fallback_actor: &ActorId,
) -> (ActorId, String) {
    if let Some(exec) = room_state.executions.get(execution_id) {
        return (exec.agent_id.clone(), exec.action_id.clone());
    }
    for item in room_state.conversation.iter().rev() {
        if let ConversationItem::Execution {
            execution_id: id,
            agent_id,
            action_id,
            ..
        } = item
            && id == execution_id
        {
            return (agent_id.clone(), action_id.clone());
        }
    }
    (fallback_actor.clone(), "action".to_string())
}

fn upsert_execution_card(
    conversation: &mut Vec<ConversationItem>,
    execution_id: &ExecutionId,
    agent_id: &ActorId,
    action_id: &str,
    status: ExecutionStatus,
    summary: String,
    updated_at_unix_ms: i64,
) {
    if let Some(ConversationItem::Execution {
        status: existing_status,
        summary: existing_summary,
        updated_at_unix_ms: existing_ts,
        ..
    }) = conversation.iter_mut().rev().find(|item| {
        matches!(item, ConversationItem::Execution { execution_id: id, .. } if id == execution_id)
    }) {
        *existing_status = status;
        *existing_summary = summary;
        *existing_ts = updated_at_unix_ms;
        return;
    }

    conversation.push(ConversationItem::Execution {
        execution_id: execution_id.clone(),
        agent_id: agent_id.clone(),
        action_id: action_id.to_string(),
        status,
        summary,
        updated_at_unix_ms,
    });
}

fn trim_vec<T>(vec: &mut Vec<T>, max_len: usize) {
    if vec.len() > max_len {
        let drop_count = vec.len() - max_len;
        vec.drain(0..drop_count);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlashCommand {
    Compact(Option<String>),
    Search(String),
    Cancel(Option<String>),
    RoomNew { id: String, title: String },
    ServerAdd,
    ServerStart(Option<String>),
    ServerStop(Option<String>),
    Help,
    Unknown(String),
}

pub fn parse_slash_command(raw: &str) -> Option<SlashCommand> {
    let trimmed = raw.trim();
    if !trimmed.starts_with('/') {
        return None;
    }
    let mut parts = trimmed.splitn(2, char::is_whitespace);
    let cmd = parts.next().unwrap_or("");
    let rest = parts.next().unwrap_or("").trim();

    Some(match cmd {
        "/compact" => {
            let focus = (!rest.is_empty()).then(|| rest.to_string());
            SlashCommand::Compact(focus)
        }
        "/search" => SlashCommand::Search(rest.to_string()),
        "/cancel" => {
            let id = (!rest.is_empty()).then(|| rest.to_string());
            SlashCommand::Cancel(id)
        }
        "/room" => {
            let mut sub = rest.split_whitespace();
            if sub.next() == Some("new")
                && let Some(id) = sub.next()
            {
                let title_parts: Vec<&str> = sub.collect();
                let title = if title_parts.is_empty() {
                    id.to_string()
                } else {
                    title_parts.join(" ")
                };
                return Some(SlashCommand::RoomNew {
                    id: id.to_string(),
                    title,
                });
            }
            SlashCommand::Unknown("usage: /room new <room_id> [title]".to_string())
        }
        "/server" => {
            let mut sub = rest.split_whitespace();
            match sub.next() {
                Some("add") => SlashCommand::ServerAdd,
                Some("start") => SlashCommand::ServerStart(sub.next().map(str::to_string)),
                Some("stop") => SlashCommand::ServerStop(sub.next().map(str::to_string)),
                _ => SlashCommand::Unknown("usage: /server add|start [id]|stop [id]".to_string()),
            }
        }
        "/help" => SlashCommand::Help,
        other => SlashCommand::Unknown(format!("unknown command `{other}` (try /help)")),
    })
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use super::*;
    use fathom_protocol::{Actor, EventId, ExecutionMode};

    fn make_room(id: &str) -> Room {
        Room {
            id: RoomId::new(id),
            title: id.to_string(),
            created_at_unix_ms: 1,
            participants: BTreeSet::new(),
            workspaces: BTreeMap::new(),
            last_seq: 0,
        }
    }

    fn make_me(actor: &str) -> MeResponse {
        MeResponse {
            actor: Actor {
                id: ActorId::new(actor),
                display_name: actor.to_string(),
                profile: String::new(),
                debounce_ms: 0,
                disabled: false,
                created_at_unix_ms: 1,
            },
            managed_agent: None,
            active_gen_id: 1,
        }
    }

    #[test]
    fn dedups_seq_tracks_unread_across_rooms_and_updates_executions_in_place() {
        let mut state = WorkbenchState::new(WorkbenchOptions {
            home: None,
            initial_servers: vec![
                ServerTarget {
                    id: "local".to_string(),
                    server_url: "http://127.0.0.1:7700".to_string(),
                    token: "t1".to_string(),
                    actor_id: None,
                    origin: crate::registry::ServerOrigin::Remote,
                },
                ServerTarget {
                    id: "prod".to_string(),
                    server_url: "https://fathom.example.com".to_string(),
                    token: "t2".to_string(),
                    actor_id: None,
                    origin: crate::registry::ServerOrigin::Remote,
                },
            ],
            initial_room: None,
        });

        state.sync_server_metadata(
            "local",
            make_me("admin"),
            Vec::new(),
            vec![make_room("lobby"), make_room("dev")],
            Vec::new(),
        );
        state.sync_server_metadata(
            "prod",
            make_me("alice"),
            Vec::new(),
            vec![make_room("ops")],
            Vec::new(),
        );

        let local_lobby = RoomKey::new("local", RoomId::new("lobby"));
        let prod_ops = RoomKey::new("prod", RoomId::new("ops"));
        assert_eq!(state.active, Some(local_lobby.clone()));

        // Live message in inactive room increments unread; duplicate seq is ignored.
        let ev1 = RoomEvent {
            room_id: RoomId::new("ops"),
            seq: 1,
            event_id: EventId::new("ev1"),
            actor_id: ActorId::new("fathom"),
            created_at_unix_ms: 100,
            kind: RoomEventKind::MessagePosted {
                message_id: "m1".into(),
                content: "alert".to_string(),
                in_reply_to: None,
            },
        };
        state.apply_room_event(&prod_ops, ev1.clone(), false);
        state.apply_room_event(&prod_ops, ev1, false);
        assert_eq!(state.servers["prod"].rooms[&RoomId::new("ops")].unread, 1);

        // Switching to prod/ops clears unread.
        state.select_room(prod_ops.clone());
        assert_eq!(state.servers["prod"].rooms[&RoomId::new("ops")].unread, 0);

        // ExecutionStarted -> Updated -> Finished mutates a single ConversationItem::Execution.
        let exec_id = ExecutionId::new("exec_1");
        state.apply_room_event(
            &local_lobby,
            RoomEvent {
                room_id: RoomId::new("lobby"),
                seq: 1,
                event_id: EventId::new("e1"),
                actor_id: ActorId::new("fathom"),
                created_at_unix_ms: 10,
                kind: RoomEventKind::ExecutionStarted {
                    execution_id: exec_id.clone(),
                    agent_id: ActorId::new("fathom"),
                    action_id: "shell__run".to_string(),
                    mode: ExecutionMode::Await,
                },
            },
            false,
        );
        state.apply_room_event(
            &local_lobby,
            RoomEvent {
                room_id: RoomId::new("lobby"),
                seq: 2,
                event_id: EventId::new("e2"),
                actor_id: ActorId::new("fathom"),
                created_at_unix_ms: 20,
                kind: RoomEventKind::ExecutionFinished {
                    execution_id: exec_id.clone(),
                    status: ExecutionStatus::Succeeded,
                    summary: "ok".to_string(),
                },
            },
            false,
        );
        let conv = &state.servers["local"].rooms[&RoomId::new("lobby")].conversation;
        assert_eq!(conv.len(), 1);
        assert_eq!(
            conv[0],
            ConversationItem::Execution {
                execution_id: exec_id,
                agent_id: ActorId::new("fathom"),
                action_id: "shell__run".to_string(),
                status: ExecutionStatus::Succeeded,
                summary: "ok".to_string(),
                updated_at_unix_ms: 20,
            }
        );
    }

    #[test]
    fn parses_slash_commands() {
        assert_eq!(
            parse_slash_command("/compact focus topic"),
            Some(SlashCommand::Compact(Some("focus topic".to_string())))
        );
        assert_eq!(
            parse_slash_command("/search 한글 키워드"),
            Some(SlashCommand::Search("한글 키워드".to_string()))
        );
        assert_eq!(
            parse_slash_command("/room new backend Backend Team"),
            Some(SlashCommand::RoomNew {
                id: "backend".to_string(),
                title: "Backend Team".to_string()
            })
        );
        assert_eq!(
            parse_slash_command("/server stop work"),
            Some(SlashCommand::ServerStop(Some("work".to_string())))
        );
        assert_eq!(parse_slash_command("hello team"), None);
    }
}
