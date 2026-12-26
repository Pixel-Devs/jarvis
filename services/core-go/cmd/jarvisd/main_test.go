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
	if int(parsed["context_bytes"].(float64)) != hc.ByteLen() {
		t.Fatalf("expected context_bytes=%d, got %v", hc.ByteLen(), parsed["context_bytes"])
	}
	sources, ok := parsed["context_sources"].([]any)
	if !ok || len(sources) != 3 {
		t.Fatalf("expected 3 context_sources, got %v", parsed["context_sources"])
	}
}
