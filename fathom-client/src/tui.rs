use std::io::{self, IsTerminal};
use std::time::Duration;

use anyhow::{Result, anyhow};
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use fathom_protocol::{
    ActorId, CompactRoomRequest, Room, RoomEvent, RoomEventKind, RoomId, RoomStreamFrame,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::widgets::{Block, Borders, Paragraph, Wrap};
use tokio::sync::mpsc;

use crate::ClientConfig;
use crate::api::{FathomClient, StreamUpdate, wait_for_server};
use crate::util::{format_event_line, new_message_id};

const MAX_LINES: usize = 5_000;

#[derive(Clone, Copy, PartialEq, Eq)]
enum ActiveTab {
    Conversation,
    Events,
}

#[derive(Default)]
struct LineBuffer {
    lines: Vec<String>,
    scroll: u16,
    follow: bool,
}

impl LineBuffer {
    fn new() -> Self {
        Self {
            lines: Vec::new(),
            scroll: 0,
            follow: true,
        }
    }

    fn push_line(&mut self, line: String) {
        self.lines.push(line);
        if self.lines.len() > MAX_LINES {
            let drop_count = self.lines.len() - MAX_LINES;
            self.lines.drain(0..drop_count);
            self.scroll = self.scroll.saturating_sub(drop_count as u16);
        }
    }

    fn rendered_text(&self, width: u16) -> String {
        if self.lines.is_empty() {
            "(no events yet)".to_string()
        } else {
            wrap_lines(&self.lines.join("\n"), width).join("\n")
        }
    }

    fn max_scroll(&self, height: u16, width: u16) -> u16 {
        if height == 0 {
            return 0;
        }
        let content = if self.lines.is_empty() {
            "(no events yet)".to_string()
        } else {
            self.lines.join("\n")
        };
        wrap_lines(&content, width)
            .len()
            .saturating_sub(height as usize)
            .min(u16::MAX as usize) as u16
    }

    fn sync_scroll(&mut self, height: u16, width: u16) {
        let max_scroll = self.max_scroll(height, width);
        if self.follow || self.scroll > max_scroll {
            self.scroll = max_scroll;
        }
    }

    fn scroll_up(&mut self, amount: u16) {
        self.follow = false;
        self.scroll = self.scroll.saturating_sub(amount);
    }

    fn scroll_down(&mut self, amount: u16, height: u16, width: u16) {
        let max_scroll = self.max_scroll(height, width);
        self.scroll = self.scroll.saturating_add(amount).min(max_scroll);
        self.follow = self.scroll == max_scroll;
    }
}

struct App {
    room_id: RoomId,
    actor_id: ActorId,
    input: String,
    status: String,
    active_tab: ActiveTab,
    conversation: LineBuffer,
    events: LineBuffer,
}

impl App {
    fn new(room_id: RoomId, actor_id: ActorId) -> Self {
        Self {
            room_id,
            actor_id,
            input: String::new(),
            status: "connected".to_string(),
            active_tab: ActiveTab::Conversation,
            conversation: LineBuffer::new(),
            events: LineBuffer::new(),
        }
    }

    fn active_buffer_mut(&mut self) -> &mut LineBuffer {
        match self.active_tab {
            ActiveTab::Conversation => &mut self.conversation,
            ActiveTab::Events => &mut self.events,
        }
    }

    fn push_room_event(&mut self, event: &RoomEvent) {
        self.events.push_line(format_event_line(event));
        if let RoomEventKind::MessagePosted { content, .. } = &event.kind {
            self.conversation
                .push_line(format!("[{}] {}", event.actor_id, content));
        } else if let RoomEventKind::ConfigRollback {
            rolled_back_gen_id,
            restored_gen_id,
            reason,
            ..
        } = &event.kind
        {
            self.conversation.push_line(format!(
                "[system] ConfigRollback {rolled_back_gen_id} -> {restored_gen_id}: {reason}"
            ));
        }
    }

    fn push_notice(&mut self, msg: String) {
        self.events.push_line(msg.clone());
        self.conversation.push_line(msg);
    }

    fn switch_tab(&mut self) {
        self.active_tab = match self.active_tab {
            ActiveTab::Conversation => ActiveTab::Events,
            ActiveTab::Events => ActiveTab::Conversation,
        };
    }
}

enum UiEvent {
    Stream(StreamUpdate),
    Status(String),
}

pub async fn run_tui(config: ClientConfig) -> Result<()> {
    if !io::stdout().is_terminal() {
        return Err(anyhow!(
            "interactive TUI requires a real terminal (TTY); run directly in your shell"
        ));
    }

    wait_for_server(&config.server_url, Duration::from_secs(12)).await?;
    let client = FathomClient::new(&config.server_url, config.token);
    let room = resolve_and_join_room(&client, &config.actor_id, config.room_id).await?;
    let history = client.list_room_events(&room.id, 0, 200).await?;

    let mut app = App::new(room.id.clone(), config.actor_id.clone());
    app.push_notice(format!(
        "[local] room={} actor={}",
        room.id, config.actor_id
    ));
    for event in &history {
        app.push_room_event(event);
    }

    let (ui_tx, mut ui_rx) = mpsc::unbounded_channel::<UiEvent>();
    let stream_client = client.clone();
    let stream_room_id = room.id.clone();
    let stream_tx = ui_tx.clone();
    tokio::spawn(async move {
        let (raw_tx, mut raw_rx) = mpsc::unbounded_channel::<StreamUpdate>();
        let forward_tx = stream_tx.clone();
        tokio::spawn(async move {
            while let Some(update) = raw_rx.recv().await {
                if forward_tx.send(UiEvent::Stream(update)).is_err() {
                    break;
                }
            }
        });
        if let Err(err) = stream_client
            .stream_room_events(&stream_room_id, raw_tx)
            .await
        {
            let _ = stream_tx.send(UiEvent::Stream(StreamUpdate::Notice(format!(
                "[stream] error: {err}"
            ))));
        }
    });

    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    let result = run_event_loop(&client, &mut app, &ui_tx, &mut ui_rx, &mut terminal).await;

    disable_raw_mode()?;
    execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
    terminal.show_cursor()?;

    result
}

async fn resolve_and_join_room(
    client: &FathomClient,
    actor_id: &ActorId,
    requested_room: Option<RoomId>,
) -> Result<Room> {
    let room = match requested_room {
        Some(room_id) => match client.get_room(&room_id).await? {
            Some(existing) => existing,
            None => {
                let title = room_id.as_str().to_string();
                client.create_room(Some(room_id), &title).await?
            }
        },
        None => {
            let rooms = client.list_rooms().await?;
            if let Some(lobby) = rooms.into_iter().find(|r| r.id.as_str() == "lobby") {
                lobby
            } else {
                client
                    .create_room(Some(RoomId::new("lobby")), "Lobby")
                    .await?
            }
        }
    };

    if !room.participants.contains(actor_id) {
        let _ = client
            .append_room_events(
                &room.id,
                vec![RoomEventKind::ParticipantAdded {
                    target_actor_id: actor_id.clone(),
                }],
            )
            .await?;
    }

    Ok(room)
}

async fn run_event_loop(
    client: &FathomClient,
    app: &mut App,
    ui_tx: &mpsc::UnboundedSender<UiEvent>,
    ui_rx: &mut mpsc::UnboundedReceiver<UiEvent>,
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
) -> Result<()> {
    let mut seen_seq = 0u64;

    loop {
        while let Ok(item) = ui_rx.try_recv() {
            match item {
                UiEvent::Stream(StreamUpdate::Frame(RoomStreamFrame::Event { event })) => {
                    if event.seq > seen_seq {
                        seen_seq = event.seq;
                        app.push_room_event(&event);
                    }
                }
                UiEvent::Stream(StreamUpdate::Frame(RoomStreamFrame::Lagged { skipped })) => {
                    app.push_notice(format!("[stream] lagged, skipped {skipped} events"));
                }
                UiEvent::Stream(StreamUpdate::Notice(msg)) => {
                    app.push_notice(msg);
                }
                UiEvent::Status(status) => {
                    app.status = status;
                }
            }
        }

        let area: Rect = terminal.size()?.into();
        let rows = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Min(5),
                Constraint::Length(3),
                Constraint::Length(1),
            ])
            .split(area);
        let vp_height = rows[0].height.saturating_sub(2);
        let vp_width = rows[0].width.saturating_sub(2).max(1);
        app.active_buffer_mut().sync_scroll(vp_height, vp_width);

        terminal.draw(|frame| {
            let tab_name = match app.active_tab {
                ActiveTab::Conversation => "Conversation",
                ActiveTab::Events => "Events",
            };
            let title = format!("Fathom Room: {} [{}]", app.room_id, tab_name);
            let buf = match app.active_tab {
                ActiveTab::Conversation => &app.conversation,
                ActiveTab::Events => &app.events,
            };
            let body = Paragraph::new(buf.rendered_text(vp_width))
                .scroll((buf.scroll, 0))
                .block(Block::default().title(title).borders(Borders::ALL));
            frame.render_widget(body, rows[0]);

            let input = Paragraph::new(app.input.as_str()).block(
                Block::default()
                    .title(format!("{} ({})", app.actor_id, app.status))
                    .borders(Borders::ALL),
            );
            frame.render_widget(input, rows[1]);

            let footer = Paragraph::new(
                "Shift+Tab switch tab | Enter post (/compact [focus]) | Up/Down/PgUp/PgDn scroll | Esc clear | Ctrl+C quit",
            )
            .wrap(Wrap { trim: false });
            frame.render_widget(footer, rows[2]);

            let cursor_x = rows[1]
                .x
                .saturating_add(1)
                .saturating_add(app.input.chars().count() as u16);
            let cursor_y = rows[1].y.saturating_add(1);
            frame.set_cursor_position((cursor_x, cursor_y));
        })?;

        if !event::poll(Duration::from_millis(60))? {
            continue;
        }
        let Event::Key(key) = event::read()? else {
            continue;
        };
        if key.kind != KeyEventKind::Press {
            continue;
        }

        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            return Ok(());
        }

        let page = vp_height.max(1);
        match key.code {
            KeyCode::BackTab => app.switch_tab(),
            KeyCode::Up => app.active_buffer_mut().scroll_up(1),
            KeyCode::Down => app.active_buffer_mut().scroll_down(1, vp_height, vp_width),
            KeyCode::PageUp => app.active_buffer_mut().scroll_up(page),
            KeyCode::PageDown => app
                .active_buffer_mut()
                .scroll_down(page, vp_height, vp_width),
            KeyCode::Esc => app.input.clear(),
            KeyCode::Backspace => {
                app.input.pop();
            }
            KeyCode::Enter => {
                let text = std::mem::take(&mut app.input);
                let trimmed = text.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let post_client = client.clone();
                let room_id = app.room_id.clone();
                let tx = ui_tx.clone();
                if let Some(focus) = parse_compact_command(trimmed) {
                    app.status = "compacting".to_string();
                    tokio::spawn(async move {
                        let result = post_client
                            .compact_room(
                                &room_id,
                                CompactRoomRequest {
                                    actor_ids: Vec::new(),
                                    focus,
                                },
                            )
                            .await;
                        match result {
                            Ok(resp) => {
                                let _ = tx.send(UiEvent::Status("connected".to_string()));
                                let targets = if resp.targeted_actors.is_empty() {
                                    "none".to_string()
                                } else {
                                    resp.targeted_actors
                                        .iter()
                                        .map(ActorId::as_str)
                                        .collect::<Vec<_>>()
                                        .join(", ")
                                };
                                let _ = tx.send(UiEvent::Stream(StreamUpdate::Notice(format!(
                                    "[compact] requested for: {targets}"
                                ))));
                            }
                            Err(err) => {
                                let _ = tx.send(UiEvent::Status("compact_failed".to_string()));
                                let _ = tx.send(UiEvent::Stream(StreamUpdate::Notice(format!(
                                    "[compact] failed: {err}"
                                ))));
                            }
                        }
                    });
                    continue;
                }
                app.status = "sending".to_string();
                tokio::spawn(async move {
                    let result = post_client
                        .append_room_events(
                            &room_id,
                            vec![RoomEventKind::MessagePosted {
                                message_id: new_message_id(),
                                content: text,
                                in_reply_to: None,
                            }],
                        )
                        .await;
                    match result {
                        Ok(_) => {
                            let _ = tx.send(UiEvent::Status("connected".to_string()));
                        }
                        Err(err) => {
                            let _ = tx.send(UiEvent::Status("send_failed".to_string()));
                            let _ = tx.send(UiEvent::Stream(StreamUpdate::Notice(format!(
                                "[send] failed: {err}"
                            ))));
                        }
                    }
                });
            }
            KeyCode::Char(ch) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                app.input.push(ch);
            }
            _ => {}
        }
    }
}

fn parse_compact_command(trimmed: &str) -> Option<Option<String>> {
    if trimmed == "/compact" {
        return Some(None);
    }
    trimmed
        .strip_prefix("/compact ")
        .map(|rest| Some(rest.trim().to_string()).filter(|s| !s.is_empty()))
}

fn wrap_lines(source: &str, width: u16) -> Vec<String> {
    let width = usize::from(width.max(1));
    let mut wrapped = Vec::new();
    for line in source.split('\n') {
        if line.is_empty() {
            wrapped.push(String::new());
            continue;
        }
        let mut current = String::new();
        let mut count = 0usize;
        for ch in line.chars() {
            if count == width {
                wrapped.push(current);
                current = String::new();
                count = 0;
            }
            current.push(ch);
            count += 1;
        }
        wrapped.push(current);
    }
    if wrapped.is_empty() {
        wrapped.push(String::new());
    }
    wrapped
}
