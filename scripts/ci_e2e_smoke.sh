#!/usr/bin/env bash
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO_ROOT"

NATS_PORT="${NATS_PORT:-14229}"
GW_PORT="${GW_PORT:-14009}"
INT_PORT="${INT_PORT:-13009}"

RUN_ID="${RUN_ID:-$$}"
NATS_CONTAINER="jarvis-ci-smoke-nats-${RUN_ID}"
INT_CONTAINER="jarvis-ci-smoke-integrations-${RUN_ID}"
CORE_CONTAINER="jarvis-ci-smoke-core-${RUN_ID}"

CORE_IMAGE="${CORE_IMAGE:-jarvis-ci-smoke-core:test}"
INT_IMAGE="${INT_IMAGE:-jarvis-ci-smoke-integrations:test}"
DEFAULT_EDGE_BIN="$REPO_ROOT/services/edge-rust/target/debug/jarvis-edge"
EDGE_BIN="${EDGE_BIN:-$DEFAULT_EDGE_BIN}"
CLEANUP_IMAGES="${CLEANUP_IMAGES:-1}"

BUILT_CORE=0
BUILT_INT=0
CLEANED=0
GW_PID=""
TMP_DIR=""

cleanup() {
  local exit_code=$?
  if [[ "$CLEANED" == "1" ]]; then
    return "$exit_code"
  fi
  CLEANED=1
  set +e
  if [[ -n "$GW_PID" ]]; then
    kill "$GW_PID" 2>/dev/null || true
    wait "$GW_PID" 2>/dev/null || true
  fi
  docker rm -f "$CORE_CONTAINER" "$INT_CONTAINER" "$NATS_CONTAINER" >/dev/null 2>&1 || true
  if [[ "$CLEANUP_IMAGES" == "1" ]]; then
    if [[ "$BUILT_CORE" == "1" ]]; then
      docker rmi "$CORE_IMAGE" >/dev/null 2>&1 || true
    fi
    if [[ "$BUILT_INT" == "1" ]]; then
      docker rmi "$INT_IMAGE" >/dev/null 2>&1 || true
    fi
  fi
  if [[ -n "$TMP_DIR" ]]; then
    rm -rf "$TMP_DIR"
  fi
  return "$exit_code"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

TMP_DIR="$(mktemp -d)"
mkdir -p "$TMP_DIR/notes" "$TMP_DIR/mock-bin"

assert_container_running() {
  local name="$1"
  local running
  running="$(docker inspect -f '{{.State.Running}}' "$name" 2>/dev/null || echo false)"
  if [[ "$running" != "true" ]]; then
    echo "[smoke] Container $name exited unexpectedly:" >&2
    docker logs "$name" >&2 || true
    exit 1
  fi
}

# Build missing images/binaries when running locally.
if ! docker info >/dev/null 2>&1; then
  echo "[smoke] Docker daemon is not reachable" >&2
  exit 1
fi
if ! docker image inspect "$CORE_IMAGE" >/dev/null 2>&1; then
  echo "[smoke] Building $CORE_IMAGE..."
  BUILT_CORE=1
  docker build -t "$CORE_IMAGE" services/core-go >/dev/null
fi
if ! docker image inspect "$INT_IMAGE" >/dev/null 2>&1; then
  echo "[smoke] Building $INT_IMAGE..."
  BUILT_INT=1
  docker build -t "$INT_IMAGE" services/integrations-ts >/dev/null
fi
if [[ ! -x "$EDGE_BIN" ]]; then
  if [[ "$EDGE_BIN" != "$DEFAULT_EDGE_BIN" ]]; then
    echo "[smoke] Custom EDGE_BIN is not executable: $EDGE_BIN" >&2
    exit 1
  fi
  echo "[smoke] Building jarvis-edge..."
  cargo build --manifest-path services/edge-rust/Cargo.toml
fi

# Isolated synthetic desktop wrappers checking expected flags (never touch real host clipboard/screen).
cat > "$TMP_DIR/mock-bin/wl-paste" <<'EOF'
#!/bin/sh
if [ "$1" != "--no-newline" ] || [ "$2" != "--type" ] || [ "$3" != "text" ]; then
  echo "unexpected wl-paste args: $*" >&2
  exit 2
fi
printf '%s' 'CI_SMOKE_CLIP_SECRET'
EOF
cat > "$TMP_DIR/mock-bin/hyprctl" <<'EOF'
#!/bin/sh
if [ "$1" != "activewindow" ] || [ "$2" != "-j" ]; then
  echo "unexpected hyprctl args: $*" >&2
  exit 2
fi
printf '%s\n' '{"class":"kitty","title":"ci-smoke-win","workspace":{"id":1,"name":"1:ci"}}'
EOF
chmod +x "$TMP_DIR/mock-bin/wl-paste" "$TMP_DIR/mock-bin/hyprctl"

# Write mock SSE AI Gateway auditing static prefix byte-identity and host context delivery.
cat > "$TMP_DIR/mock_gateway.py" <<'EOF'
import hashlib
import json
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

LOCK = threading.Lock()
AUDIT = []
EXPECTED_AUTH = "Bearer sk-ci-smoke"


class Handler(BaseHTTPRequestHandler):
    def log_message(self, fmt, *args):
        return

    def do_GET(self):
        if self.path == "/healthz":
            self.send_response(200)
            self.end_headers()
            self.wfile.write(b"jarvis-ci-mock-gw")
            return
        if self.path == "/audit":
            with LOCK:
                sys_hashes = {r["sys_sha256"] for r in AUDIT}
                tool_hashes = {r["tools_sha256"] for r in AUDIT}
                payload = {
                    "request_count": len(AUDIT),
                    "prefix_byte_identical": len(AUDIT) > 0
                    and len(sys_hashes) == 1
                    and len(tool_hashes) == 1,
                    "include_usage_all_true": len(AUDIT) > 0
                    and all(r["include_usage"] for r in AUDIT),
                    "requests": AUDIT,
                }
            data = json.dumps(payload).encode("utf-8")
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)
            return
        self.send_response(404)
        self.end_headers()

    def do_POST(self):
        if not self.path.endswith("/chat/completions"):
            self.send_response(404)
            self.end_headers()
            return
        try:
            length = int(self.headers.get("Content-Length", "0"))
            body = json.loads(self.rfile.read(length).decode("utf-8"))
        except Exception:
            self.send_response(400)
            self.end_headers()
            return

        messages = body.get("messages")
        if not isinstance(messages, list) or not messages or not isinstance(messages[0], dict):
            self.send_response(400)
            self.end_headers()
            return

        tools = body.get("tools", [])
        stream_opts = body.get("stream_options") or {}
        sys_raw = json.dumps(messages[0], sort_keys=False).encode("utf-8")
        tools_raw = json.dumps(tools, sort_keys=False).encode("utf-8")
        user_content = messages[1].get("content", "") if len(messages) > 1 and isinstance(messages[1], dict) else ""
        if not isinstance(user_content, str):
            user_content = ""

        auth_ok = self.headers.get("Authorization") == EXPECTED_AUTH
        trace_header = self.headers.get("X-Jarvis-Trace-ID", "")

        with LOCK:
            idx = len(AUDIT) + 1
            AUDIT.append(
                {
                    "idx": idx,
                    "auth_ok": auth_ok,
                    "has_trace_header": bool(trace_header),
                    "sys_role": messages[0].get("role"),
                    "sys_sha256": hashlib.sha256(sys_raw).hexdigest(),
                    "tools_sha256": hashlib.sha256(tools_raw).hexdigest(),
                    "include_usage": bool(stream_opts.get("include_usage")),
                    "has_host_context": '<host_context untrusted="true"' in user_content,
                    "has_clip_secret": "CI_SMOKE_CLIP_SECRET" in user_content,
                    "has_win_title": "ci-smoke-win" in user_content,
                    "tool_names": [
                        t.get("function", {}).get("name", "") for t in tools if isinstance(t, dict)
                    ],
                }
            )

        has_ctx = '<host_context untrusted="true"' in user_content
        reply_text = "CI smoke context ok." if has_ctx else "CI smoke plain ok."
        cached = 180 if has_ctx else 90

        if body.get("stream"):
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Cache-Control", "no-cache")
            self.end_headers()
            time.sleep(0.01)
            chunk1 = {
                "id": f"chatcmpl-ci-{idx}",
                "model": "gemini/gemini-3.5-flash-lite",
                "choices": [{"index": 0, "delta": {"content": reply_text}, "finish_reason": None}],
            }
            chunk2 = {
                "id": f"chatcmpl-ci-{idx}",
                "model": "gemini/gemini-3.5-flash-lite",
                "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
                "usage": {
                    "prompt_tokens": 300,
                    "completion_tokens": 10,
                    "total_tokens": 310,
                    "prompt_tokens_details": {"cached_tokens": cached},
                },
            }
            self.wfile.write(f"data: {json.dumps(chunk1)}\n\n".encode("utf-8"))
            self.wfile.write(f"data: {json.dumps(chunk2)}\n\n".encode("utf-8"))
            self.wfile.write(b"data: [DONE]\n\n")
            self.wfile.flush()
            return

        data = json.dumps(
            {
                "id": f"chatcmpl-ci-{idx}",
                "model": "gemini/gemini-3.5-flash-lite",
                "choices": [{"index": 0, "message": {"role": "assistant", "content": reply_text}}],
                "usage": {
                    "prompt_tokens": 300,
                    "completion_tokens": 10,
                    "total_tokens": 310,
                    "prompt_tokens_details": {"cached_tokens": cached},
                },
            }
        ).encode("utf-8")
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)


if __name__ == "__main__":
    port = int(sys.argv[1])
    ThreadingHTTPServer(("127.0.0.1", port), Handler).serve_forever()
EOF

echo "[smoke] Starting isolated NATS, mock gateway, integrations-ts, and core-go..."
docker run -d --name "$NATS_CONTAINER" -p "127.0.0.1:${NATS_PORT}:4222" nats:2.10-alpine -js >/dev/null

nats_ready=0
for _ in $(seq 1 40); do
  assert_container_running "$NATS_CONTAINER"
  if python3 -c "import socket, sys; s = socket.create_connection(('127.0.0.1', int(sys.argv[1])), 0.5); s.close()" "$NATS_PORT" >/dev/null 2>&1; then
    nats_ready=1
    break
  fi
  sleep 0.25
done
if [[ "$nats_ready" != "1" ]]; then
  echo "[smoke] NATS did not open port $NATS_PORT in time" >&2
  docker logs "$NATS_CONTAINER" >&2 || true
  exit 1
fi

python3 "$TMP_DIR/mock_gateway.py" "$GW_PORT" &
GW_PID=$!

gw_ready=0
for _ in $(seq 1 40); do
  if ! kill -0 "$GW_PID" 2>/dev/null; then
    echo "[smoke] mock_gateway.py exited unexpectedly" >&2
    exit 1
  fi
  if body="$(curl -fsS --connect-timeout 2 --max-time 5 "http://127.0.0.1:${GW_PORT}/healthz" 2>/dev/null)" && [[ "$body" == "jarvis-ci-mock-gw" ]]; then
    gw_ready=1
    break
  fi
  sleep 0.25
done
if [[ "$gw_ready" != "1" ]]; then
  echo "[smoke] mock gateway did not become ready on port $GW_PORT" >&2
  exit 1
fi

# Note: --network host is intended for Linux CI runners / native Linux Docker.
docker run -d --name "$INT_CONTAINER" --network host \
  -v "$TMP_DIR/notes:/data/notes" \
  -e "PORT=${INT_PORT}" \
  -e "HOST=127.0.0.1" \
  -e "NOTES_ROOT=/data/notes" \
  -e "NATS_URL=nats://127.0.0.1:${NATS_PORT}" \
  "$INT_IMAGE" >/dev/null

int_ready=0
for _ in $(seq 1 80); do
  assert_container_running "$INT_CONTAINER"
  if curl -fsS --connect-timeout 2 --max-time 5 "http://127.0.0.1:${INT_PORT}/healthz" >/dev/null 2>&1; then
    int_ready=1
    break
  fi
  sleep 0.25
done
if [[ "$int_ready" != "1" ]]; then
  echo "[smoke] integrations-ts did not become ready on port $INT_PORT:" >&2
  docker logs "$INT_CONTAINER" >&2 || true
  exit 1
fi

docker run -d --name "$CORE_CONTAINER" --network host \
  -v "$REPO_ROOT/docs:/data/docs:ro" \
  -e "NATS_URL=nats://127.0.0.1:${NATS_PORT}" \
  -e "AI_GATEWAY_URL=http://127.0.0.1:${GW_PORT}/v1" \
  -e "AI_GATEWAY_KEY=sk-ci-smoke" \
  -e "JARVIS_MODE=read_only" \
  -e "MAX_TOOL_ITERATIONS=6" \
  -e "MCP_DOCS_BIN=/usr/local/bin/jarvis-mcp-docs" \
  -e "MCP_DOCS_ROOT=/data/docs" \
  -e "MCP_INTEGRATIONS_URL=http://127.0.0.1:${INT_PORT}/sse" \
  "$CORE_IMAGE" >/dev/null

core_ready=0
for _ in $(seq 1 80); do
  assert_container_running "$CORE_CONTAINER"
  logs="$(docker logs "$CORE_CONTAINER" 2>&1 || true)"
  if [[ "$logs" == *"integrations-ts mcp unavailable"* ]]; then
    echo "[smoke] core-go degraded without integrations-ts:" >&2
    echo "$logs" >&2
    exit 1
  fi
  if [[ "$logs" == *"core-go daemon started"* && "$logs" == *"integrations-ts mcp initialized"* ]]; then
    core_ready=1
    break
  fi
  sleep 0.25
done
if [[ "$core_ready" != "1" ]]; then
  echo "[smoke] core-go did not become ready in time:" >&2
  docker logs "$CORE_CONTAINER" >&2 || true
  docker logs "$INT_CONTAINER" >&2 || true
  exit 1
fi

echo "[smoke] Verifying webhook ingestion fails closed (503) without WEBHOOK_INGEST_SECRET..."
ingest_body="$TMP_DIR/ingest_503.json"
ingest_status="$(curl -sS -o "$ingest_body" -w '%{http_code}' --connect-timeout 2 --max-time 5 \
  -X POST -H 'Content-Type: application/json' \
  -d '{"event_type":"ping","title":"Smoke","body":""}' \
  "http://127.0.0.1:${INT_PORT}/webhooks/in/gmail")"
if [[ "$ingest_status" != "503" ]] || ! grep -q "webhook ingestion disabled" "$ingest_body"; then
  echo "[smoke] expected 503 webhook ingestion disabled, got status=$ingest_status body=$(cat "$ingest_body" 2>/dev/null)" >&2
  exit 1
fi

echo "[smoke] Running Turn 1 (plain --once) and Turn 2 (--clip --win --once)..."
NATS_URL="nats://127.0.0.1:${NATS_PORT}" AUDIO_PLAYBACK=false RESPONSE_TIMEOUT_SECS=30 \
  "$EDGE_BIN" --once "Ping CI smoke" >"$TMP_DIR/turn1.out" 2>"$TMP_DIR/turn1.err"
cat "$TMP_DIR/turn1.err" "$TMP_DIR/turn1.out"

PATH="$TMP_DIR/mock-bin:$PATH" NATS_URL="nats://127.0.0.1:${NATS_PORT}" AUDIO_PLAYBACK=false RESPONSE_TIMEOUT_SECS=30 \
  "$EDGE_BIN" --clip --win --once "Context CI smoke" >"$TMP_DIR/turn2.out" 2>"$TMP_DIR/turn2.err"
cat "$TMP_DIR/turn2.err" "$TMP_DIR/turn2.out"

curl -fsS --connect-timeout 2 --max-time 5 "http://127.0.0.1:${GW_PORT}/audit" > "$TMP_DIR/audit.json"
docker logs "$CORE_CONTAINER" > "$TMP_DIR/core.log" 2>&1

python3 - "$TMP_DIR/audit.json" "$TMP_DIR/core.log" "$TMP_DIR/turn1.out" "$TMP_DIR/turn2.out" "$TMP_DIR/turn2.err" <<'EOF'
import json
import sys

audit_path, log_path, t1_path, t2_out_path, t2_err_path = sys.argv[1:6]
with open(audit_path, "r", encoding="utf-8") as fh:
    audit = json.load(fh)
with open(log_path, "r", encoding="utf-8") as fh:
    raw_logs = fh.read()
with open(t1_path, "r", encoding="utf-8") as fh:
    t1_out = fh.read()
with open(t2_out_path, "r", encoding="utf-8") as fh:
    t2_out = fh.read()
with open(t2_err_path, "r", encoding="utf-8") as fh:
    t2_err = fh.read()

assert "CI smoke plain ok." in t1_out, f"unexpected turn1 output: {t1_out!r}"
assert "CI smoke context ok." in t2_out, f"unexpected turn2 output: {t2_out!r}"
assert "[context | ctx:clip,win]" in t2_err, f"missing discreet context badge: {t2_err!r}"

assert audit["request_count"] == 2, f"expected 2 requests, got {audit['request_count']}"
assert audit["prefix_byte_identical"] is True, "static [system + tools] prefix was not byte-identical"
assert audit["include_usage_all_true"] is True, "stream_options.include_usage was not true on all requests"

expected_tools = [
    "append_note",
    "create_calendar_event",
    "create_note",
    "list_connectors",
    "list_docs",
    "list_notes",
    "read_doc",
    "read_note",
    "send_gmail_message",
    "send_whatsapp_message",
    "trigger_n8n_webhook",
]
r1, r2 = audit["requests"][0], audit["requests"][1]
for r in (r1, r2):
    assert r["auth_ok"] is True, "missing or invalid Authorization header"
    assert r["has_trace_header"] is True, "missing X-Jarvis-Trace-ID header"
    assert r["sys_role"] == "system", f"messages[0] role must be system, got {r['sys_role']!r}"
    assert r["tool_names"] == expected_tools, f"unexpected tool order: {r['tool_names']}"
assert r1["has_host_context"] is False, "plain turn unexpectedly included host_context"
assert r2["has_host_context"] is True, "context turn missing <host_context untrusted=\"true\">"
assert r2["has_clip_secret"] is True, "context turn missing clipboard payload"
assert r2["has_win_title"] is True, "context turn missing active_window title"

entries = []
for line in raw_logs.splitlines():
    line = line.strip()
    if line.startswith("{"):
        entries.append(json.loads(line))
published = [e for e in entries if e.get("msg") == "publishing agent response"]
assert len(published) == 2, f"expected 2 publishing agent response logs, got {len(published)}"
p1, p2 = published[0], published[1]
assert p1["cached_tokens"] == 90, f"unexpected p1 cached_tokens: {p1}"
assert p1["context_sources"] == [], f"unexpected p1 context_sources: {p1}"
assert p1["context_bytes"] == 0, f"unexpected p1 context_bytes: {p1}"
assert p1["context_truncated"] is False, f"unexpected p1 context_truncated: {p1}"
assert p2["cached_tokens"] == 180, f"unexpected p2 cached_tokens: {p2}"
assert p2["context_sources"] == ["clipboard", "active_window"], f"unexpected p2 context_sources: {p2}"
assert p2["context_bytes"] > 0, f"unexpected p2 context_bytes: {p2}"
assert p2["context_truncated"] is False, f"unexpected p2 context_truncated: {p2}"

for forbidden in ("CI_SMOKE_CLIP_SECRET", "ci-smoke-win", "1:ci", "sk-ci-smoke"):
    assert forbidden not in raw_logs, f"core-go logs leaked sensitive token {forbidden!r}"
    assert forbidden not in t2_out and forbidden not in t2_err, f"edge-rust output leaked {forbidden!r}"

print("[smoke] E2E assertions PASSED (prefix_byte_identical=true, 11 sorted tools, exact JSON logs, zero leaks)")
EOF
