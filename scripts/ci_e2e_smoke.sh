#!/usr/bin/env bash
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO_ROOT"

NATS_PORT="${NATS_PORT:-14229}"
GW_PORT="${GW_PORT:-14009}"
INT_PORT="${INT_PORT:-13009}"

NATS_CONTAINER="jarvis-ci-smoke-nats"
INT_CONTAINER="jarvis-ci-smoke-integrations"
CORE_CONTAINER="jarvis-ci-smoke-core"

CORE_IMAGE="${CORE_IMAGE:-jarvis-ci-smoke-core:test}"
INT_IMAGE="${INT_IMAGE:-jarvis-ci-smoke-integrations:test}"
EDGE_BIN="${EDGE_BIN:-$REPO_ROOT/services/edge-rust/target/debug/jarvis-edge}"
CLEANUP_IMAGES="${CLEANUP_IMAGES:-1}"

BUILT_CORE=0
BUILT_INT=0
GW_PID=""
TMP_DIR="$(mktemp -d)"

cleanup() {
  local exit_code=$?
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
  rm -rf "$TMP_DIR"
  exit "$exit_code"
}
trap cleanup EXIT

mkdir -p "$TMP_DIR/notes" "$TMP_DIR/mock-bin"

# Build missing images/binaries when running locally.
if ! docker image inspect "$CORE_IMAGE" >/dev/null 2>&1; then
  echo "[smoke] Building $CORE_IMAGE..."
  docker build -t "$CORE_IMAGE" services/core-go >/dev/null
  BUILT_CORE=1
fi
if ! docker image inspect "$INT_IMAGE" >/dev/null 2>&1; then
  echo "[smoke] Building $INT_IMAGE..."
  docker build -t "$INT_IMAGE" services/integrations-ts >/dev/null
  BUILT_INT=1
fi
if [[ ! -x "$EDGE_BIN" ]]; then
  echo "[smoke] Building jarvis-edge..."
  cargo build --manifest-path services/edge-rust/Cargo.toml
fi

# Isolated synthetic desktop wrappers (never touch real host clipboard or screen).
cat > "$TMP_DIR/mock-bin/wl-paste" <<'EOF'
#!/bin/sh
printf '%s' 'CI_SMOKE_CLIP_SECRET'
EOF
cat > "$TMP_DIR/mock-bin/hyprctl" <<'EOF'
#!/bin/sh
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


class Handler(BaseHTTPRequestHandler):
    def log_message(self, fmt, *args):
        return

    def do_GET(self):
        if self.path == "/healthz":
            self.send_response(200)
            self.end_headers()
            self.wfile.write(b"ok")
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
        length = int(self.headers.get("Content-Length", "0"))
        body = json.loads(self.rfile.read(length).decode("utf-8"))
        messages = body.get("messages", [])
        tools = body.get("tools", [])
        stream_opts = body.get("stream_options") or {}
        sys_raw = json.dumps(messages[0] if messages else {}, sort_keys=False).encode("utf-8")
        tools_raw = json.dumps(tools, sort_keys=False).encode("utf-8")
        user_content = messages[1].get("content", "") if len(messages) > 1 else ""

        with LOCK:
            idx = len(AUDIT) + 1
            AUDIT.append(
                {
                    "idx": idx,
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

        reply_text = "CI smoke context ok." if '<host_context untrusted="true"' in user_content else "CI smoke plain ok."
        cached = 180 if '<host_context untrusted="true"' in user_content else 90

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

python3 "$TMP_DIR/mock_gateway.py" "$GW_PORT" &
GW_PID=$!

# Wait for mock gateway readiness.
for _ in $(seq 1 40); do
  if curl -fsS "http://127.0.0.1:${GW_PORT}/healthz" >/dev/null 2>&1; then
    break
  fi
  sleep 0.25
done
curl -fsS "http://127.0.0.1:${GW_PORT}/healthz" >/dev/null

docker run -d --name "$INT_CONTAINER" --network host \
  -v "$TMP_DIR/notes:/data/notes" \
  -e "PORT=${INT_PORT}" \
  -e "HOST=127.0.0.1" \
  -e "NOTES_ROOT=/data/notes" \
  -e "NATS_URL=nats://127.0.0.1:${NATS_PORT}" \
  "$INT_IMAGE" >/dev/null

for _ in $(seq 1 80); do
  if curl -fsS "http://127.0.0.1:${INT_PORT}/healthz" >/dev/null 2>&1; then
    break
  fi
  sleep 0.25
done
curl -fsS "http://127.0.0.1:${INT_PORT}/healthz" >/dev/null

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

ready=0
for _ in $(seq 1 80); do
  logs="$(docker logs "$CORE_CONTAINER" 2>&1 || true)"
  if [[ "$logs" == *"core-go daemon started"* && "$logs" == *"integrations-ts mcp initialized"* ]]; then
    ready=1
    break
  fi
  sleep 0.25
done
if [[ "$ready" != "1" ]]; then
  echo "[smoke] core-go did not become ready in time:" >&2
  docker logs "$CORE_CONTAINER" >&2 || true
  docker logs "$INT_CONTAINER" >&2 || true
  exit 1
fi

echo "[smoke] Running Turn 1 (plain --once) and Turn 2 (--clip --win --once)..."
NATS_URL="nats://127.0.0.1:${NATS_PORT}" AUDIO_PLAYBACK=false \
  "$EDGE_BIN" --once "Ping CI smoke"

PATH="$TMP_DIR/mock-bin:$PATH" NATS_URL="nats://127.0.0.1:${NATS_PORT}" AUDIO_PLAYBACK=false \
  "$EDGE_BIN" --clip --win --once "Context CI smoke"

curl -fsS "http://127.0.0.1:${GW_PORT}/audit" > "$TMP_DIR/audit.json"
docker logs "$CORE_CONTAINER" > "$TMP_DIR/core.log" 2>&1

python3 - "$TMP_DIR/audit.json" "$TMP_DIR/core.log" <<'EOF'
import json
import sys

audit_path, log_path = sys.argv[1], sys.argv[2]
with open(audit_path, "r", encoding="utf-8") as fh:
    audit = json.load(fh)
with open(log_path, "r", encoding="utf-8") as fh:
    logs = fh.read()

assert audit["request_count"] == 2, f"expected 2 requests, got {audit['request_count']}"
assert audit["prefix_byte_identical"] is True, "static [system + tools] prefix was not byte-identical"
assert audit["include_usage_all_true"] is True, "stream_options.include_usage was not true on all requests"

expected_tools = ["append_note", "create_note", "list_docs", "list_notes", "read_doc", "read_note"]
r1, r2 = audit["requests"][0], audit["requests"][1]
assert r1["tool_names"] == expected_tools, f"unexpected tool order r1: {r1['tool_names']}"
assert r2["tool_names"] == expected_tools, f"unexpected tool order r2: {r2['tool_names']}"
assert r1["has_host_context"] is False, "plain turn unexpectedly included host_context"
assert r2["has_host_context"] is True, "context turn missing <host_context untrusted=\"true\">"
assert r2["has_clip_secret"] is True, "context turn missing clipboard payload"
assert r2["has_win_title"] is True, "context turn missing active_window title"

for required_token in ("publishing agent response", "cached_tokens", "context_sources", "context_bytes"):
    assert required_token in logs, f"core-go logs missing {required_token!r}"
for forbidden in ("CI_SMOKE_CLIP_SECRET", "ci-smoke-win"):
    assert forbidden not in logs, f"core-go logs leaked sensitive context {forbidden!r}"

print("[smoke] E2E assertions PASSED (prefix_byte_identical=true, 6 sorted tools, zero secret leaks)")
EOF
