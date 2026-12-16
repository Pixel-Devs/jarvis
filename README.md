# Jarvis — Polyglot Local-First Terminal AI Assistant

[![CI](https://github.com/Pixel-Devs/jarvis/actions/workflows/ci.yml/badge.svg)](https://github.com/Pixel-Devs/jarvis/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](LICENSE)

> **Language / Idioma:** [English (EN)](#english-documentation) | [Português (PT-BR)](#documentação-em-português-pt-br)

---

## English Documentation

Jarvis is a **local-first, event-driven personal AI assistant** built as a polyglot microservices monorepo. Each language runs where it excels: **Rust** runs natively on the host for low-latency audio capture and terminal UX, **Go** orchestrates LLM workflows, MCP tool execution, and safety guardrails inside Docker, and **Python** handles local speech-to-text and text-to-speech inference.

### Architecture

- **Control & Text Plane ([events.schema.json](contracts/schemas/events.schema.json)):** NATS Pub/Sub + JetStream carries JSON envelopes with mandatory UUIDv7 `trace_id` propagation across all services. Raw audio never touches NATS.
- **Audio Plane ([audio.proto](contracts/proto/audio.proto)):** gRPC streaming carries raw 16-bit PCM audio between `edge-rust` (host) and `ml-python` (Docker) for both STT (`TranscribeStream`) and TTS playback (`StreamAudio`).
- **LLM Gateway:** `core-go` never calls LLM provider APIs directly; all inference routes through a self-hosted LiteLLM **AI Gateway** (`http://ai-gateway:4000/v1`) with a `$5.00 / 30d` budget cap (`infra/gateway/config.yaml`). By default (**Hybrid Mode**), `jarvis-fast` uses **Gemini Flash** (`gemini/gemini-3.5-flash-lite` via `GEMINI_API_KEY`) with automatic fallback to `jarvis-local` (**Ollama** `ollama_chat/qwen3:4b`).

```mermaid
flowchart LR
    subgraph Host["Host Machine (Native)"]
        ER["edge-rust (cpal audio, CLI / Push-to-Talk)"]
    end

    subgraph Bus["Message & Audio Transport"]
        NATS["NATS JetStream (Control, Text, Confirm, State)"]
        GRPC["gRPC Streaming (16kHz PCM Audio)"]
    end

    subgraph Docker["Docker Compose Backend"]
        CG["core-go (Orchestrator, mcp-go, Circuit Breaker)"]
        MCP["Read-Only MCP Server (MVP: docs/)"]
        MLP["ml-python (faster-whisper STT, Piper/Kokoro TTS)"]
        GW["ai-gateway (LiteLLM Proxy + $5/30d Cap)"]
        CL["Gemini Flash (jarvis-fast Default)"]
        OL["Ollama qwen3:4b (jarvis-local Fallback / Offline)"]
        MEM["ai-memory (Git-versioned Engineering Wiki)"]
    end

    ER -- "jarvis.input.text / confirm" --> NATS
    NATS -- "jarvis.agent.response / audio.play" --> ER
    ER -- "PCM AudioChunk" --> GRPC
    GRPC --> MLP
    MLP -- "Transcript -> jarvis.input.text" --> NATS
    NATS -- "jarvis.agent.response" --> MLP
    NATS <--> CG
    CG <--> MCP
    CG -- "OpenAI-compatible /v1" --> GW
    GW -- "jarvis-fast (Hybrid Default)" --> CL
    GW -. "jarvis-local (Fallback / Offline)" .-> OL
    MEM -. "ADRs & Handoffs" .- CG
```

### Polyglot Service Breakdown

| Service | Language | Runtime | Responsibility |
| :--- | :--- | :--- | :--- |
| `services/edge-rust` | **Rust** | **Native Host** | Real-time audio capture (`cpal`), playback, CLI/push-to-talk (MVP), `ratatui` TUI & `ort` VAD/Wake Word (V1). |
| `services/core-go` | **Go** | Docker | Central daemon, LLM orchestration, MCP Host (`mcp-go`), Circuit Breaker, Approval Gates, and `trace_id` routing. |
| `services/ml-python` | **Python (`uv`)** | Docker | Local AI worker for STT (`faster-whisper` `small`/`int8`) and TTS (`Piper` / `Kokoro-82M`) over gRPC + NATS. |
| `services/integrations-ts` | **TypeScript (`pnpm`)** | Docker (V1) | Custom MCP servers and external bridges (WhatsApp, n8n, Playwright). |
| `services/edge-xr` | **Web / WebXR** | Browser / Quest 3 (V2) | Spatial Passthrough HUD connected to NATS over WebSocket. |

### AI FinOps & Security Guardrails

#### 4-Tier Cost Ladder

| Tier | Engine | Cost | Role |
| :--- | :--- | :--- | :--- |
| **Tier 0** | Deterministic Go + Semantic Cache (V2) | `$0` | Exact command matching in Go and `messkan/prompt-cache` (V2). |
| **Tier 1** | Local **Ollama** (`jarvis-local`: `ollama_chat/qwen3:4b`) | `$0` | Automatic cloud fallback, 100% offline mode, and webhook triage. |
| **Tier 2** | **Gemini Flash** (`jarvis-fast`: `gemini/gemini-3.5-flash-lite`) | Low / Free Tier | **Current MVP hybrid default** for daily voice/text conversations and simple MCP tool calling. |
| **Tier 3** | **Gemini Pro / Claude Sonnet** | On Escalation | Complex planning with automatic `prompt-refiner` when lower tiers fail. |

#### Safety & Governance

- **Read-Only MVP Lock:** `core-go` enforces `JARVIS_MODE=read_only` with a single read-only MCP server (scoped to `docs/`).
- **Circuit Breaker:** Hard cap of `MAX_TOOL_ITERATIONS=6` tool-calling loops per `trace_id`.
- **Approval Gates:** Destructive actions or external side effects require explicit user confirmation via `jarvis.agent.confirm`.
- **Zero Direct LLM Calls:** All model requests go through `http://ai-gateway:4000/v1` with a `$5.00 / 30d` budget cap in `infra/gateway/config.yaml`.
- **End-to-End Traceability:** Every NATS message and gRPC stream carries a UUIDv7 `trace_id`.

### Quickstart (Hybrid Default & 100% Offline MVP)

#### Prerequisites

- **Docker** & **Docker Compose v2**
- **[just](https://github.com/casey/just)** command runner
- **Rust toolchain** (`cargo`) + ALSA headers (`libasound2-dev` on Debian/Ubuntu or `alsa-lib` + `pkgconf` on Arch) for running `edge-rust` natively on the host

#### Setup & Run (Hybrid Mode — Current Default)

In Hybrid Mode (`infra/gateway/config.yaml`), `core-go` requests `jarvis-fast` (`gemini/gemini-3.5-flash-lite` via `GEMINI_API_KEY`) with a `$5.00 / 30d` budget cap and automatic fallback to `jarvis-local` (`ollama_chat/qwen3:4b`):

1. Create your local `.env` and set your Gemini API key:
   ```bash
   cp .env.example .env
   # Edit .env and uncomment/set GEMINI_API_KEY=...
   ```

2. Start the base infrastructure (`NATS`, `ai-memory`, `Ollama`, and `ai-gateway`):
   ```bash
   just infra-up
   ```

3. Pull the local Tier 1 model (`qwen3:4b`) into Ollama (required for fallback and offline mode):
   ```bash
   just pull-local-model
   ```

4. Check container and NATS health:
   ```bash
   just status
   ```

5. Start the full backend and launch `edge-rust` natively on the host (type `/ptt` in the REPL for push-to-talk voice):
   ```bash
   just dev
   ```

6. Stop all containers:
   ```bash
   just down
   ```

#### Running in 100% Offline Mode (No API Key)

You can run Jarvis completely offline using only local Ollama (`qwen3:4b`) in two ways:
- **Direct local routing (recommended for offline):** Set `AI_MODEL=jarvis-local` in `core-go`'s environment (for example via `infra/docker-compose.override.yml`) so `core-go` skips cloud calls entirely and targets `jarvis-local` directly.
- **Automatic fallback:** Leave `GEMINI_API_KEY` unset/commented in `.env`; LiteLLM will automatically fall back from `jarvis-fast` to `jarvis-local` on Ollama.

### Roadmap

#### MVP (`v0.1.0` — Completed)
- Base Docker infrastructure: `NATS`, `ai-memory`, `Ollama` (`qwen3:4b`), and `ai-gateway` (LiteLLM).
- `core-go`: NATS consumer/publisher, AI Gateway client, `JARVIS_MODE=read_only`, Circuit Breaker (`MAX_TOOL_ITERATIONS=6`), and 1 read-only MCP server (`docs/`).
- `edge-rust`: Native host CLI + push-to-talk audio capture/playback (`cpal`) + gRPC client (`tonic`).
- `ml-python`: `faster-whisper` STT + `Piper` TTS over gRPC and NATS.
- Structured logging with end-to-end UUIDv7 `trace_id`.

#### V1 (`v0.2.0`) — Daily Driver & Proactivity
- Local Wake Word (`ort`), immediate wake acknowledgment, sentence-streaming TTS, and barge-in interruption.
- Full `ratatui` TUI with live service state panel (`jarvis.sys.state.*`) and on-demand host context (clipboard / active window).
- `integrations-ts` + `n8n` (WhatsApp, Gmail, Calendar) protected by Approval Gates (`jarvis.agent.confirm`).
- Focus Mode, JetStream notification batching (Digest), Parallel Tool Calling, and native Prompt Caching.

#### V2 (`v1.0.0`) — Scale, Hardening & Spatial HUD
- **Meta Quest 3 Spatial HUD (`services/edge-xr`):** NATS WebSocket (`port 8080`) driving a floating Passthrough panel for conversation, approval queue, gateway telemetry, and proactive feed.
- Semantic cache (`messkan/prompt-cache`), Tier 3 automatic Prompt Refiner, and production memory via MCP (`Graphiti` bi-temporal graph / `Basic Memory`).
- Full observability (`OpenTelemetry` + `Langfuse`), `Promptfoo` regression suites, ephemeral Docker code sandbox, and Speaker Verification (WeSpeaker ONNX).

### Documentation & ADRs

- **Architecture Decisions:** [ADR-001: MVP Scope](docs/ai-memory/ADR-001-mvp-scope.md)
- **Architecture Overview:** [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)
- **Roadmap:** [docs/ROADMAP.md](docs/ROADMAP.md)
- **Agent Invariants:** [AGENTS.md](AGENTS.md)
- **Contracts:** [NATS Event Schema](contracts/schemas/events.schema.json) | [gRPC Audio Proto](contracts/proto/audio.proto)

---

## Documentação em Português (PT-BR)

O **Jarvis** é um **assistente pessoal de IA via terminal, *local-first* e orientado a eventos**, construído como um monorepo de microsserviços poliglota. Cada linguagem roda onde entrega mais resultado: **Rust** roda nativamente no host para captura de áudio com baixa latência e UX de terminal, **Go** orquestra fluxos de LLM, ferramentas MCP e travas de segurança no Docker, e **Python** executa a inferência local de STT e TTS.

### Arquitetura

*(Veja o diagrama Mermaid na seção em inglês acima.)*

- **Plano de Controle e Texto ([events.schema.json](contracts/schemas/events.schema.json)):** NATS Pub/Sub + JetStream trafega envelopes JSON com `trace_id` (UUIDv7) obrigatório em todos os serviços. Áudio bruto nunca trafega no NATS.
- **Plano de Áudio ([audio.proto](contracts/proto/audio.proto)):** Streaming gRPC trafega áudio PCM 16-bit entre `edge-rust` (host) e `ml-python` (Docker), tanto para STT (`TranscribeStream`) quanto para reprodução TTS (`StreamAudio`).
- **AI Gateway:** o `core-go` nunca chama APIs de LLM diretamente; todo tráfego passa pelo **AI Gateway** self-hosted (LiteLLM em `http://ai-gateway:4000/v1`) com teto de `$5.00 / 30d` (`infra/gateway/config.yaml`). Por padrão (**Modo Híbrido**), `jarvis-fast` usa **Gemini Flash** (`gemini/gemini-3.5-flash-lite` via `GEMINI_API_KEY`) com *fallback* automático para `jarvis-local` (**Ollama** `ollama_chat/qwen3:4b`).

### Divisão dos Serviços Poliglotas

| Serviço | Linguagem | Execução | Responsabilidade |
| :--- | :--- | :--- | :--- |
| `services/edge-rust` | **Rust** | **Nativo no Host** | Captura e reprodução de áudio (`cpal`), CLI/*push-to-talk* (MVP), TUI `ratatui` e VAD/Wake Word `ort` (V1). |
| `services/core-go` | **Go** | Docker | Daemon central, orquestração de LLM, Host MCP (`mcp-go`), Circuit Breaker, Approval Gates e roteamento por `trace_id`. |
| `services/ml-python` | **Python (`uv`)** | Docker | Worker local de IA para STT (`faster-whisper` `small`/`int8`) e TTS (`Piper` / `Kokoro-82M`) via gRPC + NATS. |
| `services/integrations-ts` | **TypeScript (`pnpm`)** | Docker (V1) | Servidores MCP customizados e pontes externas (WhatsApp, n8n, Playwright). |
| `services/edge-xr` | **Web / WebXR** | Browser / Quest 3 (V2) | HUD espacial em Passthrough conectado ao NATS via WebSocket. |

### FinOps de IA (Escada de 4 Níveis) e Segurança

| Nível | Motor | Custo | Papel |
| :--- | :--- | :--- | :--- |
| **Nível 0** | Go determinístico + Cache Semântico (V2) | `R$ 0` | Comandos exatos tratados em Go e `messkan/prompt-cache` (V2). |
| **Nível 1** | **Ollama local** (`jarvis-local`: `ollama_chat/qwen3:4b`) | `R$ 0` | Fallback automático da nuvem, modo 100% offline e triagem de webhooks. |
| **Nível 2** | **Gemini Flash** (`jarvis-fast`: `gemini/gemini-3.5-flash-lite`) | Baixo custo / Free Tier | **Padrão atual no modo híbrido do MVP** para conversas por voz/texto e *tool calling* simples via MCP. |
| **Nível 3** | **Gemini Pro / Claude Sonnet** | Sob escalonamento | Planejamento complexo com `prompt-refiner` automático quando os níveis inferiores falharem. |

- **Trava Somente-Leitura no MVP:** `core-go` impõe `JARVIS_MODE=read_only` com 1 servidor MCP somente-leitura (restrito a `docs/`).
- **Circuit Breaker:** limite máximo de `MAX_TOOL_ITERATIONS=6` iterações de *tool calling* por `trace_id`.
- **Approval Gates:** ações destrutivas ou envios externos exigem confirmação explícita via `jarvis.agent.confirm`.
- **Zero Chamadas Diretas a LLMs:** toda requisição passa por `http://ai-gateway:4000/v1` com teto de `$5.00 / 30d` em `infra/gateway/config.yaml`.
- **Rastreabilidade Ponta a Ponta:** todo evento NATS e stream gRPC carrega um `trace_id` UUIDv7.

### Início Rápido (Modo Híbrido Padrão e Modo 100% Offline)

#### Pré-requisitos

- **Docker** e **Docker Compose v2**
- **[just](https://github.com/casey/just)**
- **Toolchain Rust** (`cargo`) + headers ALSA (`alsa-lib` e `pkgconf` no Arch, ou `libasound2-dev` e `pkg-config` no Debian/Ubuntu) para rodar o `edge-rust` nativamente no host

#### Passo a Passo (Modo Híbrido — Padrão Atual)

No Modo Híbrido (`infra/gateway/config.yaml`), o `core-go` usa `jarvis-fast` (`gemini/gemini-3.5-flash-lite` via `GEMINI_API_KEY`) com teto de `$5.00 / 30d` e *fallback* automático para `jarvis-local` (`ollama_chat/qwen3:4b`):

1. Crie seu `.env` local e configure sua chave da API do Gemini:
   ```bash
   cp .env.example .env
   # Edite o .env e descomente/defina GEMINI_API_KEY=...
   ```

2. Suba a infraestrutura base (`NATS`, `ai-memory`, `Ollama` e `ai-gateway`):
   ```bash
   just infra-up
   ```

3. Baixe o modelo local de Nível 1 (`qwen3:4b`) no Ollama (necessário para o fallback e para o modo offline):
   ```bash
   just pull-local-model
   ```

4. Verifique o status dos containers e a saúde do NATS:
   ```bash
   just status
   ```

5. Suba todo o backend e abra o `edge-rust` nativamente no host (digite `/ptt` no REPL para usar voz *push-to-talk*):
   ```bash
   just dev
   ```

6. Para encerrar os containers:
   ```bash
   just down
   ```

#### Rodando em Modo 100% Offline (Sem API Key)

Você pode rodar o Jarvis totalmente offline usando apenas o Ollama local (`qwen3:4b`) de duas formas:
- **Roteamento local direto (recomendado para offline):** Defina `AI_MODEL=jarvis-local` no ambiente do `core-go` (por exemplo via `infra/docker-compose.override.yml`) para que o `core-go` evite chamadas em nuvem e aponte diretamente para `jarvis-local`.
- **Fallback automático:** Deixe `GEMINI_API_KEY` comentada/vazia no `.env`; o LiteLLM fará o *fallback* automático de `jarvis-fast` para `jarvis-local` no Ollama.

### Roadmap

- **MVP (`v0.1.0` — Concluído):** Infra base (`NATS`, `ai-memory`, `Ollama` `qwen3:4b`, `ai-gateway`), `core-go` (`read_only`, Circuit Breaker, MCP `docs/`), `ml-python` (`faster-whisper` + `Piper` via gRPC/NATS), `edge-rust` nativo no host (CLI + *push-to-talk*) e logs com `trace_id` UUIDv7.
- **V1 (`v0.2.0`):** Wake word local (`ort`), *wake acknowledgment*, TTS em streaming por frase, *barge-in*, TUI completa em `ratatui`, `integrations-ts` + `n8n` com *Approval Gates*, contexto sob demanda, Focus Mode / Digest e Parallel Tool Calling.
- **V2 (`v1.0.0`):** HUD espacial no **Meta Quest 3** (`services/edge-xr` via NATS WebSocket), cache semântico, Refiner automático no Nível 3, memória de produção (`Graphiti` / `Basic Memory`), `OpenTelemetry` + `Langfuse`, `Promptfoo`, Sandbox Docker efêmero e Speaker Verification.

### Documentação & ADRs

- **Decisões Arquiteturais:** [ADR-001: Escopo do MVP](docs/ai-memory/ADR-001-mvp-scope.md)
- **Visão de Arquitetura:** [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)
- **Roadmap:** [docs/ROADMAP.md](docs/ROADMAP.md)
- **Invariantes para Agentes:** [AGENTS.md](AGENTS.md)
- **Contratos:** [Schema de Eventos NATS](contracts/schemas/events.schema.json) | [Proto de Áudio gRPC](contracts/proto/audio.proto)

---

## License / Licença

Released under the [MIT License](LICENSE).
