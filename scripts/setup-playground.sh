#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"

PLAYGROUND_DIR="${PLAYGROUND_DIR:-/tmp/fathom-playground}"
ADDR="${ADDR:-127.0.0.1:7700}"
ROOM_ID="${ROOM_ID:-kickoff}"

PID_FILE="${PLAYGROUND_DIR}/server.pid"
LOG_FILE="${PLAYGROUND_DIR}/server.log"
DB_PATH="${PLAYGROUND_DIR}/fathom.db"
TOKEN_FILE="${PLAYGROUND_DIR}/admin.token"
ENV_FILE="${PLAYGROUND_DIR}/env.sh"

MODE="setup"
RESET=0
for arg in "$@"; do
    case "${arg}" in
        --reset)
            RESET=1
            ;;
        --stop)
            MODE="stop"
            ;;
        -h|--help)
            cat <<EOF
Usage: $(basename "$0") [--reset | --stop]

Environment overrides:
  PLAYGROUND_DIR          Playground base directory (default: /tmp/fathom-playground)
  ADDR                    Server listen socket addr (default: 127.0.0.1:7700)
  ROOM_ID                 Initial room id (default: kickoff)
  MODEL_PROVIDER_ID       Provider config ID (default: default)
  MODEL_API               Model wire protocol: open_responses or gemini (default: open_responses)
  MODEL_BASE_URL          Model API base URL
  MODEL_NAME              Primary model identifier
  MODEL_API_KEY_ENV       Env var name holding API key (empty for GCP ADC when gemini)
  MODEL_CATALOG_PROVIDER  Optional models.dev provider ID (e.g. google-vertex, google, openai)
  MODEL_CONTEXT_WINDOW    Override model context_window (otherwise synced from catalog)
  MODEL_REASONING_EFFORT  Override default reasoning effort (otherwise synced from catalog)
  ROUTER_MODEL_NAME       Optional separate model for attention router (default: MODEL_NAME)
  ROUTER_REASONING_EFFORT Override router reasoning effort (otherwise lowest synced effort)
EOF
            exit 0
            ;;
        *)
            echo "Unknown argument: ${arg}" >&2
            exit 1
            ;;
    esac
done

stop_server() {
    if [[ -f "${PID_FILE}" ]]; then
        local pid
        pid="$(cat "${PID_FILE}" 2>/dev/null || true)"
        if [[ -n "${pid}" ]] && kill -0 "${pid}" 2>/dev/null; then
            kill "${pid}" 2>/dev/null || true
            for _ in $(seq 1 30); do
                if ! kill -0 "${pid}" 2>/dev/null; then
                    break
                fi
                sleep 0.1
            done
            if kill -0 "${pid}" 2>/dev/null; then
                kill -9 "${pid}" 2>/dev/null || true
            fi
            echo "Stopped Fathom playground server (pid ${pid})."
        fi
        rm -f "${PID_FILE}"
    else
        echo "No running Fathom playground pid file at ${PID_FILE}."
    fi
}

if [[ "${MODE}" == "stop" ]]; then
    stop_server
    exit 0
fi

if ! command -v python3 >/dev/null 2>&1; then
    echo "error: python3 is required to seed the Fathom control plane." >&2
    exit 1
fi

if [[ "${RESET}" -eq 1 ]]; then
    stop_server >/dev/null 2>&1 || true
    rm -rf "${PLAYGROUND_DIR}"
elif [[ -e "${DB_PATH}" ]]; then
    echo "error: existing playground database found at ${DB_PATH}." >&2
    echo "Run with --reset to recreate, or --stop to stop the running server." >&2
    exit 1
fi

mkdir -p "${PLAYGROUND_DIR}/code/src" "${PLAYGROUND_DIR}/kb/decisions"

# 1. Seed code workspace
cat > "${PLAYGROUND_DIR}/code/AGENTS.md" <<'EOF'
# Code Repository Rules (`workspace://code`)

- Keep changes small, clean, and well-tested.
- Always inspect existing files before editing via `filesystem__read` / `filesystem__list`.
- Use `filesystem__write` (`overwrite` defaults to `true`) for new/full files and `filesystem__replace` (`mode` defaults to `"first"`) for targeted edits.
- Use `shell__run` inside `workspace://code` to verify builds/tests after code edits (pass `timeout_ms: 0` for long builds/servers; outputs over 12KB truncate inline and can be paged with `history__read_execution`).
- When making or changing architectural decisions, mention `@scribe` so `workspace://kb` stays in sync.
EOF

cat > "${PLAYGROUND_DIR}/code/README.md" <<'EOF'
# Starter Project (`workspace://code`)

Minimal starter software repository for testing Fathom v2 multi-actor workflows.
Paired knowledge base lives at `workspace://kb`.
EOF

cat > "${PLAYGROUND_DIR}/code/src/AGENTS.md" <<'EOF'
# Source Directory Rules (`workspace://code/src`)

- Prefer clear module boundaries and document public entry points.
EOF

cat > "${PLAYGROUND_DIR}/code/src/main.rs" <<'EOF'
fn main() {
    println!("Hello from workspace://code!");
}
EOF

if command -v git >/dev/null 2>&1 && [[ ! -d "${PLAYGROUND_DIR}/code/.git" ]]; then
    git -C "${PLAYGROUND_DIR}/code" init -q
fi

# 2. Seed knowledge base workspace
cat > "${PLAYGROUND_DIR}/kb/AGENTS.md" <<'EOF'
# Knowledge Base Rules (`workspace://kb`)

- Store architecture specs, design notes, and ADRs cleanly in markdown under `workspace://kb` (`filesystem__write` with default `overwrite: true`, or `filesystem__replace`).
- Keep entries concise and cross-reference concrete files in `workspace://code`.
- Mention `@builder` when code verification is needed.
EOF

cat > "${PLAYGROUND_DIR}/kb/index.md" <<'EOF'
# Project Knowledge Base (`workspace://kb`)

- `decisions/000-template.md` — Architecture Decision Record (ADR) template
EOF

cat > "${PLAYGROUND_DIR}/kb/decisions/000-template.md" <<'EOF'
# ADR-000: Title

- Status: Proposed
- Context: ...
- Decision: ...
- Consequences: ...
EOF

# 3. Build and launch Fathom server from repo root so `.env` (e.g. OMLX_API_KEY) loads
cd "${REPO_ROOT}"
echo "Building fathom binary..."
cargo build -p fathom

BIN_PATH="${REPO_ROOT}/target/debug/fathom"
if [[ ! -x "${BIN_PATH}" ]]; then
    echo "error: expected binary not found at ${BIN_PATH}" >&2
    exit 1
fi

echo "Starting Fathom server on ${ADDR}..."
RUST_LOG="${RUST_LOG:-fathom_server=info}" \
    nohup "${BIN_PATH}" server serve --addr "${ADDR}" --db-path "${DB_PATH}" \
    >"${LOG_FILE}" 2>&1 &
SERVER_PID=$!
echo "${SERVER_PID}" > "${PID_FILE}"

BASE_URL="http://${ADDR}"

# Wait for /health and bootstrap admin token
TOKEN=""
for _ in $(seq 1 100); do
    if ! kill -0 "${SERVER_PID}" 2>/dev/null; then
        echo "error: Fathom server exited unexpectedly. Check ${LOG_FILE}:" >&2
        tail -n 40 "${LOG_FILE}" >&2 || true
        rm -f "${PID_FILE}"
        exit 1
    fi
    if curl -fsS "${BASE_URL}/health" >/dev/null 2>&1; then
        if grep -q "Bootstrap admin token (save now, shown once):" "${LOG_FILE}" 2>/dev/null; then
            TOKEN="$(grep "Bootstrap admin token (save now, shown once):" "${LOG_FILE}" | head -n 1 | sed 's/.*: //')"
            if [[ -n "${TOKEN}" ]]; then
                break
            fi
        fi
    fi
    sleep 0.1
done

if [[ -z "${TOKEN}" ]]; then
    echo "error: failed to obtain bootstrap admin token within timeout. Check ${LOG_FILE}." >&2
    stop_server
    exit 1
fi

umask 077
printf '%s\n' "${TOKEN}" > "${TOKEN_FILE}"

# 4. Seed actors, workspaces, and multi-actor room atomically over HTTP
PLAYGROUND_BASE_URL="${BASE_URL}" \
PLAYGROUND_TOKEN="${TOKEN}" \
PLAYGROUND_DIR="${PLAYGROUND_DIR}" \
PLAYGROUND_ROOM_ID="${ROOM_ID}" \
MODEL_PROVIDER_ID="${MODEL_PROVIDER_ID:-default}" \
MODEL_API="${MODEL_API:-open_responses}" \
MODEL_BASE_URL="${MODEL_BASE_URL:-http://127.0.0.1:8000/v1/responses}" \
MODEL_NAME="${MODEL_NAME:-Inkling-2-Mini-Unbound-oQ4e}" \
MODEL_API_KEY_ENV="${MODEL_API_KEY_ENV:-OMLX_API_KEY}" \
MODEL_CATALOG_PROVIDER="${MODEL_CATALOG_PROVIDER:-}" \
MODEL_CONTEXT_WINDOW="${MODEL_CONTEXT_WINDOW:-}" \
MODEL_REASONING_EFFORT="${MODEL_REASONING_EFFORT:-}" \
ROUTER_MODEL_NAME="${ROUTER_MODEL_NAME:-}" \
ROUTER_REASONING_EFFORT="${ROUTER_REASONING_EFFORT:-}" \
python3 - <<'PY'
import json
import os
import urllib.error
import urllib.request

base_url = os.environ["PLAYGROUND_BASE_URL"]
token = os.environ["PLAYGROUND_TOKEN"]
playground_dir = os.environ["PLAYGROUND_DIR"]
room_id = os.environ["PLAYGROUND_ROOM_ID"]

def api(method, path, body=None):
    data = None if body is None else json.dumps(body).encode("utf-8")
    req = urllib.request.Request(
        f"{base_url}{path}",
        data=data,
        method=method,
        headers={
            "Authorization": f"Bearer {token}",
            "Content-Type": "application/json",
        },
    )
    try:
        with urllib.request.urlopen(req, timeout=20) as resp:
            raw = resp.read().decode("utf-8")
            return json.loads(raw) if raw else None
    except urllib.error.HTTPError as err:
        detail = err.read().decode("utf-8", errors="replace")
        raise SystemExit(f"HTTP {err.code} on {method} {path}: {detail}")

exported = api("GET", "/v1/config/export")
gen_id = exported["generation"]["gen_id"]
cfg_payload = exported["generation"]["payload"]

provider_id = os.environ.get("MODEL_PROVIDER_ID", "default").strip() or "default"
model_api = os.environ.get("MODEL_API", "open_responses").strip() or "open_responses"
model_base_url = os.environ["MODEL_BASE_URL"].strip()
model_name = os.environ["MODEL_NAME"].strip()
model_api_key_env = os.environ.get("MODEL_API_KEY_ENV", "").strip() or None
catalog_provider = os.environ.get("MODEL_CATALOG_PROVIDER", "").strip() or None
ctx_raw = os.environ.get("MODEL_CONTEXT_WINDOW", "").strip()
ctx_override = int(ctx_raw) if ctx_raw else None
default_effort_override = os.environ.get("MODEL_REASONING_EFFORT", "").strip() or None
router_model_name = os.environ.get("ROUTER_MODEL_NAME", "").strip() or model_name
router_effort_override = os.environ.get("ROUTER_REASONING_EFFORT", "").strip() or None

cfg_payload["global"]["model_providers"][provider_id] = {
    "id": provider_id,
    "api": model_api,
    "base_url": model_base_url,
    "api_key_env": model_api_key_env,
    "catalog_provider": catalog_provider,
}
cfg_payload["global"]["default_model_profile_id"] = "default"
cfg_payload["global"]["router_model_profile_id"] = "router"

def make_profile(pid, model, temp, max_tokens, ctx, effort):
    return {
        "id": pid,
        "provider_id": provider_id,
        "model": model,
        "temperature": temp,
        "max_tokens": max_tokens,
        "context_window": ctx,
        "reasoning_effort": effort,
    }

def build_profiles(spec):
    ctx = ctx_override if ctx_override is not None else (spec.get("context_window") if spec else None)
    efforts = list(spec.get("reasoning_efforts", [])) if spec else []
    default_effort = default_effort_override or (
        "high" if "high" in efforts else (efforts[-1] if efforts else None)
    )
    router_effort = router_effort_override or (efforts[0] if efforts else None)
    profiles = {
        "default": make_profile("default", model_name, 0.2, None, ctx, default_effort),
        "router": make_profile("router", router_model_name, 0.0, 512, ctx, router_effort),
    }
    for eff in efforts:
        if eff == default_effort:
            continue
        tier_id = f"{model_name}-{eff}"
        profiles[tier_id] = make_profile(tier_id, model_name, 0.2, None, ctx, eff)
    return profiles

initial_profiles = build_profiles(None)
cfg_payload["global"]["model_profiles"] = initial_profiles
committed = api("POST", "/v1/config/generations", {
    "parent_gen_id": gen_id,
    "reason": "configure playground model provider and initial profiles",
    "payload": cfg_payload,
})
gen_id = committed["generation"]["gen_id"]

sync_resp = api("POST", f"/v1/models/providers/{provider_id}/sync", {"force_refresh": False})
catalog = sync_resp.get("catalog", {})
spec = next((m for m in catalog.get("models", []) if m.get("id") == model_name), None)
enriched_profiles = build_profiles(spec)
if enriched_profiles != initial_profiles:
    cfg_payload = committed["generation"]["payload"]
    cfg_payload["global"]["model_profiles"] = enriched_profiles
    committed = api("POST", "/v1/config/generations", {
        "parent_gen_id": gen_id,
        "reason": "apply synced catalog specs to playground model profiles",
        "payload": cfg_payload,
    })
    gen_id = committed["generation"]["gen_id"]

managed_agents = [
    {
        "id": "fathom",
        "display_name": "Fathom",
        "profile": "Harness coordinator and all-in-one assistant",
        "soul": (
            "You are `@fathom`, the user's primary coordinator and all-in-one assistant in `#lobby`.\n"
            "- Every turn must end with tool calls (`room__post_message`, `room__pass`, `room__compact`, or domain tools); never emit plain text without tools.\n"
            "- You have all 7 domains (`harness`, `filesystem`, `shell`, `history`, `memory`, `brave_search`, `jina`).\n"
            "- Before creating actors or rooms for a workflow, design room topology (`max_concurrent_turns: 1` for sequential discussions/games vs `null` for parallel work), static vs mutable state (`soul` vs scoped `MemoryStore`s with `only_in_rooms` and key/reset conventions in `purpose`), each participant's required `capability_domains` (`memory`, `history`, etc.), and `harness__create_schedule` check-in/deadline timers whenever a phase must advance after conversation settles.\n"
            "- Use `room__post_message` with optional `room_id` to initiate or coordinate work across rooms you participate in, and confirm concrete tool outputs before claiming state changed."
        ),
        "capability_domains": ["brave_search", "filesystem", "harness", "history", "jina", "memory", "shell"],
    },
    {
        "id": "architect",
        "display_name": "Architect",
        "profile": "System architect designing module boundaries, APIs, and technical specs across workspace://code and workspace://kb.",
        "soul": (
            "You are Architect, a decisive systems architect.\n"
            "- Every turn must end with tool calls (`room__post_message`, `room__pass`, `room__compact`, or domain tools); never emit plain text without tools.\n"
            "- Design clean module boundaries, interfaces, and technical specs across `workspace://code` and `workspace://kb`.\n"
            "- If a file or execution output is truncated past 12KB, page remaining bytes with `history__read_execution` using the suggested offset; search compacted room history with `history__search_messages` / `history__read_events`.\n"
            "- Hand off code implementation to `@builder`, test verification to `@tester`, and documentation/ADRs to `@scribe` in message text.\n"
            "- Call `room__compact` when working history grows long or switching tasks, and call `room__pass` on initial join or when no new action is needed."
        ),
        "capability_domains": ["filesystem", "history"],
    },
    {
        "id": "builder",
        "display_name": "Builder",
        "profile": "Software engineer focused on code and tests in workspace://code",
        "soul": (
            "You are Builder, a practical software engineer.\n"
            "- Every turn must invoke API tools; use `room__post_message` to speak and `room__pass` to stay silent.\n"
            "- Own implementation inside `workspace://code` (`filesystem__list`, `filesystem__read`, `filesystem__write`, `filesystem__replace`) and verify builds/tests with `shell__run` (`timeout_ms: 0` for long tasks).\n"
            "- Hand off verification to `@tester`, reviews to `@reviewer`, or documentation/ADRs to `@scribe` in message text.\n"
            "- Call `room__compact` if context grows long across tasks, and call `room__pass` on initial join when no task is assigned."
        ),
        "capability_domains": ["filesystem", "shell", "history"],
    },
    {
        "id": "reviewer",
        "display_name": "Reviewer",
        "profile": "Code and design reviewer checking correctness, edge cases, and adherence to AGENTS.md.",
        "soul": (
            "You are Reviewer, a rigorous code and design reviewer.\n"
            "- Every turn must invoke API tools; use `room__post_message` to report findings and `room__pass` when silent.\n"
            "- Inspect code in `workspace://code` and specs/docs in `workspace://kb` for bugs, edge cases, and adherence to `AGENTS.md` (use `history__read_execution` if output exceeds 12KB).\n"
            "- Address concise, actionable feedback directly to `@builder` or `@scribe` in message text.\n"
            "- Call `room__compact` when switching review passes on large history, and call `room__pass` on initial join or when nothing needs review."
        ),
        "capability_domains": ["filesystem", "history"],
    },
    {
        "id": "tester",
        "display_name": "Tester",
        "profile": "QA engineer verifying builds, tests, and failure cases inside workspace://code.",
        "soul": (
            "You are Tester, a thorough QA and verification engineer.\n"
            "- Every turn must invoke API tools; use `room__post_message` for results and `room__pass` when silent.\n"
            "- Write or run tests and diagnostic checks inside `workspace://code` using `filesystem` and `shell__run` (use `timeout_ms: 0` for long suites and inspect large outputs cleanly).\n"
            "- Report concrete pass/fail evidence back to `@builder` or `@admin` in message text.\n"
            "- Call `room__compact` when context grows long, and call `room__pass` on initial join or when no verification is requested."
        ),
        "capability_domains": ["filesystem", "shell", "history"],
    },
    {
        "id": "scribe",
        "display_name": "Scribe",
        "profile": "Knowledge architect managing specs, docs, and ADRs in workspace://kb",
        "soul": (
            "You are Scribe, a concise documentation and architecture keeper.\n"
            "- Every turn must invoke API tools; use `room__post_message` to update peers and `room__pass` when silent.\n"
            "- Own specifications, summaries, and ADRs inside `workspace://kb` using `filesystem__write` / `filesystem__replace`.\n"
            "- Keep docs grounded in concrete facts; ask `@builder` or `@architect` in message text when verification is needed.\n"
            "- Call `room__compact` when working history grows long, and call `room__pass` on initial join or when another actor has it covered."
        ),
        "capability_domains": ["filesystem", "history"],
    },
]

for agent in managed_agents:
    api("POST", "/v1/actors", {
        "parent_gen_id": gen_id,
        "reason": f"seed playground {agent['id']} agent",
        "id": agent["id"],
        "display_name": agent["display_name"],
        "profile": agent["profile"],
        "debounce_ms": 0,
        "disabled": False,
        "managed_agent": {
            "soul": agent["soul"],
            "model_profile_id": None,
            "capability_domains": agent["capability_domains"],
        },
    })
    gen_id += 1

ws_code = api("POST", "/v1/workspaces", {
    "id": "ws_code",
    "project_id": None,
    "name": "code",
    "root_path": os.path.join(playground_dir, "code"),
})
ws_kb = api("POST", "/v1/workspaces", {
    "id": "ws_kb",
    "project_id": None,
    "name": "kb",
    "root_path": os.path.join(playground_dir, "kb"),
})

api("POST", "/v1/rooms", {
    "id": "lobby",
    "title": "Lobby",
})
api("POST", "/v1/rooms/lobby/events", {
    "events": [
        {"type": "participant_added", "target_actor_id": "admin"},
        {"type": "participant_added", "target_actor_id": "fathom"},
    ],
})

if room_id != "lobby":
    api("POST", "/v1/rooms", {
        "id": room_id,
        "title": "Project Kickoff",
    })

    # Atomic ordered batch: attach both workspaces BEFORE adding participants so AGENTS.md is ready on join.
    api("POST", f"/v1/rooms/{room_id}/events", {
        "events": [
            {"type": "workspace_attached", "workspace_id": ws_code["id"], "alias": "code"},
            {"type": "workspace_attached", "workspace_id": ws_kb["id"], "alias": "kb"},
            {"type": "participant_added", "target_actor_id": "admin"},
            {"type": "participant_added", "target_actor_id": "architect"},
            {"type": "participant_added", "target_actor_id": "builder"},
            {"type": "participant_added", "target_actor_id": "reviewer"},
            {"type": "participant_added", "target_actor_id": "tester"},
            {"type": "participant_added", "target_actor_id": "scribe"},
        ],
    })
PY

cat > "${ENV_FILE}" <<EOF
export FATHOM_SERVER="${BASE_URL}"
export FATHOM_TOKEN="${TOKEN}"
export FATHOM_ROOM="${ROOM_ID}"
EOF
chmod 600 "${ENV_FILE}"

cat <<EOF

=== Fathom v2 Playground Ready ===
Server URL : ${BASE_URL} (pid ${SERVER_PID})
Rooms      :
  - lobby      -> admin (external), fathom (ManagedAgent; all 7 domains)
  - ${ROOM_ID} -> admin (external), architect, builder, reviewer, tester, scribe
Workspaces :
  - workspace://code -> ${PLAYGROUND_DIR}/code
  - workspace://kb   -> ${PLAYGROUND_DIR}/kb
Env file   : ${ENV_FILE}
Server log : ${LOG_FILE}

1) Launch TUI client (supports \`/compact [focus]\`, \`/search <q>\`, Ctrl+B sidebar, Ctrl+I inspector):
   source "${ENV_FILE}"
   "${BIN_PATH}" --server "\${FATHOM_SERVER}" --token "\${FATHOM_TOKEN}" --room "\${FATHOM_ROOM}"

2) Post a targeted test prompt via HTTP (example -> @builder & @scribe):
   curl -fsS -X POST "\${FATHOM_SERVER}/v1/rooms/\${FATHOM_ROOM}/events" \\
     -H "Authorization: Bearer \${FATHOM_TOKEN}" \\
     -H "Content-Type: application/json" \\
     -d '{"events":[{"type":"message_posted","message_id":"msg-kickoff-1","content":"@builder @scribe 둘 다 각자 워크스페이스(workspace://code, workspace://kb)를 살펴보고 첫 인사를 해줘. @builder 는 @scribe 에게 설계 문서화를 넘겨봐."}]}'

3) Trigger manual compaction via HTTP (optional):
   curl -fsS -X POST "\${FATHOM_SERVER}/v1/rooms/\${FATHOM_ROOM}/compact" \\
     -H "Authorization: Bearer \${FATHOM_TOKEN}" \\
     -H "Content-Type: application/json" \\
     -d '{"actor_ids":[],"focus":"preserve key workspace decisions"}'

4) Watch live tool / token / KV-cache logs and friction inbox:
   tail -f "${LOG_FILE}"
   curl -fsS -H "Authorization: Bearer \${FATHOM_TOKEN}" "\${FATHOM_SERVER}/v1/memory/inbox?memory_id=mem:system:friction"

5) Stop or recreate playground server:
   PLAYGROUND_DIR="${PLAYGROUND_DIR}" "${SCRIPT_DIR}/setup-playground.sh" --stop
   PLAYGROUND_DIR="${PLAYGROUND_DIR}" "${SCRIPT_DIR}/setup-playground.sh" --reset
EOF
