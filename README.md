# Jarvis — Polyglot Local-First Terminal AI Assistant

[![CI](https://github.com/Pixel-Devs/jarvis/actions/workflows/ci.yml/badge.svg)](https://github.com/Pixel-Devs/jarvis/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](LICENSE)

> **Repository:** <https://github.com/Pixel-Devs/jarvis>
> **Language / Idioma:** [English (EN)](#english-documentation) | [Português (PT-BR)](#documentação-em-português-pt-br)

---

## English Documentation

Jarvis is a **local-first, event-driven personal AI assistant** built as a polyglot microservices monorepo. Each language runs where it excels: **Rust** runs natively on the host for low-latency audio capture, hands-free VAD/Wake Word, and `ratatui` TUI; **Go** orchestrates LLM workflows, deterministic Prompt Caching, Multi-MCP execution, Focus Mode/Digest, and safety guardrails inside Docker; **Python** handles local STT/TTS inference; and **TypeScript** runs sandboxed MCP tools, fail-closed webhook ingestion, and the anti-SSRF `n8n` bridge.

### Architecture

- **Control & Text Plane ([events.schema.json](contracts/schemas/events.schema.json)):** NATS Pub/Sub + JetStream (`JARVIS_EVENTS_IN`) carries JSON envelopes with mandatory UUIDv7 `trace_id` propagation across all services. Raw audio never touches NATS.
- **Audio Plane ([audio.proto](contracts/proto/audio.proto)):** gRPC streaming carries raw 16-bit PCM audio between `edge-rust` (host) and `ml-python` (Docker) for both STT (`TranscribeStream`) and TTS playback (`StreamAudio`).
- **LLM Gateway:** `core-go` never calls LLM provider APIs directly; all inference routes through a self-hosted LiteLLM **AI Gateway** (`http://ai-gateway:4000/v1`) with `drop_params: true` and a `$5.00 / 30d` budget cap (`infra/gateway/config.yaml`). By default (**Hybrid Mode**), `jarvis-fast` uses **Gemini Flash** (`gemini/gemini-3.5-flash-lite` via `GEMINI_API_KEY`) with automatic fallback to `jarvis-local` (**Ollama** `ollama_chat/qwen3:4b`).

```mermaid
flowchart LR
    subgraph Host["Host Machine (Native)"]
        ER["edge-rust (ratatui TUI, ort VAD/Wake/Barge-in, cpal audio, opt-in Context & Focus)"]
    end

    subgraph Bus["Message & Audio Transport"]
        NATS["NATS + JetStream (Control, Text, Confirm, Digest, State)"]
        GRPC["gRPC Streaming (16kHz PCM Audio)"]
    end

    subgraph Docker["Docker Compose Backend (Dev / HomeLab 24/7)"]
        CG["core-go (SSE Stream, Prompt Caching, Parallel MCP, Focus/Digest, Approval Gates)"]
        MCPD["jarvis-mcp-docs (stdio Read-Only: docs/)"]
        INT["integrations-ts (MCP SSE: Notes, Fail-Closed Webhooks & n8n Bridge)"]
        MLP["ml-python (faster-whisper STT, Ordered Piper/Kokoro TTS)"]
        GW["ai-gateway (LiteLLM Proxy + drop_params + $5/30d Cap)"]
        CL["Gemini Flash (jarvis-fast Default)"]
        OL["Ollama qwen3:4b (jarvis-local Fallback / Digest / Offline)"]
        MEM["ai-memory (Git-versioned Engineering Wiki)"]
    end

    ER -- "jarvis.input.text / confirm / cancel / focus" --> NATS
    NATS -- "jarvis.agent.response / digest / audio.play / sys.state" --> ER
    ER -- "PCM AudioChunk" --> GRPC
    GRPC --> MLP
    MLP -- "Transcript -> jarvis.input.text" --> NATS
    NATS -- "jarvis.agent.response / cancel" --> MLP
    NATS <--> CG
    CG <-- "stdio (2 tools)" --> MCPD
    CG <-- "SSE (9 tools)" --> INT
    INT -- "POST /webhooks/in/:app -> JetStream" --> NATS
    CG -- "OpenAI-compatible /v1" --> GW
    GW -- "jarvis-fast (Hybrid Default)" --> CL
    GW -. "jarvis-local (Fallback / Digest / Offline)" .-> OL
    MEM -. "ADRs & Handoffs" .- CG
```

### Polyglot Service Breakdown

| Service | Language | Runtime | Responsibility |
| :--- | :--- | :--- | :--- |
| `services/edge-rust` | **Rust** | **Native Host** | Real-time audio capture (`cpal`), `ort` VAD/Wake Word & barge-in (`--handsfree`), `ratatui` TUI (`--tui`), opt-in host context (`--clip`/`--win`/`--ocr`), Focus Mode (`Ctrl+F`), and interactive Approval Gates. |
| `services/core-go` | **Go** | Docker | Central daemon, SSE sentence-streaming, deterministic `[system + tools]` Prompt Caching + FinOps (`cached_tokens`, `cache_hit_ratio`, `ttft_ms`), Parallel Tool Calling, 11 sorted MCP tools, JetStream Digest (`JARVIS_EVENTS_IN`), Circuit Breaker (`MAX_TOOL_ITERATIONS=6`), and Approval Gates. |
| `services/ml-python` | **Python (`uv`)** | Docker | Local AI worker for STT (`faster-whisper` `small`/`int8`) and ordered sentence TTS (`Piper` / `Kokoro-82M`) with trace cancellation (`jarvis.agent.cancel`) and 10s heartbeats. |
| `services/integrations-ts` | **TypeScript (`pnpm`)** | Docker | Multi-MCP SSE server (`notes/` sandbox), fail-closed proactive webhook ingest (`POST /webhooks/in/:app`), and anti-SSRF `n8n` bridge (`WhatsApp`, `Gmail`, `Calendar`). |
| `services/edge-xr` | **Web / WebXR** | Browser / Quest 3 (V2) | Spatial Passthrough HUD connected to NATS over WebSocket. |

### AI FinOps & Security Guardrails

#### 4-Tier Cost Ladder

| Tier | Engine | Cost | Role |
| :--- | :--- | :--- | :--- |
| **Tier 0** | Deterministic Go + Semantic Cache (V2) | `$0` | Exact command matching in Go and `messkan/prompt-cache` (V2). |
| **Tier 1** | Local **Ollama** (`jarvis-local`: `ollama_chat/qwen3:4b`) | `$0` | Automatic cloud fallback, 100% offline mode, and Focus Mode Digest summarization. |
| **Tier 2** | **Gemini Flash** (`jarvis-fast`: `gemini/gemini-3.5-flash-lite`) | Low / Free Tier | **Current hybrid default** for daily voice/text conversations and MCP tool calling with native Prompt Caching. |
| **Tier 3** | **Gemini Pro / Claude Sonnet** | On Escalation | Complex planning with automatic `prompt-refiner` when lower tiers fail (V2). |

#### Safety & Governance

- **Read-Only Default Lock:** `core-go` enforces `JARVIS_MODE=read_only` by default; `write` and `destructive` MCP tools require `JARVIS_MODE=read_write` plus explicit human confirmation via `jarvis.agent.confirm`.
- **Circuit Breaker:** Hard cap of `MAX_TOOL_ITERATIONS=6` tool-calling loops per `trace_id`.
- **Fail-Closed Connectors:** Inbound webhooks (`POST /webhooks/in/:app`) return `503` without `WEBHOOK_INGEST_SECRET`; outbound `n8n` connectors allowlist targets via `N8N_ALLOWED_WEBHOOKS` with anti-SSRF checks.
- **Zero Direct LLM Calls:** All model requests go through `http://ai-gateway:4000/v1`, and `ai-gateway` receives only `LITELLM_MASTER_KEY` and `GEMINI_API_KEY`.
- **End-to-End Traceability:** Every NATS message and gRPC stream carries a UUIDv7 `trace_id`.

### Quickstart (Local Dev & HomeLab 24/7)

#### Prerequisites

- **Docker** & **Docker Compose v2**
- **[just](https://github.com/casey/just)** command runner
- **Rust toolchain** (`cargo`) + ALSA headers (`libasound2-dev` on Debian/Ubuntu or `alsa-lib` + `pkgconf` on Arch/Omarchy) for running `edge-rust` natively on the host

#### Setup & Run (Hybrid Mode — Current Default)

1. Create your local `.env` and set your Gemini API key (optional in 100% offline mode):
   ```bash
   cp .env.example .env
   # Edit .env and uncomment/set GEMINI_API_KEY=...
   ```

2. Start the base infrastructure (`NATS`, `ai-memory`, `Ollama`, and `ai-gateway`) and pull the Tier 1 model (`qwen3:4b`):
   ```bash
   just infra-up
   just pull-local-model
   just status
   ```

3. Start the full backend and launch `edge-rust` natively on the host:
   ```bash
   just dev          # Backend + interactive CLI REPL
   just tui          # Full ratatui TUI (live status, Focus Mode, Approval Gates)
   just handsfree    # Continuous hands-free voice loop (run `just pull-voice-models` first)
   ```

4. Stop all containers:
   ```bash
   just down
   ```

#### HomeLab 24/7 Profile (Omarchy Linux + Tailscale/LAN)

For 24/7 server deployment with token-authenticated NATS (port `8222` disabled) and remote `edge-rust` clients over Tailscale/LAN, use `infra/docker-compose.homelab.yml` and follow **[docs/HOMELAB.md](docs/HOMELAB.md)**.

#### Running in 100% Offline Mode (No API Key)

- **Direct local routing (recommended for offline):** Set `AI_MODEL=jarvis-local` in `core-go`'s environment so `core-go` skips cloud calls entirely and targets `jarvis-local` directly.
- **Automatic fallback:** Leave `GEMINI_API_KEY` unset/commented in `.env`; LiteLLM will automatically fall back from `jarvis-fast` to `jarvis-local` on Ollama.

### Roadmap

#### MVP (`v0.1.0` — Completed)
- Base Docker infrastructure (`NATS`, `ai-memory`, `Ollama`, `ai-gateway`), `core-go` (`read_only`, Circuit Breaker, `jarvis-mcp-docs`), `edge-rust` CLI + push-to-talk, `ml-python` (`faster-whisper` + `Piper`), and UUIDv7 `trace_id` logs.

#### V1 (`v0.2.0` — Completed)
- **V1.1:** Sentence-streaming TTS (`core-go` SSE + `SentenceSplitter`, `ml-python` ordered queue) & full `ratatui` TUI with 10s heartbeats.
- **V1.2:** Multi-MCP (`integrations-ts` sandboxed Markdown notes), Approval Gates (`jarvis.agent.confirm`), and Parallel Tool Calling.
- **V1.3:** Local Wake Word (`ort` + fallback), local wake beep (~120ms), silence endpointing (`--handsfree`), and barge-in (`jarvis.agent.cancel`).
- **V1.4:** Native Prompt Caching (deterministic `[system + tools]` prefix, `drop_params: true`, FinOps `cached_tokens`/`cache_hit_ratio`/`ttft_ms`).
- **V1.5:** 100% opt-in on-demand host context (`--clip`, `--win`, `--ocr` -> `<host_context untrusted="true">`).
- **V1.6:** Focus Mode (`Ctrl+F` / `/focus` / `/digest`), JetStream `JARVIS_EVENTS_IN`, 2-phase `AckSync()`, and `jarvis-local` Digest.
- **V1.7:** Fail-closed external connectors (`n8n`, WhatsApp, Gmail, Calendar) with anti-SSRF allowlist and 11 sorted MCP tools.
- **HomeLab 24/7:** `infra/docker-compose.homelab.yml`, `infra/nats/nats-server.homelab.conf`, `NATS_AUTH_TOKEN` across all 4 NATS clients, and [docs/HOMELAB.md](docs/HOMELAB.md).

#### V2 (`v1.0.0` — Planned)
- **Meta Quest 3 Spatial HUD (`services/edge-xr`):** NATS WebSocket (`port 8080`) driving a floating Passthrough panel for conversation, approval queue, gateway telemetry, and proactive feed.
- Semantic cache (`messkan/prompt-cache`), Tier 3 automatic Prompt Refiner, and production memory via MCP (`Graphiti` bi-temporal graph / `Basic Memory`).
- Full observability (`OpenTelemetry` + `Langfuse`), `Promptfoo` regression suites, ephemeral Docker code sandbox, and Speaker Verification (WeSpeaker ONNX).

### Documentation & ADRs

- **Architecture Overview:** [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)
- **HomeLab 24/7 Deploy Guide:** [docs/HOMELAB.md](docs/HOMELAB.md)
- **V1 Validation Report:** [docs/V1_VALIDATION_REPORT.md](docs/V1_VALIDATION_REPORT.md)
- **Roadmap:** [docs/ROADMAP.md](docs/ROADMAP.md)
- **Agent Invariants:** [AGENTS.md](AGENTS.md)
- **Contracts:** [NATS Event Schema](contracts/schemas/events.schema.json) | [gRPC Audio Proto](contracts/proto/audio.proto)
- **Architecture Decision Records (ADRs):**
  - [ADR-001: MVP Scope](docs/ai-memory/ADR-001-mvp-scope.md)
  - [ADR-002: V1.1 Streaming & TUI](docs/ai-memory/ADR-002-v1-1-streaming-tui.md)
  - [ADR-003: V1.2 Approval Gates & `integrations-ts`](docs/ai-memory/ADR-003-approval-gates-and-integrations-ts.md)
  - [ADR-004: V1.3 Voice VAD, Wake & Barge-in](docs/ai-memory/ADR-004-voice-vad-wake-bargein.md)
  - [ADR-005: V1.4 Native Prompt Caching](docs/ai-memory/ADR-005-native-prompt-caching.md)
  - [ADR-006: V1.5 On-Demand Host Context](docs/ai-memory/ADR-006-ondemand-host-context.md)
  - [ADR-007: V1.6 Focus Mode & JetStream Digest](docs/ai-memory/ADR-007-focus-mode-and-jetstream-digest.md)
  - [ADR-008: V1.7 External Connectors & `n8n` Bridge](docs/ai-memory/ADR-008-external-connectors-n8n-bridge.md)

---

## Documentação em Português (PT-BR)

O **Jarvis** é um **assistente pessoal de IA via terminal, *local-first* e orientado a eventos**, construído como um monorepo de microsserviços poliglota. Cada linguagem roda onde entrega mais resultado: **Rust** roda nativamente no host para áudio em baixa latência, VAD/Wake Word e TUI `ratatui`; **Go** orquestra LLMs, Prompt Caching determinístico, execução Multi-MCP, Focus Mode/Digest e travas de segurança no Docker; **Python** executa STT/TTS local; e **TypeScript** provê tools MCP sandboxed, ingestão de webhooks *fail-closed* e a ponte `n8n` anti-SSRF.

### Arquitetura

*(Veja o diagrama Mermaid na seção em inglês acima.)*

- **Plano de Controle e Texto ([events.schema.json](contracts/schemas/events.schema.json)):** NATS Pub/Sub + JetStream (`JARVIS_EVENTS_IN`) trafega envelopes JSON com `trace_id` (UUIDv7) obrigatório em todos os serviços. Áudio bruto nunca trafega no NATS.
- **Plano de Áudio ([audio.proto](contracts/proto/audio.proto)):** Streaming gRPC trafega áudio PCM 16-bit entre `edge-rust` (host) e `ml-python` (Docker), tanto para STT (`TranscribeStream`) quanto para reprodução TTS (`StreamAudio`).
- **AI Gateway:** o `core-go` nunca chama APIs de LLM diretamente; todo tráfego passa pelo **AI Gateway** self-hosted (LiteLLM em `http://ai-gateway:4000/v1`) com `drop_params: true` e teto de `$5.00 / 30d` (`infra/gateway/config.yaml`). Por padrão (**Modo Híbrido**), `jarvis-fast` usa **Gemini Flash** (`gemini/gemini-3.5-flash-lite` via `GEMINI_API_KEY`) com *fallback* automático para `jarvis-local` (**Ollama** `ollama_chat/qwen3:4b`).

### Divisão dos Serviços Poliglotas

| Serviço | Linguagem | Execução | Responsabilidade |
| :--- | :--- | :--- | :--- |
| `services/edge-rust` | **Rust** | **Nativo no Host** | Captura/reprodução de áudio (`cpal`), VAD/Wake Word `ort` e *barge-in* (`--handsfree`), TUI `ratatui` (`--tui`), contexto sob demanda opt-in (`--clip`/`--win`/`--ocr`), Focus Mode (`Ctrl+F`) e Approval Gates interativos. |
| `services/core-go` | **Go** | Docker | Daemon central, streaming SSE por frase, Prompt Caching determinístico + FinOps (`cached_tokens`, `cache_hit_ratio`, `ttft_ms`), Parallel Tool Calling, 11 tools MCP ordenadas, Digest no JetStream (`JARVIS_EVENTS_IN`), Circuit Breaker (`MAX_TOOL_ITERATIONS=6`) e Approval Gates. |
| `services/ml-python` | **Python (`uv`)** | Docker | Worker local de IA para STT (`faster-whisper` `small`/`int8`) e TTS ordenado por frase (`Piper` / `Kokoro-82M`) com cancelamento de traces (`jarvis.agent.cancel`) e heartbeats de 10s. |
| `services/integrations-ts` | **TypeScript (`pnpm`)** | Docker | Servidor MCP SSE (notas Markdown sandboxed), ingestão proativa *fail-closed* (`POST /webhooks/in/:app`) e ponte `n8n` anti-SSRF (`WhatsApp`, `Gmail`, `Calendar`). |
| `services/edge-xr` | **Web / WebXR** | Browser / Quest 3 (V2) | HUD espacial em Passthrough conectado ao NATS via WebSocket. |

### FinOps de IA (Escada de 4 Níveis) e Segurança

| Nível | Motor | Custo | Papel |
| :--- | :--- | :--- | :--- |
| **Nível 0** | Go determinístico + Cache Semântico (V2) | `R$ 0` | Comandos exatos tratados em Go e `messkan/prompt-cache` (V2). |
| **Nível 1** | **Ollama local** (`jarvis-local`: `ollama_chat/qwen3:4b`) | `R$ 0` | Fallback automático da nuvem, modo 100% offline e sumarização de Digest no Focus Mode. |
| **Nível 2** | **Gemini Flash** (`jarvis-fast`: `gemini/gemini-3.5-flash-lite`) | Baixo custo / Free Tier | **Padrão atual no modo híbrido** para conversas por voz/texto e *tool calling* MCP com Prompt Caching nativo. |
| **Nível 3** | **Gemini Pro / Claude Sonnet** | Sob escalonamento | Planejamento complexo com `prompt-refiner` automático quando os níveis inferiores falharem (V2). |

- **Trava Somente-Leitura por Padrão:** `core-go` impõe `JARVIS_MODE=read_only`; tools `write` e `destructive` exigem `JARVIS_MODE=read_write` e confirmação humana explícita via `jarvis.agent.confirm`.
- **Circuit Breaker:** limite máximo de `MAX_TOOL_ITERATIONS=6` iterações de *tool calling* por `trace_id`.
- **Conectores Fail-Closed:** webhooks de entrada (`POST /webhooks/in/:app`) respondem `503` sem `WEBHOOK_INGEST_SECRET`; chamadas de saída passam por allowlist estrita em `N8N_ALLOWED_WEBHOOKS` com defesa anti-SSRF.
- **Zero Chamadas Diretas a LLMs:** toda requisição passa por `http://ai-gateway:4000/v1`, e o `ai-gateway` recebe apenas `LITELLM_MASTER_KEY` e `GEMINI_API_KEY`.
- **Rastreabilidade Ponta a Ponta:** todo evento NATS e stream gRPC carrega um `trace_id` UUIDv7.

### Início Rápido (Dev Local & HomeLab 24/7)

#### Pré-requisitos

- **Docker** e **Docker Compose v2**
- **[just](https://github.com/casey/just)**
- **Toolchain Rust** (`cargo`) + headers ALSA (`alsa-lib` e `pkgconf` no Arch/Omarchy, ou `libasound2-dev` e `pkg-config` no Debian/Ubuntu) para rodar o `edge-rust` nativamente no host

#### Passo a Passo (Modo Híbrido — Padrão Atual)

1. Crie seu `.env` local e configure sua chave da API do Gemini (opcional no modo 100% offline):
   ```bash
   cp .env.example .env
   # Edite o .env e descomente/defina GEMINI_API_KEY=...
   ```

2. Suba a infraestrutura base (`NATS`, `ai-memory`, `Ollama` e `ai-gateway`) e baixe o modelo local de Nível 1 (`qwen3:4b`):
   ```bash
   just infra-up
   just pull-local-model
   just status
   ```

3. Suba todo o backend e abra o `edge-rust` nativamente no host:
   ```bash
   just dev          # Backend + CLI REPL interativo
   just tui          # TUI completa em ratatui (status ao vivo, Focus Mode, Approval Gates)
   just handsfree    # Loop contínuo de voz hands-free (rode `just pull-voice-models` antes)
   ```

4. Para encerrar os containers:
   ```bash
   just down
   ```

#### Perfil HomeLab 24/7 (Omarchy Linux + Tailscale/LAN)

Para rodar o backend 24/7 com NATS autenticado por token (porta `8222` desabilitada) e conectar clientes `edge-rust` remotos via Tailscale/LAN, utilize `infra/docker-compose.homelab.yml` e siga o guia em **[docs/HOMELAB.md](docs/HOMELAB.md)**.

#### Rodando em Modo 100% Offline (Sem API Key)

- **Roteamento local direto (recomendado para offline):** Defina `AI_MODEL=jarvis-local` no ambiente do `core-go` para que ele evite chamadas em nuvem e aponte diretamente para `jarvis-local`.
- **Fallback automático:** Deixe `GEMINI_API_KEY` comentada/vazia no `.env`; o LiteLLM fará o *fallback* automático de `jarvis-fast` para `jarvis-local` no Ollama.

### Roadmap

- **MVP (`v0.1.0` — Concluído):** Infra base (`NATS`, `ai-memory`, `Ollama` `qwen3:4b`, `ai-gateway`), `core-go` (`read_only`, Circuit Breaker, `jarvis-mcp-docs`), `ml-python` (`faster-whisper` + `Piper` via gRPC/NATS), `edge-rust` nativo no host (CLI + *push-to-talk*) e logs com `trace_id` UUIDv7.
- **V1 (`v0.2.0` — Concluído):** Streaming TTS por frase e TUI `ratatui` (V1.1), Multi-MCP + Approval Gates + Parallel Tool Calling (V1.2), Wake Word/VAD `ort` + *barge-in* (V1.3), Prompt Caching nativo + FinOps (V1.4), contexto sob demanda opt-in (V1.5), Focus Mode + JetStream Digest (V1.6), conectores externos `n8n`/WhatsApp/Gmail/Calendar *fail-closed* (V1.7) e perfil **HomeLab 24/7** (`docs/HOMELAB.md`).
- **V2 (`v1.0.0` — Planejado):** HUD espacial no **Meta Quest 3** (`services/edge-xr` via NATS WebSocket), cache semântico, Refiner automático no Nível 3, memória de produção (`Graphiti` / `Basic Memory`), `OpenTelemetry` + `Langfuse`, `Promptfoo`, Sandbox Docker efêmero e Speaker Verification.

### Documentação & ADRs

- **Visão de Arquitetura:** [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)
- **Guia HomeLab 24/7:** [docs/HOMELAB.md](docs/HOMELAB.md)
- **Relatório de Validação V1:** [docs/V1_VALIDATION_REPORT.md](docs/V1_VALIDATION_REPORT.md)
- **Roadmap:** [docs/ROADMAP.md](docs/ROADMAP.md)
- **Invariantes para Agentes:** [AGENTS.md](AGENTS.md)
- **Contratos:** [Schema de Eventos NATS](contracts/schemas/events.schema.json) | [Proto de Áudio gRPC](contracts/proto/audio.proto)
- **Registros de Decisão Arquitetural (ADRs):**
  - [ADR-001: Escopo do MVP](docs/ai-memory/ADR-001-mvp-scope.md)
  - [ADR-002: V1.1 Streaming & TUI](docs/ai-memory/ADR-002-v1-1-streaming-tui.md)
  - [ADR-003: V1.2 Approval Gates & `integrations-ts`](docs/ai-memory/ADR-003-approval-gates-and-integrations-ts.md)
  - [ADR-004: V1.3 Voz VAD, Wake & Barge-in](docs/ai-memory/ADR-004-voice-vad-wake-bargein.md)
  - [ADR-005: V1.4 Prompt Caching Nativo](docs/ai-memory/ADR-005-native-prompt-caching.md)
  - [ADR-006: V1.5 Contexto sob Demanda](docs/ai-memory/ADR-006-ondemand-host-context.md)
  - [ADR-007: V1.6 Focus Mode & JetStream Digest](docs/ai-memory/ADR-007-focus-mode-and-jetstream-digest.md)
  - [ADR-008: V1.7 Conectores Externos & Ponte `n8n`](docs/ai-memory/ADR-008-external-connectors-n8n-bridge.md)

---

## License / Licença

Released under the [MIT License](LICENSE).
