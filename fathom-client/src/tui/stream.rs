use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use fathom_protocol::{
    ActorRecord, AgentActivity, Execution, ExecutionId, ExecutionPayloadSlice, MeResponse, Room,
    RoomEvent, RoomId, RoomMessageSearchHit, RoomStreamFrame,
};
use tokio::sync::{Notify, mpsc};
use tokio::task::AbortHandle;

use crate::api::{FathomClient, StreamUpdate};
use crate::registry::{ServerOrigin, ServerTarget};
use crate::server_ctl::probe_server_health;
use crate::tui::state::{PayloadStream, RoomKey, ServerConnStatus};

pub enum UiEvent {
    ServerStatus {
        server_id: String,
        status: ServerConnStatus,
    },
    ServerSynced {
        server_id: String,
        me: MeResponse,
        actors: Vec<ActorRecord>,
        rooms: Vec<Room>,
        executions: Vec<Execution>,
    },
    ExecutionsRefreshed {
        server_id: String,
        executions: Vec<Execution>,
    },
    RoomHistory {
        key: RoomKey,
        events: Vec<RoomEvent>,
    },
    RoomLiveEvent {
        key: RoomKey,
        event: RoomEvent,
    },
    RoomAgentActivity {
        key: RoomKey,
        activity: AgentActivity,
    },
    RoomActivityCleared {
        key: RoomKey,
    },
    RoomNotice {
        key: RoomKey,
        text: String,
    },
    SearchCompleted {
        key: RoomKey,
        query: String,
        result: Result<Vec<RoomMessageSearchHit>, String>,
    },
    ExecutionPayloadLoaded {
        server_id: String,
        execution_id: ExecutionId,
        stream: PayloadStream,
        result: Result<ExecutionPayloadSlice, String>,
    },
    Toast(String),
    WizardFinished(Result<ServerTarget, String>),
    ServerStopped(String),
}

struct ManagedSupervisor {
    refresh_notify: Arc<Notify>,
    abort: AbortHandle,
}

#[derive(Default)]
pub struct StreamCoordinator {
    supervisors: BTreeMap<String, ManagedSupervisor>,
}

impl StreamCoordinator {
    pub fn start_server(&mut self, target: ServerTarget, ui_tx: mpsc::UnboundedSender<UiEvent>) {
        self.stop_server(&target.id);
        let server_id = target.id.clone();
        let refresh_notify = Arc::new(Notify::new());
        let notify_clone = Arc::clone(&refresh_notify);
        let handle = tokio::spawn(async move {
            run_server_supervisor(target, notify_clone, ui_tx).await;
        });
        self.supervisors.insert(
            server_id,
            ManagedSupervisor {
                refresh_notify,
                abort: handle.abort_handle(),
            },
        );
    }

    pub fn stop_server(&mut self, server_id: &str) {
        if let Some(prev) = self.supervisors.remove(server_id) {
            prev.abort.abort();
        }
    }

    pub fn trigger_refresh(&self, server_id: &str) {
        if let Some(sup) = self.supervisors.get(server_id) {
            sup.refresh_notify.notify_one();
        }
    }
}

impl Drop for StreamCoordinator {
    fn drop(&mut self) {
        for sup in self.supervisors.values() {
            sup.abort.abort();
        }
    }
}

struct RoomStreamTask {
    abort: AbortHandle,
}

impl Drop for RoomStreamTask {
    fn drop(&mut self) {
        self.abort.abort();
    }
}

async fn run_server_supervisor(
    target: ServerTarget,
    refresh_notify: Arc<Notify>,
    ui_tx: mpsc::UnboundedSender<UiEvent>,
) {
    let client = FathomClient::new(&target.server_url, target.token.clone());
    let mut room_tasks: BTreeMap<RoomId, RoomStreamTask> = BTreeMap::new();
    let mut connected_once = false;

    loop {
        if !probe_server_health(&target.server_url).await {
            room_tasks.clear();
            connected_once = false;
            let status = match &target.origin {
                ServerOrigin::Local { .. } => ServerConnStatus::Stopped,
                ServerOrigin::Remote => ServerConnStatus::Error("server unreachable".to_string()),
            };
            if ui_tx
                .send(UiEvent::ServerStatus {
                    server_id: target.id.clone(),
                    status,
                })
                .is_err()
            {
                return;
            }
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(2)) => {}
                _ = refresh_notify.notified() => {}
            }
            continue;
        }

        if !connected_once {
            match fetch_full_sync(&client).await {
                Ok((me, actors, rooms, executions)) => {
                    sync_room_workers(&target.id, &client, &rooms, &mut room_tasks, &ui_tx);
                    if ui_tx
                        .send(UiEvent::ServerSynced {
                            server_id: target.id.clone(),
                            me,
                            actors,
                            rooms,
                            executions,
                        })
                        .is_err()
                    {
                        return;
                    }
                    connected_once = true;
                }
                Err(err) => {
                    room_tasks.clear();
                    if ui_tx
                        .send(UiEvent::ServerStatus {
                            server_id: target.id.clone(),
                            status: ServerConnStatus::Error(err.to_string()),
                        })
                        .is_err()
                    {
                        return;
                    }
                }
            }
        } else {
            match fetch_full_sync(&client).await {
                Ok((me, actors, rooms, executions)) => {
                    sync_room_workers(&target.id, &client, &rooms, &mut room_tasks, &ui_tx);
                    if ui_tx
                        .send(UiEvent::ServerSynced {
                            server_id: target.id.clone(),
                            me,
                            actors,
                            rooms,
                            executions,
                        })
                        .is_err()
                    {
                        return;
                    }
                }
                Err(_) => {
                    connected_once = false;
                }
            }
        }

        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(3)) => {}
            _ = refresh_notify.notified() => {}
        }
    }
}

async fn fetch_full_sync(
    client: &FathomClient,
) -> anyhow::Result<(MeResponse, Vec<ActorRecord>, Vec<Room>, Vec<Execution>)> {
    let me = client.me().await?;
    let actors = client.list_actors().await?.actors;
    let rooms = client.list_rooms().await?;
    let executions = client.list_executions(None).await?;
    Ok((me, actors, rooms, executions))
}

fn sync_room_workers(
    server_id: &str,
    client: &FathomClient,
    rooms: &[Room],
    room_tasks: &mut BTreeMap<RoomId, RoomStreamTask>,
    ui_tx: &mpsc::UnboundedSender<UiEvent>,
) {
    for room in rooms {
        if room_tasks.contains_key(&room.id) {
            continue;
        }
        let key = RoomKey::new(server_id.to_string(), room.id.clone());
        let task_client = client.clone();
        let task_tx = ui_tx.clone();
        let join = tokio::spawn(async move {
            run_room_stream_worker(key, task_client, task_tx).await;
        });
        room_tasks.insert(
            room.id.clone(),
            RoomStreamTask {
                abort: join.abort_handle(),
            },
        );
    }
}

async fn run_room_stream_worker(
    key: RoomKey,
    client: FathomClient,
    ui_tx: mpsc::UnboundedSender<UiEvent>,
) {
    let mut seen_seq = 0u64;
    let mut backoff_ms = 800u64;

    loop {
        // Catch up all events past `seen_seq` cleanly (initial load or reconnect gap fill).
        loop {
            match client.list_room_events(&key.room_id, seen_seq, 500).await {
                Ok(batch) => {
                    if let Some(last) = batch.last() {
                        seen_seq = last.seq;
                    }
                    let count = batch.len();
                    if ui_tx
                        .send(UiEvent::RoomHistory {
                            key: key.clone(),
                            events: batch,
                        })
                        .is_err()
                    {
                        return;
                    }
                    if count < 500 {
                        break;
                    }
                }
                Err(err) => {
                    let _ = ui_tx.send(UiEvent::RoomNotice {
                        key: key.clone(),
                        text: format!("[sync] history error: {err}"),
                    });
                    break;
                }
            }
        }

        let (raw_tx, mut raw_rx) = mpsc::unbounded_channel::<StreamUpdate>();
        let stream_client = client.clone();
        let stream_room_id = key.room_id.clone();
        let stream_task = tokio::spawn(async move {
            let _ = stream_client
                .stream_room_events(&stream_room_id, raw_tx)
                .await;
        });

        let mut received_any = false;
        while let Some(update) = raw_rx.recv().await {
            received_any = true;
            backoff_ms = 800;
            match update {
                StreamUpdate::Frame(RoomStreamFrame::Event { event }) => {
                    if event.seq > seen_seq {
                        seen_seq = event.seq;
                    }
                    let is_exec_change = matches!(
                        event.kind,
                        fathom_protocol::RoomEventKind::ExecutionStarted { .. }
                            | fathom_protocol::RoomEventKind::ExecutionFinished { .. }
                            | fathom_protocol::RoomEventKind::ExecutionCanceled { .. }
                    );
                    if ui_tx
                        .send(UiEvent::RoomLiveEvent {
                            key: key.clone(),
                            event,
                        })
                        .is_err()
                    {
                        stream_task.abort();
                        return;
                    }
                    if is_exec_change {
                        let refresh_client = client.clone();
                        let refresh_tx = ui_tx.clone();
                        let sid = key.server_id.clone();
                        let rid = key.room_id.clone();
                        tokio::spawn(async move {
                            if let Ok(execs) = refresh_client.list_executions(Some(&rid)).await {
                                let _ = refresh_tx.send(UiEvent::ExecutionsRefreshed {
                                    server_id: sid,
                                    executions: execs,
                                });
                            }
                        });
                    }
                }
                StreamUpdate::Frame(RoomStreamFrame::Activity { activity }) => {
                    if ui_tx
                        .send(UiEvent::RoomAgentActivity {
                            key: key.clone(),
                            activity,
                        })
                        .is_err()
                    {
                        stream_task.abort();
                        return;
                    }
                }
                StreamUpdate::Frame(RoomStreamFrame::Lagged { skipped }) => {
                    let _ = ui_tx.send(UiEvent::RoomNotice {
                        key: key.clone(),
                        text: format!("[stream] lagged ({skipped} skipped), catching up..."),
                    });
                    break;
                }
                StreamUpdate::Notice(msg) => {
                    let _ = ui_tx.send(UiEvent::RoomNotice {
                        key: key.clone(),
                        text: msg,
                    });
                }
            }
        }

        stream_task.abort();
        let _ = ui_tx.send(UiEvent::RoomActivityCleared { key: key.clone() });
        if !received_any {
            backoff_ms = (backoff_ms * 2).min(5_000);
        }
        tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
    }
}
