# AGENTS.md — Regras Fixas do Monorepo Jarvis

Este arquivo define as invariantes do projeto. Qualquer agente de IA operando neste repositório DEVE respeitar estas regras.

## 1. Arquitetura Poliglota
- `services/edge-rust/` — **Nativo no host** (nunca no Docker). Captura de áudio (`cpal`), VAD/Wake Word (`ort`), reprodução e CLI/TUI (`ratatui`).
- `services/core-go/` — Daemon central no Docker. Orquestrador de LLM, Host MCP (`mcp-go`), roteador de eventos, Circuit Breaker e Approval Gates.
- `services/ml-python/` — Worker de IA local no Docker (gerenciado com `uv`). STT (`faster-whisper`) e TTS (`Piper` / `Kokoro-82M`).
- `services/integrations-ts/` — (V1) Servidores MCP customizados e pontes externas (`pnpm`).

## 2. Comunicação e Contratos
- **NATS (`contracts/schemas/events.schema.json`):** Apenas eventos de controle, texto, proatividade, confirmações e telemetria. Toda mensagem exige `trace_id` (UUIDv7).
- **gRPC / Wyoming (`contracts/proto/audio.proto`):** Exclusivo para áudio bruto (PCM) entre `edge-rust` e `ml-python`. Nunca publique áudio cru no NATS.
- Sempre atualize `contracts/` antes de alterar o código dos serviços.

## 3. Economia de Tokens e Segurança (Obrigatório)
- O `core-go` **nunca** chama APIs de LLM diretamente; todo tráfego passa pelo AI Gateway (`http://ai-gateway:4000/v1`).
- No MVP, `JARVIS_MODE=read_only` e `MAX_TOOL_ITERATIONS=6` (Circuit Breaker).
- Ações destrutivas ou envios externos exigem confirmação explícita via `jarvis.agent.confirm`.

## 4. Skills e Memória
- Leia `.agents/skills/*/SKILL.md` sob demanda conforme a tarefa.
- Registre decisões arquiteturais relevantes e armadilhas encontradas no `ai-memory` (escopo definido em `.ai-memory.toml`).

## 5. Validação Multi-Agente e Testes Ponta a Ponta (Obrigatório)
- Toda nova entrega ou PR do roadmap (`V1.4`, `V1.5`, `V1.6`, `V1.7`, `V2+`) DEVE passar por revisão com **até 5 agentes especializados** (contratos/segurança, concorrência, serviços alterados, regressão entre serviços e caça a bugs/lacunas de teste) antes de `git push`, abertura de PR ou merge.
- Todos os achados `Critical`, `High` e `Medium` devem ser corrigidos com testes automatizados correspondentes e revalidados.
- Toda entrega DEVE incluir **teste funcional real ponta a ponta (E2E)** exercitando os fluxos construídos (ex.: subir serviços necessários, interagir com `edge-rust --tui`/CLI em um novo terminal `tmux`/PTY, validar endpoints HTTP/SSE/gRPC/NATS, logs estruturados FinOps ou navegador Web quando houver interface web), limpando todos os processos/containers temporários ao final.
- Siga o procedimento completo em `.agents/skills/pr-validation/SKILL.md`.
