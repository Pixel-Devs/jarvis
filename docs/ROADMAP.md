# Roadmap — Projeto Jarvis

## MVP (v0.1.0 — Concluído)
- [x] Infra base no Docker: `NATS`, `ai-memory`, `Ollama` (`qwen3:4b`) e `AI Gateway` (LiteLLM com Gemini Flash + fallback local).
- [x] `core-go`: assinatura NATS, chamada ao AI Gateway, `JARVIS_MODE=read_only`, Circuit Breaker (máx. 6 iterações) e 1 MCP somente-leitura.
- [x] `edge-rust`: CLI nativo no host conectado ao NATS + gravação *push-to-talk* (`cpal`).
- [x] `ml-python`: STT (`faster-whisper`) + TTS (`Piper`/`Kokoro`) via gRPC + NATS.
- [x] Logs estruturados com `trace_id` (UUIDv7) de ponta a ponta.

## V1 (Uso Diário e Proatividade)
- [x] **V1.1:** TTS em streaming por frase (`core-go` SSE + `SentenceSplitter`, `ml-python` fila por `seq`, `edge-rust` fila ordenada e `/stop`).
- [x] **V1.1:** TUI completa em `ratatui` (`edge-rust --tui` / `just tui`) com painel de status ao vivo (`jarvis.sys.state.*`, heartbeats a cada 10s).
- [ ] Wake Word local (`ort`), *wake acknowledgment* e *barge-in* automático via VAD.
- [ ] `integrations-ts` + `n8n` (WhatsApp, Gmail, Calendar) com *Approval Gates* (`jarvis.agent.confirm`).
- [ ] Contexto sob demanda no `edge-rust` (clipboard / janela ativa / OCR pontual).
- [ ] Focus Mode automático e Digest inteligente (batching de notificações no NATS JetStream).
- [ ] Parallel Tool Calling no `core-go` e Prompt Caching nativo (prefixo estático).

## V2 (Escala, Blindagem e Inteligência Avançada)
- [ ] Cache semântico (`messkan/prompt-cache`) e comandos determinísticos de Nível 0.
- [ ] Escalonamento Nível 3 com Prompt Refiner automático (`internal/agent/refiner.go`).
- [ ] Memória de produção via MCP (`Graphiti` bi-temporal ou `Basic Memory` + Obsidian).
- [ ] Observabilidade completa (`OpenTelemetry` + `Langfuse`) e testes de regressão (`Promptfoo`).
- [ ] Blindagem: Sandbox Docker efêmero para execução de código e *Speaker Verification* (WeSpeaker ONNX).
