---
type: Note
---
## ADR-002: Streaming por Frase, Heartbeats e TUI `ratatui` (V1.1)
- **Status:** Implementado
- **Fase:** V1.1
- **Data:** 2026-12-15
- **Contexto:** No MVP (`v0.1.0-mvp`), o `core-go` aguardava a resposta completa do LLM antes de publicar no NATS, aumentando a latência percebida até o primeiro áudio TTS no `edge-rust`, além de oferecer apenas REPL em linha de comando sem visibilidade em tempo real do estado dos serviços.
- **Decisão:**
  1. **Streaming SSE + Sentence Splitter (`core-go`):** `gateway.Client.ChatStream` consome SSE com `stream_options.include_usage=true` (preservando `X-Jarvis-Trace-ID`, *tool calling* e FinOps), e `agent.SentenceSplitter` remove blocos `<think>...</think>` e libera frases em pontuação terminal (`.`, `?`, `!` seguido de espaço) ou `\n` sem quebrar versões/decimais (`v0.1.0`, `3.14`).
  2. **Contrato Incremental Retrocompatível (`contracts/schemas/events.schema.json`):** `jarvis.agent.response` e `jarvis.audio.play` passam a aceitar `seq` (int >= 0, default `0`) e `is_final` (bool, default `true`), mantendo `JARVIS_MODE=read_only`, `MAX_TOOL_ITERATIONS=6` e zero PCM bruto no NATS.
  3. **Fila Sequencial de TTS (`ml-python`):** `TTSDispatcher` processa chunks por `trace_id` em fila assíncrona ordenada, armazena no `AudioStore` (default `32` itens) com `audio_id = "<trace_id>:<seq>"` e publica `jarvis.audio.play` com `seq` e `is_final`.
  4. **Heartbeats e TUI `ratatui` (`edge-rust`):** Todos os serviços publicam heartbeats a cada 10s em `jarvis.sys.state.<svc>` (`status`, `service`, `uptime_sec`). O `edge-rust --tui` (`just tui`) exibe barra de status ao vivo, painel de conversa em tempo real e fila de áudio ordenada com atalhos `/ptt` (`Ctrl+R`), `/stop` (`Ctrl+S`) e `/quit` (`Ctrl+C`).
- **Consequências:** Redução significativa da latência até a primeira frase falada sem abrir mão da compatibilidade com `--once`, `--ptt` e o REPL padrão do MVP.
