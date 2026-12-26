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
     - Zero captura automática em background: `edge-rust` só aciona binários do host quando o usuário passa explicitamente `--clip`, `--win`, `--ocr` (CLI/`--once`) ou `/clip`, `/win`, `/ocr`, `/ctx` (REPL/TUI). Flags de contexto são recusadas com `--tui`, `--handsfree` ou `--ptt`.
  2. **Estratégia Hyprland/Wayland + Fallbacks sem Dependências Pesadas (`services/edge-rust/src/context.rs`):**
     - `ContextProvider` trait abstrai captura para testes unitários determinísticos sem display/Wayland no CI.
     - Clipboard: `wl-paste --no-newline` com fallback para `xclip -o -selection clipboard` e `xsel -ob`.
     - Janela ativa: `hyprctl activewindow -j` (parse de `class`, `title`, `workspace.name`) com fallback para `xdotool getactivewindow getwindowname`.
     - OCR pontual: `slurp` -> `grim -g <region> -` -> `tesseract stdin stdout -l por+eng` (com retry em memória para `-l eng` se `por` não estiver instalado). O PNG trafega exclusivamente em memória via pipes (zero arquivos temporários em disco), com timeouts explícitos, drenagem concorrente de `stdout`/`stderr` e `stdin` fechado (`Stdio::null()` quando sem payload) para evitar deadlocks e interferência no terminal.
     - Truncamento seguro em fronteira de caractere UTF-8 controlado por `MAX_CONTEXT_FIELD_BYTES` (default `8192`), marcando `truncated: true` quando excedido.
  3. **Preservação do Prompt Caching e Defesa contra *Prompt Injection* (`services/core-go`):**
     - `events.ExtractInputText` valida estritamente `payload.context` (sem campos extras, `sources` único/não vazio, teto defensivo UTF-8 de `256 KiB` por campo).
     - `agent.Orchestrator` mantém `DefaultSystemPrompt` (`messages[0]`) e `tools` byte-a-byte idênticos aos da V1.4; `formatHostContext` injeta os dados exclusivamente ao final da mensagem `user` dentro de `<host_context untrusted="true" ...>...</host_context>`, neutralizando tentativas de fechamento de tag (`</host_context>`, `</active_window>`, `</clipboard>`, `</ocr_text>`) e escapando atributos HTML.
  4. **Privacidade em Logs e UI:**
     - Na TUI `ratatui` e no REPL, exibe-se apenas um selo discreto das fontes anexadas (`ctx:clip,win`, `ctx:ocr`), nunca o conteúdo bruto capturado.
     - Em `services/core-go/cmd/jarvisd/main.go`, os logs JSON estruturados registram exclusivamente `context_sources`, `context_bytes` e `context_truncated`, nunca `clipboard`, `active_window` ou `ocr_text`.
- **Consequências:** O usuário ganha produtividade imediata com clipboard, janela ativa e OCR pontual em Hyprland/Wayland e X11 sem adicionar crates GUI/OCR pesadas ao `Cargo.toml`, sem risco de vazamento de segredos em logs/histórico da TUI e mantendo 100% da eficiência de *implicit prompt caching* da V1.4, `JARVIS_MODE=read_only` e `MAX_TOOL_ITERATIONS=6`.