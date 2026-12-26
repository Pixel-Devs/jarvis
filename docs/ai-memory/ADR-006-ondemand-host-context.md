---
type: Note
---
## ADR-006: Contexto sob Demanda 100% Opt-in no `edge-rust` (V1.5)
- **Status:** Implementado
- **Fase:** V1.5
- **Data:** 2026-12-26
- **Contexto:** Após o streaming TTS por frase (V1.1), Approval Gates e Parallel Tool Calling (V1.2), voz *hands-free* (V1.3) e Prompt Caching nativo com prefixo estático determinístico (V1.4), o Jarvis precisava responder sobre o que está na área de transferência, na janela ativa ou em uma região da tela sem introduzir captura contínua em background, dependências nativas pesadas no Rust ou quebra de cache no LLM.
- **Decisão:**
  1. **Modelo 100% Opt-in e Contrato Retrocompatível (`contracts/schemas/events.schema.json`):**
     - Adicionados `$defs.ActiveWindowContext`, `$defs.HostContext` e `$defs.InputTextPayload` com `context` opcional em `jarvis.input.text` (`sources`, `clipboard`, `active_window`, `ocr_text`, `truncated`), preservando compatibilidade total com eventos sem `context` (incluindo campos extras de STT do `ml-python`).
     - Decodificadores Go (`ExtractInputText`) e Rust (`parse_input_text`) exigem conformidade estrita com o schema: `sources` não vazio e sem duplicatas, rejeição de `null` explícito em campos opcionais, consistência entre `sources` e campos presentes e teto defensivo UTF-8 de `256 KiB` por campo no `core-go`.
     - Zero captura automática em background: `edge-rust` só aciona binários do host quando o usuário passa explicitamente `--clip`, `--win`, `--ocr` (CLI/`--once`) ou `/clip`, `/win`, `/ocr`, `/ctx` (REPL/TUI). Flags de contexto são recusadas em qualquer ordem quando combinadas com `--tui`, `--handsfree` ou `--ptt`.
  2. **Estratégia Hyprland/Wayland + Fallbacks sem Dependências Pesadas (`services/edge-rust/src/context.rs`):**
     - `ContextProvider` trait abstrai captura para testes unitários determinísticos sem display/Wayland no CI.
     - Clipboard: `wl-paste --no-newline --type text` (retornando vazio/não-texto diretamente sem ler X11 obsoleto), com fallback para `xclip -o -selection clipboard` e `xsel -ob` apenas quando Wayland está indisponível.
     - Janela ativa: `hyprctl activewindow -j` (parse de `class`, `title`, `workspace.name`, sem vazar `stdout` bruto em erros) com fallback para `xdotool getactivewindow getwindowname`.
     - OCR pontual: `slurp` (validando geometria `<x>,<y> <w>x<h>` inclusive coordenadas negativas multi-monitor) -> `grim -g <region> -` (cap de `16 MiB` em memória) -> `tesseract stdin stdout -l por+eng` (retry condicional em memória para `-l eng` somente quando falta `por.traineddata`).
     - Subprocessos executados em grupo de processos dedicado no Unix (`process_group(0)`), com `kill(-pid, SIGKILL)` real em cancelamento/timeout (`Ctrl+S`/`/stop`/`Ctrl+C`), leitura limitada de `stdout`/`stderr`, `stdin` fechado (`Stdio::null()` quando sem payload) e joins com timeout para evitar deadlocks e processos órfãos.
     - Truncamento seguro em fronteira de caractere UTF-8 controlado por `MAX_CONTEXT_FIELD_BYTES` (default `8192`, clamp máximo em `256 KiB`), marcando `truncated: true` quando excedido.
  3. **Preservação do Prompt Caching e Defesa contra *Prompt Injection* (`services/core-go`):**
     - `events.ExtractInputText` valida estritamente `payload.context` (chaves *case-sensitive*, sem campos extras, `sources` único/não vazio e `strings.Clone` na truncagem defensiva).
     - `agent.Orchestrator` declara a política de `<host_context untrusted="true">` no `DefaultSystemPrompt` estático (`messages[0]`) e mantém `[system + tools]` byte-a-byte idênticos aos da V1.4; `formatHostContext` injeta os dados exclusivamente ao final da mensagem `user` dentro de `<host_context untrusted="true" ...>...</host_context>`, removendo caracteres de controle/bidi overrides, escapando atributos HTML e neutralizando tags de abertura/fechamento (inclusive com espaços internos) e `</`.
  4. **Privacidade em Logs e UI:**
     - Na TUI `ratatui` e no REPL, exibe-se apenas um selo discreto das fontes anexadas (`ctx:clip,win`, `ctx:ocr`, com aviso de truncamento quando aplicável), nunca o conteúdo bruto capturado nem `stdout` bruto de erros.
     - Em `services/core-go/cmd/jarvisd/main.go`, os logs JSON estruturados registram exclusivamente `context_sources`, `context_bytes` e `context_truncated`, nunca `clipboard`, `active_window` ou `ocr_text`.
- **Consequências:** O usuário ganha produtividade imediata com clipboard, janela ativa e OCR pontual em Hyprland/Wayland e X11 sem adicionar crates GUI/OCR pesadas ao `Cargo.toml`, sem risco de vazamento de segredos em logs/histórico da TUI e mantendo 100% da eficiência de *implicit prompt caching* da V1.4, `JARVIS_MODE=read_only` e `MAX_TOOL_ITERATIONS=6`.