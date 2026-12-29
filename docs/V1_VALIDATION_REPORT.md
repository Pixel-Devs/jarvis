# Relatório de Entrega e Matriz de Validação — Jarvis V1 (`v0.1.0-mvp..main`)

> **Escopo:** Tudo o que entrou no código desde a tag `v0.1.0-mvp` (`908be2d`) até `main` (`6c9ced5`).
> **Volume total:** `91 arquivos` alterados (`+25.428` / `-787` linhas).
> **Objetivo deste documento:** Permitir auditoria rápida do código entregue e distinguir com transparência o que já foi **testado automaticamente / em E2E** daquilo que ainda vale **testar manualmente no host real / com credenciais reais**.

---

## 1. Linha do Tempo da V1 (Merges na `main`)

| Fase | Merge / Commit | ADR | Resumo da Entrega |
| :--- | :--- | :--- | :--- |
| **V1.1** | `77c250c` (branch `feat/v1-1-tui-streaming`) | [ADR-002](ai-memory/ADR-002-v1-1-streaming-tui.md) | Streaming SSE por frase, `SentenceSplitter`, fila ordenada de TTS, heartbeats de 10s e TUI `ratatui` (`edge-rust --tui` / `just tui`). |
| **V1.2** | `9e13491` (PR #1) | [ADR-003](ai-memory/ADR-003-approval-gates-and-integrations-ts.md) | `services/integrations-ts` (MCP SSE sandboxed para notas Markdown), Multi-MCP Registry, *Approval Gates* (`jarvis.agent.confirm`) e *Parallel Tool Calling*. |
| **V1.3** | `cdcd04c` (PR #2) | [ADR-004](ai-memory/ADR-004-voice-vad-wake-bargein.md) | Voz *hands-free* (`--handsfree` / `Ctrl+H`), VAD/Wake Word (`ort` + fallbacks determinísticos), bip local (~120ms), *endpointing* e *barge-in* (`jarvis.agent.cancel`). |
| **V1.4** | `78d94b1` (PR #3) | [ADR-005](ai-memory/ADR-005-native-prompt-caching.md) | Prompt Caching nativo: prefixo estático determinístico `[system + tools]`, JSON canônico ordenado, `drop_params: true` no LiteLLM e telemetria de `cached_tokens`, `cache_hit_ratio` e `ttft_ms`. |
| **V1.5** | `5f339f0` (PR #4) | [ADR-006](ai-memory/ADR-006-ondemand-host-context.md) | Contexto sob demanda 100% opt-in (`--clip`, `--win`, `--ocr` / `/clip`, `/win`, `/ocr`, `/ctx`), `<host_context untrusted="true">` e logs apenas com metadados. |
| **CI Hardening** | `9653a8d` (PR #5) | — | Workflows endurecidos (`ci.yml`, `docker-e2e.yml`, `security.yml`, `dependabot.yml`), `validate_contracts.py`, `ci_e2e_smoke.sh`, upgrade Go 1.26 / `mcp-go` v1.10 e deps Rust. |
| **V1.6** | `ff5c664` (PR #22) | [ADR-007](ai-memory/ADR-007-focus-mode-and-jetstream-digest.md) | Focus Mode (`Ctrl+F` / `/focus` / `/digest`), stream JetStream `JARVIS_EVENTS_IN`, `AckSync()` em 2 fases, resumo em `jarvis-local` com fallback determinístico e auto-detecção opt-in (`FOCUS_AUTO_DETECT=false`). |
| **V1.7** | `6c9ced5` (PR #23) | [ADR-008](ai-memory/ADR-008-external-connectors-n8n-bridge.md) | Conectores externos (`n8n`, WhatsApp, Gmail, Calendar): ingestão proativa *fail-closed* (`POST /webhooks/in/:app`), ponte de saída anti-SSRF, 5 novas tools MCP e política de acesso no `core-go`. |

---

## 2. Inventário Técnico por Camada

### 2.1 Contratos e Infraestrutura
- **`contracts/schemas/events.schema.json`**:
  - V1.1: `seq` e `is_final` opcionais em `jarvis.agent.response` e `jarvis.audio.play`; heartbeat `jarvis.sys.state.<svc>`.
  - V1.2: `jarvis.agent.confirm` e `jarvis.agent.confirm.reply`.
  - V1.3: `jarvis.audio.wake` (`ort | energy | manual`) e `jarvis.agent.cancel` (`barge_in | user_stop | new_input`).
  - V1.5: `$defs.ActiveWindowContext`, `$defs.HostContext`, `$defs.InputTextPayload`.
  - V1.6: `$defs.EventsInPayload`, `$defs.SysFocusPayload`, `$defs.DigestItem`, `$defs.AgentDigestPayload`, extensão de `$defs.SysStatePayload` (`focus_mode`, `focus_reason`, `pending_digest_count`).
  - V1.7: extensão de `$defs.SysStatePayload` (`mcp_tools`, `notes_root`, `webhook_ingest_enabled`, `ingest_allowed_apps`, `n8n_connectors`).
- **`infra/gateway/config.yaml`**: `litellm_settings: { drop_params: true }`, roteamento `jarvis-fast` (Gemini Flash) e `jarvis-local` (Ollama `qwen3:4b`).
- **`infra/docker-compose.yml` & `.env.example`**:
  - Persistência JetStream em `nats_data` (`/data`).
  - `tzdata` e `TZ=${TZ:-UTC}` no `core-go` para `FOCUS_SCHEDULE`.
  - `ai-gateway` isolado (não monta mais `../.env` inteiro; recebe apenas `LITELLM_MASTER_KEY` e `GEMINI_API_KEY`).
  - `INGEST_ALLOWED_APPS=${INGEST_ALLOWED_APPS-n8n,whatsapp,gmail,calendar}` (sem `:`, permitindo string vazia para desabilitar todos os apps).
- **CI/CD & Scripts**:
  - `.github/workflows/ci.yml` (Go, Python, Rust, TypeScript, Validate Infra & Contracts).
  - `.github/workflows/docker-e2e.yml` (3 builds Docker + Headless E2E).
  - `.github/workflows/security.yml` (Go Vulnerabilities, Rust Dependency Audit, Secret Scan Gitleaks).
  - `scripts/validate_contracts.py` (validação estrutural/JSON Schema e YAML).
  - `scripts/ci_e2e_smoke.sh` (E2E real em containers isolados + `jarvis-edge --once`).

### 2.2 `services/core-go/`
- **Streaming & Splitter (`internal/gateway/client.go`, `internal/agent/splitter.go`):** consumo SSE com `stream_options.include_usage=true`, remoção de `<think>...</think>` e liberação por frase sem quebrar versões/decimais.
- **Cancelamento (`internal/agent/tracker.go`):** `TraceTracker` mapeando `trace_id -> context.CancelFunc` para abortar streams em voo ao receber `jarvis.agent.cancel`.
- **Multi-MCP & Prompt Caching (`internal/mcp/tools.go`, `host.go`, `registry.go`, `internal/agent/orchestrator.go`):**
  - Agrega `jarvis-mcp-docs` (`stdio`) + `integrations-ts` (`SSE`) com degradação graciosa.
  - 11 tools ordenadas lexicograficamente com JSON canônico (`UseNumber()`, preservação de inteiros `> 2^53`):
    - `ToolReadOnly`: `list_connectors`, `list_docs`, `list_notes`, `read_doc`, `read_note`
    - `ToolWrite`: `append_note`, `create_calendar_event`, `create_note`, `trigger_n8n_webhook`
    - `ToolDestructive`: `send_gmail_message`, `send_whatsapp_message` (+ fallback *fail-closed* para qualquer tool desconhecida)
  - `JARVIS_MODE=read_only` bloqueia tools != `ToolReadOnly`; em `read_write`, `write`/`destructive` passam pelo `NATSConfirmer` (`CONFIRM_TIMEOUT_SEC=30`).
  - *Parallel Tool Calling* para chamadas `ToolReadOnly` preservando ordem das mensagens `role: "tool"`.
  - Prefixo estático `[system + tools]` imutável; `<host_context untrusted="true">` entra apenas no final da mensagem `user`.
  - Logs JSON FinOps: `cached_tokens`, `cache_hit_ratio`, `ttft_ms`, `context_sources`, `context_bytes`, `context_truncated` (nunca conteúdo bruto).
- **Focus Mode & JetStream Digest (`internal/focus/controller.go`, `digest.go`, `internal/events/envelope.go`):**
  - Stream durável `JARVIS_EVENTS_IN` (`jarvis.events.in.>`, 24h / 1000 msgs / 64 MiB) + pull consumer `core-go-events` (`AckExplicit`, `AckWait: 30s`).
  - *Bypass* imediato de `priority: "urgent"`.
  - Retenção deduplicada por sequência + `AckSync()` em 2 fases (`BeginFlush` -> `CommitFlush` / `RollbackFlush` + `NakAll` no shutdown).
  - Sumarização em `DIGEST_MODEL=jarvis-local` com fallback determinístico PT-BR (`deterministic-fallback`) e sanitização de `<think>`, C0/C1, zero-width e bidi (em paridade com `webhookIngest.ts`).

### 2.3 `services/edge-rust/`
- **TUI `ratatui`:** painel de conversa em tempo real, barra de status ao vivo (`jarvis.sys.state.*`), fila de áudio ordenada, atalhos `Ctrl+R` (`/ptt`), `Ctrl+S` (`/stop`), `Ctrl+H` (`/handsfree`), `Ctrl+F` (`/focus`), `/digest` e `Ctrl+C` (`/quit`).
- **Approval Gates:** modal interativo na TUI (`y`/`n`, `/approve`/`/deny`).
- **Voz Hands-Free (`src/vad.rs`, `src/wake.rs`, `src/handsfree.rs`, `src/audio.rs`):** `ort` (`load-dynamic`) com fallbacks automáticos `EnergyVad` / `VadFallbackWake`, bip local de ~120ms (`880Hz -> 1175Hz`), *endpointing* e *barge-in* com debounce.
- **Contexto sob Demanda (`src/context.rs`):** `wl-paste` (fallback `xclip`/`xsel`), `hyprctl activewindow -j` (fallback `xdotool`), OCR via `slurp` -> `grim` -> `tesseract -l por+eng` (fallback `eng`), isolamento de grupo de processos Unix com `kill(-pid, SIGKILL)` em cancelamento/timeout, truncamento UTF-8 seguro e selo discreto `ctx:clip,win`.
- **Focus Mode (`src/focus.rs`):** comandos `/focus`, `/focus on [30m]`, `/focus off`, `/digest`, `Ctrl+F`, badge responsivo em 80 colunas e auto-detecção opt-in (`FOCUS_AUTO_DETECT=false` por padrão).

### 2.4 `services/ml-python/`
- `TTSDispatcher` com fila assíncrona ordenada por `trace_id`/`seq`, `AudioStore` (`<trace_id>:<seq>`) e descarte imediato de traces cancelados (`max_cancelled=64`).
- Heartbeat de 10s em `jarvis.sys.state.ml-python`.

### 2.5 `services/integrations-ts/`
- **Sandbox de Notas (`src/notesStore.ts`):** `list_notes`, `read_note`, `create_note`, `append_note` sob `NOTES_ROOT` com defesa contra traversal, symlinks (`fs.realpath`), corte UTF-8 seguro (`trimUtf8Tail`) e mascaramento de erros do SO.
- **Ingestão Proativa Fail-Closed (`src/webhookIngest.ts`):**
  - `POST /webhooks/in/:app` responde `503` se `WEBHOOK_INGEST_SECRET` estiver vazio.
  - Valida `:app` contra `INGEST_ALLOWED_APPS`.
  - Auth em tempo constante (`crypto.timingSafeEqual` + normalização HMAC-SHA256) via `X-Jarvis-Webhook-Secret`, `Authorization: Bearer` ou `X-Jarvis-Signature-256`; headers duplicados -> `401`.
  - Body cap `64 KiB` (`413`), timeout `10s` (`408`), profundidade máx. `16` e nós máx. `512` em `metadata`, proteção contra prototype pollution, sanitização de controle/bidi e `msgID` escopado por `${subject}:${traceId}`.
- **Ponte `n8n` Anti-SSRF (`src/n8nClient.ts`, `src/mcpServer.ts`, `src/index.ts`):**
  - Allowlist estrita via `N8N_ALLOWED_WEBHOOKS` (JSON ou CSV) + `N8N_WEBHOOK_BASE_URL` + `N8N_OUTBOUND_SECRET`.
  - Bloqueio de URLs arbitrárias do LLM, protocolos != `http/https`, credenciais embutidas, `//`, `\`, `#`, `..` (multi-decode até 5 passes), hosts de metadata (incluindo trailing dot `metadata.google.internal.` / `metadata.goog.`), `169.254.0.0/16`, `0.0.0.0/8`, `::`, `fe80::/10`, `fd00:ec2::254` e IPv4-mapped IPv6 (`::ffff:x:y`).
  - `redirect: "error"`, timeout com clamp `1..60s`, cap de `16 KiB`, scrubbing de segredos **após** remoção de controles/bidi e `BASIC_AUTH_RE` preservando e-mails em respostas JSON.
  - 5 novas tools MCP: `list_connectors`, `trigger_n8n_webhook`, `create_calendar_event`, `send_gmail_message`, `send_whatsapp_message` (aliases reservados bloqueados em `trigger_n8n_webhook`).
  - Shutdown gracioso: `SIGINT`/`SIGTERM` registrados antes de `connectNatsWithRetry()`, `POST /messages` retorna `503` em `shuttingDown` e é drenado junto com `activeWebhooks` antes de `nc.drain()`.

---

## 3. Matriz de Validação — O que Realmente Foi Posto à Prova

| Camada / Fluxo | Testes Unitários | CI (PR #23: **12/12**) | E2E Real Executado | Precisa Teste Manual Real? |
| :--- | :--- | :--- | :--- | :--- |
| Contratos JSON Schema & YAML | `validate_contracts.py` | **PASS** (19s) | Verificado no smoke | Baixo (local não tinha `jsonschema` pip; CI valida completo) |
| `core-go` (orchestrator, splitter, tracker, confirm, guard, focus, gateway, mcp, envelope) | **13 arquivos `*_test.go`** | **PASS** (43s) + `govulncheck` (18s) | **PASS** (container real + NATS JetStream + `jarvis-edge`) | Testar com LiteLLM + Gemini Flash real para medir `cached_tokens` real |
| `integrations-ts` (notesStore, webhookIngest, n8nClient, mcpServer) | **2 arquivos / 14 testes** (`vitest`) | **PASS** (13s) | **PASS** (`503` fail-closed + 11 tools SSE no `core-go`) | **Sim:** conectar a uma instância real do `n8n` (WhatsApp, Gmail, Calendar) + `WEBHOOK_INGEST_SECRET` real |
| `ml-python` (TTSDispatcher, AudioStore, cancelamento, eventos) | `tests/test_ml_service.py` | **PASS** (9s) | Não incluído no `ci_e2e_smoke.sh` (Docker build OK) | **Sim:** validar áudio PT-BR real (`faster-whisper` + `Piper`/`Kokoro`) e *barge-in* audível |
| `edge-rust` (TUI, VAD, Wake, Hands-Free, Context, Focus) | Testes Rust (`cargo test`) | **PASS** (36s) + audit (9s) | **PASS** (`--once` e `--clip --win --once` com mocks) + TUI validada em `tmux` 80×24 na V1.6 | **Sim:** testar microfone real (`--handsfree`), modelos `.onnx` reais, `slurp`/`grim`/`tesseract` reais e `FOCUS_AUTO_DETECT=true` no Hyprland |
| Segurança & Builds Docker | Revisão com 5 agentes na V1.4–V1.7 | **PASS** (Gitleaks 5s, 3 Docker builds + E2E 43s) | **PASS** (`ci_e2e_smoke.sh` local e CI) | Testar `docker compose up` completo com `.env` real |

> **Resumo da revisão da V1.7 (PR #23):** 5 agentes especializados encontraram **4 achados `Medium`** (`POST /messages` sem drain no shutdown, registro tardio de `SIGINT`/`SIGTERM`, `isBlockedHost` sem normalizar trailing dot/IPv4-mapped hex e `BASIC_AUTH_RE` corrompendo e-mails em JSON). **Todos os 4 foram corrigidos** com testes de regressão e revalidados localmente e no CI (12/12).

---

## 4. Checklist de Validação Manual Recomendado (No Seu Ambiente Real)

Use este roteiro para colocar cada frente à prova no dia a dia:

- [ ] **1. Stack completa + Prompt Caching real (`V1.1` / `V1.4`):**
  - Subir `docker compose -f infra/docker-compose.yml up -d` com `.env` real (`GEMINI_API_KEY`, `LITELLM_MASTER_KEY`).
  - Fazer 2 perguntas seguidas no `just tui` e conferir nos logs do `core-go` os campos `cached_tokens`, `cache_hit_ratio` e `ttft_ms`.
- [ ] **2. Voz Hands-Free + Barge-in (`V1.3`):**
  - Testar `jarvis-edge --handsfree` (ou `Ctrl+H` na TUI) com microfone real, falar por cima durante uma resposta longa e verificar se o áudio para e o `core-go` aborta o stream sem erro ruidoso.
- [ ] **3. Approval Gates + Notas (`V1.2`):**
  - Com `JARVIS_MODE=read_only`, pedir para criar uma nota -> deve bloquear imediatamente.
  - Com `JARVIS_MODE=read_write`, pedir para criar uma nota -> confirmar modal `y`/`n` na TUI e conferir arquivo criado em `NOTES_ROOT`.
- [ ] **4. Contexto sob Demanda real (`V1.5`):**
  - Copiar um texto e executar `jarvis-edge --clip --win --once "Resuma"` e depois `--ocr` com `slurp`/`grim`/`tesseract` reais no Hyprland. Conferir que o conteúdo bruto **não** aparece nos logs do `core-go`.
- [ ] **5. Focus Mode + JetStream Digest real (`V1.6`):**
  - Pressionar `Ctrl+F`, publicar eventos em `jarvis.events.in.gmail` (1 `normal`, 1 `urgent`). Verificar que o `urgent` fura o foco na hora e que o `normal` aparece no `/digest`.
- [ ] **6. Conectores Externos reais (`V1.7`):**
  - Definir `WEBHOOK_INGEST_SECRET` e `N8N_ALLOWED_WEBHOOKS` (JSON) apontando para um `n8n` real.
  - Enviar `POST /webhooks/in/gmail` sem segredo (esperar `401`) e com `X-Jarvis-Webhook-Secret` / `X-Jarvis-Signature-256` (esperar `202`).
  - Acionar `list_connectors` (read-only) e testar `send_gmail_message` / `send_whatsapp_message` em `read_write` validando que exigem aprovação `destructive`.

---

## 5. Débitos Conhecidos / Evoluções Registradas para a V2

Documentados nos ADRs `005`–`008` (não bloqueantes para a V1):
- Enforcement global de budget no LiteLLM (`max_budget` / `budget_duration`) exige `DATABASE_URL` no gateway (`ADR-005`).
- Autenticação mútua/bearer no endpoint MCP `/sse` (além de `MCP_ALLOWED_HOSTS` para DNS rebinding) (`ADR-008`).
- Janela anti-replay (`X-Jarvis-Timestamp`) para HMAC em webhooks expostos remotamente (`ADR-008`).
- Pinning DNS contra rebinding para hosts externos quando `N8N_ALLOW_EXTERNAL_ORIGINS=true` (`ADR-008`).
- Escopo V2 do [ROADMAP.md](ROADMAP.md): cache semântico (`messkan/prompt-cache`), Nível 0 determinístico, Prompt Refiner Nível 3, memória de produção (`Graphiti`/`Basic Memory`), `OpenTelemetry` + `Langfuse` + `Promptfoo`, sandbox Docker efêmero e *Speaker Verification* (WeSpeaker ONNX).
