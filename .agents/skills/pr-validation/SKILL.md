---
name: pr-validation
description: Procedimento padrão obrigatório de validação pré-PR/merge a partir da V1.4: revisão paralela com até 5 agentes especializados e testes funcionais reais ponta a ponta (TUI em novo terminal tmux, endpoints HTTP/SSE/gRPC/NATS ou navegador Web). Use ao finalizar qualquer feature, fase do roadmap (V1.4, V1.5, V1.6, V1.7, V2+) ou PR.
---

# Validação Multi-Agente e E2E Real (Padrão V1.4+)

## Quando aplicar
Obrigatório em **toda** nova entrega, branch de feature ou PR (`V1.4`, `V1.5`, `V1.6`, `V1.7`, `V2+`) **antes** de `git push`, abertura de PR ou merge na `main`.

## 1. Revisão Paralela com até 5 Agentes Especializados
Dispare até 5 subagentes `research` em paralelo avaliando `git diff main..HEAD`, dividindo o escopo conforme a entrega:
1. **Contratos, Segurança & Infra:** `AGENTS.md`, `contracts/`, `infra/gateway/config.yaml`, `docker-compose.yml`, CI/Dockerfile e `.env.example`.
2. **Concorrência & Resiliência:** *races*, cancelamentos, timeouts, shutdown limpo, vazamentos de goroutine/task/thread e ordem de eventos.
3. **Domínio / Serviços Alterados:** correção funcional específica dos módulos modificados (`core-go`, `edge-rust`, `ml-python`, `integrations-ts`, `edge-xr`).
4. **Integração Entre Serviços:** compatibilidade wire (NATS/gRPC/MCP SSE/OpenAI gateway), invariantes (`JARVIS_MODE=read_only`, `MAX_TOOL_ITERATIONS=6`, zero PCM no NATS, `trace_id` UUIDv7).
5. **Caça Adversarial a Bugs & Lacunas de Teste:** *edge cases*, *panics*, *nil/empty*, precisão de métricas/telemetria, docs/ADRs e cobertura de testes unitários.

### Critério de Severidade
- **Critical / High / Medium:** corrigir obrigatoriamente antes de push/PR/merge, adicionando testes unitários ou de regressão.
- **Low:** corrigir quando seguro e de baixo risco, ou registrar explicitamente como débito conhecido.

## 2. Testes Funcionais Reais Ponta a Ponta (E2E)
Execute ao menos um teste E2E real cobrindo os fluxos afetados:
- **Terminal / TUI (`edge-rust`):** subir os serviços necessários e abrir `jarvis-edge --tui` (ou CLI/`--once`/`--handsfree`) em um novo terminal desacoplado via `tmux`, enviar comandos reais, capturar a tela (`tmux capture-pane -p`) e validar badges de status (`jarvis.sys.state.*`), streaming, Approval Gates e cancelamento.
- **Backend / Barramento / Gateway:** validar chamadas reais sobre NATS, gRPC, MCP SSE (`integrations-ts` / `jarvis-mcp-docs`), endpoints HTTP/SSE e logs JSON estruturados de FinOps (`trace_id`, `cached_tokens`, `cache_hit_ratio`, `ttft_ms`).
- **Navegador Web (quando houver UI/WebXR/dashboard):** abrir e exercitar a interface via navegador headless/automatizado ou DevTools verificando renderização, console sem erros e comunicação WebSocket/HTTP.

## 3. Limpeza e Checklist Final
1. Encerrar todas as sessões `tmux`, servidores mock/temporários e containers criados exclusivamente para o teste E2E.
2. Rodar as validações automatizadas dos serviços afetados (`go vet`/`go test`, `cargo clippy`/`cargo test`, `ruff`/`pytest`, `tsc`/`vitest`, `docker compose config --quiet`, `events.schema.json`, `git diff --check`).
3. Commitar em *Conventional Commits* na branch da entrega e apresentar os vereditos dos 5 agentes, correções aplicadas e evidências do E2E ao usuário antes de `git push` ou merge.
