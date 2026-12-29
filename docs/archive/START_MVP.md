> [!NOTE]
> **Documento Histórico (`v0.1.0-mvp`):** Este arquivo serviu como guia de inicialização do MVP. Para rodar e operar o Jarvis V1 (`v0.2.0`) atualmente, consulte [`README.md`](../../README.md) e [`docs/HOMELAB.md`](../HOMELAB.md).

# START_MVP.md — Prompt de Inicialização para IA via Terminal

Use este arquivo para iniciar o desenvolvimento do MVP do Jarvis com um agente de IA no terminal (Claude Code, Gemini CLI, Codex, OpenCode, Aider, etc.) dentro do VS Code.

## Como usar
1. Extraia o `.zip` e abra a pasta `jarvis/` no VS Code.
2. Copie `.env.example` para `.env` e preencha sua `GEMINI_API_KEY`.
3. No terminal integrado, abra sua IA de preferência e envie o comando:
   > `Leia AGENTS.md, docs/ARCHITECTURE.md, docs/ROADMAP.md e START_MVP.md, e comece executando a Etapa 1.`

---

## Contexto e Escopo do MVP (Aprovado pelo Conselho)
- **Entra agora (MVP):** `NATS`, `ai-memory`, `Ollama` (fallback Nível 1), `AI Gateway` (LiteLLM com Gemini Flash Nível 2), `core-go` (modo `read_only`, 1 MCP somente-leitura, Circuit Breaker máx. 6 iterações), `ml-python` (STT `faster-whisper` + TTS `Piper`/`Kokoro`) e `edge-rust` mínimo (CLI + push-to-talk, rodando nativo no host).
- **Fica de fora (V1/V2):** `integrations-ts` (WhatsApp/n8n), wake word/barge-in, cache semântico, Refiner Nível 3, `Graphiti`/`Basic Memory`, Speaker Verification e `Promptfoo`.

## Plano de Execução Passo a Passo

### Etapa 1 — Subir Infraestrutura Base
- Validar `infra/docker-compose.yml`, `infra/nats/nats-server.conf` e `infra/gateway/config.yaml`.
- Rodar `just infra-up` e `just pull-local-model` (`qwen3:4b`).
- Confirmar saúde do NATS (`http://127.0.0.1:8222/healthz`) e do AI Gateway (`http://127.0.0.1:4000/health`).

### Etapa 2 — Skeleton do `core-go` (Texto -> LLM -> Resposta via NATS)
- Inicializar `services/core-go/go.mod` e criar `cmd/jarvisd/main.go` + `Dockerfile`.
- Assinar `jarvis.input.text`, validar envelope JSON (`trace_id`), chamar `AI_GATEWAY_URL` (`model: jarvis-fast`) e publicar resposta em `jarvis.agent.response`.
- Implementar Circuit Breaker (`MAX_TOOL_ITERATIONS=6`) e trava `JARVIS_MODE=read_only`.

### Etapa 3 — Skeleton do `edge-rust` (CLI Nativo no Host)
- Inicializar `services/edge-rust/Cargo.toml`.
- Conectar em `nats://127.0.0.1:4222`.
- Permitir digitar um comando no terminal, publicar em `jarvis.input.text` com `trace_id` (UUIDv7) e exibir o retorno de `jarvis.agent.response`.

### Etapa 4 — Primeiro MCP Somente-Leitura no `core-go`
- Integrar `mcp-go` ao `core-go` conectando a 1 servidor MCP somente-leitura (ex: filesystem restrito a `docs/`).
- Validar *tool calling* ponta a ponta pelo terminal do `edge-rust`.

### Etapa 5 — Camada de Voz (`ml-python` + Push-to-Talk no `edge-rust`)
- Inicializar `services/ml-python/pyproject.toml` com `uv` e criar `Dockerfile`.
- Expor servidor gRPC (`contracts/proto/audio.proto`) para receber áudio do `edge-rust`, transcrever com `faster-whisper` (`small`, `int8`), publicar em `jarvis.input.text`, ouvir `jarvis.agent.response` e sintetizar áudio com `Piper`/`Kokoro` em `jarvis.audio.play`.
- Adicionar captura (`cpal`) e reprodução de áudio no `edge-rust` ativada por atalho (push-to-talk).

## Critério de Conclusão do MVP
Você pressiona um atalho no terminal (`edge-rust`), faz uma pergunta sobre um arquivo em `docs/`, o `ml-python` transcreve, o `core-go` consulta o MCP via Gemini Flash (com fallback automático para Ollama), e o `edge-rust` exibe o texto e toca a resposta no fone com `trace_id` rastreável nos logs.
