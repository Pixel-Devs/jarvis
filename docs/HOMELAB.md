# Jarvis HomeLab 24/7 — Guia de Deploy no Omarchy Linux

Este guia descreve como rodar o backend do **Jarvis (`v0.2.0`)** 24/7 em um servidor doméstico / notebook com **Omarchy Linux**, mantendo o `edge-rust` nativo no host (ou conectado remotamente via **Tailscale** / **LAN**).

---

## 1. Arquitetura e Segurança do Perfil HomeLab

O perfil HomeLab usa [infra/docker-compose.homelab.yml](../infra/docker-compose.homelab.yml) e [infra/nats/nats-server.homelab.conf](../infra/nats/nats-server.homelab.conf):

- **NATS autenticado e *fail-closed*:** exige `NATS_AUTH_TOKEN` via `authorization { token: $NATS_AUTH_TOKEN }`. Se `NATS_AUTH_TOKEN` não estiver definido, o `nats-server` recusa iniciar.
- **Porta `8222` desabilitada:** `http_port` não é exposta na rede no perfil HomeLab.
- **Bind controlado por `HOMELAB_BIND_IP`:** apenas `4222` (NATS), `50051` (gRPC áudio) e `3001` (MCP SSE / webhooks) são expostas em `${HOMELAB_BIND_IP:-127.0.0.1}` (use o IP da interface Tailscale ou IP fixo da LAN, nunca `0.0.0.0` em redes não confiáveis).
- **Serviços internos restritos a `127.0.0.1`:** `ai-gateway` (`:4000`), `ollama` (`:11434`) e `ai-memory` (`:8085`) ficam isolados em loopback no servidor.
- **Volumes persistentes:** `nats_data`, `ollama_data` e `ml_models` preservam streams JetStream, modelos Ollama e caches Whisper/Piper entre reinícios.
- **Invariantes preservadas:** `edge-rust` nativo no host, `JARVIS_MODE=read_only` por padrão, `MAX_TOOL_ITERATIONS=6`, zero PCM no NATS e `trace_id` UUIDv7.

---

## 2. Pré-requisitos no Servidor (Omarchy Linux)

1. **Docker** e **Docker Compose v2** ativos (`systemctl enable --now docker`).
2. **Tailscale** (recomendado para acesso remoto seguro) ou IP fixo na LAN.
3. **Operação 24/7 em notebook:** configure o `logind` para não suspender ao fechar a tampa (em `/etc/systemd/logind.conf`, ajuste `HandleLidSwitch=ignore` e reinicie `systemd-logind`) e mantenha o notebook conectado à energia.

---

## 3. Configuração do `.env` Seguro

Na raiz do repositório:

```bash
cp .env.example .env
```

Gere segredos fortes e configure o IP de bind (ex.: IP do Tailscale `100.x.y.z`):

```bash
openssl rand -hex 32   # use para NATS_AUTH_TOKEN
openssl rand -hex 32   # use para WEBHOOK_INGEST_SECRET (se habilitar webhooks)
```

Exemplo mínimo seguro no `.env`:

```env
HOMELAB_BIND_IP=100.64.0.10
NATS_AUTH_TOKEN=<token-gerado-acima>

# LLM (opcional se usar apenas Ollama local)
# GEMINI_API_KEY=<sua-chave>
LITELLM_MASTER_KEY=<chave-forte-gateway>

# Segurança (mantenha read_only até precisar de Approval Gates em escrita)
JARVIS_MODE=read_only
CONFIRM_TIMEOUT_SEC=30

# Focus Mode / Digest
TZ=America/Sao_Paulo
DIGEST_MODEL=jarvis-local

# Conectores externos (opcional — ingestão permanece 503 fail-closed sem segredo)
# WEBHOOK_INGEST_SECRET=<outro-token-gerado>
# INGEST_ALLOWED_APPS=n8n,whatsapp,gmail,calendar
# MCP_ALLOWED_HOSTS=100.64.0.10:3001,integrations-ts:3001
```

---

## 4. Subindo o Backend 24/7

```bash
# Subir todos os serviços do backend com build
docker compose --env-file .env -f infra/docker-compose.homelab.yml up -d --build

# Baixar o modelo local de fallback e Digest (Nível 1)
docker exec -it jarvis-ollama ollama pull qwen3:4b

# Verificar containers e logs
docker compose --env-file .env -f infra/docker-compose.homelab.yml ps
docker compose --env-file .env -f infra/docker-compose.homelab.yml logs -f core-go integrations-ts
```

---

## 5. Conectando o `edge-rust` (Local ou Remoto via Tailscale/LAN)

No seu desktop/notebook cliente (ou no próprio servidor), compile ou rode o `edge-rust` nativamente apontando para o `HOMELAB_BIND_IP` e passando o mesmo `NATS_AUTH_TOKEN`:

```bash
# TUI completa (ratatui)
NATS_URL="nats://100.64.0.10:4222" \
NATS_AUTH_TOKEN="<mesmo-token-do-servidor>" \
ML_GRPC_URL="http://100.64.0.10:50051" \
cargo run --manifest-path services/edge-rust/Cargo.toml -- --tui
```

Outros modos úteis:
- **Hands-free (VAD/Wake/Barge-in):** troque `--tui` por `--handsfree` (baixe o Silero VAD antes com `just pull-voice-models`).
- **Consulta rápida com contexto:** `--clip --win --once "Resuma este trecho"`.

> **Nota de segurança:** passe o token sempre via `NATS_AUTH_TOKEN`, nunca embutido na URL (`nats://token@host`), evitando vazamento em logs e garantindo compatibilidade com todos os clientes NATS do monorepo.

---

## 6. Checklist de Validação Manual da V1

Antes de considerar o ambiente HomeLab pronto para uso diário, valide os itens abaixo (detalhes completos em [V1_VALIDATION_REPORT.md](V1_VALIDATION_REPORT.md)):

- [ ] **Fail-closed NATS:** confirmar que `nats` não sobe sem `NATS_AUTH_TOKEN` e que um cliente sem token é rejeitado.
- [ ] **Prompt Caching + FinOps (`V1.1` / `V1.4`):** enviar 2 perguntas seguidas no `--tui` e verificar `cached_tokens`, `cache_hit_ratio` e `ttft_ms` nos logs JSON do `core-go`.
- [ ] **Voz Hands-Free + Barge-in (`V1.3`):** testar `--handsfree` com microfone real e interromper uma resposta longa falando por cima.
- [ ] **Approval Gates (`V1.2`):** validar bloqueio em `JARVIS_MODE=read_only` e confirmação `y`/`n` na TUI em `JARVIS_MODE=read_write`.
- [ ] **Contexto opt-in (`V1.5`):** rodar `--clip --win --once` e `--ocr` no Hyprland; confirmar que o conteúdo bruto não aparece nos logs do `core-go`.
- [ ] **Focus Mode + Digest (`V1.6`):** ativar `Ctrl+F`, enviar evento `normal` e evento `urgent` para `jarvis.events.in.gmail` e validar bypass do `urgent` + resumo no `/digest`.
- [ ] **Conectores `n8n` (`V1.7`):** validar `503`/`401` em `POST /webhooks/in/:app` sem segredo válido e fluxo `202` com `X-Jarvis-Webhook-Secret`.
