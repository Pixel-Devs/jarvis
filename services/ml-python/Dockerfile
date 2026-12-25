FROM python:3.12-slim

COPY --from=ghcr.io/astral-sh/uv:latest /uv /usr/local/bin/uv

RUN apt-get update && apt-get install -y --no-install-recommends libgomp1 \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /app

COPY services/ml-python/pyproject.toml /app/pyproject.toml
COPY services/ml-python/uv.lock /app/uv.lock
COPY services/ml-python/src /app/src
COPY contracts/proto/audio.proto /contracts/proto/audio.proto

RUN uv sync --frozen --no-dev \
    && mkdir -p /app/src/jarvis_ml/proto \
    && touch /app/src/jarvis_ml/proto/__init__.py \
    && /app/.venv/bin/python -m grpc_tools.protoc \
        -I/contracts/proto \
        --python_out=/app/src/jarvis_ml/proto \
        --grpc_python_out=/app/src/jarvis_ml/proto \
        /contracts/proto/audio.proto \
    && sed -i 's/^import audio_pb2 as audio__pb2$/from jarvis_ml.proto import audio_pb2 as audio__pb2/' \
        /app/src/jarvis_ml/proto/audio_pb2_grpc.py

EXPOSE 50051

ENTRYPOINT ["/app/.venv/bin/python", "-m", "jarvis_ml.main"]
