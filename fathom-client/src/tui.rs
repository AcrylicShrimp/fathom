pub mod input;
pub mod render;
pub mod state;
pub mod stream;

use std::io::{self, IsTerminal};
use std::time::Duration;

use anyhow::{Result, anyhow};
use crossterm::event::{self, Event};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use tokio::sync::mpsc;

pub use state::{WorkbenchOptions, WorkbenchState};

use input::{LoopControl, handle_key_event};
use render::{compute_layout_and_scroll, draw_workbench};
use state::Overlay;
use stream::{StreamCoordinator, UiEvent};

struct TuiTerminalGuard;

impl TuiTerminalGuard {
    fn enter() -> Result<(Self, Terminal<CrosstermBackend<io::Stdout>>)> {
        enable_raw_mode()?;
        let mut stdout = io::stdout();
        execute!(stdout, EnterAlternateScreen)?;
        let backend = CrosstermBackend::new(stdout);
        let terminal = Terminal::new(backend)?;
        Ok((Self, terminal))
    }
}

impl Drop for TuiTerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let mut stdout = io::stdout();
        let _ = execute!(stdout, LeaveAlternateScreen);
        let _ = execute!(stdout, crossterm::cursor::Show);
    }
}

pub async fn run_workbench(options: WorkbenchOptions) -> Result<()> {
    if !io::stdout().is_terminal() {
        return Err(anyhow!(
            "interactive TUI requires a real terminal (TTY); run directly in your shell"
        ));
    }

    let initial_servers = options.initial_servers.clone();
    let mut state = WorkbenchState::new(options);

    let (ui_tx, mut ui_rx) = mpsc::unbounded_channel::<UiEvent>();
    let mut streams = StreamCoordinator::default();
    for target in initial_servers {
        streams.start_server(target, ui_tx.clone());
    }

    let (_guard, mut terminal) = TuiTerminalGuard::enter()?;

    loop {
        while let Ok(item) = ui_rx.try_recv() {
            apply_ui_event(&mut state, &mut streams, &ui_tx, item);
        }

        let size: ratatui::layout::Rect = terminal.size()?.into();
        let geom = compute_layout_and_scroll(size, &mut state);

        terminal.draw(|frame| {
            draw_workbench(frame, &geom, &state);
        })?;

        if !event::poll(Duration::from_millis(50))? {
            continue;
        }
        let Event::Key(key) = event::read()? else {
            continue;
        };
        match handle_key_event(key, &mut state, &geom, &mut streams, &ui_tx) {
            LoopControl::Continue => {}
            LoopControl::Quit => return Ok(()),
        }
    }
}

fn apply_ui_event(
    state: &mut WorkbenchState,
    streams: &mut StreamCoordinator,
    ui_tx: &mpsc::UnboundedSender<UiEvent>,
    event: UiEvent,
) {
    match event {
        UiEvent::ServerStatus { server_id, status } => {
            state.set_server_status(&server_id, status);
        }
        UiEvent::ServerSynced {
            server_id,
            me,
            actors,
            rooms,
            executions,
        } => {
            state.sync_server_metadata(&server_id, me, actors, rooms, executions);
            if state.status_line == "connecting..." {
                state.status_line = "connected".to_string();
            }
        }
        UiEvent::ExecutionsRefreshed {
            server_id,
            executions,
        } => {
            state.update_room_executions(&server_id, executions);
        }
        UiEvent::RoomHistory { key, events } => {
            if let Some(rs) = state
                .servers
                .get_mut(&key.server_id)
                .and_then(|s| s.rooms.get_mut(&key.room_id))
            {
                rs.history_loaded = true;
            }
            for ev in events {
                state.apply_room_event(&key, ev, true);
            }
        }
        UiEvent::RoomLiveEvent { key, event } => {
            state.apply_room_event(&key, event, false);
        }
        UiEvent::RoomAgentActivity { key, activity } => {
            state.apply_agent_activity(&key, activity);
        }
        UiEvent::RoomActivityCleared { key } => {
            state.clear_room_activities(&key);
        }
        UiEvent::RoomNotice { key, text } => {
            if let Some(rs) = state
                .servers
                .get_mut(&key.server_id)
                .and_then(|s| s.rooms.get_mut(&key.room_id))
            {
                rs.push_notice(text);
            }
        }
        UiEvent::SearchCompleted { key, query, result } => {
            if let Some(rs) = state
                .servers
                .get_mut(&key.server_id)
                .and_then(|s| s.rooms.get_mut(&key.room_id))
                && rs.search_query == query
            {
                rs.searching = false;
                match result {
                    Ok(hits) => {
                        rs.search_hits = hits;
                        state.status_line = format!("{} search hits", rs.search_hits.len());
                    }
                    Err(err) => {
                        rs.search_hits.clear();
                        state.status_line = format!("search failed: {err}");
                    }
                }
            }
        }
        UiEvent::ExecutionPayloadLoaded {
            server_id,
            execution_id,
            stream,
            result,
        } => {
            if let Some(Overlay::ExecutionViewer(viewer)) = &mut state.overlay
                && viewer.server_id == server_id
                && viewer.execution_id == execution_id
                && viewer.stream == stream
            {
                viewer.loading = false;
                match result {
                    Ok(slice) => {
                        viewer.total_bytes = slice.total_bytes;
                        viewer.offset = slice.offset;
                        viewer.next_offset = slice.next_offset;
                        viewer.content = slice.content;
                    }
                    Err(err) => {
                        viewer.content = format!("Failed to load payload: {err}");
                    }
                }
            }
        }
        UiEvent::Toast(msg) => {
            state.status_line = msg;
        }
        UiEvent::WizardFinished(result) => match result {
            Ok(target) => {
                let server_id = target.id.clone();
                state.overlay = None;
                state.upsert_server(target.clone());
                streams.start_server(target, ui_tx.clone());
                state.status_line = format!("added server `{server_id}`");
            }
            Err(err) => {
                if let Some(Overlay::AddServerWizard(wiz)) = &mut state.overlay {
                    wiz.busy = false;
                    wiz.status_msg = None;
                    wiz.error_msg = Some(err);
                } else {
                    state.status_line = format!("server start failed: {err}");
                }
            }
        },
        UiEvent::ServerStopped(server_id) => {
            state.set_server_status(&server_id, state::ServerConnStatus::Stopped);
            state.status_line = format!("stopped `{server_id}`");
        }
    }
}
