---
type: Note
---
## ADR-004: Voz Fluida — VAD (`ort` + Fallback), Wake Word, Wake Acknowledgment e Barge-in (V1.3)
- **Status:** Implementado
- **Fase:** V1.3
- **Data:** 2026-12-24
- **Contexto:** Após o streaming TTS por frase (V1.1) e Approval Gates (V1.2), o `edge-rust` ainda dependia de *push-to-talk* manual (`/ptt`) e não conseguia interromper uma resposta em voo no `core-go` e `ml-python` quando o usuário falava por cima (*barge-in*) ou acionava `/stop`.
- **Decisão:**
  1. **Contratos NATS (`contracts/schemas/events.schema.json`):** Documentação de `jarvis.audio.wake` (`keyword`, `confidence`, `engine`: `"ort" | "energy" | "manual"`) e `jarvis.agent.cancel` (`target_trace_id`, `reason`: `"barge_in" | "user_stop" | "new_input"`), mantendo zero PCM bruto no NATS e propagando `trace_id` UUIDv7.
  2. **Cancelamento Ativo no `core-go` (`internal/agent/tracker.go` + `cmd/jarvisd/main.go`):** Registro concorrente `trace_id -> context.CancelFunc` (`TraceTracker`). Ao receber `jarvis.agent.cancel`, o `core-go` aborta imediatamente o stream SSE/execução em curso e encerra sem publicar erro ruidoso em `jarvis.agent.response`.
  3. **Descarte de Fila TTS no `ml-python` (`src/jarvis_ml/main.py`):** `TTSDispatcher` mantém conjunto LRU limitado (`max_cancelled=64`) de traces cancelados e descarta frases pendentes antes da síntese Piper e antes de publicar `jarvis.audio.play`.
  4. **`edge-rust` Hands-Free (`src/vad.rs`, `src/wake.rs`, `src/handsfree.rs`, `src/audio.rs`):**
     - `ort` com `default-features = false, features = ["load-dynamic"]` para compilar no CI sem download de binários nem modelos `.onnx` em disco.
     - `OrtSileroVad` (Silero v5/v4) com fallback automático para `EnergyVad` determinístico; `OrtWakeWord` com fallback automático para `VadFallbackWake`.
     - `synthesize_wake_beep_pcm()` (~120 ms, `880Hz -> 1175Hz` com fade-in/out) reproduzido localmente de forma não-bloqueante ao detectar ativação.
     - *Endpointing* configurável (`VAD_SILENCE_MS=900`, `MAX_UTTERANCE_SECS=15`) e *barge-in* com debounce e limiar elevado (`BARGE_IN_FRAMES=4`, `BARGE_IN_RMS_THRESHOLD=0.045`) para evitar falsos positivos por eco.
     - Suporte via `--handsfree` na CLI e `Ctrl+H` / `/handsfree` na TUI `ratatui`.
- **Consequências:** Experiência de voz contínua *hands-free* com interrupção instantânea ponta a ponta, mantendo `JARVIS_MODE=read_only`, `MAX_TOOL_ITERATIONS=6` e compatibilidade total com builds sem microfone ou `.onnx`.
