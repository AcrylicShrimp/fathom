<div align="center">

<h1>Fathom</h1>

<p><strong>Deterministic, local-first multi-actor agent harness in Rust.</strong></p>

<p>
  <img alt="Rust Edition 2024" src="https://img.shields.io/badge/rust-edition%202024-orange?style=flat-square&logo=rust" />
  <img alt="OpenResponses" src="https://img.shields.io/badge/model%20api-OpenResponses-111827?style=flat-square" />
  <img alt="SQLite WAL + FTS5" src="https://img.shields.io/badge/storage-SQLite%20WAL%20%2B%20FTS5-0f766e?style=flat-square" />
  <img alt="MIT License" src="https://img.shields.io/badge/license-MIT-blue?style=flat-square" />
</p>

<p>
  <a href="#quick-start">Quick Start</a> •
  <a href="#why-fathom">Why Fathom</a> •
  <a href="#architecture">Architecture</a> •
  <a href="#cli--daemon-lifecycle">CLI &amp; Daemons</a> •
  <a href="#tui-workbench">TUI Workbench</a> •
  <a href="#capability-domains">Capability Domains</a> •
  <a href="#http--streaming-api">API</a>
</p>

</div>

---

Fathom is an inspectable, room-based runtime and multi-server terminal workbench for coordinating **humans, managed LLM agents, scripts, and scheduled workers** over one deterministic event stream — built from the ground up for **KV-cache stability**, **self-management via tools**, and **zero-friction Day-0 onboarding**.

```text
  fathom                     → Setup Wizard on first launch → connects to all local & remote servers
  fathom server start        → Detached local daemon (~/.fathom/servers/<id>/), survives TUI exit
  @fathom in #lobby          → Conversational coordinator with harness, fs, shell, memory, history
```

---

## Why Fathom?

Most agent frameworks bolt multi-agent chat, prompt caching, memory, scheduling, and terminal UX on top of fragile wrappers. Fathom unifies them around a small deterministic core:

- **Uniform Multi-Actor Rooms** — Humans, CLI clients, webhooks/scripts, and managed agents are all `Actor`s in shared `Room`s governed by one policy evaluator (`Default-Allow / Policy-Deny`) and one append-only `RoomEvent` stream.
- **2-Tier Room Attention Gate + `room__pass`** — A lightweight room-level router decides which managed agents need to wake on each burst (`Actor.debounce_ms`), fails open on errors, and enforces strict tool-only turns (`room__post_message`, `room__pass`, `room__compact`, or domain actions).
- **KV-Cache-First Prompt Compiler** — Each `(Room, ManagedAgent)` compiles a frozen `role: "system"` Stable Prefix ordered canonically with `BTreeMap`/`BTreeSet`. Runtime updates append O(1) `ContractDelta` items, tool outputs truncate inline at 12KB with lossless offset/limit paging (`history__read_execution`), and compacted history stays verbatim-searchable via SQLite FTS5 (`history__search_messages` / `history__read_events`).
- **Self-Managing Starter Agent (`@fathom`)** — Instead of burying you in config forms, Fathom boots `#lobby` with `@fathom` holding `harness`, `history`, `memory`, `filesystem`, and `shell`. Ask in plain language to spin up specialist teammates, attach `workspace://` directories, create rooms, schedule jobs, or roll back config generations.
- **Bounded Memory & Durable Scheduler** — SQLite-backed `MemoryStore`s split `Raw Inbox` (including auto-ingested execution/boot friction), bounded `Curated Store`, FTS5 archival deletion, and `OnlyWhenSoleExternalActor` DM privacy isolation. Cron/interval/one-shot schedules persist across restarts and run in `system` or project rooms.
- **Host-Aware Sandboxed Tooling** — `filesystem__*` confines every path to attached `workspace://<alias>/<subpath>` roots and auto-injects root + nested subdirectory `AGENTS.md`. `shell__run` auto-detects host OS, architecture, and native shell dialect and advertises them into prompts and tool schemas.
- **Multi-Server × Multi-Room Ratatui Workbench** — Connect simultaneously to any number of local daemons and remote servers over HTTP/SSE, switch rooms with `Ctrl+K`, edit multiline CJK/Korean text cleanly (`unicode-width`), and inspect/cancel live tool executions (`Ctrl+I`).

---

## Quick Start

### Prerequisites

- **Rust toolchain** (Edition 2024)
- An **OpenResponses** (`/v1/responses`) compatible endpoint — OpenAI, local `oMLX` / `vLLM`, or any compatible proxy

### Launch

```bash
cargo run -p fathom
```

Or install the `fathom` binary onto your `PATH`:

```bash
cargo install --path fathom
fathom
```

On first launch (no servers registered under `~/.fathom`), the interactive **Setup Wizard** guides you through two paths:

1. **New Local Server**:
   - **Step 1/2 — Local Server Setup**: choose a Server ID (default `local`) and bind address (default `127.0.0.1:7700`).
   - **Step 2/2 — Default Model Setup**: pick a preset (`Local oMLX / vLLM`, `OpenAI`, or `Custom OpenResponses`), enter Base URL, Model Name, and optional API key (saved with `0600` permissions to `~/.fathom/servers/<id>/.env`).
   - Fathom verifies model connectivity (`Enter`, or `Ctrl+S` to save without testing), starts the local daemon in the background, creates `#lobby`, and drops you straight into conversation with `@fathom`.
2. **Connect to Existing / Remote Server**:
   - Enter Server URL, Bearer token, and optional label. Fathom resolves your identity via `GET /v1/me` and connects using the remote server's configuration.

### Try Your First Conversation in `#lobby`

Once inside `#lobby`, talk directly to `@fathom`:

```text
Attach ./my-repo as workspace://app, create a Rust reviewer teammate `@reviewer`,
and create a `#backend` room for us to review the auth module.
```

Because `@fathom` owns the `harness` domain, it executes the public Control Plane APIs deterministically under its audited identity and brings `#backend` live into your sidebar.

---

## Architecture

```text
+-----------------------------------------------------------------------------+
|  Clients:  `fathom` Multi-Server TUI Workbench  |  External Scripts / Bots  |
+-----------------------------------------------------------------------------+
                       |  HTTP/JSON + SSE / WebSocket (`fathom-protocol`)
                       v
+-----------------------------------------------------------------------------+
|  ControlPlane (`fathom-server`)                                             |
|  - Auth Tokens + PolicyEvaluator (Default-Allow / Policy-Deny, /v1/me)      |
|  - Immutable ConfigGenerations (CAS optimistic locking + boot rollback)     |
|  - Durable Scheduler (`at`, `after`, `interval`, `cron` + `ScheduleRun`)    |
+-----------------------------------------------------------------------------+
          |                                           |
          v                                           v
+-----------------------------------+   +-------------------------------------+
|  RoomKernel (per Room)            |   |  SQLite (`WAL` + `FTS5`)            |
|  - Ordered atomic RoomEvents      |   |  - `rooms`, `room_events(_fts)`     |
|  - 2-Tier Attention Gate (Router) |   |  - `executions`, `prompt_checkpoints` |
|  - ManagedAgent Runners           |   |  - `config_generations`, `schedules`  |
|    * Stable Prefix + Deltas       |   |  - `memory_stores/_inbox/_curated`  |
|    * OpenResponses SSE            |   +-------------------------------------+
|    * CapabilityDomains            |
+-----------------------------------+
```

For the full design specification (prompt compilation invariants, attention gate, compaction policy, memory privacy, and boot watchdog), see [docs/designs/2026-12-06.00.fathom-v2-architecture.md](docs/designs/2026-12-06.00.fathom-v2-architecture.md).

---

## CLI & Daemon Lifecycle

`fathom` cleanly separates background daemon management (`fathom server ...`) from the pure HTTP/SSE workbench (`fathom`). Stopping the TUI never interrupts scheduled jobs or running background tools.

```bash
# Launch multi-server TUI workbench (runs Setup Wizard if empty; auto-starts stopped local daemons)
fathom

# Launch TUI without auto-starting stopped local servers
fathom --no-autostart

# Open Setup Wizard to add another local or remote server
fathom setup

# Attach directly to a single server without modifying ~/.fathom
fathom --server http://127.0.0.1:7700 --token <TOKEN> --room lobby

# Local daemon lifecycle (defaults to --id local)
fathom server start [--id work] [--addr 127.0.0.1:7701]
fathom server serve [--id local] [--addr 127.0.0.1:7700] [--db-path /custom/path.db]
fathom server stop  [--id work]
fathom server list
```

### `$FATHOM_HOME` Disk Layout (`~/.fathom`)

Override the base directory with `FATHOM_HOME`:

```text
~/.fathom/
├── client.json                  # Remote server profiles & last active room (0600)
└── servers/
    └── local/
        ├── fathom.db            # Authoritative SQLite state (WAL)
        ├── server.json          # Bind address, admin token, PID metadata (0600)
        ├── .env                 # Optional per-server API keys (0600, loaded pre-Tokio)
        └── server.log           # Detached daemon stdout/stderr log
```

---

## TUI Workbench

```text
+--------------------+-------------------------------------+-------------------------------+
| Servers & Rooms    | local / #lobby  (2 actors) | ⚡1   | Room Inspector                |
| ● local            |-------------------------------------| Participants (2)              |
|  ▶ #lobby          | [14:32] admin                       |  • admin                      |
|    #backend (2)    |   Check `workspace://app` tests.    |  • fathom [agent]             |
| ● remote           |   ⚙ fathom · shell__run ⏳ running  | Workspaces (1)                |
|    #ops            | [14:32] fathom [agent]              |  ws://app -> ws_01            |
|                    |   All 14 tests passed.              | Executions (3) [Enter:view]   |
|                    +-------------------------------------+  ✓ fathom · filesystem__read  |
|                    | admin (connected)                   |  ⏳ fathom · shell__run       |
| a:add s:start/stop | Message or /help...                 |                               |
+--------------------+-------------------------------------+-------------------------------+
```

### Keybindings

| Context | Shortcut | Action |
|---|---|---|
| Global | `Ctrl+B` / `Ctrl+I` | Toggle left sidebar / right inspector |
| Global | `Ctrl+K` | Quick switcher across all servers and rooms |
| Global | `Tab` / `Shift+Tab` | Cycle focused pane / cycle `Conversation` · `Events` · `Search` |
| Global | `PgUp` / `PgDn` (`Alt+Up`/`Down`) | Scroll active viewport |
| Global | `Ctrl+C` | Quit TUI (managed local daemons keep running) |
| Input | `Enter` / `Alt+Enter` (`Ctrl+J`) | Send message (or slash command) / insert newline |
| Sidebar | `Up`/`Down` · `Enter` · `s` · `a` | Navigate · join/start · start/stop local server · add server |
| Inspector | `Up`/`Down` · `Enter` · `x` | Select execution · open paged Input/Result viewer · cancel running |

### Slash Commands

- `/compact [focus]` — Trigger manual compaction in the active room
- `/search <query>` — Full-text FTS5 search over room message history
- `/room new <id> [title]` — Create a new room on the active server and join it
- `/cancel [exec_id]` — Cancel a specific execution (or the latest active one)
- `/server add | start [id] | stop [id]` — Manage servers without leaving the TUI
- `/help` — Show shortcut and command reference

---

## Capability Domains

In addition to built-in room actions (`room__post_message`, `room__pass`, `room__compact`), managed agents can be granted any subset of Fathom's 7 capability domains (`<domain>__<action>`):

| Domain | Actions | Purpose |
|---|---|---|
| `filesystem` | `list_workspaces`, `list`, `read`, `write`, `replace`, `glob`, `search` | Root-jailed `workspace://<alias>/<subpath>` operations + automatic nested `AGENTS.md` discovery |
| `shell` | `run` | Detached/foreground command execution in `workspace://` with host OS/arch/shell auto-detection (`POSIX` / `PowerShell`) |
| `history` | `search_messages`, `read_events`, `list_executions`, `get_execution`, `read_execution` | Room-scoped SQLite FTS5 message search, `seq` window inspection, and lossless byte-paged execution input/result inspection |
| `memory` | `create_store`, `update_store`, `delete_store`, `list_stores`, `append_inbox`, `list_inbox`, `list_curated`, `upsert_curated`, `delete_curated`, `archive_inbox`, `search_archive` | Bounded `MemoryStore` scopes (`only_in_rooms` / privacy), inbox + curated entries, FTS5 deletion archival |
| `harness` | 22 actions (`create_room`, `create_workspace`, `create_actor`, `upsert_managed_agent`, `create_schedule`, `update_global_config`, `rollback_config`, `compact_room`, `cancel_execution`, ...) | Full conversational self-management through the public Control Plane under the agent's own audited `ActorId` |
| `brave_search` | `web_search` | Web search via Brave Search API (`BRAVE_API_KEY`) |
| `jina` | `read_url` | Clean web page extraction via Jina Reader API (`JINA_API_KEY`) |

See [.env.example](.env.example) for optional tool API keys (`OPENAI_API_KEY`, `BRAVE_API_KEY`, `JINA_API_KEY`).

---

## HTTP & Streaming API

All control plane endpoints sit behind `Bearer` token authentication (except `/health`):

| Group | Endpoints |
|---|---|
| Health & Identity | `GET /health`, `GET /v1/me` |
| Actors & Tokens | `GET/POST /v1/actors`, `PATCH /v1/actors/{id}`, `PUT/DELETE /v1/actors/{id}/agent`, `GET/POST /v1/tokens`, `DELETE /v1/tokens/{id}` |
| Projects & Workspaces | `GET/POST /v1/projects`, `DELETE /v1/projects/{id}`, `GET/POST /v1/workspaces`, `GET/DELETE /v1/workspaces/{id}` |
| Rooms & Streams | `GET/POST /v1/rooms`, `GET /v1/rooms/{id}`, `GET/POST /v1/rooms/{id}/events`, `GET /v1/rooms/{id}/events/search`, `POST /v1/rooms/{id}/compact`, `GET /v1/rooms/{id}/events/stream` (SSE), `GET /v1/rooms/{id}/stream` (WS) |
| Config Generations | `GET/POST /v1/config/generations`, `GET /v1/config/generations/{gen_id}`, `POST /v1/config/rollback`, `GET /v1/config/export`, `POST /v1/config/apply` |
| Schedules | `GET/POST /v1/schedules`, `PATCH/DELETE /v1/schedules/{id}`, `GET /v1/schedules/{id}/runs` |
| Memory Stores | `GET/POST /v1/memory/stores`, `PATCH/DELETE /v1/memory/stores/{id}`, `GET/POST /v1/memory/inbox`, `GET/PUT/DELETE /v1/memory/curated`, `POST /v1/memory/archive`, `GET /v1/memory/search` |
| Executions | `GET /v1/executions`, `GET /v1/executions/{id}`, `GET /v1/executions/{id}/input`, `GET /v1/executions/{id}/result`, `POST /v1/executions/{id}/cancel` |

---

## Workspace & Development

### Crate Layout

| Crate | Role |
|---|---|
| [fathom](fathom) | Unified CLI binary (`fathom`, `fathom setup`, `fathom server ...`) |
| [fathom-client](fathom-client) | HTTP/SSE client, `$FATHOM_HOME` registry, daemon controller, Setup Wizard, CJK text engine & Ratatui TUI workbench |
| [fathom-server](fathom-server) | Axum control plane, SQLite store, `RoomKernel`, router, prompt compiler, scheduler, `harness`/`memory`/`history` domains |
| [fathom-protocol](fathom-protocol) | Pure `serde` wire DTOs and strong ID types shared across server and clients |
| [fathom-capability-domain](fathom-capability-domain) | `CapabilityDomain` trait and action envelope abstractions |
| `envs/*` | Out-of-core capability domain crates: [fs](envs/fathom-capability-domain-fs), [shell](envs/fathom-capability-domain-shell), [brave-search](envs/fathom-capability-domain-brave-search), [jina](envs/fathom-capability-domain-jina) |

### Checks & Playground

```bash
cargo fmt --all
cargo clippy --workspace --all-targets
cargo test --workspace
```

To spin up an isolated multi-agent playground (`architect`, `builder`, `reviewer`, `tester`, `scribe`) backed by sample workspaces in `/tmp/fathom-playground`:

```bash
./scripts/setup-playground.sh
```

See [AGENTS.md](AGENTS.md) for repository workflow conventions and architectural rules.

---

<div align="center">
<sub>MIT License</sub>
</div>
