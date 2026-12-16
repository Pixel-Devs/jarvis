---
type: Note
---
## ADR-003: Approval Gates, Multi-MCP & Parallel Tool Calling (V1.2)
- **Status:** Implementado
- **Fase:** V1.2
- **Data:** 2026-12-15
- **Contexto:** Após o streaming por frase e TUI `ratatui` (V1.1), o Jarvis precisava suportar seu primeiro servidor MCP em TypeScript (`services/integrations-ts`) para escrita sandboxed de notas Markdown sem abrir mão das travas de segurança (`JARVIS_MODE=read_only` por padrão, `MAX_TOOL_ITERATIONS=6` e confirmação humana para efeitos colaterais).
- **Decisão:**
  1. **`services/integrations-ts` (TypeScript + `pnpm`):** Servidor MCP sobre HTTP SSE (`:3001/sse`, `/messages`, `/healthz`) gerenciando notas `.md` sob `NOTES_ROOT` (`/data/notes`) com validação estrita de path traversal, paths absolutos e escape por symlinks via `fs.realpath`, além de heartbeat de 10s em `jarvis.sys.state.integrations-ts`.
  2. **Multi-MCP Registry (`internal/mcp/registry.go`):** `core-go` agrega simultaneamente `jarvis-mcp-docs` (`stdio`) e `integrations-ts` (`SSE`), mantendo classificação *fail-closed* (`list_docs`/`read_doc`/`list_notes`/`read_note` = `ToolReadOnly`; `create_note`/`append_note` = `ToolWrite`; desconhecidas = `ToolDestructive`) e degradação graciosa se `integrations-ts` estiver indisponível.
  3. **Approval Gates (`jarvis.agent.confirm` / `jarvis.agent.confirm.reply`):** Em `JARVIS_MODE=read_only`, qualquer tool != `ToolReadOnly` é bloqueada imediatamente. Em `JARVIS_MODE=read_write`, tools `write`/`destructive` passam pelo `NATSConfirmer` com timeout configurável (`CONFIRM_TIMEOUT_SEC=30`), operando *fail-closed* em caso de `deny`, erro ou timeout. A TUI `edge-rust` exibe modal interativo com atalhos `y`/`n` e `/approve`/`/deny`.
  4. **Parallel Tool Calling (`internal/agent/orchestrator.go`):** Chamadas `ToolReadOnly` de um mesmo turno executam em paralelo preservando a ordem original das mensagens `role: "tool"`, enquanto chamadas `write`/`destructive` executam sequencialmente pelo Approval Gate.
- **Consequências:** Escrita controlada em sandbox com auditoria por `trace_id` + `confirm_id` e menor latência em consultas simultâneas de leitura.
