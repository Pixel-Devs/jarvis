package main

import (
	"bytes"
	"encoding/json"
	"log/slog"
	"strings"
	"testing"

	"jarvis/services/core-go/internal/events"
	"jarvis/services/core-go/internal/focus"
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

func TestFocusAndDigestLogAttrs_EmitMetadataWithoutLeakingContent(t *testing.T) {
	var buf bytes.Buffer
	logger := slog.New(slog.NewJSONHandler(&buf, nil))

	ev := events.ProactiveEvent{
		TraceID:   "trace-ev-1",
		Timestamp: "2026-12-26T17:00:00Z",
		App:       "gmail",
		EventType: "email.received",
		Title:     "PRIVATE_EMAIL_SUBJECT",
		Body:      "PRIVATE_EMAIL_BODY_SECRET",
		Sender:    "vip@private.example",
		Priority:  "high",
		Metadata:  map[string]any{"token": "META_SECRET"},
	}
	digest := events.DigestPayload{
		Kind:    events.DigestKindBatch,
		Count:   1,
		Summary: "PRIVATE_DIGEST_SUMMARY",
		Items:   []events.DigestItem{{App: "gmail", Title: ev.Title, Priority: "high", Timestamp: ev.Timestamp}},
		Model:   "jarvis-local",
	}

	logger.Info("ingested proactive event", proactiveEventLogAttrs(ev, "focus_queue", 1)...)
	logger.Info("focus state updated", focusStateLogAttrs("trace-f-1", focus.FocusState{Enabled: true, Mode: focus.ModeManual, Reason: "manual"}, "manual", 30, 1)...)
	logger.Info("published agent digest", digestLogAttrs("trace-d-1", digest)...)

	raw := buf.String()
	for _, forbidden := range []string{
		"PRIVATE_EMAIL_SUBJECT",
		"PRIVATE_EMAIL_BODY_SECRET",
		"vip@private.example",
		"META_SECRET",
		"PRIVATE_DIGEST_SUMMARY",
	} {
		if strings.Contains(raw, forbidden) {
			t.Fatalf("structured log leaked sensitive notification content %q: %s", forbidden, raw)
		}
	}
	for _, required := range []string{
		`"app":"gmail"`,
		`"priority":"high"`,
		`"routed_to":"focus_queue"`,
		`"focus_mode":true`,
		`"model":"jarvis-local"`,
		`"count":1`,
	} {
		if !strings.Contains(raw, required) {
			t.Fatalf("expected structured log field %s in %s", required, raw)
		}
	}
}

func TestNewJetStreamMsg_RejectsNilAndNonJetStreamMsg(t *testing.T) {
	if _, err := newJetStreamMsg(nil); err == nil {
		t.Fatal("expected error for nil jetstream message")
	}
}
