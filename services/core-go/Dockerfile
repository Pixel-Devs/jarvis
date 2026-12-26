FROM golang:1.26-alpine AS builder

WORKDIR /src

COPY go.mod go.sum ./
RUN go mod download

COPY . .
RUN CGO_ENABLED=0 GOOS=linux go build -trimpath -ldflags="-s -w" -o /out/jarvisd ./cmd/jarvisd \
 && CGO_ENABLED=0 GOOS=linux go build -trimpath -ldflags="-s -w" -o /out/jarvis-mcp-docs ./cmd/mcp-docs

FROM alpine:3.21

RUN apk add --no-cache ca-certificates tzdata && adduser -D -H -u 10001 jarvis

COPY --from=builder /out/jarvisd /usr/local/bin/jarvisd
COPY --from=builder /out/jarvis-mcp-docs /usr/local/bin/jarvis-mcp-docs

USER jarvis

ENTRYPOINT ["/usr/local/bin/jarvisd"]
