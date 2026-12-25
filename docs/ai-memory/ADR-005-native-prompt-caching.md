---
type: Note
---
## ADR-005: Prompt Caching Nativo — Prefixo Estático Determinístico e Telemetria de Cache/TTFT (V1.4)
- **Status:** Implementado
- **Fase:** V1.4
- **Data:** 2026-12-24
- **Contexto:** Após o streaming TTS por frase (V1.1), Approval Gates e Parallel Tool Calling (V1.2) e voz *hands-free* (V1.3), o `core-go` ainda dependia da ordem de retorno de cada servidor MCP e da ordem de iteração de `map` em Go ao serializar as definições de `tools`, reduzindo a taxa de acerto do *implicit prompt caching* no Gemini Flash via AI Gateway. Além disso, os logs FinOps não mediam `cached_tokens`, `cache_hit_ratio` nem `ttft_ms`.
- **Decisão:**
  1. **Ordenação Determinística e JSON Canônico de Tools (`services/core-go/internal/mcp/tools.go`, `host.go`, `registry.go`):**
     - Tipagem fixa (`ToolDefinition`, `FunctionDefinition`) com ordem de campos imutável (`type` -> `function`, `name` -> `description` -> `parameters`).
     - `canonicalizeParameters()` normaliza recursivamente o JSON Schema ordenando chaves de objetos e arrays `"required"` de strings lexicograficamente.
     - `canonicalizeAndSortTools()` ordena estavelmente todas as definições por `function.name` tanto no `Host` quanto no `Registry` Multi-MCP, garantindo prefixos byte-a-byte idênticos independente da ordem de registro dos servidores.
  2. **Contrato de Prefixo Imutável (`services/core-go/internal/agent/orchestrator.go`):**
     - `DefaultSystemPrompt` permanece 100% estático (sem timestamps, `trace_id` ou estado dinâmico).
     - `staticSystemMessage()` e `buildInitialMessages(userText, dynamicContext...)` impõem que qualquer contexto dinâmico futuro (ex.: V1.5 — clipboard, janela ativa, OCR) entre exclusivamente no final da mensagem `user`, preservando `[system + tools]` idêntico.
     - `sortedToolDefs()` mantém a ordenação estável mesmo para implementações customizadas/mocks de `ToolExecutor`.
  3. **Fallback Seguro no AI Gateway (`infra/gateway/config.yaml`):**
     - Adicionado `litellm_settings: { drop_params: true }` para descartar parâmetros específicos de provedor/cache ou `stream_options` durante fallback automático de `jarvis-fast` (Gemini Flash) para `jarvis-local` (Ollama `qwen3:4b`), preservando `max_budget: 5.0` e `budget_duration: "30d"`.
  4. **Telemetria de FinOps (`gateway/client.go`, `agent/orchestrator.go`, `cmd/jarvisd/main.go`):**
     - `gateway.Usage` estendido com `PromptTokensDetails.CachedTokens`, `CacheReadInputTokens` e helper `CachedTokens()`, com merge seguro em chunks SSE no `ChatStream`.
     - `agent.Result` acumula `CachedTokens` por `trace_id` (incluindo consumo parcial em erros de meio de loop), calcula `CacheHitRatio` (`cached_tokens / prompt_tokens`) e registra `TTFTMs` até o primeiro delta recebido.
     - `cmd/jarvisd/main.go` emite `cached_tokens`, `cache_hit_ratio` (4 casas) e `ttft_ms` nos logs JSON estruturados mantendo `contracts/schemas/events.schema.json` inalterado (`additionalProperties: false` em `$defs.Usage`).
- **Consequências:** Prefixos `[system + tools]` byte-a-byte estáveis maximizam o reaproveitamento implícito de cache no Gemini Flash (reduzindo custo e TTFT), sem acoplamento a SDKs proprietários, preservando `JARVIS_MODE=read_only`, `MAX_TOOL_ITERATIONS=6` e compatibilidade integral com o fallback local Ollama.
