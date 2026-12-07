use std::io::{self, IsTerminal};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Wrap};
use ratatui::{Frame, Terminal};
use tokio::sync::mpsc;

use fathom_protocol::{
    BUILTIN_PROVIDER_TEMPLATES, ModelProvider, ProbeModelRequest, ProviderTemplate,
};

use crate::api::FathomClient;
use crate::bootstrap::{StarterBootstrapConfig, bootstrap_server_with_starter_agent};
use crate::registry::{
    RemoteServerProfile, ServerOrigin, ServerTarget, load_local_server, next_available_local_port,
    next_available_local_server_id, server_db_path, server_env_path, upsert_dotenv_var,
    upsert_remote_server, validate_server_id,
};
use crate::server_ctl::{is_pid_alive, start_local_server, stop_local_server};
use crate::text::{TextEditor, display_width, truncate_display_width};
use crate::util::now_unix_ms;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WizardOutcome {
    Added(ServerTarget),
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WizardScreen {
    ChooseMode,
    LocalServerForm,
    LocalModelForm,
    RemoteForm,
}

#[derive(Debug, Clone)]
pub struct WizardState {
    pub home: PathBuf,
    pub allow_cancel: bool,
    pub screen: WizardScreen,
    pub mode_idx: usize,
    pub template_idx: usize,
    pub local_server_focus: usize,
    pub local_model_focus: usize,
    pub local_id: TextEditor,
    pub local_addr: TextEditor,
    pub base_url: TextEditor,
    pub model: TextEditor,
    pub api_key_env: TextEditor,
    pub api_key_val: TextEditor,
    pub remote_focus: usize,
    pub remote_url: TextEditor,
    pub remote_token: TextEditor,
    pub remote_id: TextEditor,
    pub reveal_secrets: bool,
    pub status_msg: Option<String>,
    pub error_msg: Option<String>,
    pub busy: bool,
}

impl WizardState {
    pub fn new(home: &Path, allow_cancel: bool) -> Self {
        let default_id = next_available_local_server_id(home).unwrap_or_else(|_| "local".into());
        let default_port = next_available_local_port(home);
        let default_addr = if default_port == 0 {
            "127.0.0.1:7700".to_string()
        } else {
            format!("127.0.0.1:{default_port}")
        };
        let tmpl = &BUILTIN_PROVIDER_TEMPLATES[0];

        Self {
            home: home.to_path_buf(),
            allow_cancel,
            screen: WizardScreen::ChooseMode,
            mode_idx: 0,
            template_idx: 0,
            local_server_focus: 0,
            local_model_focus: 0,
            local_id: TextEditor::with_text(default_id),
            local_addr: TextEditor::with_text(default_addr),
            base_url: TextEditor::with_text(tmpl.default_base_url),
            model: TextEditor::new(),
            api_key_env: TextEditor::with_text(tmpl.default_api_key_env),
            api_key_val: TextEditor::new(),
            remote_focus: 0,
            remote_url: TextEditor::with_text("http://127.0.0.1:7700"),
            remote_token: TextEditor::new(),
            remote_id: TextEditor::new(),
            reveal_secrets: false,
            status_msg: None,
            error_msg: None,
            busy: false,
        }
    }

    pub fn provider_template(&self) -> &'static ProviderTemplate {
        &BUILTIN_PROVIDER_TEMPLATES[self.template_idx.min(BUILTIN_PROVIDER_TEMPLATES.len() - 1)]
    }

    fn apply_template(&mut self, idx: usize) {
        self.template_idx = idx % BUILTIN_PROVIDER_TEMPLATES.len();
        let tmpl = self.provider_template();
        self.base_url.set_text(tmpl.default_base_url);
        self.api_key_env.set_text(tmpl.default_api_key_env);
        self.error_msg = None;
    }

    fn active_local_server_editor_mut(&mut self) -> Option<&mut TextEditor> {
        match self.local_server_focus {
            0 => Some(&mut self.local_id),
            1 => Some(&mut self.local_addr),
            _ => None,
        }
    }

    fn active_local_model_editor_mut(&mut self) -> Option<&mut TextEditor> {
        match self.local_model_focus {
            1 => Some(&mut self.base_url),
            2 => Some(&mut self.model),
            3 => Some(&mut self.api_key_env),
            4 => Some(&mut self.api_key_val),
            _ => None,
        }
    }

    fn active_remote_editor_mut(&mut self) -> Option<&mut TextEditor> {
        match self.remote_focus {
            0 => Some(&mut self.remote_url),
            1 => Some(&mut self.remote_token),
            2 => Some(&mut self.remote_id),
            _ => None,
        }
    }
}

pub enum WizardCommand {
    Continue,
    SubmitLocal { verify_model: bool },
    SubmitRemote,
    Cancel,
}

pub fn handle_wizard_key(state: &mut WizardState, key: KeyEvent) -> WizardCommand {
    if key.kind != KeyEventKind::Press || state.busy {
        return WizardCommand::Continue;
    }
    state.error_msg = None;

    if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
        return WizardCommand::Cancel;
    }

    match state.screen {
        WizardScreen::ChooseMode => match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                state.mode_idx = state.mode_idx.saturating_sub(1);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                state.mode_idx = (state.mode_idx + 1).min(1);
            }
            KeyCode::Enter => {
                state.screen = if state.mode_idx == 0 {
                    WizardScreen::LocalServerForm
                } else {
                    WizardScreen::RemoteForm
                };
            }
            KeyCode::Esc if state.allow_cancel => return WizardCommand::Cancel,
            _ => {}
        },
        WizardScreen::LocalServerForm => match key.code {
            KeyCode::Esc => {
                state.screen = WizardScreen::ChooseMode;
                state.status_msg = None;
            }
            KeyCode::Tab | KeyCode::Down => {
                state.local_server_focus = (state.local_server_focus + 1) % 2;
            }
            KeyCode::BackTab | KeyCode::Up => {
                state.local_server_focus = (state.local_server_focus + 1) % 2;
            }
            KeyCode::Enter => match validate_local_server_fields(state) {
                Ok(_) => {
                    state.screen = WizardScreen::LocalModelForm;
                    state.status_msg = None;
                }
                Err(err) => {
                    state.error_msg = Some(err.to_string());
                }
            },
            _ => {
                if let Some(editor) = state.active_local_server_editor_mut() {
                    apply_editor_key(editor, key);
                }
            }
        },
        WizardScreen::LocalModelForm => {
            if key.code == KeyCode::Char('r') && key.modifiers.contains(KeyModifiers::CONTROL) {
                state.reveal_secrets = !state.reveal_secrets;
                return WizardCommand::Continue;
            }
            if key.code == KeyCode::Char('s') && key.modifiers.contains(KeyModifiers::CONTROL) {
                return WizardCommand::SubmitLocal {
                    verify_model: false,
                };
            }
            match key.code {
                KeyCode::Esc => {
                    state.screen = WizardScreen::LocalServerForm;
                    state.status_msg = None;
                }
                KeyCode::Tab | KeyCode::Down => {
                    state.local_model_focus = (state.local_model_focus + 1) % 5;
                }
                KeyCode::BackTab | KeyCode::Up => {
                    state.local_model_focus = (state.local_model_focus + 4) % 5;
                }
                KeyCode::Enter => {
                    return WizardCommand::SubmitLocal { verify_model: true };
                }
                KeyCode::Left if state.local_model_focus == 0 => {
                    let count = BUILTIN_PROVIDER_TEMPLATES.len();
                    let prev = (state.template_idx + count - 1) % count;
                    state.apply_template(prev);
                }
                KeyCode::Right if state.local_model_focus == 0 => {
                    let next = (state.template_idx + 1) % BUILTIN_PROVIDER_TEMPLATES.len();
                    state.apply_template(next);
                }
                _ => {
                    if let Some(editor) = state.active_local_model_editor_mut() {
                        apply_editor_key(editor, key);
                    }
                }
            }
        }
        WizardScreen::RemoteForm => {
            if key.code == KeyCode::Char('r') && key.modifiers.contains(KeyModifiers::CONTROL) {
                state.reveal_secrets = !state.reveal_secrets;
                return WizardCommand::Continue;
            }
            match key.code {
                KeyCode::Esc => {
                    state.screen = WizardScreen::ChooseMode;
                    state.status_msg = None;
                }
                KeyCode::Tab | KeyCode::Down => {
                    state.remote_focus = (state.remote_focus + 1) % 3;
                }
                KeyCode::BackTab | KeyCode::Up => {
                    state.remote_focus = (state.remote_focus + 2) % 3;
                }
                KeyCode::Enter => return WizardCommand::SubmitRemote,
                _ => {
                    if let Some(editor) = state.active_remote_editor_mut() {
                        apply_editor_key(editor, key);
                    }
                }
            }
        }
    }

    WizardCommand::Continue
}

fn validate_local_server_fields(state: &WizardState) -> Result<(String, SocketAddr)> {
    let id = state.local_id.as_str().trim().to_string();
    validate_server_id(&id)?;

    let addr: SocketAddr = state
        .local_addr
        .as_str()
        .trim()
        .parse()
        .map_err(|_| anyhow!("listen address must be host:port (e.g. 127.0.0.1:7700)"))?;
    Ok((id, addr))
}

fn apply_editor_key(editor: &mut TextEditor, key: KeyEvent) {
    if key.modifiers.contains(KeyModifiers::CONTROL) {
        match key.code {
            KeyCode::Char('u') => editor.clear_to_line_start(),
            KeyCode::Char('w') => editor.delete_prev_word(),
            KeyCode::Char('a') => editor.move_home(),
            KeyCode::Char('e') => editor.move_end(),
            _ => {}
        }
        return;
    }
    match key.code {
        KeyCode::Left => editor.move_left(),
        KeyCode::Right => editor.move_right(),
        KeyCode::Home => editor.move_home(),
        KeyCode::End => editor.move_end(),
        KeyCode::Backspace => editor.backspace(),
        KeyCode::Delete => editor.delete(),
        KeyCode::Char(ch) => editor.insert_char(ch),
        _ => {}
    }
}

pub async fn execute_local_wizard_submit(
    state: &WizardState,
    verify_model: bool,
) -> Result<ServerTarget> {
    let (id, addr) = validate_local_server_fields(state)?;

    let base_url = state.base_url.as_str().trim().to_string();
    if base_url.is_empty() {
        bail!("model base URL must not be empty");
    }
    let model = state.model.as_str().trim().to_string();
    if model.is_empty() {
        bail!("model name must not be empty");
    }

    let api_key_env_trimmed = state.api_key_env.as_str().trim().to_string();
    let api_key_val_trimmed = state.api_key_val.as_str().trim().to_string();
    let api_key_env = (!api_key_env_trimmed.is_empty()).then_some(api_key_env_trimmed.clone());

    let effective_key = if !api_key_val_trimmed.is_empty() {
        Some(api_key_val_trimmed.clone())
    } else if let Some(env_name) = api_key_env.as_deref() {
        std::env::var(env_name)
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    } else {
        None
    };

    if !api_key_val_trimmed.is_empty() {
        let env_name = api_key_env
            .as_deref()
            .ok_or_else(|| anyhow!("specify API Key Env name when providing an API key value"))?;
        upsert_dotenv_var(
            &server_env_path(&state.home, &id),
            env_name,
            &api_key_val_trimmed,
        )?;
        if let Some(existing) = load_local_server(&state.home, &id)?
            && existing.pid.is_some_and(is_pid_alive)
        {
            let _ = stop_local_server(&state.home, &id).await?;
        }
    }

    let rec = start_local_server(&state.home, &id, Some(addr)).await?;
    let server_url = format!("http://{}", rec.listen_addr);
    let client = FathomClient::new(&server_url, rec.admin_token.clone());

    let tmpl = state.provider_template();
    if verify_model {
        client
            .probe_model(&ProbeModelRequest {
                api: tmpl.api,
                base_url: base_url.clone(),
                model: model.clone(),
                api_key_env: api_key_env.clone(),
                api_key: effective_key,
            })
            .await?;
    }

    let provider = ModelProvider {
        id: tmpl.id.to_string(),
        api: tmpl.api,
        base_url,
        api_key_env,
        catalog_provider: tmpl.catalog_provider.map(str::to_string),
    };
    let _room = bootstrap_server_with_starter_agent(
        &client,
        &StarterBootstrapConfig {
            provider,
            model,
            default_reasoning_effort: None,
            context_window: None,
            sync_catalog: true,
        },
    )
    .await?;

    Ok(ServerTarget {
        id: rec.id.clone(),
        server_url,
        token: rec.admin_token,
        actor_id: Some(fathom_protocol::ActorId::new("admin")),
        origin: ServerOrigin::Local {
            db_path: server_db_path(&state.home, &rec.id),
            listen_addr: rec.listen_addr,
            pid: rec.pid,
        },
    })
}

pub async fn execute_remote_wizard_submit(state: &WizardState) -> Result<ServerTarget> {
    let raw_url = state.remote_url.as_str().trim();
    if raw_url.is_empty() {
        bail!("server URL must not be empty");
    }
    let server_url = if raw_url.starts_with("http://") || raw_url.starts_with("https://") {
        raw_url.trim_end_matches('/').to_string()
    } else {
        format!("http://{}", raw_url.trim_end_matches('/'))
    };

    let token = state.remote_token.as_str().trim().to_string();
    if token.is_empty() {
        bail!("bearer token must not be empty");
    }

    let id = {
        let typed = state.remote_id.as_str().trim();
        if typed.is_empty() {
            derive_remote_id_from_url(&server_url)
        } else {
            typed.to_string()
        }
    };
    validate_server_id(&id)?;

    let client = FathomClient::new(&server_url, token.clone());
    let _health = client.health().await?;
    let me = client.me().await?;

    upsert_remote_server(
        &state.home,
        RemoteServerProfile {
            id: id.clone(),
            server_url: server_url.clone(),
            token: token.clone(),
            actor_id: me.actor.id.clone(),
            created_at_unix_ms: now_unix_ms(),
        },
    )?;

    Ok(ServerTarget {
        id,
        server_url,
        token,
        actor_id: Some(me.actor.id),
        origin: ServerOrigin::Remote,
    })
}

fn derive_remote_id_from_url(url: &str) -> String {
    let without_scheme = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .unwrap_or(url);
    let host_port = without_scheme.split('/').next().unwrap_or("remote");
    let sanitized: String = host_port
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .take(40)
        .collect();
    let trimmed = sanitized.trim_matches('-');
    if trimmed.is_empty() {
        "remote".to_string()
    } else {
        trimmed.to_string()
    }
}

pub fn draw_wizard(frame: &mut Frame<'_>, area: Rect, state: &WizardState) {
    let box_width = area.width.min(82);
    let box_height = match state.screen {
        WizardScreen::ChooseMode => area.height.min(18),
        WizardScreen::LocalServerForm => area.height.min(16),
        WizardScreen::LocalModelForm => area.height.min(23),
        WizardScreen::RemoteForm => area.height.min(19),
    };
    let popup = centered_rect(area, box_width, box_height);
    frame.render_widget(Clear, popup);

    let outer = Block::default()
        .title(" Fathom Setup Wizard ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Cyan));
    let inner = outer.inner(popup);
    frame.render_widget(outer, popup);

    match state.screen {
        WizardScreen::ChooseMode => draw_choose_mode(frame, inner, state),
        WizardScreen::LocalServerForm => draw_local_server_form(frame, inner, state),
        WizardScreen::LocalModelForm => draw_local_model_form(frame, inner, state),
        WizardScreen::RemoteForm => draw_remote_form(frame, inner, state),
    }
}

fn draw_choose_mode(frame: &mut Frame<'_>, area: Rect, state: &WizardState) {
    let sections = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Length(6),
            Constraint::Min(1),
            Constraint::Length(2),
        ])
        .split(area);

    let intro = Paragraph::new(vec![
        Line::from(Span::styled(
            "Welcome to Fathom v2",
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from(Span::styled(
            "Choose how to connect your workspace:",
            Style::default().fg(Color::DarkGray),
        )),
    ]);
    frame.render_widget(intro, sections[0]);

    let options = [
        (
            "New Local Server",
            "Configure a model provider, start a background daemon, and chat with `@fathom`.",
        ),
        (
            "Connect to Existing / Remote Server",
            "Attach to any running Fathom server using URL + Bearer token (uses remote server config).",
        ),
    ];

    let mut lines = Vec::new();
    for (idx, (title, desc)) in options.iter().enumerate() {
        let selected = idx == state.mode_idx;
        let marker = if selected { "▶ " } else { "  " };
        let title_style = if selected {
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::White)
        };
        lines.push(Line::from(vec![
            Span::styled(marker, title_style),
            Span::styled(*title, title_style),
        ]));
        lines.push(Line::from(vec![
            Span::raw("  "),
            Span::styled(*desc, Style::default().fg(Color::DarkGray)),
        ]));
        lines.push(Line::from(""));
    }
    frame.render_widget(
        Paragraph::new(lines).wrap(Wrap { trim: false }),
        sections[1],
    );

    render_status_and_footer(
        frame,
        sections[2],
        sections[3],
        state,
        if state.allow_cancel {
            "Up/Down choose  |  Enter continue  |  Esc cancel"
        } else {
            "Up/Down choose  |  Enter continue  |  Ctrl+C quit"
        },
    );
}

fn draw_local_server_form(frame: &mut Frame<'_>, area: Rect, state: &WizardState) {
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(2),
            Constraint::Length(2),
            Constraint::Length(2),
            Constraint::Min(2),
            Constraint::Length(2),
        ])
        .split(area);

    let header = Paragraph::new(Line::from(vec![
        Span::styled(
            "Step 1/2 — Local Server Setup",
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            "  — daemon ID and local HTTP bind address",
            Style::default().fg(Color::DarkGray),
        ),
    ]));
    frame.render_widget(header, rows[0]);

    let fields: [(&str, &TextEditor); 2] = [
        ("Server ID   ", &state.local_id),
        ("Listen Addr ", &state.local_addr),
    ];

    let mut cursor_target: Option<(u16, u16)> = None;
    for (idx, (label, editor)) in fields.iter().enumerate() {
        let focused = state.local_server_focus == idx && !state.busy;
        if let Some(pos) = render_field_row(frame, rows[idx + 1], label, editor, false, "", focused)
        {
            cursor_target = Some(pos);
        }
    }

    render_status_and_footer(
        frame,
        rows[3],
        rows[4],
        state,
        "Tab/Up/Down field | Enter next (model setup) | Esc back",
    );

    if let Some((cx, cy)) = cursor_target {
        frame.set_cursor_position((cx, cy));
    }
}

fn draw_local_model_form(frame: &mut Frame<'_>, area: Rect, state: &WizardState) {
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(2),
            Constraint::Length(2),
            Constraint::Length(2),
            Constraint::Length(2),
            Constraint::Length(2),
            Constraint::Length(2),
            Constraint::Min(2),
            Constraint::Length(2),
        ])
        .split(area);

    let header = Paragraph::new(Line::from(vec![
        Span::styled(
            "Step 2/2 — Default Model Setup",
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!(
                "  — `{}` ({})",
                state.local_id.as_str().trim(),
                state.local_addr.as_str().trim()
            ),
            Style::default().fg(Color::DarkGray),
        ),
    ]));
    frame.render_widget(header, rows[0]);

    let preset_style = if state.local_model_focus == 0 {
        Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(Color::Cyan)
    };
    let preset_prefix = if state.local_model_focus == 0 {
        "▶ "
    } else {
        "  "
    };
    let tmpl = state.provider_template();
    let preset_line = Paragraph::new(Line::from(vec![
        Span::styled(format!("{preset_prefix}Provider: "), preset_style),
        Span::styled(format!("< {} >", tmpl.label), preset_style),
        Span::styled(
            "  (Left/Right to switch)",
            Style::default().fg(Color::DarkGray),
        ),
    ]));
    frame.render_widget(preset_line, rows[1]);

    let mut cursor_target: Option<(u16, u16)> = None;
    let env_name = state.api_key_env.as_str().trim();
    let env_detected = !env_name.is_empty()
        && std::env::var(env_name)
            .map(|v| !v.trim().is_empty())
            .unwrap_or(false);
    let env_suffix = if env_name.is_empty() && tmpl.supports_gcp_adc {
        " (empty = GCP ADC / gcloud)"
    } else if env_detected {
        " (detected in env)"
    } else {
        ""
    };

    let fields: [(&str, &TextEditor, bool, &str); 4] = [
        ("Base URL    ", &state.base_url, false, ""),
        ("Model Name  ", &state.model, false, " (required model ID)"),
        ("API Key Env ", &state.api_key_env, false, env_suffix),
        (
            "API Key Val ",
            &state.api_key_val,
            !state.reveal_secrets,
            " (optional, saved 0600)",
        ),
    ];

    for (idx, (label, editor, masked, suffix)) in fields.iter().enumerate() {
        let focus_idx = idx + 1;
        let focused = state.local_model_focus == focus_idx && !state.busy;
        if let Some(pos) = render_field_row(
            frame,
            rows[idx + 2],
            label,
            editor,
            *masked,
            suffix,
            focused,
        ) {
            cursor_target = Some(pos);
        }
    }

    render_status_and_footer(
        frame,
        rows[6],
        rows[7],
        state,
        "Tab/Up/Down field | Enter test & start | Ctrl+S save without test | Ctrl+R reveal | Esc back",
    );

    if let Some((cx, cy)) = cursor_target {
        frame.set_cursor_position((cx, cy));
    }
}

fn draw_remote_form(frame: &mut Frame<'_>, area: Rect, state: &WizardState) {
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(2),
            Constraint::Length(2),
            Constraint::Length(2),
            Constraint::Length(2),
            Constraint::Min(2),
            Constraint::Length(2),
        ])
        .split(area);

    let header = Paragraph::new(Line::from(vec![
        Span::styled(
            "Connect to Existing Server",
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            "  — actor identity resolved automatically via `/v1/me`",
            Style::default().fg(Color::DarkGray),
        ),
    ]));
    frame.render_widget(header, rows[0]);

    let fields: [(&str, &TextEditor, bool, &str); 3] = [
        ("Server URL  ", &state.remote_url, false, ""),
        (
            "Bearer Token",
            &state.remote_token,
            !state.reveal_secrets,
            "",
        ),
        (
            "Server Label",
            &state.remote_id,
            false,
            " (optional, defaults from host)",
        ),
    ];

    let mut cursor_target: Option<(u16, u16)> = None;
    for (idx, (label, editor, masked, suffix)) in fields.iter().enumerate() {
        let focused = state.remote_focus == idx && !state.busy;
        if let Some(pos) = render_field_row(
            frame,
            rows[idx + 1],
            label,
            editor,
            *masked,
            suffix,
            focused,
        ) {
            cursor_target = Some(pos);
        }
    }

    render_status_and_footer(
        frame,
        rows[4],
        rows[5],
        state,
        "Tab/Up/Down field | Enter verify & connect | Ctrl+R reveal token | Esc back",
    );

    if let Some((cx, cy)) = cursor_target {
        frame.set_cursor_position((cx, cy));
    }
}

fn render_field_row(
    frame: &mut Frame<'_>,
    area: Rect,
    label: &str,
    editor: &TextEditor,
    masked: bool,
    suffix: &str,
    focused: bool,
) -> Option<(u16, u16)> {
    let prefix = if focused { "▶ " } else { "  " };
    let label_full = format!("{prefix}{label}: ");
    let prefix_width = display_width(&label_full) as u16;
    let available = area.width.saturating_sub(prefix_width).max(8);

    let (lines, cx, cy) = if masked {
        editor.render_masked_lines_and_cursor(available)
    } else {
        editor.render_lines_and_cursor(available)
    };
    let visible_val = lines
        .get(usize::from(cy))
        .or_else(|| lines.last())
        .cloned()
        .unwrap_or_default();

    let label_style = if focused {
        Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(Color::Gray)
    };
    let val_style = if focused {
        Style::default().fg(Color::White)
    } else {
        Style::default().fg(Color::Cyan)
    };

    let mut spans = vec![
        Span::styled(label_full, label_style),
        Span::styled(visible_val, val_style),
    ];
    if !suffix.is_empty() && editor.is_empty() {
        spans.push(Span::styled(
            suffix.to_string(),
            Style::default().fg(Color::DarkGray),
        ));
    } else if suffix.contains("detected in env") {
        spans.push(Span::styled(
            suffix.to_string(),
            Style::default().fg(Color::Green),
        ));
    }

    frame.render_widget(Paragraph::new(Line::from(spans)), area);
    if focused {
        Some((
            area.x
                .saturating_add(prefix_width)
                .saturating_add(cx)
                .min(area.right().saturating_sub(1)),
            area.y,
        ))
    } else {
        None
    }
}

fn render_status_and_footer(
    frame: &mut Frame<'_>,
    status_area: Rect,
    footer_area: Rect,
    state: &WizardState,
    help_text: &str,
) {
    let status_line = if let Some(err) = state.error_msg.as_deref() {
        Line::from(Span::styled(
            format!("Error: {err}"),
            Style::default().fg(Color::Red),
        ))
    } else if let Some(msg) = state.status_msg.as_deref() {
        Line::from(Span::styled(
            msg.to_string(),
            Style::default().fg(Color::Yellow),
        ))
    } else {
        Line::from("")
    };
    frame.render_widget(
        Paragraph::new(status_line).wrap(Wrap { trim: false }),
        status_area,
    );

    let footer = Paragraph::new(truncate_display_width(
        help_text,
        footer_area.width as usize,
    ))
    .style(Style::default().fg(Color::DarkGray));
    frame.render_widget(footer, footer_area);
}

fn centered_rect(area: Rect, width: u16, height: u16) -> Rect {
    let x = area.x + area.width.saturating_sub(width) / 2;
    let y = area.y + area.height.saturating_sub(height) / 2;
    Rect::new(x, y, width.min(area.width), height.min(area.height))
}

struct WizardTerminalGuard;

impl WizardTerminalGuard {
    fn enter() -> Result<(Self, Terminal<CrosstermBackend<io::Stdout>>)> {
        enable_raw_mode()?;
        let mut stdout = io::stdout();
        execute!(stdout, EnterAlternateScreen)?;
        let backend = CrosstermBackend::new(stdout);
        let terminal = Terminal::new(backend)?;
        Ok((Self, terminal))
    }
}

impl Drop for WizardTerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let mut stdout = io::stdout();
        let _ = execute!(stdout, LeaveAlternateScreen);
        let _ = execute!(stdout, crossterm::cursor::Show);
    }
}

pub async fn run_setup_wizard_standalone(home: &Path, allow_cancel: bool) -> Result<WizardOutcome> {
    if !io::stdout().is_terminal() {
        bail!("interactive setup wizard requires a real terminal (TTY)");
    }

    let (_guard, mut terminal) = WizardTerminalGuard::enter()?;
    let mut state = WizardState::new(home, allow_cancel);
    let (res_tx, mut res_rx) = mpsc::unbounded_channel::<Result<ServerTarget>>();

    loop {
        while let Ok(res) = res_rx.try_recv() {
            state.busy = false;
            state.status_msg = None;
            match res {
                Ok(target) => return Ok(WizardOutcome::Added(target)),
                Err(err) => state.error_msg = Some(err.to_string()),
            }
        }

        terminal.draw(|frame| {
            let area = frame.area();
            draw_wizard(frame, area, &state);
        })?;

        if !event::poll(Duration::from_millis(50))? {
            continue;
        }
        let Event::Key(key) = event::read()? else {
            continue;
        };
        match handle_wizard_key(&mut state, key) {
            WizardCommand::Continue => {}
            WizardCommand::Cancel => return Ok(WizardOutcome::Cancelled),
            WizardCommand::SubmitLocal { verify_model } => {
                state.busy = true;
                state.error_msg = None;
                state.status_msg = Some(if verify_model {
                    "Testing model connection & starting local server...".to_string()
                } else {
                    "Starting local server & provisioning @fathom...".to_string()
                });
                let snapshot = state.clone();
                let tx = res_tx.clone();
                tokio::spawn(async move {
                    let _ = tx.send(execute_local_wizard_submit(&snapshot, verify_model).await);
                });
            }
            WizardCommand::SubmitRemote => {
                state.busy = true;
                state.error_msg = None;
                state.status_msg = Some("Verifying remote server & /v1/me...".to_string());
                let snapshot = state.clone();
                let tx = res_tx.clone();
                tokio::spawn(async move {
                    let _ = tx.send(execute_remote_wizard_submit(&snapshot).await);
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn press(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn local_wizard_separates_server_and_model_screens() {
        let dir = tempdir().expect("tempdir");
        let mut state = WizardState::new(dir.path(), true);
        assert_eq!(state.screen, WizardScreen::ChooseMode);

        // Choose "New Local Server" -> lands on Step 1/2 (LocalServerForm).
        assert!(matches!(
            handle_wizard_key(&mut state, press(KeyCode::Enter)),
            WizardCommand::Continue
        ));
        assert_eq!(state.screen, WizardScreen::LocalServerForm);

        // Invalid listen address keeps user on Step 1/2 with error_msg.
        state.local_addr.set_text("not-an-addr");
        assert!(matches!(
            handle_wizard_key(&mut state, press(KeyCode::Enter)),
            WizardCommand::Continue
        ));
        assert_eq!(state.screen, WizardScreen::LocalServerForm);
        assert!(state.error_msg.is_some());

        // Valid address advances to Step 2/2 (LocalModelForm).
        state.local_addr.set_text("127.0.0.1:7755");
        assert!(matches!(
            handle_wizard_key(&mut state, press(KeyCode::Enter)),
            WizardCommand::Continue
        ));
        assert_eq!(state.screen, WizardScreen::LocalModelForm);

        // Provider template switching on focus=0 updates connection defaults cleanly.
        assert_eq!(state.local_model_focus, 0);
        assert_eq!(state.provider_template().id, "local");
        let _ = handle_wizard_key(&mut state, press(KeyCode::Right));
        assert_eq!(state.provider_template().id, "openai");
        assert_eq!(state.provider_template().catalog_provider, Some("openai"));
        assert_eq!(state.api_key_env.as_str(), "OPENAI_API_KEY");

        let _ = handle_wizard_key(&mut state, press(KeyCode::Right));
        assert_eq!(state.provider_template().id, "vertex");
        assert_eq!(
            state.provider_template().api,
            fathom_protocol::ModelApi::Gemini
        );
        assert_eq!(
            state.provider_template().catalog_provider,
            Some("google-vertex")
        );
        assert_eq!(state.api_key_env.as_str(), "X_GOOG_API_KEY");

        let _ = handle_wizard_key(&mut state, press(KeyCode::Right));
        assert_eq!(state.provider_template().id, "google");
        assert_eq!(
            state.provider_template().api,
            fathom_protocol::ModelApi::Gemini
        );
        assert_eq!(state.provider_template().catalog_provider, Some("google"));

        let _ = handle_wizard_key(&mut state, press(KeyCode::Left));
        assert_eq!(state.provider_template().id, "vertex");

        // Esc returns to Step 1/2 preserving entered server values.
        let _ = handle_wizard_key(&mut state, press(KeyCode::Esc));
        assert_eq!(state.screen, WizardScreen::LocalServerForm);
        assert_eq!(state.local_addr.as_str(), "127.0.0.1:7755");
    }
}
