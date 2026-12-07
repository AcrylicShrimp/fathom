use std::path::PathBuf;

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use fathom_protocol::{ActorId, CompactRoomRequest, ExecutionId, RoomEventKind, RoomId};
use tokio::sync::mpsc;

use crate::api::FathomClient;
use crate::registry::{ServerOrigin, ServerTarget, resolve_fathom_home, save_last_active};
use crate::server_ctl::{start_local_server, stop_local_server};
use crate::text::TextEditor;
use crate::tui::render::LayoutGeometry;
use crate::tui::state::{
    CenterTab, ExecutionViewerState, FocusPane, Overlay, PayloadStream, RoomKey, ServerConnStatus,
    SidebarRow, SlashCommand, WorkbenchState, parse_slash_command,
};
use crate::tui::stream::{StreamCoordinator, UiEvent};
use crate::util::new_message_id;
use crate::wizard::{
    WizardCommand, WizardState, execute_local_wizard_submit, execute_remote_wizard_submit,
    handle_wizard_key,
};

pub enum LoopControl {
    Continue,
    Quit,
}

pub fn handle_key_event(
    key: KeyEvent,
    state: &mut WorkbenchState,
    geom: &LayoutGeometry,
    streams: &mut StreamCoordinator,
    ui_tx: &mpsc::UnboundedSender<UiEvent>,
) -> LoopControl {
    if key.kind != KeyEventKind::Press {
        return LoopControl::Continue;
    }

    if let Some(overlay) = state.overlay.take() {
        return handle_overlay_key(overlay, key, state, streams, ui_tx);
    }

    if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
        return LoopControl::Quit;
    }

    if key.modifiers.contains(KeyModifiers::CONTROL) {
        match key.code {
            KeyCode::Char('b') => {
                state.show_sidebar = !state.show_sidebar;
                if !state.show_sidebar && state.focus == FocusPane::Sidebar {
                    state.focus = FocusPane::Input;
                }
                return LoopControl::Continue;
            }
            KeyCode::Char('i') => {
                state.show_inspector = !state.show_inspector;
                if !state.show_inspector && state.focus == FocusPane::Inspector {
                    state.focus = FocusPane::Input;
                }
                return LoopControl::Continue;
            }
            KeyCode::Char('k') => {
                state.overlay = Some(Overlay::QuickSwitcher {
                    query: TextEditor::new(),
                    selected: 0,
                });
                return LoopControl::Continue;
            }
            _ => {}
        }
    }

    match key.code {
        KeyCode::BackTab => {
            state.center_tab = state.center_tab.next();
            return LoopControl::Continue;
        }
        KeyCode::Tab => {
            state.focus = next_visible_focus(state.focus, geom);
            return LoopControl::Continue;
        }
        _ => {}
    }

    match state.focus {
        FocusPane::Sidebar => handle_sidebar_key(key, state, streams, ui_tx),
        FocusPane::Inspector => handle_inspector_key(key, state, ui_tx),
        FocusPane::Input => handle_input_key(key, state, geom, streams, ui_tx),
    }
    LoopControl::Continue
}

fn next_visible_focus(current: FocusPane, geom: &LayoutGeometry) -> FocusPane {
    let mut cycle = vec![FocusPane::Input];
    if geom.sidebar_area.is_some() {
        cycle.push(FocusPane::Sidebar);
    }
    if geom.inspector_area.is_some() {
        cycle.push(FocusPane::Inspector);
    }
    let idx = cycle.iter().position(|p| *p == current).unwrap_or(0);
    cycle[(idx + 1) % cycle.len()]
}

fn handle_overlay_key(
    mut overlay: Overlay,
    key: KeyEvent,
    state: &mut WorkbenchState,
    _streams: &mut StreamCoordinator,
    ui_tx: &mpsc::UnboundedSender<UiEvent>,
) -> LoopControl {
    match &mut overlay {
        Overlay::Help => {
            if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
                return LoopControl::Quit;
            }
            if matches!(key.code, KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q')) {
                return LoopControl::Continue;
            }
            state.overlay = Some(overlay);
            LoopControl::Continue
        }
        Overlay::QuickSwitcher { query, selected } => {
            if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
                return LoopControl::Quit;
            }
            let matches = state.quick_switcher_matches(query.as_str());
            match key.code {
                KeyCode::Esc => return LoopControl::Continue,
                KeyCode::Up => {
                    *selected = selected.saturating_sub(1);
                }
                KeyCode::Down => {
                    if !matches.is_empty() {
                        *selected = (*selected + 1).min(matches.len() - 1);
                    }
                }
                KeyCode::Enter => {
                    if let Some((room_key, _)) =
                        matches.get((*selected).min(matches.len().saturating_sub(1)))
                    {
                        select_and_persist_room(state, room_key.clone());
                        state.focus = FocusPane::Input;
                    }
                    return LoopControl::Continue;
                }
                KeyCode::Backspace => {
                    query.backspace();
                    *selected = 0;
                }
                KeyCode::Char(ch) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                    query.insert_char(ch);
                    *selected = 0;
                }
                _ => {}
            }
            state.overlay = Some(overlay);
            LoopControl::Continue
        }
        Overlay::ExecutionViewer(viewer) => {
            if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
                return LoopControl::Quit;
            }
            match key.code {
                KeyCode::Esc | KeyCode::Char('q') => return LoopControl::Continue,
                KeyCode::Up | KeyCode::Char('k') => {
                    viewer.scroll = viewer.scroll.saturating_sub(1);
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    viewer.scroll = viewer.scroll.saturating_add(1);
                }
                KeyCode::PageUp => {
                    viewer.scroll = viewer.scroll.saturating_sub(16);
                }
                KeyCode::PageDown => {
                    viewer.scroll = viewer.scroll.saturating_add(16);
                }
                KeyCode::Char('i') if viewer.stream != PayloadStream::Input => {
                    viewer.stream = PayloadStream::Input;
                    viewer.offset = 0;
                    viewer.scroll = 0;
                    request_execution_slice(state, viewer, ui_tx);
                }
                KeyCode::Char('r') if viewer.stream != PayloadStream::Result => {
                    viewer.stream = PayloadStream::Result;
                    viewer.offset = 0;
                    viewer.scroll = 0;
                    request_execution_slice(state, viewer, ui_tx);
                }
                KeyCode::Char('n') => {
                    if let Some(next_off) = viewer.next_offset {
                        viewer.offset = next_off;
                        viewer.scroll = 0;
                        request_execution_slice(state, viewer, ui_tx);
                    }
                }
                KeyCode::Char('p') if viewer.offset > 0 => {
                    viewer.offset = viewer.offset.saturating_sub(viewer.limit);
                    viewer.scroll = 0;
                    request_execution_slice(state, viewer, ui_tx);
                }
                _ => {}
            }
            state.overlay = Some(overlay);
            LoopControl::Continue
        }
        Overlay::AddServerWizard(wiz) => {
            match handle_wizard_key(wiz, key) {
                WizardCommand::Continue => {
                    state.overlay = Some(overlay);
                }
                WizardCommand::Cancel => {}
                WizardCommand::SubmitLocal { verify_model } => {
                    wiz.busy = true;
                    wiz.error_msg = None;
                    wiz.status_msg = Some("Provisioning local server...".to_string());
                    let snap = (*wiz).clone();
                    let tx = ui_tx.clone();
                    tokio::spawn(async move {
                        let res = execute_local_wizard_submit(&snap, verify_model)
                            .await
                            .map_err(|e| e.to_string());
                        let _ = tx.send(UiEvent::WizardFinished(res));
                    });
                    state.overlay = Some(overlay);
                }
                WizardCommand::SubmitRemote => {
                    wiz.busy = true;
                    wiz.error_msg = None;
                    wiz.status_msg = Some("Verifying remote server...".to_string());
                    let snap = (*wiz).clone();
                    let tx = ui_tx.clone();
                    tokio::spawn(async move {
                        let res = execute_remote_wizard_submit(&snap)
                            .await
                            .map_err(|e| e.to_string());
                        let _ = tx.send(UiEvent::WizardFinished(res));
                    });
                    state.overlay = Some(overlay);
                }
            }
            LoopControl::Continue
        }
    }
}

fn handle_sidebar_key(
    key: KeyEvent,
    state: &mut WorkbenchState,
    streams: &mut StreamCoordinator,
    ui_tx: &mpsc::UnboundedSender<UiEvent>,
) {
    let rows = state.sidebar_rows();
    if !rows.is_empty() && state.sidebar_cursor >= rows.len() {
        state.sidebar_cursor = rows.len() - 1;
    }

    match key.code {
        KeyCode::Esc => state.focus = FocusPane::Input,
        KeyCode::Up | KeyCode::Char('k') => {
            state.sidebar_cursor = state.sidebar_cursor.saturating_sub(1);
        }
        KeyCode::Down | KeyCode::Char('j') => {
            if !rows.is_empty() {
                state.sidebar_cursor = (state.sidebar_cursor + 1).min(rows.len() - 1);
            }
        }
        KeyCode::Char('a') => open_add_server_wizard(state),
        KeyCode::Char('s') => {
            if let Some(row) = rows.get(state.sidebar_cursor) {
                let server_id = match row {
                    SidebarRow::Server(id) => id.clone(),
                    SidebarRow::Room(rk) => rk.server_id.clone(),
                };
                toggle_local_server(state, &server_id, streams, ui_tx);
            }
        }
        KeyCode::Enter => {
            if let Some(row) = rows.get(state.sidebar_cursor).cloned() {
                match row {
                    SidebarRow::Room(room_key) => {
                        select_and_persist_room(state, room_key);
                        state.focus = FocusPane::Input;
                    }
                    SidebarRow::Server(server_id) => {
                        if let Some(srv) = state.servers.get(&server_id)
                            && srv.status == ServerConnStatus::Stopped
                        {
                            start_local_server_in_bg(state, &server_id, streams, ui_tx);
                        } else {
                            let first = state.ordered_room_ids(&server_id).into_iter().next();
                            if let Some(room_id) = first {
                                select_and_persist_room(state, RoomKey::new(server_id, room_id));
                                state.focus = FocusPane::Input;
                            }
                        }
                    }
                }
            }
        }
        _ => {}
    }
}

fn handle_inspector_key(
    key: KeyEvent,
    state: &mut WorkbenchState,
    ui_tx: &mpsc::UnboundedSender<UiEvent>,
) {
    let Some(active_key) = state.active.clone() else {
        return;
    };
    let exec_count = state
        .active_room_state()
        .map_or(0, |rs| rs.executions.len());

    match key.code {
        KeyCode::Esc => state.focus = FocusPane::Input,
        KeyCode::Up | KeyCode::Char('k') => {
            if let Some(rs) = state.active_room_state_mut() {
                rs.inspector_selected_exec = rs.inspector_selected_exec.saturating_sub(1);
            }
        }
        KeyCode::Down | KeyCode::Char('j') => {
            if let Some(rs) = state.active_room_state_mut()
                && exec_count > 0
            {
                rs.inspector_selected_exec = (rs.inspector_selected_exec + 1).min(exec_count - 1);
            }
        }
        KeyCode::Enter => {
            let selected_exec = state.active_room_state().and_then(|rs| {
                let list = rs.executions_newest_first();
                if list.is_empty() {
                    return None;
                }
                let idx = rs.inspector_selected_exec.min(list.len() - 1);
                Some(list[idx].clone())
            });
            if let Some(exec) = selected_exec {
                let mut viewer = ExecutionViewerState {
                    server_id: active_key.server_id.clone(),
                    execution_id: exec.id.clone(),
                    action_id: exec.action_id.clone(),
                    status: exec.status,
                    stream: PayloadStream::Result,
                    offset: 0,
                    limit: 8192,
                    total_bytes: 0,
                    content: String::new(),
                    next_offset: None,
                    scroll: 0,
                    loading: true,
                };
                request_execution_slice(state, &mut viewer, ui_tx);
                state.overlay = Some(Overlay::ExecutionViewer(viewer));
            }
        }
        KeyCode::Char('x') => {
            let selected_id = state.active_room_state().and_then(|rs| {
                let list = rs.executions_newest_first();
                if list.is_empty() {
                    return None;
                }
                let idx = rs.inspector_selected_exec.min(list.len() - 1);
                Some(list[idx].id.clone())
            });
            if let Some(exec_id) = selected_id {
                cancel_execution_in_bg(state, &active_key, exec_id, ui_tx);
            }
        }
        _ => {}
    }
}

fn handle_input_key(
    key: KeyEvent,
    state: &mut WorkbenchState,
    geom: &LayoutGeometry,
    streams: &mut StreamCoordinator,
    ui_tx: &mpsc::UnboundedSender<UiEvent>,
) {
    let page = geom.center_body.height.saturating_sub(2).max(1);
    if key.modifiers.contains(KeyModifiers::ALT) {
        match key.code {
            KeyCode::Enter => {
                state.input.insert_newline();
                return;
            }
            KeyCode::Up => {
                scroll_center(state, geom, -3);
                return;
            }
            KeyCode::Down => {
                scroll_center(state, geom, 3);
                return;
            }
            _ => {}
        }
    }

    if key.modifiers.contains(KeyModifiers::CONTROL) {
        match key.code {
            KeyCode::Char('j') => state.input.insert_newline(),
            KeyCode::Char('u') => state.input.clear_to_line_start(),
            KeyCode::Char('w') => state.input.delete_prev_word(),
            KeyCode::Char('a') => state.input.move_home(),
            KeyCode::Char('e') => state.input.move_end(),
            _ => {}
        }
        return;
    }

    match key.code {
        KeyCode::PageUp => scroll_center(state, geom, -(page as i32)),
        KeyCode::PageDown => scroll_center(state, geom, page as i32),
        KeyCode::Esc => {
            if !state.input.is_empty() {
                state.input.clear();
            } else if state.center_tab != CenterTab::Conversation {
                state.center_tab = CenterTab::Conversation;
            }
        }
        KeyCode::Left => state.input.move_left(),
        KeyCode::Right => state.input.move_right(),
        KeyCode::Up => {
            if state.input.as_str().contains('\n') {
                state.input.move_up();
            } else {
                scroll_center(state, geom, -1);
            }
        }
        KeyCode::Down => {
            if state.input.as_str().contains('\n') {
                state.input.move_down();
            } else {
                scroll_center(state, geom, 1);
            }
        }
        KeyCode::Home => state.input.move_home(),
        KeyCode::End => state.input.move_end(),
        KeyCode::Backspace => state.input.backspace(),
        KeyCode::Delete => state.input.delete(),
        KeyCode::Enter => submit_input(state, streams, ui_tx),
        KeyCode::Char(ch) => state.input.insert_char(ch),
        _ => {}
    }
}

fn scroll_center(state: &mut WorkbenchState, geom: &LayoutGeometry, delta: i32) {
    let tab = state.center_tab;
    let Some(rs) = state.active_room_state_mut() else {
        return;
    };
    let (scroll, follow, max_scroll) = match tab {
        CenterTab::Conversation => (
            &mut rs.conv_scroll,
            &mut rs.conv_follow,
            geom.conv_max_scroll,
        ),
        CenterTab::Events => (
            &mut rs.events_scroll,
            &mut rs.events_follow,
            geom.events_max_scroll,
        ),
        CenterTab::Search => return,
    };
    if delta < 0 {
        *follow = false;
        *scroll = scroll.saturating_sub((-delta) as u16);
    } else {
        *scroll = scroll.saturating_add(delta as u16).min(max_scroll);
        *follow = *scroll == max_scroll;
    }
}

fn submit_input(
    state: &mut WorkbenchState,
    streams: &mut StreamCoordinator,
    ui_tx: &mpsc::UnboundedSender<UiEvent>,
) {
    let text = state.input.take();
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return;
    }

    if let Some(cmd) = parse_slash_command(trimmed) {
        execute_slash_command(cmd, state, streams, ui_tx);
        return;
    }

    let Some(active_key) = state.active.clone() else {
        state.status_line = "no active room selected".to_string();
        return;
    };
    let Some(srv) = state.servers.get(&active_key.server_id) else {
        return;
    };
    let client = FathomClient::new(&srv.target.server_url, srv.target.token.clone());
    let self_actor = srv.self_actor_id();
    let already_joined = srv
        .rooms
        .get(&active_key.room_id)
        .is_some_and(|rs| rs.room.participants.contains(&self_actor));

    state.status_line = "sending...".to_string();
    let tx = ui_tx.clone();
    tokio::spawn(async move {
        let mut events = Vec::new();
        if !already_joined {
            events.push(RoomEventKind::ParticipantAdded {
                target_actor_id: self_actor,
            });
        }
        events.push(RoomEventKind::MessagePosted {
            message_id: new_message_id(),
            content: text,
            in_reply_to: None,
        });
        match client.append_room_events(&active_key.room_id, events).await {
            Ok(_) => {
                let _ = tx.send(UiEvent::Toast("connected".to_string()));
            }
            Err(err) => {
                let _ = tx.send(UiEvent::Toast("send_failed".to_string()));
                let _ = tx.send(UiEvent::RoomNotice {
                    key: active_key,
                    text: format!("[send] failed: {err}"),
                });
            }
        }
    });
}

fn execute_slash_command(
    cmd: SlashCommand,
    state: &mut WorkbenchState,
    streams: &mut StreamCoordinator,
    ui_tx: &mpsc::UnboundedSender<UiEvent>,
) {
    match cmd {
        SlashCommand::Help => {
            state.overlay = Some(Overlay::Help);
        }
        SlashCommand::ServerAdd => {
            open_add_server_wizard(state);
        }
        SlashCommand::ServerStart(maybe_id) => {
            let target_id = maybe_id
                .or_else(|| state.active.as_ref().map(|k| k.server_id.clone()))
                .unwrap_or_else(|| "local".to_string());
            start_local_server_in_bg(state, &target_id, streams, ui_tx);
        }
        SlashCommand::ServerStop(maybe_id) => {
            let target_id = maybe_id
                .or_else(|| state.active.as_ref().map(|k| k.server_id.clone()))
                .unwrap_or_else(|| "local".to_string());
            stop_local_server_in_bg(state, &target_id, streams, ui_tx);
        }
        SlashCommand::Compact(focus) => {
            let Some(active_key) = state.active.clone() else {
                state.status_line = "no active room".to_string();
                return;
            };
            let Some(srv) = state.servers.get(&active_key.server_id) else {
                return;
            };
            let client = FathomClient::new(&srv.target.server_url, srv.target.token.clone());
            state.status_line = "compacting...".to_string();
            let tx = ui_tx.clone();
            tokio::spawn(async move {
                match client
                    .compact_room(
                        &active_key.room_id,
                        CompactRoomRequest {
                            actor_ids: Vec::new(),
                            focus,
                        },
                    )
                    .await
                {
                    Ok(resp) => {
                        let targets: Vec<&str> =
                            resp.targeted_actors.iter().map(ActorId::as_str).collect();
                        let label = if targets.is_empty() {
                            "none".to_string()
                        } else {
                            targets.join(", ")
                        };
                        let _ = tx.send(UiEvent::Toast("connected".to_string()));
                        let _ = tx.send(UiEvent::RoomNotice {
                            key: active_key,
                            text: format!("[compact] requested for: {label}"),
                        });
                    }
                    Err(err) => {
                        let _ = tx.send(UiEvent::Toast("compact_failed".to_string()));
                        let _ = tx.send(UiEvent::RoomNotice {
                            key: active_key,
                            text: format!("[compact] failed: {err}"),
                        });
                    }
                }
            });
        }
        SlashCommand::Search(query) => {
            if query.trim().is_empty() {
                state.status_line = "usage: /search <query>".to_string();
                return;
            }
            let Some(active_key) = state.active.clone() else {
                return;
            };
            let Some(srv) = state.servers.get(&active_key.server_id) else {
                return;
            };
            let client = FathomClient::new(&srv.target.server_url, srv.target.token.clone());
            if let Some(rs) = state.active_room_state_mut() {
                rs.search_query = query.clone();
                rs.searching = true;
            }
            state.center_tab = CenterTab::Search;
            let tx = ui_tx.clone();
            tokio::spawn(async move {
                let res = client
                    .search_room_events(&active_key.room_id, &query, 50)
                    .await
                    .map(|r| r.hits)
                    .map_err(|e| e.to_string());
                let _ = tx.send(UiEvent::SearchCompleted {
                    key: active_key,
                    query,
                    result: res,
                });
            });
        }
        SlashCommand::Cancel(maybe_id) => {
            let Some(active_key) = state.active.clone() else {
                return;
            };
            let target_exec = match maybe_id {
                Some(raw) => Some(ExecutionId::new(raw)),
                None => state.active_room_state().and_then(|rs| {
                    rs.executions_newest_first()
                        .into_iter()
                        .find(|e| !e.status.is_terminal())
                        .map(|e| e.id.clone())
                }),
            };
            let Some(exec_id) = target_exec else {
                state.status_line = "no running execution to cancel".to_string();
                return;
            };
            cancel_execution_in_bg(state, &active_key, exec_id, ui_tx);
        }
        SlashCommand::RoomNew { id, title } => {
            let Some(active_key) = state.active.clone() else {
                state.status_line = "no active server".to_string();
                return;
            };
            let Some(srv) = state.servers.get(&active_key.server_id) else {
                return;
            };
            let server_id = active_key.server_id.clone();
            let client = FathomClient::new(&srv.target.server_url, srv.target.token.clone());
            let self_actor = srv.self_actor_id();
            let room_id = RoomId::new(id);
            state.status_line = format!("creating #{room_id}...");
            let tx = ui_tx.clone();
            let refresh_sid = server_id.clone();
            streams.trigger_refresh(&refresh_sid);
            tokio::spawn(async move {
                match client.create_room(Some(room_id.clone()), &title).await {
                    Ok(room) => {
                        let _ = client
                            .append_room_events(
                                &room.id,
                                vec![RoomEventKind::ParticipantAdded {
                                    target_actor_id: self_actor,
                                }],
                            )
                            .await;
                        let _ = tx.send(UiEvent::Toast(format!(
                            "created {server_id} / #{}",
                            room.id
                        )));
                    }
                    Err(err) => {
                        let _ = tx.send(UiEvent::Toast(format!("room create failed: {err}")));
                    }
                }
            });
        }
        SlashCommand::Unknown(msg) => {
            state.status_line = msg;
        }
    }
}

fn open_add_server_wizard(state: &mut WorkbenchState) {
    let home = state
        .home
        .clone()
        .or_else(|| resolve_fathom_home().ok())
        .unwrap_or_else(|| PathBuf::from(".fathom"));
    state.overlay = Some(Overlay::AddServerWizard(Box::new(WizardState::new(
        &home, true,
    ))));
}

fn toggle_local_server(
    state: &mut WorkbenchState,
    server_id: &str,
    streams: &mut StreamCoordinator,
    ui_tx: &mpsc::UnboundedSender<UiEvent>,
) {
    let Some(srv) = state.servers.get(server_id) else {
        return;
    };
    if !matches!(srv.target.origin, ServerOrigin::Local { .. }) {
        state.status_line = format!("`{server_id}` is a remote server");
        return;
    }
    match srv.status {
        ServerConnStatus::Stopped | ServerConnStatus::Error(_) => {
            start_local_server_in_bg(state, server_id, streams, ui_tx);
        }
        ServerConnStatus::Connected | ServerConnStatus::Connecting => {
            stop_local_server_in_bg(state, server_id, streams, ui_tx);
        }
    }
}

fn start_local_server_in_bg(
    state: &mut WorkbenchState,
    server_id: &str,
    streams: &mut StreamCoordinator,
    ui_tx: &mpsc::UnboundedSender<UiEvent>,
) {
    let Some(home) = state.home.clone() else {
        state.status_line = "cannot start local server in ad-hoc mode".to_string();
        return;
    };
    let sid = server_id.to_string();
    state.set_server_status(&sid, ServerConnStatus::Connecting);
    state.status_line = format!("starting local server `{sid}`...");
    streams.trigger_refresh(&sid);
    let tx = ui_tx.clone();
    tokio::spawn(async move {
        match start_local_server(&home, &sid, None).await {
            Ok(rec) => {
                let target = ServerTarget {
                    id: rec.id.clone(),
                    server_url: format!("http://{}", rec.listen_addr),
                    token: rec.admin_token,
                    actor_id: Some(ActorId::new("admin")),
                    origin: ServerOrigin::Local {
                        db_path: crate::registry::server_db_path(&home, &rec.id),
                        listen_addr: rec.listen_addr,
                        pid: rec.pid,
                    },
                };
                let _ = tx.send(UiEvent::WizardFinished(Ok(target)));
            }
            Err(err) => {
                let _ = tx.send(UiEvent::ServerStatus {
                    server_id: sid,
                    status: ServerConnStatus::Error(err.to_string()),
                });
            }
        }
    });
}

fn stop_local_server_in_bg(
    state: &mut WorkbenchState,
    server_id: &str,
    streams: &mut StreamCoordinator,
    ui_tx: &mpsc::UnboundedSender<UiEvent>,
) {
    let Some(home) = state.home.clone() else {
        state.status_line = "cannot stop server in ad-hoc mode".to_string();
        return;
    };
    let sid = server_id.to_string();
    streams.stop_server(&sid);
    state.set_server_status(&sid, ServerConnStatus::Stopped);
    state.status_line = format!("stopping local server `{sid}`...");
    let tx = ui_tx.clone();
    tokio::spawn(async move {
        match stop_local_server(&home, &sid).await {
            Ok(_) => {
                let _ = tx.send(UiEvent::ServerStopped(sid));
            }
            Err(err) => {
                let _ = tx.send(UiEvent::Toast(format!("stop `{sid}` failed: {err}")));
            }
        }
    });
}

fn cancel_execution_in_bg(
    state: &mut WorkbenchState,
    active_key: &RoomKey,
    execution_id: ExecutionId,
    ui_tx: &mpsc::UnboundedSender<UiEvent>,
) {
    let Some(srv) = state.servers.get(&active_key.server_id) else {
        return;
    };
    let client = FathomClient::new(&srv.target.server_url, srv.target.token.clone());
    let key = active_key.clone();
    let tx = ui_tx.clone();
    tokio::spawn(async move {
        match client.cancel_execution(&execution_id).await {
            Ok(_) => {
                let _ = tx.send(UiEvent::Toast(format!("canceled {execution_id}")));
            }
            Err(err) => {
                let _ = tx.send(UiEvent::RoomNotice {
                    key,
                    text: format!("[cancel] failed for {execution_id}: {err}"),
                });
            }
        }
    });
}

fn request_execution_slice(
    state: &WorkbenchState,
    viewer: &mut ExecutionViewerState,
    ui_tx: &mpsc::UnboundedSender<UiEvent>,
) {
    let Some(srv) = state.servers.get(&viewer.server_id) else {
        return;
    };
    viewer.loading = true;
    let client = FathomClient::new(&srv.target.server_url, srv.target.token.clone());
    let server_id = viewer.server_id.clone();
    let exec_id = viewer.execution_id.clone();
    let stream = viewer.stream;
    let offset = viewer.offset;
    let limit = viewer.limit;
    let tx = ui_tx.clone();
    tokio::spawn(async move {
        let res = match stream {
            PayloadStream::Result => client.read_execution_result(&exec_id, offset, limit).await,
            PayloadStream::Input => client.read_execution_input(&exec_id, offset, limit).await,
        }
        .map_err(|e| e.to_string());
        let _ = tx.send(UiEvent::ExecutionPayloadLoaded {
            server_id,
            execution_id: exec_id,
            stream,
            result: res,
        });
    });
}

pub fn select_and_persist_room(state: &mut WorkbenchState, key: RoomKey) {
    state.select_room(key.clone());
    if let Some(home) = state.home.as_deref() {
        let _ = save_last_active(home, &key.server_id, &key.room_id);
    }
}
