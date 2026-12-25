---
type: Note
---
## ADR-005: Prompt Caching Nativo — Prefixo Estático Determinístico e Telemetria de Cache/TTFT (V1.4)
- **Status:** Implementado
- **Fase:** V1.4
- **Data:** 2026-12-25
- **Contexto:** Após o streaming TTS por frase (V1.1), Approval Gates e Parallel Tool Calling (V1.2) e voz *hands-free* (V1.3), o `core-go` ainda dependia da ordem de retorno de cada servidor MCP e da ordem de iteração de `map` em Go ao serializar as definições de `tools`, reduzindo a taxa de acerto do *implicit prompt caching* no Gemini Flash via AI Gateway. Além disso, os logs FinOps não mediam `cached_tokens`, `cache_hit_ratio` nem `ttft_ms`.
- **Decisão:**
  1. **Ordenação Determinística e JSON Canônico de Tools (`services/core-go/internal/mcp/tools.go`, `host.go`, `registry.go`):**
     - Tipagem fixa (`ToolDefinition`, `FunctionDefinition`) com ordem de campos imutável (`type` -> `function`, `name` -> `description` -> `parameters`).
     - `canonicalizeParameters()` decodifica com `UseNumber()` (preservando inteiros `> 2^53`), exige schema objeto e normaliza recursivamente chaves e arrays `"required"`/`"dependentRequired"` sem mutar palavras-chave de dados (`const`, `default`, `enum`, `examples`).
     - `canonicalizeAndSortTools()` rejeita nomes vazios/duplicados, valida alinhamento entre `ToolNames()` e `ListTools()` no `Registry` e ordena estavelmente por `function.name` tanto no `Host` quanto no `Registry` Multi-MCP (com `cloneToolDefs()` evitando aliasing de `Parameters`).
  2. **Contrato de Prefixo Imutável (`services/core-go/internal/agent/orchestrator.go`):**
     - `DefaultSystemPrompt` permanece 100% estático (sem timestamps, `trace_id` ou estado dinâmico).
     - `staticSystemMessage()` e `buildInitialMessages(userText, dynamicContext...)` impõem que qualquer contexto dinâmico futuro (ex.: V1.5 — clipboard, janela ativa, OCR) entre exclusivamente no final da mensagem `user`, preservando `[system + tools]` idêntico.
     - `sortedToolDefs()` garante ordenação estável por `function.name` (incluindo fallback JSON para structs em `map[string]any`) mesmo para implementações customizadas/mocks de `ToolExecutor`.
  3. **Fallback Seguro no AI Gateway (`infra/gateway/config.yaml`):**
     - Adicionado `litellm_settings: { drop_params: true }` globalmente para descartar parâmetros não suportados por provedor durante roteamento (`jarvis-fast` Gemini Flash e fallback `jarvis-local` Ollama `qwen3:4b`). `stream_options.include_usage: true` é suportado por ambos; `max_budget: 5.0` e `budget_duration: "30d"` seguem declarados no YAML (enforcement global em runtime no LiteLLM exige `DATABASE_URL` + seção `litellm_settings`, previsto para evolução futura).
  4. **Telemetria de FinOps (`gateway/client.go`, `agent/orchestrator.go`, `agent/splitter.go`, `cmd/jarvisd/main.go`):**
     - `gateway.Usage` estendido com `PromptTokensDetails.CachedTokens`, `CacheReadInputTokens` e helper `CachedTokens()`, com merge seguro de chunks SSE (inclusive `total_tokens` parcial e retenção de usage parcial em erros/cancelamentos de meio de stream).
     - `agent.Result` acumula `CachedTokens` por `trace_id` (inclusive em erros/cancelamentos parciais), calcula `CacheHitRatio` limitado a `[0.0, 1.0]` (`0` quando `prompt_tokens == 0`) e registra `TTFTMs` até o primeiro texto visível (ignorando blocos `<think>...</think>` via `SentenceSplitter.HasVisibleContent()` e medindo latência total no fallback não-streaming `Chat`).
     - `cmd/jarvisd/main.go` emite `cached_tokens`, `cache_hit_ratio` (4 casas) e `ttft_ms` nos logs JSON estruturados de sucesso, erro e cancelamento limpo (`context.Canceled`), mantendo `contracts/schemas/events.schema.json` inalterado (`additionalProperties: false` em `$defs.Usage`).
- **Consequências:** Prefixos `[system + tools]` byte-a-byte estáveis maximizam o reaproveitamento implícito de cache no Gemini Flash (reduzindo custo e TTFT), sem acoplamento a SDKs proprietários, preservando `JARVIS_MODE=read_only`, `MAX_TOOL_ITERATIONS=6` e compatibilidade integral com o fallback local Ollama.
