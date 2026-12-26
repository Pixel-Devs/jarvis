package main

import (
	"bytes"
	"encoding/json"
	"log/slog"
	"strings"
	"testing"

	"jarvis/services/core-go/internal/events"
)

func TestHostContextLogAttrs_EmitsMetadataWithoutLeakingContent(t *testing.T) {
	var buf bytes.Buffer
	logger := slog.New(slog.NewJSONHandler(&buf, nil))

	hc := &events.HostContext{
		Sources:   []string{"clipboard", "active_window", "ocr"},
		Clipboard: "SUPER_SECRET_TOKEN_12345",
		ActiveWindow: &events.ActiveWindowContext{
			Class:     "kitty",
			Title:     "PRIVATE_WINDOW_TITLE",
			Workspace: "secret-ws",
		},
		OCRText:   "SENSITIVE_OCR_TEXT",
		Truncated: true,
	}

	logger.Info("publishing agent response", append([]any{"trace_id", "trace-log-1"}, hostContextLogAttrs(hc)...)...)
	raw := buf.String()

	for _, forbidden := range []string{
		"SUPER_SECRET_TOKEN_12345",
		"PRIVATE_WINDOW_TITLE",
		"secret-ws",
		"SENSITIVE_OCR_TEXT",
	} {
		if strings.Contains(raw, forbidden) {
			t.Fatalf("structured log leaked sensitive content %q: %s", forbidden, raw)
		}
	}

	var parsed map[string]any
	if err := json.Unmarshal(buf.Bytes(), &parsed); err != nil {
		t.Fatalf("invalid JSON log: %v", err)
	}
	if parsed["context_truncated"] != true {
		t.Fatalf("expected context_truncated=true, got %v", parsed["context_truncated"])
	}
	ctxBytes, ok := parsed["context_bytes"].(float64)
	if !ok || int(ctxBytes) != hc.ByteLen() {
		t.Fatalf("expected context_bytes=%d, got %v", hc.ByteLen(), parsed["context_bytes"])
	}
	sources, ok := parsed["context_sources"].([]any)
	if !ok || len(sources) != 3 {
		t.Fatalf("expected 3 context_sources, got %v", parsed["context_sources"])
	}

	// Nil HostContext must emit non-nil empty slice, 0 bytes, and truncated=false.
	buf.Reset()
	logger.Info("received input text", append([]any{"trace_id", "trace-nil"}, hostContextLogAttrs(nil)...)...)
	var nilParsed map[string]any
	if err := json.Unmarshal(buf.Bytes(), &nilParsed); err != nil {
		t.Fatalf("invalid nil-context JSON log: %v", err)
	}
	nilSources, ok := nilParsed["context_sources"].([]any)
	if !ok || len(nilSources) != 0 {
		t.Fatalf("expected empty array context_sources for nil, got %v", nilParsed["context_sources"])
	}
	if bytesVal, ok := nilParsed["context_bytes"].(float64); !ok || bytesVal != 0 {
		t.Fatalf("expected context_bytes=0 for nil, got %v", nilParsed["context_bytes"])
	}
	if nilParsed["context_truncated"] != false {
		t.Fatalf("expected context_truncated=false for nil, got %v", nilParsed["context_truncated"])
	}
}
