---
name: nats-contracts
description: Define e valida a topologia de tópicos NATS, o envelope JSON padrão e a fronteira entre NATS e gRPC/Wyoming no monorepo do Jarvis. Use ao criar novos eventos, integrações ou serviços.
---

# NATS Contracts & Event Routing

## Regras de Fronteira
- **NATS (Pub/Sub):** Apenas eventos de controle, texto, proatividade, confirmações e telemetria.
- **gRPC Streaming / Wyoming Protocol:** Exclusivo para áudio bruto (PCM) entre `edge-rust` (host) e `ml-python` (Docker). Nunca publique áudio cru no NATS.

## Topologia Padrão
- `jarvis.audio.wake` — `edge-rust` -> NATS (telemetria de ativação por voz / hands-free)
- `jarvis.input.text` — `ml-python` / TUI -> `core-go` (comando transcrito ou digitado)
- `jarvis.agent.response` — `core-go` -> `ml-python`, TUI (texto final ou chunks por frase)
- `jarvis.agent.cancel` — `edge-rust` -> `core-go`, `ml-python` (cancelamento imediato de stream LLM e fila TTS em barge-in/stop)
- `jarvis.audio.play` — `ml-python` -> `edge-rust` (metadados de áudio sintetizado para reprodução via gRPC)
- `jarvis.events.in.<app>` — `integrations-ts` / `n8n` -> `core-go` (mensagens proativas)
- `jarvis.agent.confirm` / `jarvis.agent.confirm.reply` — `core-go` <-> `edge-rust` (Approval Gate para ações sensíveis)
- `jarvis.sys.state.<svc>` — Todos -> TUI (heartbeat e estado)

## Checklist antes de commitar
1. Atualizou `contracts/schemas/events.schema.json` antes de alterar o código dos serviços?
2. O `trace_id` original foi propagado de ponta a ponta?
3. Ações com efeito colateral externo passam por `jarvis.agent.confirm`?
