---
type: Note
---
## ADR-007: Focus Mode Automático e Digest Inteligente via NATS JetStream (V1.6)
- **Status:** Implementado
- **Fase:** V1.6
- **Data:** 2026-12-26
- **Contexto:** Com o pipeline de voz (V1.1/V1.3), Approval Gates e Multi-MCP (V1.2), Prompt Caching estático (V1.4) e contexto sob demanda (V1.5) estabilizados, o Jarvis precisava ingerir notificações proativas (`jarvis.events.in.<app>`) sem interromper o trabalho focado, sem perder mensagens em reinicializações do `core-go` e sem inflar custos de nuvem nem violar privacidade no host.
- **Decisão:**
  1. **Contratos (`contracts/schemas/events.schema.json`):**
     - Adicionados `$defs.EventsInPayload` (`jarvis.events.in.<app>`), `$defs.SysFocusPayload` (`jarvis.sys.focus`, exigindo `enabled` quando `action == "set"`), `$defs.DigestItem` (`additionalProperties: false`) e `$defs.AgentDigestPayload` (`jarvis.agent.digest`).
     - Estendido `$defs.SysStatePayload` com `focus_mode`, `focus_reason` e `pending_digest_count` opcionais, preservando retrocompatibilidade total com MVP e V1.1–V1.5.
  2. **Persistência Durável no NATS JetStream (`infra/` e `cmd/jarvisd`):**
     - `infra/nats/nats-server.conf` já habilita `jetstream` em `/data` com volume persistente `nats_data` no `infra/docker-compose.yml`. A imagem `core-go` instala `tzdata` e recebe `TZ=${TZ:-UTC}` para avaliar `FOCUS_SCHEDULE` no fuso horário configurado.
     - `core-go` cria/atualiza de forma idempotente (com retries no startup e recuperação de `ErrConsumerDeleted`) o stream `JARVIS_EVENTS_IN` (`jarvis.events.in.>`, `MaxAge: 24h`, `MaxMsgs: 1000`, `MaxBytes: 64 MiB`, `Storage: FileStorage`, `Discard: DiscardOld`) e o pull consumer durável `core-go-events` (`AckExplicit`, `AckWait: 30s`, `MaxAckPending: 1000`), preservando campos customizados de stream e validando/atualizando drift do consumer existente.
  3. **Política de `AckSync()` Seguro em 2 Fases (`internal/focus/controller.go`):**
     - `ExtractProactiveEvent` vincula o primeiro token `<app>` do subject ao `payload.app` e sanitiza campos de linha única (incluindo C1 e bidi) antes de exigir não-vazio.
     - Eventos `urgent` fazem *bypass* imediato do Focus Mode (`urgent_alert`); eventos `low`/`normal`/`high` com foco ativo ficam retidos (sem `Metadata`) e sem `Ack()`, deduplicados por sequência do stream JetStream (inclusive na borda exata de expiração) e renovados periodicamente com `InProgress()` a cada `10s`.
     - No *flush* em lotes limitados (`<= 50` itens e `<= 256 KiB` estimados, evitando exceder o limite padrão de `1 MiB` do NATS), `BeginFlush()` move o lote para `inFlight`, o `core-go` publica `jarvis.agent.digest` com `FlushTimeout` e **somente após publicação bem-sucedida** chama `CommitFlush()` (`AckSync()` fora do mutex, mantendo *tombstone* em `seenSeqs` caso algum `AckSync()` falhe). Em erro de publicação, `RollbackFlush()` devolve o lote à fila e agenda retry com backoff. No shutdown gracioso, `focusSub`/`sub` são desinscritos e `NakAll()` libera os itens pendentes ao JetStream.
     - Envelopes inválidos, payloads fora do schema ou mensagens sem metadata JetStream recebem `Term()` para evitar loops infinitos.
  4. **Resumo em Nível 1 (`jarvis-local`) com Fallback Determinístico (`internal/focus/digest.go`):**
     - Digests em lote usam `DIGEST_MODEL` (default `jarvis-local`, custo zero via Ollama) com `Tools: nil`, prompt curto em PT-BR e bloco `<untrusted_events>` sanitizado contra injeção de prompt, zero-width chars, controles C0/C1 e *bidi overrides*, preservando intacto o prefixo estático `[system + tools]` da V1.4 na conversa principal.
     - Blocos `<think>...</think>` (inclusive aninhados, *mixed-case* e não fechados) são removidos com matcher ASCII *byte-preserving* (imune a expansão Unicode como `İ`/`K`); saídas são limitadas a `8192` bytes UTF-8 e `resp.Model` é sanitizado. Qualquer erro, timeout ou resposta vazia aciona `FormatDeterministicDigest` (`model: "deterministic-fallback"`).
  5. **Privacidade e Opt-in Estrito no Host (`services/edge-rust`):**
     - Auto-detecção de foco via janela ativa (`FOCUS_AUTO_DETECT`) permanece **`false` por padrão** (zero polling ou subprocessos em background) e opera exclusivamente no modo `--tui`. Quando ativada explicitamente, consulta `hyprctl activewindow -j` (ou `xdotool getactivewindow getwindowname` + `getwindowclassname` no X11) a cada `5s`, compara classes com `FOCUS_AUTO_APPS` (`code,zed,nvim,zoom`) por fronteira de token, ignora janelas sem `class`/não-match inicial sem emitir `auto:clear` espúrio e só confirma transição após `publish_sys_focus` (timeout de `2s`) concluir com sucesso, enviando apenas `reason: "auto:<app>"` (nunca o título da janela).
     - `edge-rust` sanitiza sequências ANSI CSI/OSC, controles C1 e bidi tanto em `summary` quanto em `model`, e exibe `focus:ON (N) [<reason>]` / `focus:OFF` visível inclusive em terminais de 80 colunas.
     - Logs JSON do `core-go` registram exclusivamente metadados (`app`, `priority`, `routed_to`, `focus_mode`, `kind`, `count`, `model`), nunca `title`, `body`, `sender`, `metadata` ou `summary`.
- **Consequências:** Notificações proativas sobrevivem a restarts do `core-go` e falhas do Ollama sem perda silenciosa, mantendo `JARVIS_MODE=read_only`, `MAX_TOOL_ITERATIONS=6`, custo zero na sumarização e zero monitoramento silencioso no host por padrão.
