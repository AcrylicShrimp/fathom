use std::collections::BTreeMap;
use std::time::Instant;

use fathom_protocol::{ActorId, ActorRecord, AgentActivityPhase, ExecutionStatus};
use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Wrap};

use crate::registry::ServerOrigin;
use crate::text::{render_markdown_lines, truncate_display_width, wrap_display_lines};
use crate::tui::state::{
    CenterTab, ConversationItem, ExecutionViewerState, FocusPane, Overlay, PayloadStream,
    RoomState, ServerConnStatus, SidebarRow, WorkbenchState,
};
use crate::util::{format_hhmm, now_unix_ms};
use crate::wizard::draw_wizard;

#[derive(Debug, Clone, Copy)]
pub struct LayoutGeometry {
    pub sidebar_area: Option<Rect>,
    pub center_header: Rect,
    pub center_body: Rect,
    pub center_activity: Rect,
    pub center_input: Rect,
    pub center_footer: Rect,
    pub inspector_area: Option<Rect>,
    pub conv_max_scroll: u16,
    pub events_max_scroll: u16,
}

pub fn compute_layout_and_scroll(area: Rect, state: &mut WorkbenchState) -> LayoutGeometry {
    let show_sidebar = state.show_sidebar && area.width >= 72;
    let show_inspector = state.show_inspector && area.width >= 100;

    let mut horiz_constraints = Vec::new();
    if show_sidebar {
        horiz_constraints.push(Constraint::Length(26));
    }
    horiz_constraints.push(Constraint::Min(36));
    if show_inspector {
        horiz_constraints.push(Constraint::Length(34));
    }

    let panes = Layout::default()
        .direction(Direction::Horizontal)
        .constraints(horiz_constraints)
        .split(area);

    let mut pane_idx = 0usize;
    let sidebar_area = if show_sidebar {
        let r = panes[pane_idx];
        pane_idx += 1;
        Some(r)
    } else {
        None
    };
    let center_area = panes[pane_idx];
    pane_idx += 1;
    let inspector_area = if show_inspector {
        Some(panes[pane_idx])
    } else {
        None
    };

    let input_inner_w = center_area.width.saturating_sub(2).max(1);
    let (input_lines, _, _) = state.input.render_lines_and_cursor(input_inner_w);
    let input_box_h = (input_lines.len().clamp(1, 6) + 2) as u16;

    let center_rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(2),
            Constraint::Min(5),
            Constraint::Length(1),
            Constraint::Length(input_box_h),
            Constraint::Length(1),
        ])
        .split(center_area);

    let body_h = center_rows[1].height.saturating_sub(2) as usize;
    let body_w = center_rows[1].width.saturating_sub(2).max(1) as usize;

    let (conv_max_scroll, events_max_scroll) = if let Some(key) = state.active.clone() {
        let (conv_len, events_len) = {
            let Some(srv) = state.servers.get(&key.server_id) else {
                return empty_geom(sidebar_area, center_rows, inspector_area);
            };
            let Some(rs) = srv.rooms.get(&key.room_id) else {
                return empty_geom(sidebar_area, center_rows, inspector_area);
            };
            let conv_lines = build_conversation_lines(rs, &srv.actors, body_w);
            let evt_lines: usize = rs
                .events
                .iter()
                .map(|l| wrap_display_lines(l, body_w).len())
                .sum::<usize>()
                .max(1);
            (conv_lines.len(), evt_lines)
        };

        let conv_max = conv_len.saturating_sub(body_h).min(u16::MAX as usize) as u16;
        let events_max = events_len.saturating_sub(body_h).min(u16::MAX as usize) as u16;

        if let Some(rs) = state.active_room_state_mut() {
            if rs.conv_follow || rs.conv_scroll > conv_max {
                rs.conv_scroll = conv_max;
            }
            if rs.events_follow || rs.events_scroll > events_max {
                rs.events_scroll = events_max;
            }
        }
        (conv_max, events_max)
    } else {
        (0, 0)
    };

    LayoutGeometry {
        sidebar_area,
        center_header: center_rows[0],
        center_body: center_rows[1],
        center_activity: center_rows[2],
        center_input: center_rows[3],
        center_footer: center_rows[4],
        inspector_area,
        conv_max_scroll,
        events_max_scroll,
    }
}

fn empty_geom(
    sidebar_area: Option<Rect>,
    center_rows: std::rc::Rc<[Rect]>,
    inspector_area: Option<Rect>,
) -> LayoutGeometry {
    LayoutGeometry {
        sidebar_area,
        center_header: center_rows[0],
        center_body: center_rows[1],
        center_activity: center_rows[2],
        center_input: center_rows[3],
        center_footer: center_rows[4],
        inspector_area,
        conv_max_scroll: 0,
        events_max_scroll: 0,
    }
}

pub fn draw_workbench(frame: &mut Frame<'_>, geom: &LayoutGeometry, state: &WorkbenchState) {
    if let Some(sidebar_rect) = geom.sidebar_area {
        draw_sidebar(frame, sidebar_rect, state);
    }

    draw_center_header(frame, geom.center_header, state);
    draw_center_body(frame, geom.center_body, state);
    draw_activity_bar(frame, geom.center_activity, state);
    draw_input_box(frame, geom.center_input, state);
    draw_footer(frame, geom.center_footer, state);

    if let Some(inspector_rect) = geom.inspector_area {
        draw_inspector(frame, inspector_rect, state);
    }

    if let Some(overlay) = &state.overlay {
        match overlay {
            Overlay::QuickSwitcher { query, selected } => {
                draw_quick_switcher(frame, frame.area(), state, query.as_str(), *selected);
            }
            Overlay::ExecutionViewer(viewer) => {
                draw_execution_viewer(frame, frame.area(), viewer);
            }
            Overlay::Help => {
                draw_help_overlay(frame, frame.area());
            }
            Overlay::AddServerWizard(wiz) => {
                draw_wizard(frame, frame.area(), wiz);
            }
        }
    }
}

fn pane_border_style(focused: bool) -> Style {
    if focused {
        Style::default().fg(Color::Cyan)
    } else {
        Style::default().fg(Color::DarkGray)
    }
}

fn draw_sidebar(frame: &mut Frame<'_>, area: Rect, state: &WorkbenchState) {
    let focused = state.focus == FocusPane::Sidebar && state.overlay.is_none();
    let block = Block::default()
        .title(" Servers & Rooms ")
        .borders(Borders::ALL)
        .border_style(pane_border_style(focused));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let sections = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(1), Constraint::Length(1)])
        .split(inner);

    let rows = state.sidebar_rows();
    let width = sections[0].width as usize;
    let visible_h = sections[0].height as usize;

    let mut lines = Vec::new();
    for (idx, row) in rows.iter().enumerate() {
        let is_selected = focused && idx == state.sidebar_cursor;
        match row {
            SidebarRow::Server(server_id) => {
                let Some(srv) = state.servers.get(server_id) else {
                    continue;
                };
                let (dot, dot_color) = match &srv.status {
                    ServerConnStatus::Connected => ("●", Color::Green),
                    ServerConnStatus::Connecting => ("↻", Color::Yellow),
                    ServerConnStatus::Stopped => ("○", Color::DarkGray),
                    ServerConnStatus::Error(_) => ("!", Color::Red),
                };
                let tag = match &srv.target.origin {
                    ServerOrigin::Local { .. } => "",
                    ServerOrigin::Remote => " [rem]",
                };
                let label =
                    truncate_display_width(&format!("{server_id}{tag}"), width.saturating_sub(2));
                let mut text_style = Style::default()
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD);
                if is_selected {
                    text_style = text_style.bg(Color::DarkGray);
                }
                lines.push(Line::from(vec![
                    Span::styled(format!("{dot} "), Style::default().fg(dot_color)),
                    Span::styled(label, text_style),
                ]));
            }
            SidebarRow::Room(key) => {
                let Some(rs) = state
                    .servers
                    .get(&key.server_id)
                    .and_then(|s| s.rooms.get(&key.room_id))
                else {
                    continue;
                };
                let is_active = state.active.as_ref() == Some(key);
                let active_execs = rs.active_execution_count();
                let active_agents = rs.agent_activities.len();
                let mut badges = String::new();
                if rs.unread > 0 {
                    badges.push_str(&format!(" ({})", rs.unread));
                }
                if active_agents == 1
                    && let Some(only) = rs.agent_activities.values().next()
                {
                    badges.push_str(&format!(
                        " {}{}",
                        spinner_frame(state.started_at),
                        format_elapsed(only.elapsed_secs())
                    ));
                } else if active_agents > 1 {
                    badges.push_str(&format!(
                        " {}{}",
                        spinner_frame(state.started_at),
                        active_agents
                    ));
                } else if active_execs > 0 {
                    badges.push_str(&format!(" ⚡{active_execs}"));
                }
                let prefix = if is_active { " ▶ #" } else { "   #" };
                let avail = width.saturating_sub(prefix.len() + badges.len());
                let name = truncate_display_width(key.room_id.as_str(), avail.max(3));

                let mut style = if is_active {
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD)
                } else if rs.unread > 0 {
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(Color::Gray)
                };
                if is_selected {
                    style = style.bg(Color::DarkGray).fg(Color::White);
                }

                let mut spans = vec![Span::styled(format!("{prefix}{name}"), style)];
                if !badges.is_empty() {
                    let badge_style = if rs.unread > 0 {
                        Style::default().fg(Color::Yellow)
                    } else if active_agents > 0 {
                        Style::default().fg(Color::Cyan)
                    } else {
                        Style::default().fg(Color::Magenta)
                    };
                    spans.push(Span::styled(badges, badge_style));
                }
                lines.push(Line::from(spans));
            }
        }
    }

    if lines.is_empty() {
        lines.push(Line::from(Span::styled(
            "(no servers)",
            Style::default().fg(Color::DarkGray),
        )));
    }

    let scroll = compute_list_scroll(state.sidebar_cursor, visible_h, lines.len());
    frame.render_widget(Paragraph::new(lines).scroll((scroll, 0)), sections[0]);

    let hint = truncate_display_width("a:add s:start/stop", width);
    frame.render_widget(
        Paragraph::new(Span::styled(hint, Style::default().fg(Color::DarkGray))),
        sections[1],
    );
}

fn draw_center_header(frame: &mut Frame<'_>, area: Rect, state: &WorkbenchState) {
    let width = area.width as usize;
    let header_line = if let (Some(key), Some(srv), Some(rs)) = (
        state.active.as_ref(),
        state.active_server_state(),
        state.active_room_state(),
    ) {
        let title_suffix = if rs.room.title.is_empty() || rs.room.title == key.room_id.as_str() {
            String::new()
        } else {
            format!(" — {}", rs.room.title)
        };
        let ws = if rs.room.workspaces.is_empty() {
            String::new()
        } else {
            let names: Vec<&str> = rs.room.workspaces.keys().map(String::as_str).collect();
            format!(" | ws: {}", names.join(","))
        };
        let active_execs = rs.active_execution_count();
        let exec_tag = if active_execs > 0 {
            format!(" | ⚡{active_execs} running")
        } else {
            String::new()
        };
        let agent_tag = if !rs.agent_activities.is_empty() {
            format!(
                " | {} {} active",
                spinner_frame(state.started_at),
                rs.agent_activities.len()
            )
        } else {
            String::new()
        };
        let turns_tag = rs
            .room
            .max_concurrent_turns
            .map_or_else(String::new, |n| format!(" | turns: {n}"));
        let status_tag = match &srv.status {
            ServerConnStatus::Connected => String::new(),
            ServerConnStatus::Connecting => " [connecting]".to_string(),
            ServerConnStatus::Stopped => " [stopped]".to_string(),
            ServerConnStatus::Error(err) => format!(" [error: {err}]"),
        };

        let left = format!(
            " {} / #{}{}  ({} actors){ws}{turns_tag}{agent_tag}{exec_tag}{status_tag}",
            key.server_id,
            key.room_id,
            title_suffix,
            rs.room.participants.len()
        );
        let right = format!(
            "[{}] ",
            match state.center_tab {
                CenterTab::Conversation => "1:Chat 2:Events 3:Search",
                CenterTab::Events => "1:Chat [2:Events] 3:Search",
                CenterTab::Search => "1:Chat 2:Events [3:Search]",
            }
        );
        let avail_left = width.saturating_sub(right.len() + 1);
        Line::from(vec![
            Span::styled(
                truncate_display_width(&left, avail_left),
                Style::default()
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(" "),
            Span::styled(right, Style::default().fg(Color::Cyan)),
        ])
    } else {
        Line::from(Span::styled(
            " Connecting to servers...",
            Style::default().fg(Color::Yellow),
        ))
    };

    let divider = Line::from(Span::styled(
        "─".repeat(width),
        Style::default().fg(Color::DarkGray),
    ));
    frame.render_widget(Paragraph::new(vec![header_line, divider]), area);
}

fn draw_center_body(frame: &mut Frame<'_>, area: Rect, state: &WorkbenchState) {
    let tab_title = format!(" {} ", state.center_tab.label());
    let block = Block::default()
        .title(tab_title)
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::DarkGray));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let width = inner.width.max(1) as usize;
    let Some(srv) = state.active_server_state() else {
        frame.render_widget(
            Paragraph::new("Select or add a server (`Ctrl+B` sidebar or `/server add`).")
                .style(Style::default().fg(Color::DarkGray)),
            inner,
        );
        return;
    };
    let Some(rs) = state.active_room_state() else {
        let msg = match &srv.status {
            ServerConnStatus::Stopped => {
                "Local server is stopped. Press `s` in sidebar or run `/server start`."
            }
            ServerConnStatus::Error(err) => err.as_str(),
            _ => "Syncing rooms from server...",
        };
        frame.render_widget(
            Paragraph::new(msg.to_string()).wrap(Wrap { trim: false }),
            inner,
        );
        return;
    };

    match state.center_tab {
        CenterTab::Conversation => {
            let lines = build_conversation_lines(rs, &srv.actors, width);
            frame.render_widget(Paragraph::new(lines).scroll((rs.conv_scroll, 0)), inner);
        }
        CenterTab::Events => {
            let mut lines = Vec::new();
            if rs.events.is_empty() {
                lines.push(Line::from(Span::styled(
                    "(no events yet)",
                    Style::default().fg(Color::DarkGray),
                )));
            } else {
                for raw in &rs.events {
                    for w in wrap_display_lines(raw, width) {
                        lines.push(Line::from(Span::styled(
                            w,
                            Style::default().fg(Color::Gray),
                        )));
                    }
                }
            }
            frame.render_widget(Paragraph::new(lines).scroll((rs.events_scroll, 0)), inner);
        }
        CenterTab::Search => {
            let lines = build_search_lines(rs, width);
            frame.render_widget(Paragraph::new(lines), inner);
        }
    }
}

fn build_conversation_lines(
    rs: &RoomState,
    actors: &BTreeMap<ActorId, ActorRecord>,
    width: usize,
) -> Vec<Line<'static>> {
    if rs.conversation.is_empty() {
        return build_empty_room_lines(rs, width);
    }

    let mut lines = Vec::new();
    for item in &rs.conversation {
        match item {
            ConversationItem::Message {
                created_at_unix_ms,
                actor_id,
                content,
                ..
            } => {
                let ts = format_hhmm(*created_at_unix_ms);
                let actor_color = color_for_actor(actor_id.as_str());
                let is_agent = actors
                    .get(actor_id)
                    .is_some_and(|rec| rec.managed_agent.is_some());
                let mut hdr = vec![
                    Span::styled(format!("[{ts}] "), Style::default().fg(Color::DarkGray)),
                    Span::styled(
                        actor_id.to_string(),
                        Style::default()
                            .fg(actor_color)
                            .add_modifier(Modifier::BOLD),
                    ),
                ];
                if is_agent {
                    hdr.push(Span::styled(
                        " [agent]",
                        Style::default().fg(Color::DarkGray),
                    ));
                }
                lines.push(Line::from(hdr));

                let md_width = width.saturating_sub(2).max(1);
                for mut md_line in render_markdown_lines(content, md_width, Style::default()) {
                    let mut indented = Vec::with_capacity(md_line.spans.len() + 1);
                    indented.push(Span::raw("  "));
                    indented.append(&mut md_line.spans);
                    lines.push(Line::from(indented));
                }
                lines.push(Line::from(""));
            }
            ConversationItem::Execution {
                agent_id,
                action_id,
                status,
                summary,
                ..
            } => {
                let (icon, st_color) = execution_status_badge(*status);
                let agent_color = color_for_actor(agent_id.as_str());
                let status_txt = status.as_str();
                let clean_summary = summary.replace('\n', " ");
                let fixed_len =
                    5 + agent_id.as_str().len() + 3 + action_id.len() + 2 + status_txt.len() + 4;
                let summary_avail = width.saturating_sub(fixed_len).min(48);

                let mut spans = vec![
                    Span::styled("  ⚙ ", Style::default().fg(Color::DarkGray)),
                    Span::styled(agent_id.to_string(), Style::default().fg(agent_color)),
                    Span::styled(" · ", Style::default().fg(Color::DarkGray)),
                    Span::styled(action_id.clone(), Style::default().fg(Color::White)),
                    Span::raw(" "),
                    Span::styled(
                        format!("{icon} {status_txt}"),
                        Style::default().fg(st_color),
                    ),
                ];
                if summary_avail >= 4
                    && !clean_summary.trim().is_empty()
                    && clean_summary.trim() != "ok"
                {
                    spans.push(Span::styled(
                        format!(
                            " ({})",
                            truncate_display_width(clean_summary.trim(), summary_avail)
                        ),
                        Style::default().fg(Color::DarkGray),
                    ));
                }
                lines.push(Line::from(spans));
            }
            ConversationItem::Divider { label, .. } => {
                let color = if label.starts_with('⚠') {
                    Color::Yellow
                } else {
                    Color::DarkGray
                };
                for wrapped in wrap_display_lines(label, width) {
                    lines.push(Line::from(Span::styled(
                        wrapped,
                        Style::default().fg(color),
                    )));
                }
            }
        }
    }
    lines
}

fn build_empty_room_lines(rs: &RoomState, width: usize) -> Vec<Line<'static>> {
    if !rs.history_loaded {
        return vec![Line::from(Span::styled(
            "(loading room history...)",
            Style::default().fg(Color::DarkGray),
        ))];
    }
    if rs.room.id.as_str() == "lobby" && rs.room.participants.iter().any(|a| a.as_str() == "fathom")
    {
        let lines_raw = [
            "Fathom Workspace Ready — `#lobby`",
            "",
            "`@fathom` 에이전트가 준비되었습니다 (`harness`, `history`, `memory`, `filesystem`, `shell`).",
            "원하는 작업이나 팀/프로젝트 구성을 대화로 바로 요청해 보세요:",
            "- \"이 폴더(./my-app)를 `workspace://app` 으로 붙이고 Rust 코더 에이전트 만들어 줘\"",
            "- \"새 프로젝트 방 `#backend` 만들고 설계 리뷰 진행해 줘\"",
            "- \"매일 오전 9시에 레포 상태를 요약하는 스케줄 걸어 줘\"",
            "",
            "단축키: `Ctrl+B` 사이드바  `Ctrl+I` 인스펙터  `Ctrl+K` 빠른 이동  `Alt+Enter` 줄바꿈  `/help` 명령어",
        ];
        let mut out = Vec::new();
        for raw in lines_raw {
            for md_line in render_markdown_lines(raw, width, Style::default()) {
                out.push(md_line);
            }
        }
        return out;
    }

    vec![Line::from(Span::styled(
        "(no messages yet — start typing below, or use Ctrl+K / Ctrl+B to switch rooms)",
        Style::default().fg(Color::DarkGray),
    ))]
}

fn build_search_lines(rs: &RoomState, width: usize) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    if rs.searching {
        lines.push(Line::from(Span::styled(
            format!("Searching `{}`...", rs.search_query),
            Style::default().fg(Color::Yellow),
        )));
        return lines;
    }
    if rs.search_query.is_empty() {
        lines.push(Line::from(Span::styled(
            "Run `/search <query>` below to search full-text room message history (FTS5).",
            Style::default().fg(Color::DarkGray),
        )));
        return lines;
    }

    lines.push(Line::from(Span::styled(
        format!(
            "Search results for {:?} ({} hits):",
            rs.search_query,
            rs.search_hits.len()
        ),
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD),
    )));
    lines.push(Line::from(""));

    if rs.search_hits.is_empty() {
        lines.push(Line::from(Span::styled(
            "(no matching messages)",
            Style::default().fg(Color::DarkGray),
        )));
        return lines;
    }

    for hit in &rs.search_hits {
        let ts = format_hhmm(hit.created_at_unix_ms);
        let color = color_for_actor(hit.actor_id.as_str());
        lines.push(Line::from(vec![
            Span::styled(
                format!("#{} {ts} ", hit.seq),
                Style::default().fg(Color::DarkGray),
            ),
            Span::styled(
                hit.actor_id.to_string(),
                Style::default().fg(color).add_modifier(Modifier::BOLD),
            ),
        ]));
        for wrapped in wrap_display_lines(&hit.content, width.saturating_sub(2).max(1)) {
            lines.push(Line::from(format!("  {wrapped}")));
        }
        lines.push(Line::from(""));
    }
    lines
}

fn draw_activity_bar(frame: &mut Frame<'_>, area: Rect, state: &WorkbenchState) {
    let width = area.width as usize;
    if width == 0 {
        return;
    }

    let line = if let (Some(srv), Some(rs)) =
        (state.active_server_state(), state.active_room_state())
    {
        let mut segments: Vec<String> = Vec::new();
        for act in rs.agent_activities.values() {
            let phase_label = match act.phase {
                AgentActivityPhase::Thinking => "thinking".to_string(),
                AgentActivityPhase::RunningTools => match &act.detail {
                    Some(detail) => format!("running {detail}"),
                    None => "running tools".to_string(),
                },
                AgentActivityPhase::Compacting => "compacting".to_string(),
                AgentActivityPhase::Idle => "idle".to_string(),
            };
            segments.push(format!(
                "@{} {} ({})",
                act.actor_id,
                phase_label,
                format_elapsed(act.elapsed_secs())
            ));
        }

        let now_ms = now_unix_ms();
        for exec in rs.executions.values() {
            if exec.status.is_terminal() {
                continue;
            }
            if rs
                .agent_activities
                .get(&exec.agent_id)
                .is_some_and(|act| act.phase == AgentActivityPhase::RunningTools)
            {
                continue;
            }
            let elapsed_secs = ((now_ms - exec.created_at_unix_ms).max(0) as u64) / 1000;
            segments.push(format!(
                "bg @{}·{} ({})",
                exec.agent_id,
                exec.action_id,
                format_elapsed(elapsed_secs)
            ));
        }

        if !segments.is_empty() {
            let spin = spinner_frame(state.started_at);
            let body = truncate_display_width(&segments.join("  ·  "), width.saturating_sub(3));
            Line::from(vec![
                Span::styled(
                    format!(" {spin} "),
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(body, Style::default().fg(Color::Yellow)),
            ])
        } else {
            let (badge, text_style) = match &srv.status {
                ServerConnStatus::Connected => (" ● idle", Style::default().fg(Color::DarkGray)),
                ServerConnStatus::Connecting => {
                    (" ↻ connecting...", Style::default().fg(Color::DarkGray))
                }
                ServerConnStatus::Stopped => {
                    (" ○ server stopped", Style::default().fg(Color::DarkGray))
                }
                ServerConnStatus::Error(_) => (" ! disconnected", Style::default().fg(Color::Red)),
            };
            Line::from(Span::styled(
                truncate_display_width(badge, width),
                text_style,
            ))
        }
    } else {
        Line::from(Span::styled(
            " ○ idle",
            Style::default().fg(Color::DarkGray),
        ))
    };

    frame.render_widget(Paragraph::new(line), area);
}

fn draw_input_box(frame: &mut Frame<'_>, area: Rect, state: &WorkbenchState) {
    let focused = state.focus == FocusPane::Input && state.overlay.is_none();
    let actor_label = state
        .active_server_state()
        .map(|s| s.self_actor_id().to_string())
        .unwrap_or_else(|| "user".to_string());
    let title = format!(" {actor_label} ({}) ", state.status_line);

    let block = Block::default()
        .title(title)
        .borders(Borders::ALL)
        .border_style(pane_border_style(focused));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let inner_w = inner.width.max(1);
    let inner_h = inner.height.max(1);
    let (lines, cx, cy) = state.input.render_lines_and_cursor(inner_w);
    let scroll_y = cy.saturating_sub(inner_h.saturating_sub(1));

    let display_lines: Vec<Line<'static>> = if state.input.is_empty() {
        vec![Line::from(Span::styled(
            "Message or /help (/compact, /search, /room new, /server add)...",
            Style::default().fg(Color::DarkGray),
        ))]
    } else {
        lines.into_iter().map(Line::from).collect()
    };

    frame.render_widget(Paragraph::new(display_lines).scroll((scroll_y, 0)), inner);

    if focused {
        let screen_x = inner
            .x
            .saturating_add(cx)
            .min(inner.right().saturating_sub(1));
        let screen_y = inner
            .y
            .saturating_add(cy.saturating_sub(scroll_y))
            .min(inner.bottom().saturating_sub(1));
        frame.set_cursor_position((screen_x, screen_y));
    }
}

fn draw_footer(frame: &mut Frame<'_>, area: Rect, state: &WorkbenchState) {
    let text = match state.focus {
        FocusPane::Input => {
            "Enter send | Alt+Enter newline | Tab pane | Shift+Tab view | Ctrl+B sidebar | Ctrl+I inspector | Ctrl+K switch | Ctrl+C quit"
        }
        FocusPane::Sidebar => {
            "Sidebar: Up/Down select | Enter join/start | s start/stop | a add server | Tab pane | Esc input | Ctrl+C quit"
        }
        FocusPane::Inspector => {
            "Inspector: Up/Down select exec | Enter inspect output | x cancel running | Tab pane | Esc input | Ctrl+C quit"
        }
    };
    frame.render_widget(
        Paragraph::new(truncate_display_width(text, area.width as usize))
            .style(Style::default().fg(Color::DarkGray)),
        area,
    );
}

fn draw_inspector(frame: &mut Frame<'_>, area: Rect, state: &WorkbenchState) {
    let focused = state.focus == FocusPane::Inspector && state.overlay.is_none();
    let outer = Block::default()
        .title(" Room Inspector ")
        .borders(Borders::ALL)
        .border_style(pane_border_style(focused));
    let inner = outer.inner(area);
    frame.render_widget(outer, area);

    let Some(srv) = state.active_server_state() else {
        return;
    };
    let Some(rs) = state.active_room_state() else {
        return;
    };

    let sections = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(7),
            Constraint::Length(5),
            Constraint::Min(5),
        ])
        .split(inner);

    let width = inner.width as usize;

    // 1. Participants
    let mut part_lines = vec![Line::from(Span::styled(
        format!("Participants ({})", rs.room.participants.len()),
        Style::default()
            .fg(Color::White)
            .add_modifier(Modifier::BOLD),
    ))];
    for actor_id in &rs.room.participants {
        if let Some(act) = rs.agent_activities.get(actor_id) {
            let short_phase = match act.phase {
                AgentActivityPhase::Thinking => "thinking",
                AgentActivityPhase::RunningTools => "tools",
                AgentActivityPhase::Compacting => "compact",
                AgentActivityPhase::Idle => "idle",
            };
            let suffix = format!(" {} {}", short_phase, format_elapsed(act.elapsed_secs()));
            part_lines.push(Line::from(vec![
                Span::styled(
                    format!(" {} ", spinner_frame(state.started_at)),
                    Style::default().fg(Color::Cyan),
                ),
                Span::styled(
                    truncate_display_width(
                        actor_id.as_str(),
                        width.saturating_sub(4 + suffix.len()),
                    ),
                    Style::default().fg(color_for_actor(actor_id.as_str())),
                ),
                Span::styled(suffix, Style::default().fg(Color::Yellow)),
            ]));
        } else {
            let is_agent = srv
                .actors
                .get(actor_id)
                .is_some_and(|rec| rec.managed_agent.is_some());
            let suffix = if is_agent { " [agent]" } else { "" };
            part_lines.push(Line::from(vec![
                Span::styled(" • ", Style::default().fg(Color::DarkGray)),
                Span::styled(
                    truncate_display_width(
                        actor_id.as_str(),
                        width.saturating_sub(4 + suffix.len()),
                    ),
                    Style::default().fg(color_for_actor(actor_id.as_str())),
                ),
                Span::styled(suffix, Style::default().fg(Color::DarkGray)),
            ]));
        }
    }
    frame.render_widget(Paragraph::new(part_lines), sections[0]);

    // 2. Workspaces
    let mut ws_lines = vec![Line::from(Span::styled(
        format!("Workspaces ({})", rs.room.workspaces.len()),
        Style::default()
            .fg(Color::White)
            .add_modifier(Modifier::BOLD),
    ))];
    if rs.room.workspaces.is_empty() {
        ws_lines.push(Line::from(Span::styled(
            " (none attached)",
            Style::default().fg(Color::DarkGray),
        )));
    } else {
        for (alias, ws) in &rs.room.workspaces {
            ws_lines.push(Line::from(Span::styled(
                truncate_display_width(&format!(" ws://{alias} -> {}", ws.workspace_id), width),
                Style::default().fg(Color::Cyan),
            )));
        }
    }
    frame.render_widget(Paragraph::new(ws_lines), sections[1]);

    // 3. Executions
    let execs = rs.executions_newest_first();
    let exec_header = Line::from(Span::styled(
        format!("Executions ({}) [Enter:view x:cancel]", execs.len()),
        Style::default()
            .fg(Color::White)
            .add_modifier(Modifier::BOLD),
    ));
    let mut exec_lines = vec![exec_header];
    if execs.is_empty() {
        exec_lines.push(Line::from(Span::styled(
            " (none yet)",
            Style::default().fg(Color::DarkGray),
        )));
    } else {
        let selected = rs.inspector_selected_exec.min(execs.len() - 1);
        let list_h = sections[2].height.saturating_sub(1) as usize;
        let offset = if selected >= list_h && list_h > 0 {
            selected + 1 - list_h
        } else {
            0
        };
        for (idx, exec) in execs.iter().enumerate().skip(offset).take(list_h.max(1)) {
            let (icon, st_color) = execution_status_badge(exec.status);
            let is_sel = focused && idx == selected;
            let text = truncate_display_width(
                &format!("{} · {}", exec.agent_id, exec.action_id),
                width.saturating_sub(3),
            );
            let mut row_style = Style::default().fg(Color::Gray);
            if is_sel {
                row_style = row_style.bg(Color::DarkGray).fg(Color::White);
            }
            exec_lines.push(Line::from(vec![
                Span::styled(format!(" {icon} "), Style::default().fg(st_color)),
                Span::styled(text, row_style),
            ]));
        }
    }
    frame.render_widget(Paragraph::new(exec_lines), sections[2]);
}

fn draw_quick_switcher(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &WorkbenchState,
    query: &str,
    selected: usize,
) {
    let popup = centered_rect(area, area.width.min(64), area.height.min(18));
    frame.render_widget(Clear, popup);

    let block = Block::default()
        .title(" Quick Switch Room (Ctrl+K) ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Yellow));
    let inner = block.inner(popup);
    frame.render_widget(block, popup);

    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(2), Constraint::Min(1)])
        .split(inner);

    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled("Filter: ", Style::default().fg(Color::Yellow)),
            Span::styled(query.to_string(), Style::default().fg(Color::White)),
        ])),
        rows[0],
    );

    let matches = state.quick_switcher_matches(query);
    let mut lines = Vec::new();
    let sel_clamped = if matches.is_empty() {
        0
    } else {
        selected.min(matches.len() - 1)
    };
    for (idx, (_key, label)) in matches.iter().enumerate() {
        let style = if idx == sel_clamped {
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::White)
        };
        let prefix = if idx == sel_clamped { "▶ " } else { "  " };
        lines.push(Line::from(Span::styled(
            truncate_display_width(&format!("{prefix}{label}"), rows[1].width as usize),
            style,
        )));
    }
    if lines.is_empty() {
        lines.push(Line::from(Span::styled(
            " (no matching rooms)",
            Style::default().fg(Color::DarkGray),
        )));
    }
    let scroll = compute_list_scroll(sel_clamped, rows[1].height as usize, lines.len());
    frame.render_widget(Paragraph::new(lines).scroll((scroll, 0)), rows[1]);
}

fn draw_execution_viewer(frame: &mut Frame<'_>, area: Rect, viewer: &ExecutionViewerState) {
    let popup = centered_rect(
        area,
        area.width.saturating_sub(6).max(40),
        area.height.saturating_sub(4).max(12),
    );
    frame.render_widget(Clear, popup);

    let block = Block::default()
        .title(format!(
            " Execution {} ({}) ",
            viewer.execution_id, viewer.action_id
        ))
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Cyan));
    let inner = block.inner(popup);
    frame.render_widget(block, popup);

    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(2),
            Constraint::Min(3),
            Constraint::Length(1),
        ])
        .split(inner);

    let end_byte = viewer.offset + viewer.content.len();
    let header = Line::from(vec![
        Span::styled(
            format!("stream: {}  ", viewer.stream.as_str()),
            Style::default().fg(Color::Yellow),
        ),
        Span::styled(
            format!("status: {}  ", viewer.status.as_str()),
            Style::default().fg(execution_status_badge(viewer.status).1),
        ),
        Span::styled(
            format!(
                "bytes: {}..{end_byte}/{}",
                viewer.offset, viewer.total_bytes
            ),
            Style::default().fg(Color::DarkGray),
        ),
    ]);
    frame.render_widget(Paragraph::new(header), rows[0]);

    let body_text = if viewer.loading {
        "Loading payload...".to_string()
    } else if viewer.content.is_empty() {
        format!("(empty {} payload)", viewer.stream.as_str())
    } else {
        viewer.content.clone()
    };
    let wrapped: Vec<Line<'static>> = wrap_display_lines(&body_text, rows[1].width.max(1) as usize)
        .into_iter()
        .map(Line::from)
        .collect();
    frame.render_widget(Paragraph::new(wrapped).scroll((viewer.scroll, 0)), rows[1]);

    let next_hint = if viewer.stream == PayloadStream::Result {
        "i:view input | n/p:page | Up/Down/PgUp/PgDn:scroll | Esc:close"
    } else {
        "r:view result | n/p:page | Up/Down/PgUp/PgDn:scroll | Esc:close"
    };
    frame.render_widget(
        Paragraph::new(truncate_display_width(next_hint, rows[2].width as usize))
            .style(Style::default().fg(Color::DarkGray)),
        rows[2],
    );
}

fn draw_help_overlay(frame: &mut Frame<'_>, area: Rect) {
    let popup = centered_rect(area, area.width.min(72), area.height.min(20));
    frame.render_widget(Clear, popup);

    let block = Block::default()
        .title(" Fathom Workbench Help (Esc to close) ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Cyan));
    let inner = block.inner(popup);
    frame.render_widget(block, popup);

    let help_lines = vec![
        "Keybindings:",
        "  Enter / Alt+Enter  Send message / insert newline (also Ctrl+J)",
        "  Tab / Shift+Tab    Cycle focused pane / cycle Chat-Events-Search",
        "  Ctrl+B / Ctrl+I    Toggle left sidebar / right inspector",
        "  Ctrl+K             Quick switch server / room",
        "  PgUp / PgDn        Scroll active viewport (or Alt+Up / Alt+Down)",
        "",
        "Slash Commands:",
        "  /compact [focus]         Compact agent context in active room",
        "  /search <query>          Search room history via SQLite FTS5",
        "  /room new <id> [title]   Create and open a new room",
        "  /cancel [exec_id]        Cancel running execution (latest if omitted)",
        "  /server add              Open Setup Wizard (add local/remote server)",
        "  /server start|stop [id]  Control managed local server daemon",
    ];
    let rendered: Vec<Line<'static>> = help_lines.into_iter().map(Line::from).collect();
    frame.render_widget(Paragraph::new(rendered).wrap(Wrap { trim: false }), inner);
}

fn spinner_frame(started_at: Instant) -> &'static str {
    const FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
    let idx = (started_at.elapsed().as_millis() / 100) as usize % FRAMES.len();
    FRAMES[idx]
}

pub(crate) fn format_elapsed(secs: u64) -> String {
    if secs >= 3600 {
        format!("{}h {:02}m", secs / 3600, (secs % 3600) / 60)
    } else if secs >= 60 {
        format!("{}m {:02}s", secs / 60, secs % 60)
    } else {
        format!("{secs}s")
    }
}

fn execution_status_badge(status: ExecutionStatus) -> (&'static str, Color) {
    match status {
        ExecutionStatus::Pending | ExecutionStatus::Running => ("⏳", Color::Yellow),
        ExecutionStatus::Succeeded => ("✓", Color::Green),
        ExecutionStatus::Failed => ("✗", Color::Red),
        ExecutionStatus::Canceled => ("⊘", Color::DarkGray),
    }
}

fn color_for_actor(actor_id: &str) -> Color {
    if actor_id == "admin" {
        return Color::LightCyan;
    }
    if actor_id == "fathom" {
        return Color::LightGreen;
    }
    const PALETTE: [Color; 6] = [
        Color::Cyan,
        Color::Yellow,
        Color::Magenta,
        Color::LightBlue,
        Color::Green,
        Color::LightRed,
    ];
    let hash: usize = actor_id.bytes().fold(0usize, |acc, b| {
        acc.wrapping_mul(31).wrapping_add(b as usize)
    });
    PALETTE[hash % PALETTE.len()]
}

fn compute_list_scroll(selected: usize, visible_h: usize, total: usize) -> u16 {
    if visible_h == 0 || total <= visible_h {
        return 0;
    }
    let max_scroll = total.saturating_sub(visible_h);
    let target = selected.saturating_sub(visible_h / 2);
    target.min(max_scroll).min(u16::MAX as usize) as u16
}

fn centered_rect(area: Rect, width: u16, height: u16) -> Rect {
    let x = area.x + area.width.saturating_sub(width) / 2;
    let y = area.y + area.height.saturating_sub(height) / 2;
    Rect::new(x, y, width.min(area.width), height.min(area.height))
}
