use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};

use arc_swap::ArcSwap;
use fathom_protocol::{
    Actor, ActorId, ActorRecord, ActorTokenMetadata, AgentActivity, AgentActivityPhase,
    AppendMemoryInboxRequest, ApplyConfigRequest, ArchiveMemoryInboxRequest,
    ArchiveMemoryInboxResponse, CancelExecutionResponse, CommitConfigGenerationRequest,
    CommitConfigGenerationResponse, CompactRoomRequest, CompactRoomResponse, CompactionTrigger,
    ConfigGeneration, ConfigGenerationStatus, ConfigPayload, CreateActorRequest,
    CreateMemoryStoreRequest, CreateProjectRequest, CreateRoomRequest, CreateScheduleRequest,
    CreateWorkspaceRequest, DeleteManagedAgentRequest, Execution, ExecutionId, ExecutionMode,
    ExecutionPayloadSlice, ExecutionStatus, IssueTokenRequest, IssueTokenResponse,
    ListActorsResponse, ListConfigGenerationsResponse, ListModelCatalogResponse, MeResponse,
    MemoryArchiveHit, MemoryCuratedEntry, MemoryId, MemoryInboxItem, MemoryStore,
    ProbeModelRequest, ProbeModelResponse, Project, ProjectId, RollbackConfigRequest, Room,
    RoomEvent, RoomEventKind, RoomId, RoomMessageSearchHit, RoomStreamFrame,
    SYSTEM_FRICTION_MEMORY_ID, Schedule, ScheduleId, ScheduleRun, ScheduleRunOutcome,
    SyncProviderCatalogResponse, TokenId, UpdateActorRequest, UpdateMemoryStoreRequest,
    UpdateScheduleRequest, UpsertManagedAgentRequest, UpsertMemoryCuratedRequest, Workspace,
    WorkspaceId,
};
use serde_json::json;
use tokio::sync::{Notify, broadcast, mpsc, oneshot};

use crate::agent::catalog::{resolve_default_models_dev_url, sync_provider_catalog};
use crate::agent::model::ModelClient;
use crate::config::{
    ConfigSnapshot, DEFAULT_ADMIN_ACTOR_ID, compile_snapshot, requires_restart,
    validate_config_payload,
};
use crate::error::AppError;
use crate::policy::PolicyEvaluator;
use crate::scheduler::{ClaimedSchedule, ScheduledTurnOutcome};
use crate::store::Store;
use crate::store::bootstrap::bootstrap_and_prepare_boot;
use crate::store::catalog as store_catalog;
use crate::store::checkpoints::{self as store_checkpoints, PromptCheckpoint};
use crate::store::config as store_config;
use crate::store::executions as store_executions;
use crate::store::memory as store_memory;
use crate::store::rooms as store_rooms;
use crate::store::schedules as store_schedules;
use crate::store::tokens as store_tokens;
use crate::store::workspaces as store_workspaces;
use crate::util::now_unix_ms;

const ROOM_BROADCAST_CAPACITY: usize = 256;

#[derive(Debug)]
pub enum RuntimeSignal {
    RoomEventsCommitted {
        room_id: RoomId,
        events: Vec<RoomEvent>,
    },
    CompactRoom {
        room_id: RoomId,
        actor_ids: Vec<ActorId>,
        focus: Option<String>,
    },
    ExecutionCanceled {
        room_id: RoomId,
        execution_id: ExecutionId,
        canceled_by: ActorId,
    },
    ConfigSwapped {
        gen_id: u64,
    },
    ScheduleTriggered {
        schedule: Schedule,
        fired_at_ms: i64,
        reply_tx: oneshot::Sender<ScheduledTurnOutcome>,
    },
}

#[derive(Clone)]
pub struct ControlPlane {
    store: Store,
    snapshot: Arc<ArcSwap<ConfigSnapshot>>,
    config_commit_lock: Arc<Mutex<()>>,
    room_channels: Arc<RwLock<BTreeMap<RoomId, broadcast::Sender<RoomStreamFrame>>>>,
    room_activities: Arc<Mutex<BTreeMap<RoomId, BTreeMap<ActorId, AgentActivity>>>>,
    room_membership_rev: Arc<AtomicU64>,
    runtime_tx: Arc<OnceLock<mpsc::UnboundedSender<RuntimeSignal>>>,
    scheduler_notify: Arc<Notify>,
    model_client: ModelClient,
    models_dev_url: Option<String>,
}

impl ControlPlane {
    pub fn open(
        db_path: &Path,
        default_listen_addr: &str,
    ) -> Result<(Self, Option<String>), AppError> {
        let model_client = ModelClient::new().map_err(AppError::Internal)?;
        let store = Store::open(db_path)?;
        let outcome =
            store.with_conn(|conn| bootstrap_and_prepare_boot(conn, default_listen_addr))?;
        let snapshot = compile_snapshot(None, &outcome.active_generation, outcome.memory_revs);

        Ok((
            Self {
                store,
                snapshot: Arc::new(ArcSwap::from_pointee(snapshot)),
                config_commit_lock: Arc::new(Mutex::new(())),
                room_channels: Arc::new(RwLock::new(BTreeMap::new())),
                room_activities: Arc::new(Mutex::new(BTreeMap::new())),
                room_membership_rev: Arc::new(AtomicU64::new(1)),
                runtime_tx: Arc::new(OnceLock::new()),
                scheduler_notify: Arc::new(Notify::new()),
                model_client,
                models_dev_url: resolve_default_models_dev_url(),
            },
            outcome.bootstrap_admin_token,
        ))
    }

    pub fn model_client(&self) -> &ModelClient {
        &self.model_client
    }

    pub fn with_models_dev_url(mut self, url: Option<String>) -> Self {
        self.models_dev_url = url;
        self
    }

    pub fn attach_runtime_sender(&self, tx: mpsc::UnboundedSender<RuntimeSignal>) {
        let _ = self.runtime_tx.set(tx);
    }

    pub fn room_membership_rev(&self) -> u64 {
        self.room_membership_rev.load(Ordering::Acquire)
    }

    pub fn list_other_joined_rooms(
        &self,
        actor_id: &ActorId,
        current_room_id: &RoomId,
    ) -> Result<BTreeMap<RoomId, String>, AppError> {
        let mut rooms = self
            .store
            .with_conn(|conn| store_rooms::list_actor_rooms(conn, actor_id))?;
        rooms.remove(current_room_id);
        Ok(rooms)
    }

    pub fn scheduler_notify(&self) -> Arc<Notify> {
        self.scheduler_notify.clone()
    }

    fn notify_scheduler(&self) {
        self.scheduler_notify.notify_one();
    }

    fn notify_runtime(&self, signal: RuntimeSignal) {
        if let Some(tx) = self.runtime_tx.get() {
            let _ = tx.send(signal);
        }
    }

    pub fn snapshot(&self) -> Arc<ConfigSnapshot> {
        self.snapshot.load_full()
    }

    pub fn store(&self) -> &Store {
        &self.store
    }

    pub fn promote_active_if_pending(&self) -> Result<(), AppError> {
        let _guard = self
            .config_commit_lock
            .lock()
            .map_err(|_| AppError::Internal("config commit lock poisoned".to_string()))?;
        let current = self.snapshot();
        if current.status != ConfigGenerationStatus::PendingVerify {
            return Ok(());
        }
        let (promoted, memory_revs) = self.store.with_conn(|conn| {
            let promoted = store_config::promote_generation_known_good(conn, current.gen_id)?;
            let tx = conn.transaction()?;
            let revs = store_memory::list_memory_revs_tx(&tx)?;
            Ok((promoted, revs))
        })?;
        let next_gen_id = promoted.gen_id;
        let next_snapshot = compile_snapshot(Some(&current), &promoted, memory_revs);
        self.snapshot.store(Arc::new(next_snapshot));
        self.notify_runtime(RuntimeSignal::ConfigSwapped {
            gen_id: next_gen_id,
        });
        Ok(())
    }

    pub fn authenticate_token(&self, plaintext: &str) -> Result<ActorId, AppError> {
        let actor_id = self
            .store
            .with_conn(|conn| store_tokens::authenticate_token(conn, plaintext))?
            .ok_or_else(|| AppError::Unauthorized("invalid or revoked bearer token".to_string()))?;

        let snapshot = self.snapshot();
        let actor = snapshot.payload.actors.get(&actor_id).ok_or_else(|| {
            AppError::Unauthorized(format!(
                "actor `{actor_id}` does not exist in active config"
            ))
        })?;
        if actor.disabled {
            return Err(AppError::Unauthorized(format!(
                "actor `{actor_id}` is disabled"
            )));
        }
        Ok(actor_id)
    }

    fn authorize(
        &self,
        actor_id: &ActorId,
        action: &str,
        resource: Option<&str>,
    ) -> Result<Arc<ConfigSnapshot>, AppError> {
        let snapshot = self.snapshot();
        PolicyEvaluator::authorize(&snapshot, actor_id, action, resource)?;
        Ok(snapshot)
    }

    pub fn whoami(&self, caller: &ActorId) -> Result<MeResponse, AppError> {
        let snapshot = self.snapshot();
        let actor = snapshot
            .payload
            .actors
            .get(caller)
            .cloned()
            .ok_or_else(|| AppError::NotFound(format!("actor `{caller}` does not exist")))?;
        let managed_agent = snapshot.payload.managed_agents.get(caller).cloned();
        Ok(MeResponse {
            actor,
            managed_agent,
            active_gen_id: snapshot.gen_id,
        })
    }

    pub fn list_actors(&self, caller: &ActorId) -> Result<ListActorsResponse, AppError> {
        let snapshot = self.authorize(caller, "actors.list", None)?;
        let actors = snapshot
            .payload
            .actors
            .values()
            .map(|actor| ActorRecord {
                managed_agent: snapshot.payload.managed_agents.get(&actor.id).cloned(),
                actor: actor.clone(),
            })
            .collect();
        Ok(ListActorsResponse {
            gen_id: snapshot.gen_id,
            actors,
        })
    }

    pub fn create_actor(
        &self,
        caller: &ActorId,
        req: CreateActorRequest,
    ) -> Result<(ActorRecord, ConfigGeneration), AppError> {
        let _snapshot = self.authorize(caller, "actors.create", Some(req.id.as_str()))?;
        if req.id.as_str().trim().is_empty() {
            return Err(AppError::BadRequest(
                "actor id must not be empty".to_string(),
            ));
        }
        let reason = if req.reason.trim().is_empty() {
            format!("create actor `{}`", req.id)
        } else {
            req.reason.trim().to_string()
        };

        let actor = Actor {
            id: req.id.clone(),
            display_name: req.display_name,
            profile: req.profile,
            debounce_ms: req.debounce_ms,
            disabled: req.disabled,
            created_at_unix_ms: now_unix_ms(),
        };
        let managed_agent = req
            .managed_agent
            .map(|input| fathom_protocol::ManagedAgent {
                actor_id: req.id.clone(),
                soul: input.soul,
                model_profile_id: input.model_profile_id,
                capability_domains: input.capability_domains,
            });

        let (generation, _) =
            self.mutate_config(caller, req.parent_gen_id, &reason, |payload| {
                if payload.actors.contains_key(&actor.id) {
                    return Err(AppError::conflict(format!(
                        "actor `{}` already exists",
                        actor.id
                    )));
                }
                payload.actors.insert(actor.id.clone(), actor.clone());
                if let Some(agent) = &managed_agent {
                    payload
                        .managed_agents
                        .insert(actor.id.clone(), agent.clone());
                }
                Ok(())
            })?;

        Ok((
            ActorRecord {
                actor,
                managed_agent,
            },
            generation,
        ))
    }

    pub fn update_actor(
        &self,
        caller: &ActorId,
        target_id: &ActorId,
        req: UpdateActorRequest,
    ) -> Result<(ActorRecord, ConfigGeneration), AppError> {
        let _snapshot = self.authorize(caller, "actors.update", Some(target_id.as_str()))?;
        let reason = if req.reason.trim().is_empty() {
            format!("update actor `{target_id}`")
        } else {
            req.reason.trim().to_string()
        };

        let (generation, _) =
            self.mutate_config(caller, req.parent_gen_id, &reason, |payload| {
                let actor = payload
                    .actors
                    .get_mut(target_id)
                    .ok_or_else(|| AppError::NotFound(format!("actor `{target_id}` not found")))?;
                if let Some(display_name) = &req.display_name {
                    actor.display_name = display_name.clone();
                }
                if let Some(profile) = &req.profile {
                    actor.profile = profile.clone();
                }
                if let Some(debounce_ms) = req.debounce_ms {
                    actor.debounce_ms = debounce_ms;
                }
                if let Some(disabled) = req.disabled {
                    actor.disabled = disabled;
                }
                Ok(())
            })?;

        let actor = generation
            .payload
            .actors
            .get(target_id)
            .cloned()
            .ok_or_else(|| AppError::Internal("updated actor missing".to_string()))?;
        let managed_agent = generation.payload.managed_agents.get(target_id).cloned();
        Ok((
            ActorRecord {
                actor,
                managed_agent,
            },
            generation,
        ))
    }

    pub fn upsert_managed_agent(
        &self,
        caller: &ActorId,
        target_id: &ActorId,
        req: UpsertManagedAgentRequest,
    ) -> Result<(ActorRecord, ConfigGeneration), AppError> {
        let _snapshot =
            self.authorize(caller, "managed_agents.upsert", Some(target_id.as_str()))?;
        let reason = if req.reason.trim().is_empty() {
            format!("upsert managed agent `{target_id}`")
        } else {
            req.reason.trim().to_string()
        };

        let agent = fathom_protocol::ManagedAgent {
            actor_id: target_id.clone(),
            soul: req.soul,
            model_profile_id: req.model_profile_id,
            capability_domains: req.capability_domains,
        };

        let (generation, _) =
            self.mutate_config(caller, req.parent_gen_id, &reason, |payload| {
                if !payload.actors.contains_key(target_id) {
                    return Err(AppError::NotFound(format!("actor `{target_id}` not found")));
                }
                payload
                    .managed_agents
                    .insert(target_id.clone(), agent.clone());
                Ok(())
            })?;

        let actor = generation
            .payload
            .actors
            .get(target_id)
            .cloned()
            .ok_or_else(|| AppError::Internal("actor missing".to_string()))?;
        Ok((
            ActorRecord {
                actor,
                managed_agent: Some(agent),
            },
            generation,
        ))
    }

    pub fn delete_managed_agent(
        &self,
        caller: &ActorId,
        target_id: &ActorId,
        req: DeleteManagedAgentRequest,
    ) -> Result<(ActorRecord, ConfigGeneration), AppError> {
        let _snapshot =
            self.authorize(caller, "managed_agents.delete", Some(target_id.as_str()))?;
        let reason = if req.reason.trim().is_empty() {
            format!("detach managed agent `{target_id}`")
        } else {
            req.reason.trim().to_string()
        };

        let (generation, _) =
            self.mutate_config(caller, req.parent_gen_id, &reason, |payload| {
                if !payload.actors.contains_key(target_id) {
                    return Err(AppError::NotFound(format!("actor `{target_id}` not found")));
                }
                if payload.managed_agents.remove(target_id).is_none() {
                    return Err(AppError::NotFound(format!(
                        "managed agent `{target_id}` is not attached"
                    )));
                }
                Ok(())
            })?;

        let actor = generation
            .payload
            .actors
            .get(target_id)
            .cloned()
            .ok_or_else(|| AppError::Internal("actor missing".to_string()))?;
        Ok((
            ActorRecord {
                actor,
                managed_agent: None,
            },
            generation,
        ))
    }

    pub fn issue_token(
        &self,
        caller: &ActorId,
        req: IssueTokenRequest,
    ) -> Result<IssueTokenResponse, AppError> {
        let snapshot = self.authorize(caller, "tokens.issue", Some(req.actor_id.as_str()))?;
        if !snapshot.payload.actors.contains_key(&req.actor_id) {
            return Err(AppError::NotFound(format!(
                "actor `{}` not found",
                req.actor_id
            )));
        }
        self.store
            .with_conn(|conn| store_tokens::issue_token(conn, &req.actor_id, &req.label))
    }

    pub fn list_tokens(
        &self,
        caller: &ActorId,
        actor_id: Option<&ActorId>,
    ) -> Result<Vec<ActorTokenMetadata>, AppError> {
        self.authorize(caller, "tokens.list", actor_id.map(ActorId::as_str))?;
        self.store
            .with_conn(|conn| store_tokens::list_tokens(conn, actor_id))
    }

    pub fn revoke_token(&self, caller: &ActorId, token_id: &TokenId) -> Result<(), AppError> {
        self.authorize(caller, "tokens.revoke", Some(token_id.as_str()))?;
        let revoked = self
            .store
            .with_conn(|conn| store_tokens::revoke_token(conn, token_id))?;
        if !revoked {
            return Err(AppError::NotFound(format!(
                "active token `{token_id}` not found"
            )));
        }
        Ok(())
    }

    pub fn create_project(
        &self,
        caller: &ActorId,
        req: CreateProjectRequest,
    ) -> Result<Project, AppError> {
        self.authorize(caller, "projects.create", None)?;
        self.store.with_conn(|conn| {
            store_workspaces::create_project(
                conn,
                req.id,
                &req.name,
                &req.source_uri,
                &req.setup_metadata_json,
            )
        })
    }

    pub fn list_projects(&self, caller: &ActorId) -> Result<Vec<Project>, AppError> {
        self.authorize(caller, "projects.list", None)?;
        self.store
            .with_conn(|conn| store_workspaces::list_projects(conn))
    }

    pub fn delete_project(&self, caller: &ActorId, id: &ProjectId) -> Result<(), AppError> {
        self.authorize(caller, "projects.delete", Some(id.as_str()))?;
        self.store
            .with_conn(|conn| store_workspaces::delete_project(conn, id))
    }

    pub fn create_workspace(
        &self,
        caller: &ActorId,
        req: CreateWorkspaceRequest,
    ) -> Result<Workspace, AppError> {
        self.authorize(caller, "workspaces.create", None)?;
        self.store.with_conn(|conn| {
            store_workspaces::create_workspace(
                conn,
                req.id,
                req.project_id,
                &req.name,
                &req.root_path,
            )
        })
    }

    pub fn list_workspaces(&self, caller: &ActorId) -> Result<Vec<Workspace>, AppError> {
        self.authorize(caller, "workspaces.list", None)?;
        self.store
            .with_conn(|conn| store_workspaces::list_workspaces(conn))
    }

    pub fn get_workspace(&self, caller: &ActorId, id: &WorkspaceId) -> Result<Workspace, AppError> {
        self.authorize(caller, "workspaces.read", Some(id.as_str()))?;
        self.store
            .with_conn(|conn| store_workspaces::get_workspace(conn, id))
    }

    pub fn delete_workspace(&self, caller: &ActorId, id: &WorkspaceId) -> Result<(), AppError> {
        self.authorize(caller, "workspaces.delete", Some(id.as_str()))?;
        self.store
            .with_conn(|conn| store_workspaces::delete_workspace(conn, id))
    }

    pub fn create_room(&self, caller: &ActorId, req: CreateRoomRequest) -> Result<Room, AppError> {
        self.authorize(caller, "rooms.create", None)?;
        self.store.with_conn(|conn| {
            store_rooms::create_room(conn, req.id, &req.title, req.max_concurrent_turns)
        })
    }

    pub fn list_rooms(&self, caller: &ActorId) -> Result<Vec<Room>, AppError> {
        self.authorize(caller, "rooms.list", None)?;
        self.store.with_conn(|conn| store_rooms::list_rooms(conn))
    }

    pub fn get_room(&self, caller: &ActorId, room_id: &RoomId) -> Result<Room, AppError> {
        self.authorize(caller, "rooms.read", Some(room_id.as_str()))?;
        self.store
            .with_conn(|conn| store_rooms::get_room(conn, room_id))
    }

    pub fn list_room_events(
        &self,
        caller: &ActorId,
        room_id: &RoomId,
        after_seq: u64,
        limit: usize,
    ) -> Result<Vec<RoomEvent>, AppError> {
        self.authorize(caller, "rooms.events.list", Some(room_id.as_str()))?;
        self.store
            .with_conn(|conn| store_rooms::list_room_events(conn, room_id, after_seq, limit))
    }

    pub fn list_room_events_range(
        &self,
        caller: &ActorId,
        room_id: &RoomId,
        from_seq: u64,
        to_seq: Option<u64>,
        limit: usize,
    ) -> Result<Vec<RoomEvent>, AppError> {
        self.authorize(caller, "rooms.events.list", Some(room_id.as_str()))?;
        self.store.with_conn(|conn| {
            store_rooms::list_room_events_range(conn, room_id, from_seq, to_seq, limit)
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn search_room_messages(
        &self,
        caller: &ActorId,
        room_id: &RoomId,
        query: &str,
        actor_id: Option<&ActorId>,
        after_seq: Option<u64>,
        before_seq: Option<u64>,
        limit: usize,
    ) -> Result<Vec<RoomMessageSearchHit>, AppError> {
        self.authorize(caller, "rooms.events.list", Some(room_id.as_str()))?;
        self.store.with_conn(|conn| {
            store_rooms::search_room_messages(
                conn, room_id, query, actor_id, after_seq, before_seq, limit,
            )
        })
    }

    pub async fn append_room_events(
        &self,
        caller: &ActorId,
        room_id: &RoomId,
        kinds: Vec<RoomEventKind>,
    ) -> Result<Vec<RoomEvent>, AppError> {
        let snapshot = self.authorize(caller, "rooms.events.append", Some(room_id.as_str()))?;
        for kind in &kinds {
            if let RoomEventKind::ParticipantAdded { target_actor_id } = kind
                && !snapshot.payload.actors.contains_key(target_actor_id)
            {
                return Err(AppError::NotFound(format!(
                    "target actor `{target_actor_id}` does not exist"
                )));
            }
        }

        let events = self
            .store
            .with_conn(|conn| store_rooms::append_room_events(conn, room_id, caller, kinds))?;
        if events.iter().any(|ev| {
            matches!(
                ev.kind,
                RoomEventKind::ParticipantAdded { .. }
                    | RoomEventKind::ParticipantRemoved { .. }
                    | RoomEventKind::RoomMetadataUpdated { .. }
            )
        }) {
            self.room_membership_rev.fetch_add(1, Ordering::Release);
        }
        self.broadcast_room_events(room_id, &events).await;
        Ok(events)
    }

    pub async fn subscribe_room(
        &self,
        caller: &ActorId,
        room_id: &RoomId,
    ) -> Result<(Vec<RoomStreamFrame>, broadcast::Receiver<RoomStreamFrame>), AppError> {
        self.authorize(caller, "rooms.stream", Some(room_id.as_str()))?;
        let _ = self
            .store
            .with_conn(|conn| store_rooms::get_room(conn, room_id))?;
        let tx = self.ensure_room_channel(room_id);
        let rx = tx.subscribe();
        let initial_frames = {
            let guard = self
                .room_activities
                .lock()
                .map_err(|_| AppError::Internal("room activities lock poisoned".to_string()))?;
            guard
                .get(room_id)
                .map(|actors| {
                    actors
                        .values()
                        .cloned()
                        .map(|activity| RoomStreamFrame::Activity { activity })
                        .collect()
                })
                .unwrap_or_default()
        };
        Ok((initial_frames, rx))
    }

    pub fn set_agent_activity(
        &self,
        room_id: &RoomId,
        actor_id: &ActorId,
        phase: AgentActivityPhase,
        detail: Option<String>,
    ) {
        let Ok(mut guard) = self.room_activities.lock() else {
            return;
        };
        let frame = if phase == AgentActivityPhase::Idle {
            let existed = match guard.get_mut(room_id) {
                Some(actors) => {
                    let removed = actors.remove(actor_id).is_some();
                    if actors.is_empty() {
                        guard.remove(room_id);
                    }
                    removed
                }
                None => false,
            };
            if !existed {
                return;
            }
            RoomStreamFrame::Activity {
                activity: AgentActivity {
                    room_id: room_id.clone(),
                    actor_id: actor_id.clone(),
                    phase: AgentActivityPhase::Idle,
                    detail: None,
                    started_at_unix_ms: now_unix_ms(),
                },
            }
        } else {
            let actors = guard.entry(room_id.clone()).or_default();
            let started_at_unix_ms = match actors.get(actor_id) {
                Some(existing) if existing.phase == phase && existing.detail == detail => {
                    return;
                }
                Some(existing) => existing.started_at_unix_ms,
                None => now_unix_ms(),
            };
            let activity = AgentActivity {
                room_id: room_id.clone(),
                actor_id: actor_id.clone(),
                phase,
                detail,
                started_at_unix_ms,
            };
            actors.insert(actor_id.clone(), activity.clone());
            RoomStreamFrame::Activity { activity }
        };

        if let Ok(ch_guard) = self.room_channels.read()
            && let Some(tx) = ch_guard.get(room_id)
        {
            let _ = tx.send(frame);
        }
    }

    pub fn compact_room(
        &self,
        caller: &ActorId,
        room_id: &RoomId,
        req: CompactRoomRequest,
    ) -> Result<CompactRoomResponse, AppError> {
        let snapshot = self.authorize(caller, "rooms.compact", Some(room_id.as_str()))?;
        let room = self.get_room_internal(room_id)?;

        let targeted_actors: Vec<ActorId> = if req.actor_ids.is_empty() {
            room.participants
                .iter()
                .filter(|id| {
                    snapshot.payload.managed_agents.contains_key(*id)
                        && snapshot
                            .payload
                            .actors
                            .get(*id)
                            .is_some_and(|actor| !actor.disabled)
                })
                .cloned()
                .collect()
        } else {
            let requested: BTreeSet<ActorId> = req.actor_ids.into_iter().collect();
            let mut valid = Vec::with_capacity(requested.len());
            for id in requested {
                if !room.participants.contains(&id) {
                    return Err(AppError::BadRequest(format!(
                        "actor `{id}` is not a participant of room `{room_id}`"
                    )));
                }
                let is_enabled_managed = snapshot.payload.managed_agents.contains_key(&id)
                    && snapshot
                        .payload
                        .actors
                        .get(&id)
                        .is_some_and(|actor| !actor.disabled);
                if !is_enabled_managed {
                    return Err(AppError::BadRequest(format!(
                        "actor `{id}` is not an enabled managed agent"
                    )));
                }
                valid.push(id);
            }
            valid
        };

        let focus = req
            .focus
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        if !targeted_actors.is_empty() {
            self.notify_runtime(RuntimeSignal::CompactRoom {
                room_id: room_id.clone(),
                actor_ids: targeted_actors.clone(),
                focus,
            });
        }

        Ok(CompactRoomResponse {
            room_id: room_id.clone(),
            targeted_actors,
        })
    }

    pub fn list_config_generations(
        &self,
        caller: &ActorId,
    ) -> Result<ListConfigGenerationsResponse, AppError> {
        let snapshot = self.authorize(caller, "config.list", None)?;
        let generations = self
            .store
            .with_conn(|conn| store_config::list_generations(conn))?;
        Ok(ListConfigGenerationsResponse {
            active_gen_id: snapshot.gen_id,
            generations,
        })
    }

    pub fn get_config_generation(
        &self,
        caller: &ActorId,
        gen_id: u64,
    ) -> Result<ConfigGeneration, AppError> {
        self.authorize(caller, "config.get", None)?;
        self.store
            .with_conn(|conn| store_config::get_generation(conn, gen_id))
    }

    pub fn export_active_config(&self, caller: &ActorId) -> Result<ConfigGeneration, AppError> {
        let snapshot = self.authorize(caller, "config.export", None)?;
        self.store
            .with_conn(|conn| store_config::get_generation(conn, snapshot.gen_id))
    }

    pub fn commit_config_generation(
        &self,
        caller: &ActorId,
        req: CommitConfigGenerationRequest,
    ) -> Result<CommitConfigGenerationResponse, AppError> {
        self.authorize(caller, "config.commit", None)?;
        let (generation, restart_needed) =
            self.commit_payload(caller, req.parent_gen_id, &req.reason, req.payload)?;
        Ok(CommitConfigGenerationResponse {
            generation,
            requires_restart: restart_needed,
        })
    }

    pub fn apply_config(
        &self,
        caller: &ActorId,
        req: ApplyConfigRequest,
    ) -> Result<CommitConfigGenerationResponse, AppError> {
        self.authorize(caller, "config.apply", None)?;
        let (generation, restart_needed) =
            self.commit_payload(caller, req.parent_gen_id, &req.reason, req.payload)?;
        Ok(CommitConfigGenerationResponse {
            generation,
            requires_restart: restart_needed,
        })
    }

    pub fn list_model_catalog(
        &self,
        caller: &ActorId,
    ) -> Result<ListModelCatalogResponse, AppError> {
        let snapshot = self.authorize(caller, "models.catalog.list", None)?;
        let mut providers = self
            .store
            .with_conn(|conn| store_catalog::load_provider_catalogs(conn))?;
        providers.retain(|id, _| snapshot.payload.global.model_providers.contains_key(id));
        Ok(ListModelCatalogResponse { providers })
    }

    pub async fn sync_provider_catalog(
        &self,
        caller: &ActorId,
        provider_id: &str,
        force_refresh: bool,
    ) -> Result<SyncProviderCatalogResponse, AppError> {
        let trimmed = provider_id.trim();
        let snapshot = self.authorize(caller, "models.catalog.sync", Some(trimmed))?;
        let provider = snapshot
            .payload
            .global
            .model_providers
            .get(trimmed)
            .cloned()
            .ok_or_else(|| {
                AppError::NotFound(format!(
                    "model provider `{trimmed}` does not exist in active config"
                ))
            })?;
        let catalog = sync_provider_catalog(
            &self.store,
            &self.model_client,
            self.models_dev_url.as_deref(),
            &provider,
            force_refresh,
        )
        .await?;
        Ok(SyncProviderCatalogResponse { catalog })
    }

    pub async fn probe_model(
        &self,
        caller: &ActorId,
        req: ProbeModelRequest,
    ) -> Result<ProbeModelResponse, AppError> {
        self.authorize(caller, "models.probe", None)?;
        self.model_client.probe(&req).await
    }

    pub async fn rollback_config(
        &self,
        caller: &ActorId,
        req: RollbackConfigRequest,
    ) -> Result<CommitConfigGenerationResponse, AppError> {
        self.authorize(caller, "config.rollback", None)?;
        let (generation, restart_needed) = {
            let _guard = self
                .config_commit_lock
                .lock()
                .map_err(|_| AppError::Internal("config commit lock poisoned".to_string()))?;
            let previous = self.snapshot();
            let (created, memory_revs) = self.store.with_conn(|conn| {
                let created = store_config::rollback_to_generation(
                    conn,
                    req.parent_gen_id,
                    req.target_gen_id,
                    caller,
                    &req.reason,
                )?;
                let tx = conn.transaction()?;
                let revs = store_memory::list_memory_revs_tx(&tx)?;
                Ok((created, revs))
            })?;
            let restart_needed = requires_restart(&previous.payload.boot, &created.payload.boot);
            if !restart_needed {
                let next_snapshot = compile_snapshot(Some(&previous), &created, memory_revs);
                self.snapshot.store(Arc::new(next_snapshot));
                self.notify_runtime(RuntimeSignal::ConfigSwapped {
                    gen_id: created.gen_id,
                });
            }
            (created, restart_needed)
        };

        let sys_room = RoomId::new(fathom_protocol::SYSTEM_ROOM_ID);
        if let Ok(events) = self
            .store
            .with_conn(|conn| store_rooms::list_room_events(conn, &sys_room, 0, 1000))
            && let Some(last) = events.last()
            && matches!(last.kind, RoomEventKind::ConfigRollback { .. })
        {
            self.broadcast_room_events(&sys_room, std::slice::from_ref(last))
                .await;
        }

        Ok(CommitConfigGenerationResponse {
            generation,
            requires_restart: restart_needed,
        })
    }

    pub async fn create_schedule(
        &self,
        caller: &ActorId,
        req: CreateScheduleRequest,
    ) -> Result<Schedule, AppError> {
        let snapshot = self.authorize(caller, "schedules.create", Some(req.room_id.as_str()))?;
        if !snapshot.payload.actors.contains_key(&req.target_actor_id) {
            return Err(AppError::NotFound(format!(
                "target actor `{}` not found",
                req.target_actor_id
            )));
        }
        let schedule = self
            .store
            .with_conn(|conn| store_schedules::create_schedule(conn, caller, req))?;
        let room_events = self.store.with_conn(|conn| {
            store_rooms::append_room_events(
                conn,
                &schedule.room_id,
                caller,
                vec![RoomEventKind::ScheduleCreated {
                    schedule_id: schedule.id.clone(),
                }],
            )
        })?;
        self.broadcast_room_events(&schedule.room_id, &room_events)
            .await;
        self.notify_scheduler();
        Ok(schedule)
    }

    pub fn list_schedules(
        &self,
        caller: &ActorId,
        room_id: Option<&RoomId>,
    ) -> Result<Vec<Schedule>, AppError> {
        self.authorize(caller, "schedules.list", room_id.map(RoomId::as_str))?;
        self.store
            .with_conn(|conn| store_schedules::list_schedules(conn, room_id))
    }

    pub async fn update_schedule(
        &self,
        caller: &ActorId,
        id: &ScheduleId,
        req: UpdateScheduleRequest,
    ) -> Result<Schedule, AppError> {
        self.authorize(caller, "schedules.update", Some(id.as_str()))?;
        let schedule = self
            .store
            .with_conn(|conn| store_schedules::update_schedule(conn, id, req))?;
        let room_events = self.store.with_conn(|conn| {
            store_rooms::append_room_events(
                conn,
                &schedule.room_id,
                caller,
                vec![RoomEventKind::ScheduleUpdated {
                    schedule_id: schedule.id.clone(),
                }],
            )
        })?;
        self.broadcast_room_events(&schedule.room_id, &room_events)
            .await;
        self.notify_scheduler();
        Ok(schedule)
    }

    pub async fn delete_schedule(&self, caller: &ActorId, id: &ScheduleId) -> Result<(), AppError> {
        self.authorize(caller, "schedules.delete", Some(id.as_str()))?;
        let deleted = self
            .store
            .with_conn(|conn| store_schedules::delete_schedule(conn, id))?;
        let room_events = self.store.with_conn(|conn| {
            store_rooms::append_room_events(
                conn,
                &deleted.room_id,
                caller,
                vec![RoomEventKind::ScheduleDeleted {
                    schedule_id: deleted.id.clone(),
                }],
            )
        })?;
        self.broadcast_room_events(&deleted.room_id, &room_events)
            .await;
        self.notify_scheduler();
        Ok(())
    }

    pub fn list_schedule_runs(
        &self,
        caller: &ActorId,
        id: &ScheduleId,
    ) -> Result<Vec<ScheduleRun>, AppError> {
        self.authorize(caller, "schedules.runs.list", Some(id.as_str()))?;
        self.store
            .with_conn(|conn| store_schedules::list_schedule_runs(conn, id))
    }

    pub fn create_memory_store(
        &self,
        caller: &ActorId,
        req: CreateMemoryStoreRequest,
    ) -> Result<MemoryStore, AppError> {
        self.authorize(caller, "memory.stores.create", Some(req.id.as_str()))?;
        let _guard = self
            .config_commit_lock
            .lock()
            .map_err(|_| AppError::Internal("config commit lock poisoned".to_string()))?;
        let (store, revs) = self
            .store
            .with_conn(|conn| store_memory::create_memory_store(conn, req))?;
        self.refresh_memory_revs(revs);
        Ok(store)
    }

    pub fn list_memory_stores(&self, caller: &ActorId) -> Result<Vec<MemoryStore>, AppError> {
        self.authorize(caller, "memory.stores.list", None)?;
        self.store
            .with_conn(|conn| store_memory::list_memory_stores(conn))
    }

    pub fn update_memory_store(
        &self,
        caller: &ActorId,
        memory_id: &MemoryId,
        req: UpdateMemoryStoreRequest,
    ) -> Result<MemoryStore, AppError> {
        self.authorize(caller, "memory.stores.update", Some(memory_id.as_str()))?;
        let _guard = self
            .config_commit_lock
            .lock()
            .map_err(|_| AppError::Internal("config commit lock poisoned".to_string()))?;
        let (store, revs) = self
            .store
            .with_conn(|conn| store_memory::update_memory_store(conn, memory_id, req))?;
        self.refresh_memory_revs(revs);
        Ok(store)
    }

    pub fn delete_memory_store(
        &self,
        caller: &ActorId,
        memory_id: &MemoryId,
    ) -> Result<(), AppError> {
        self.authorize(caller, "memory.stores.delete", Some(memory_id.as_str()))?;
        let _guard = self
            .config_commit_lock
            .lock()
            .map_err(|_| AppError::Internal("config commit lock poisoned".to_string()))?;
        let revs = self
            .store
            .with_conn(|conn| store_memory::delete_memory_store(conn, memory_id))?;
        self.refresh_memory_revs(revs);
        Ok(())
    }

    pub fn append_memory_inbox(
        &self,
        caller: &ActorId,
        req: AppendMemoryInboxRequest,
    ) -> Result<MemoryInboxItem, AppError> {
        self.authorize(caller, "memory.inbox.append", Some(req.memory_id.as_str()))?;
        self.store.with_conn(|conn| {
            store_memory::append_inbox(
                conn,
                &req.memory_id,
                caller,
                req.source_room_id.as_ref(),
                &req.content,
                &req.metadata_json,
            )
        })
    }

    pub fn list_memory_inbox(
        &self,
        caller: &ActorId,
        memory_id: &MemoryId,
        include_archived: bool,
    ) -> Result<Vec<MemoryInboxItem>, AppError> {
        self.authorize(caller, "memory.inbox.list", Some(memory_id.as_str()))?;
        self.store
            .with_conn(|conn| store_memory::list_inbox(conn, memory_id, include_archived))
    }

    pub fn upsert_memory_curated(
        &self,
        caller: &ActorId,
        req: UpsertMemoryCuratedRequest,
    ) -> Result<MemoryCuratedEntry, AppError> {
        self.authorize(caller, "memory.curated.put", Some(req.memory_id.as_str()))?;
        let _guard = self
            .config_commit_lock
            .lock()
            .map_err(|_| AppError::Internal("config commit lock poisoned".to_string()))?;
        let (entry, revs) = self.store.with_conn(|conn| {
            store_memory::upsert_curated(conn, &req.memory_id, &req.entry_key, &req.content, caller)
        })?;
        self.refresh_memory_revs(revs);
        Ok(entry)
    }

    pub fn list_memory_curated(
        &self,
        caller: &ActorId,
        memory_id: &MemoryId,
    ) -> Result<Vec<MemoryCuratedEntry>, AppError> {
        self.authorize(caller, "memory.curated.list", Some(memory_id.as_str()))?;
        self.store
            .with_conn(|conn| store_memory::list_curated(conn, memory_id))
    }

    pub fn delete_memory_curated(
        &self,
        caller: &ActorId,
        memory_id: &MemoryId,
        entry_key: &str,
    ) -> Result<(), AppError> {
        self.authorize(caller, "memory.curated.delete", Some(memory_id.as_str()))?;
        let _guard = self
            .config_commit_lock
            .lock()
            .map_err(|_| AppError::Internal("config commit lock poisoned".to_string()))?;
        let revs = self
            .store
            .with_conn(|conn| store_memory::delete_curated(conn, memory_id, entry_key))?;
        self.refresh_memory_revs(revs);
        Ok(())
    }

    pub fn archive_memory_inbox(
        &self,
        caller: &ActorId,
        req: ArchiveMemoryInboxRequest,
    ) -> Result<ArchiveMemoryInboxResponse, AppError> {
        self.authorize(caller, "memory.archive", Some(req.memory_id.as_str()))?;
        let archived_count = self
            .store
            .with_conn(|conn| store_memory::archive_inbox(conn, &req.memory_id, &req.item_ids))?;
        Ok(ArchiveMemoryInboxResponse { archived_count })
    }

    pub fn search_memory_archive(
        &self,
        caller: &ActorId,
        query: &str,
        memory_id: Option<&MemoryId>,
        limit: usize,
    ) -> Result<Vec<MemoryArchiveHit>, AppError> {
        self.authorize(caller, "memory.search", memory_id.map(MemoryId::as_str))?;
        self.store
            .with_conn(|conn| store_memory::search_archive(conn, query, memory_id, limit))
    }

    pub fn eligible_memory_stores_for_room(
        &self,
        room_id: &RoomId,
        agent_id: &ActorId,
    ) -> Result<Vec<MemoryStore>, AppError> {
        let snapshot = self.snapshot();
        let (room, stores) = self.store.with_conn(|conn| {
            let room = store_rooms::get_room(conn, room_id)?;
            let stores = store_memory::list_memory_stores(conn)?;
            Ok((room, stores))
        })?;
        Ok(store_memory::eligible_stores_for_room(
            &stores, &room, agent_id, &snapshot,
        ))
    }

    pub fn list_executions(
        &self,
        caller: &ActorId,
        room_id: Option<&RoomId>,
    ) -> Result<Vec<Execution>, AppError> {
        self.authorize(caller, "executions.list", room_id.map(RoomId::as_str))?;
        self.store
            .with_conn(|conn| store_executions::list_executions(conn, room_id))
    }

    pub fn get_execution(
        &self,
        caller: &ActorId,
        execution_id: &ExecutionId,
    ) -> Result<Execution, AppError> {
        self.authorize(caller, "executions.get", Some(execution_id.as_str()))?;
        self.store
            .with_conn(|conn| store_executions::get_execution(conn, execution_id))
    }

    pub fn read_execution_input(
        &self,
        caller: &ActorId,
        execution_id: &ExecutionId,
        offset: usize,
        limit: usize,
    ) -> Result<ExecutionPayloadSlice, AppError> {
        self.authorize(caller, "executions.input.read", Some(execution_id.as_str()))?;
        self.store.with_conn(|conn| {
            store_executions::read_execution_input_slice(conn, execution_id, offset, limit)
        })
    }

    pub fn read_execution_result(
        &self,
        caller: &ActorId,
        execution_id: &ExecutionId,
        offset: usize,
        limit: usize,
    ) -> Result<ExecutionPayloadSlice, AppError> {
        self.authorize(
            caller,
            "executions.result.read",
            Some(execution_id.as_str()),
        )?;
        self.store.with_conn(|conn| {
            store_executions::read_execution_result_slice(conn, execution_id, offset, limit)
        })
    }

    pub async fn cancel_execution(
        &self,
        caller: &ActorId,
        execution_id: &ExecutionId,
    ) -> Result<CancelExecutionResponse, AppError> {
        self.authorize(caller, "executions.cancel", Some(execution_id.as_str()))?;
        let (response, event) = self
            .store
            .with_conn(|conn| store_executions::cancel_execution(conn, execution_id, caller))?;
        if let Some(event) = event {
            let room_id = event.room_id.clone();
            self.broadcast_room_events(&room_id, &[event]).await;
        }
        if response.canceled {
            self.notify_runtime(RuntimeSignal::ExecutionCanceled {
                room_id: response.execution.room_id.clone(),
                execution_id: response.execution.id.clone(),
                canceled_by: caller.clone(),
            });
        }
        Ok(response)
    }

    pub fn list_rooms_internal(&self) -> Result<Vec<Room>, AppError> {
        self.store.with_conn(|conn| store_rooms::list_rooms(conn))
    }

    pub fn get_room_internal(&self, room_id: &RoomId) -> Result<Room, AppError> {
        self.store
            .with_conn(|conn| store_rooms::get_room(conn, room_id))
    }

    pub fn list_room_participants_with_seq(
        &self,
        room_id: &RoomId,
    ) -> Result<Vec<(ActorId, u64)>, AppError> {
        self.store
            .with_conn(|conn| store_rooms::list_room_participants_with_seq(conn, room_id))
    }

    pub fn list_room_workspace_roots(
        &self,
        room_id: &RoomId,
    ) -> Result<BTreeMap<String, (WorkspaceId, PathBuf)>, AppError> {
        self.store
            .with_conn(|conn| store_rooms::list_room_workspace_roots(conn, room_id))
    }

    pub fn list_room_events_internal(
        &self,
        room_id: &RoomId,
        after_seq: u64,
        limit: usize,
    ) -> Result<Vec<RoomEvent>, AppError> {
        self.store
            .with_conn(|conn| store_rooms::list_room_events(conn, room_id, after_seq, limit))
    }

    pub fn list_schedules_internal(&self, room_id: &RoomId) -> Result<Vec<Schedule>, AppError> {
        self.store
            .with_conn(|conn| store_schedules::list_schedules(conn, Some(room_id)))
    }

    pub fn initialize_pending_schedule_next_runs(&self) -> Result<usize, AppError> {
        self.store
            .with_conn(|conn| store_schedules::initialize_missing_next_runs(conn, now_unix_ms()))
    }

    pub fn earliest_schedule_next_run_ms(&self) -> Result<Option<i64>, AppError> {
        self.store
            .with_conn(|conn| store_schedules::earliest_next_run_ms(conn))
    }

    pub fn claim_due_schedules(&self, now_ms: i64) -> Result<Vec<ClaimedSchedule>, AppError> {
        self.store
            .with_conn(|conn| store_schedules::claim_due_schedules(conn, now_ms))
    }

    pub fn record_schedule_run_internal(
        &self,
        schedule_id: &ScheduleId,
        fired_at_ms: i64,
        outcome: ScheduleRunOutcome,
        detail: &str,
    ) -> Result<Option<ScheduleRun>, AppError> {
        self.store.with_conn(|conn| {
            store_schedules::record_schedule_run(conn, schedule_id, fired_at_ms, outcome, detail)
        })
    }

    pub async fn dispatch_scheduled_turn(
        &self,
        schedule: Schedule,
        fired_at_ms: i64,
    ) -> ScheduledTurnOutcome {
        let Some(tx) = self.runtime_tx.get() else {
            return ScheduledTurnOutcome {
                outcome: ScheduleRunOutcome::Skipped,
                detail: "room runtime is not active".to_string(),
            };
        };
        let (reply_tx, reply_rx) = oneshot::channel();
        if tx
            .send(RuntimeSignal::ScheduleTriggered {
                schedule,
                fired_at_ms,
                reply_tx,
            })
            .is_err()
        {
            return ScheduledTurnOutcome {
                outcome: ScheduleRunOutcome::Skipped,
                detail: "room runtime channel closed".to_string(),
            };
        }
        reply_rx.await.unwrap_or_else(|_| ScheduledTurnOutcome {
            outcome: ScheduleRunOutcome::Skipped,
            detail: "scheduled turn canceled before completion".to_string(),
        })
    }

    pub fn get_execution_internal(
        &self,
        execution_id: &ExecutionId,
    ) -> Result<Execution, AppError> {
        self.store
            .with_conn(|conn| store_executions::get_execution(conn, execution_id))
    }

    pub fn list_eligible_memory_curated(
        &self,
        room: &Room,
        agent_id: &ActorId,
        snapshot: &ConfigSnapshot,
    ) -> Result<BTreeMap<MemoryId, (MemoryStore, Vec<MemoryCuratedEntry>)>, AppError> {
        self.store.with_conn(|conn| {
            let stores = store_memory::list_memory_stores(conn)?;
            let eligible =
                store_memory::eligible_stores_for_room(&stores, room, agent_id, snapshot);
            let mut out = BTreeMap::new();
            for store in eligible {
                let curated = store_memory::list_curated(conn, &store.id)?;
                out.insert(store.id.clone(), (store, curated));
            }
            Ok(out)
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn start_execution(
        &self,
        room_id: &RoomId,
        agent_id: &ActorId,
        initiated_by_actor_id: &ActorId,
        action_id: &str,
        input_json: &str,
        mode: ExecutionMode,
    ) -> Result<Execution, AppError> {
        let (execution, event) = self.store.with_conn(|conn| {
            store_executions::create_execution_and_emit_start(
                conn,
                room_id,
                agent_id,
                initiated_by_actor_id,
                action_id,
                input_json,
                mode,
            )
        })?;
        self.broadcast_room_events(room_id, &[event]).await;
        Ok(execution)
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn reject_execution(
        &self,
        room_id: &RoomId,
        agent_id: &ActorId,
        initiated_by_actor_id: &ActorId,
        action_id: &str,
        input_json: &str,
        mode: ExecutionMode,
        reason: &str,
    ) -> Result<Execution, AppError> {
        let (execution, events) = self.store.with_conn(|conn| {
            store_executions::create_rejected_execution(
                conn,
                room_id,
                agent_id,
                initiated_by_actor_id,
                action_id,
                input_json,
                mode,
                reason,
            )
        })?;
        self.broadcast_room_events(room_id, &events).await;
        Ok(execution)
    }

    pub async fn update_execution(
        &self,
        execution_id: &ExecutionId,
        status: ExecutionStatus,
        summary: &str,
    ) -> Result<(), AppError> {
        let emitted = self.store.with_conn(|conn| {
            store_executions::record_execution_update(conn, execution_id, status, summary)
        })?;
        if let Some((room_id, event)) = emitted {
            self.broadcast_room_events(&room_id, &[event]).await;
        }
        Ok(())
    }

    pub async fn finish_execution(
        &self,
        execution_id: &ExecutionId,
        status: ExecutionStatus,
        result_message: &str,
        result_payload: Option<&str>,
    ) -> Result<Option<Execution>, AppError> {
        let finished = self.store.with_conn(|conn| {
            store_executions::finish_execution(
                conn,
                execution_id,
                status,
                result_message,
                result_payload,
            )
        })?;
        if let Some((execution, event)) = finished {
            self.broadcast_room_events(&execution.room_id, &[event])
                .await;
            return Ok(Some(execution));
        }
        Ok(None)
    }

    pub fn record_turn_failure_friction(&self, room_id: &RoomId, agent_id: &ActorId, detail: &str) {
        let _ = self.store.with_conn(|conn| {
            store_memory::record_friction(
                conn,
                &SYSTEM_FRICTION_MEMORY_ID.into(),
                agent_id,
                Some(room_id),
                &format!("turn_failure: agent `{agent_id}` error: {detail}"),
                json!({
                    "kind": "turn_failure",
                    "agent_id": agent_id,
                    "detail": detail,
                }),
            )
        });
    }

    pub fn get_prompt_checkpoint(
        &self,
        room_id: &RoomId,
        actor_id: &ActorId,
    ) -> Result<Option<PromptCheckpoint>, AppError> {
        self.store
            .with_conn(|conn| store_checkpoints::get_checkpoint(conn, room_id, actor_id))
    }

    pub async fn record_compaction_and_emit_event(
        &self,
        checkpoint: &PromptCheckpoint,
    ) -> Result<RoomEvent, AppError> {
        let event = self.store.with_conn(|conn| {
            store_checkpoints::record_compaction_and_emit_event(conn, checkpoint)
        })?;
        self.broadcast_room_events(&checkpoint.room_id, std::slice::from_ref(&event))
            .await;
        Ok(event)
    }

    pub fn record_compaction_failure_friction(
        &self,
        room_id: &RoomId,
        agent_id: &ActorId,
        trigger: CompactionTrigger,
        detail: &str,
    ) {
        let _ = self.store.with_conn(|conn| {
            store_memory::record_friction(
                conn,
                &SYSTEM_FRICTION_MEMORY_ID.into(),
                agent_id,
                Some(room_id),
                &format!(
                    "compaction_failure: agent `{agent_id}` trigger={} error: {detail}",
                    trigger.as_str()
                ),
                json!({
                    "kind": "compaction_failure",
                    "agent_id": agent_id,
                    "trigger": trigger.as_str(),
                    "detail": detail,
                }),
            )
        });
    }

    pub fn record_router_failure_friction(&self, room_id: &RoomId, trigger_seq: u64, detail: &str) {
        let system_actor = ActorId::new(DEFAULT_ADMIN_ACTOR_ID);
        let _ = self.store.with_conn(|conn| {
            store_memory::record_friction(
                conn,
                &SYSTEM_FRICTION_MEMORY_ID.into(),
                &system_actor,
                Some(room_id),
                &format!("router_failure: room `{room_id}` seq={trigger_seq} error: {detail}"),
                json!({
                    "kind": "router_failure",
                    "room_id": room_id,
                    "trigger_seq": trigger_seq,
                    "detail": detail,
                }),
            )
        });
    }

    fn mutate_config<F>(
        &self,
        caller: &ActorId,
        parent_gen_id: u64,
        reason: &str,
        mutator: F,
    ) -> Result<(ConfigGeneration, bool), AppError>
    where
        F: FnOnce(&mut ConfigPayload) -> Result<(), AppError>,
    {
        let _guard = self
            .config_commit_lock
            .lock()
            .map_err(|_| AppError::Internal("config commit lock poisoned".to_string()))?;
        let previous = self.snapshot();
        let mut payload = previous.payload.clone();
        mutator(&mut payload)?;
        self.commit_payload_locked(&previous, caller, parent_gen_id, reason, payload)
    }

    fn commit_payload(
        &self,
        caller: &ActorId,
        parent_gen_id: u64,
        reason: &str,
        payload: ConfigPayload,
    ) -> Result<(ConfigGeneration, bool), AppError> {
        let _guard = self
            .config_commit_lock
            .lock()
            .map_err(|_| AppError::Internal("config commit lock poisoned".to_string()))?;
        let previous = self.snapshot();
        self.commit_payload_locked(&previous, caller, parent_gen_id, reason, payload)
    }

    fn commit_payload_locked(
        &self,
        previous: &ConfigSnapshot,
        caller: &ActorId,
        parent_gen_id: u64,
        reason: &str,
        payload: ConfigPayload,
    ) -> Result<(ConfigGeneration, bool), AppError> {
        validate_config_payload(&payload)?;
        let restart_needed = requires_restart(&previous.payload.boot, &payload.boot);
        let status = if restart_needed {
            ConfigGenerationStatus::PendingVerify
        } else {
            ConfigGenerationStatus::KnownGood
        };

        let (generation, memory_revs) = self.store.with_conn(|conn| {
            let generation = store_config::commit_generation(
                conn,
                parent_gen_id,
                caller,
                reason,
                status,
                &payload,
            )?;
            let tx = conn.transaction()?;
            let revs = store_memory::list_memory_revs_tx(&tx)?;
            Ok((generation, revs))
        })?;

        if !restart_needed {
            let next_snapshot = compile_snapshot(Some(previous), &generation, memory_revs);
            self.snapshot.store(Arc::new(next_snapshot));
            self.notify_runtime(RuntimeSignal::ConfigSwapped {
                gen_id: generation.gen_id,
            });
        }
        Ok((generation, restart_needed))
    }

    fn refresh_memory_revs(&self, memory_revs: BTreeMap<MemoryId, u64>) {
        let current = self.snapshot();
        let mut updated = (*current).clone();
        updated.memory_revs = memory_revs;
        let gen_id = updated.gen_id;
        self.snapshot.store(Arc::new(updated));
        self.notify_runtime(RuntimeSignal::ConfigSwapped { gen_id });
    }

    fn ensure_room_channel(&self, room_id: &RoomId) -> broadcast::Sender<RoomStreamFrame> {
        if let Ok(guard) = self.room_channels.read()
            && let Some(tx) = guard.get(room_id)
        {
            return tx.clone();
        }
        let mut guard = self
            .room_channels
            .write()
            .expect("room channels write lock");
        guard
            .entry(room_id.clone())
            .or_insert_with(|| broadcast::channel(ROOM_BROADCAST_CAPACITY).0)
            .clone()
    }

    async fn broadcast_room_events(&self, room_id: &RoomId, events: &[RoomEvent]) {
        if events.is_empty() {
            return;
        }
        let tx = self
            .room_channels
            .read()
            .ok()
            .and_then(|guard| guard.get(room_id).cloned());
        if let Some(tx) = tx {
            for event in events {
                let _ = tx.send(RoomStreamFrame::Event {
                    event: event.clone(),
                });
            }
        }
        self.notify_runtime(RuntimeSignal::RoomEventsCommitted {
            room_id: room_id.clone(),
            events: events.to_vec(),
        });
    }
}
