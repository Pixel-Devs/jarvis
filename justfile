set dotenv-load

compose := "docker compose -f infra/docker-compose.yml"

# Lista todos os comandos disponíveis
default:
    @just --list

# Sobe apenas a infraestrutura base (NATS, Ollama, Gateway e ai-memory)
infra-up:
    {{compose}} up -d nats ai-memory ollama ai-gateway

# Sobe todo o backend do MVP no Docker
up:
    {{compose}} up -d --build

# Derruba os containers do MVP
down:
    {{compose}} down

# Acompanha logs de todos os serviços (ou de um específico: `just logs core-go`)
logs service="":
    {{compose}} logs -f {{service}}

# Baixa o modelo local de fallback (Nível 1) no Ollama
pull-local-model model="qwen3:4b":
    docker exec -it jarvis-ollama ollama pull {{model}}

# Baixa o modelo Silero VAD v5.1.2 (ONNX) para escuta hands-free no edge-rust
pull-voice-models:
    mkdir -p .cache/jarvis/models
    curl -fL "https://github.com/snakers4/silero-vad/raw/v5.1.2/src/silero_vad/data/silero_vad.onnx" -o .cache/jarvis/models/silero_vad.onnx.tmp
    mv -f .cache/jarvis/models/silero_vad.onnx.tmp .cache/jarvis/models/silero_vad.onnx
    @echo "Saved .cache/jarvis/models/silero_vad.onnx (v5.1.2)"

# Roda o edge-rust NATIVAMENTE no host (microfone + fone + CLI/TUI)
edge:
    NATS_URL=nats://127.0.0.1:4222 ML_GRPC_URL=http://127.0.0.1:50051 cargo run --manifest-path services/edge-rust/Cargo.toml

# Abre a TUI interativa (ratatui) do edge-rust no host
tui:
    NATS_URL=nats://127.0.0.1:4222 ML_GRPC_URL=http://127.0.0.1:50051 cargo run --manifest-path services/edge-rust/Cargo.toml -- --tui

# Inicia o edge-rust em modo hands-free contínuo (VAD + Wake Word + Barge-in)
handsfree:
    NATS_URL=nats://127.0.0.1:4222 ML_GRPC_URL=http://127.0.0.1:50051 cargo run --manifest-path services/edge-rust/Cargo.toml -- --handsfree

# Sobe o backend e já abre o edge-rust no terminal
dev: up edge

# Checa status dos containers e saúde do NATS
status:
    {{compose}} ps
    @curl -s http://127.0.0.1:8222/healthz && echo " | NATS OK"
