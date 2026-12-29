# Roadmap — Projeto Jarvis

## MVP (v0.1.0 — Concluído)
- [x] Infra base no Docker: `NATS`, `ai-memory`, `Ollama` (`qwen3:4b`) e `AI Gateway` (LiteLLM com Gemini Flash + fallback local).
- [x] `core-go`: assinatura NATS, chamada ao AI Gateway, `JARVIS_MODE=read_only`, Circuit Breaker (máx. 6 iterações) e 1 MCP somente-leitura.
- [x] `edge-rust`: CLI nativo no host conectado ao NATS + gravação *push-to-talk* (`cpal`).
- [x] `ml-python`: STT (`faster-whisper`) + TTS (`Piper`/`Kokoro`) via gRPC + NATS.
- [x] Logs estruturados com `trace_id` (UUIDv7) de ponta a ponta.

## V1 (v0.2.0 — Concluído)
- [x] **V1.1:** TTS em streaming por frase (`core-go` SSE + `SentenceSplitter`, `ml-python` fila por `seq`, `edge-rust` fila ordenada e `/stop`).
- [x] **V1.1:** TUI completa em `ratatui` (`edge-rust --tui` / `just tui`) com painel de status ao vivo (`jarvis.sys.state.*`, heartbeats a cada 10s).
- [x] **V1.3:** Wake Word local (`ort` + fallback `EnergyVad`/`VadFallbackWake`), *wake acknowledgment* local (bip ~120ms), *endpointing* por silêncio (`--handsfree` / `Ctrl+H`) e *barge-in* automático via `jarvis.agent.cancel`.
- [x] **V1.2:** Multi-MCP (`integrations-ts` em TypeScript/`pnpm` sobre SSE para notas Markdown sandboxed) com *Approval Gates* (`jarvis.agent.confirm` / `jarvis.agent.confirm.reply` + prompt interativo na TUI).
- [x] **V1.7:** Conectores externos (`n8n`, WhatsApp, Gmail, Calendar) protegidos pelos *Approval Gates* e ponte *fail-closed* com allowlist anti-SSRF.
- [x] **V1.5:** Contexto sob demanda no `edge-rust` (clipboard / janela ativa / OCR pontual 100% opt-in, `<host_context untrusted="true">` preservando o prefixo estático V1.4 e logs apenas com metadados).
- [x] **V1.6:** Focus Mode automático e Digest inteligente (stream `JARVIS_EVENTS_IN` no NATS JetStream, `Ack()` em 2 fases, resumo em `jarvis-local` com fallback determinístico, `Ctrl+F`/TUI e auto-detecção 100% opt-in).
- [x] **V1.2:** Parallel Tool Calling (`ToolReadOnly` em paralelo preservando ordem) no `core-go`.
- [x] **V1.4:** Prompt Caching nativo (prefixo estático determinístico `[system + tools]` no `core-go`, `drop_params: true` no LiteLLM e telemetria de `cached_tokens`, `cache_hit_ratio` e `ttft_ms`).
- [x] **HomeLab 24/7 (`v0.2.0`):** Perfil Docker dedicado (`infra/docker-compose.homelab.yml`), NATS autenticado por token sem porta HTTP `8222` (`infra/nats/nats-server.homelab.conf`), suporte a `NATS_AUTH_TOKEN` nos 4 serviços e guia [docs/HOMELAB.md](HOMELAB.md).

## V2 (Escala, Blindagem e Inteligência Avançada)
- [ ] Cache semântico (`messkan/prompt-cache`) e comandos determinísticos de Nível 0.
- [ ] Escalonamento Nível 3 com Prompt Refiner automático (`internal/agent/refiner.go`).
- [ ] Memória de produção via MCP (`Graphiti` bi-temporal ou `Basic Memory` + Obsidian).
- [ ] Observabilidade completa (`OpenTelemetry` + `Langfuse`) e testes de regressão (`Promptfoo`).
- [ ] Blindagem: Sandbox Docker efêmero para execução de código e *Speaker Verification* (WeSpeaker ONNX).
