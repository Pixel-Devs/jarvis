package events

import (
	"encoding/json"
	"strings"
	"testing"
	"unicode/utf8"
)

func TestDecodeAndValidate_Valid(t *testing.T) {
	raw := []byte(`{
		"trace_id": "019af000-0000-7000-8000-000000000001",
		"timestamp": "2026-12-06T17:00:00Z",
		"source": "edge-rust/cli",
		"priority": "normal",
		"payload": {"text": "hello jarvis"}
	}`)

	env, err := DecodeAndValidate(raw)
	if err != nil {
		t.Fatalf("expected valid envelope, got error: %v", err)
	}
	text, err := ExtractText(env)
	if err != nil {
		t.Fatalf("expected valid text, got error: %v", err)
	}
	if text != "hello jarvis" {
		t.Fatalf("expected %q, got %q", "hello jarvis", text)
	}
}

func TestDecodeAndValidate_RejectsInvalid(t *testing.T) {
	cases := []struct {
		name string
		raw  string
	}{
		{
			name: "missing trace_id",
			raw:  `{"timestamp":"2026-12-06T17:00:00Z","source":"cli","priority":"normal","payload":{"text":"hi"}}`,
		},
		{
			name: "invalid priority",
			raw:  `{"trace_id":"123","timestamp":"2026-12-06T17:00:00Z","source":"cli","priority":"urgent","payload":{"text":"hi"}}`,
		},
		{
			name: "invalid timestamp",
			raw:  `{"trace_id":"123","timestamp":"not-a-date","source":"cli","priority":"low","payload":{"text":"hi"}}`,
		},
		{
			name: "unknown top-level field",
			raw:  `{"trace_id":"123","timestamp":"2026-12-06T17:00:00Z","source":"cli","priority":"high","payload":{"text":"hi"},"extra":1}`,
		},
		{
			name: "nil payload",
			raw:  `{"trace_id":"123","timestamp":"2026-12-06T17:00:00Z","source":"cli","priority":"high"}`,
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			if _, err := DecodeAndValidate([]byte(tc.raw)); err == nil {
				t.Fatalf("expected error for %s, got nil", tc.name)
			}
		})
	}
}

func TestExtractText_Errors(t *testing.T) {
	env := NewEnvelope("trace-1", "cli", PriorityNormal, map[string]any{"text": "   "})
	if _, err := ExtractText(env); err == nil {
		t.Fatal("expected error for whitespace-only text")
	}

	envMissing := NewEnvelope("trace-1", "cli", PriorityNormal, map[string]any{})
	if _, err := ExtractText(envMissing); err == nil {
		t.Fatal("expected error for missing text")
	}
}

func TestNewResponse_RoundTrip(t *testing.T) {
	resp := NewResponse("019af000-0000-7000-8000-000000000001", "hi there", "jarvis-fast", 0, "")
	data, err := json.Marshal(resp)
	if err != nil {
		t.Fatalf("marshal failed: %v", err)
	}

	decoded, err := DecodeAndValidate(data)
	if err != nil {
		t.Fatalf("round-trip decode failed: %v", err)
	}
	if decoded.TraceID != resp.TraceID {
		t.Fatalf("trace_id mismatch: %q != %q", decoded.TraceID, resp.TraceID)
	}
	if decoded.Source != "core-go/agent" {
		t.Fatalf("unexpected source: %q", decoded.Source)
	}
	if isFinal, ok := decoded.Payload["is_final"].(bool); !ok || !isFinal {
		t.Fatalf("expected is_final=true, got %v", decoded.Payload["is_final"])
	}
}

func TestNewResponseChunkAndFinal_RoundTrip(t *testing.T) {
	chunk := NewResponseChunk("019af000-0000-7000-8000-000000000001", "First sentence.", "jarvis-fast", 0, 1)
	chunkBytes, err := json.Marshal(chunk)
	if err != nil {
		t.Fatalf("marshal chunk failed: %v", err)
	}
	decodedChunk, err := DecodeAndValidate(chunkBytes)
	if err != nil {
		t.Fatalf("decode chunk failed: %v", err)
	}
	if decodedChunk.Payload["is_final"] != false {
		t.Fatalf("expected is_final=false, got %v", decodedChunk.Payload["is_final"])
	}
	if decodedChunk.Payload["seq"] != float64(0) {
		t.Fatalf("expected seq=0, got %v", decodedChunk.Payload["seq"])
	}

	finalEnv := NewResponseFinal(
		"019af000-0000-7000-8000-000000000001",
		"Second sentence.",
		"gemini/gemini-3.5-flash-lite",
		1,
		1,
		&UsagePayload{PromptTokens: 100, CompletionTokens: 25, TotalTokens: 125},
		"",
	)
	finalBytes, err := json.Marshal(finalEnv)
	if err != nil {
		t.Fatalf("marshal final failed: %v", err)
	}
	decodedFinal, err := DecodeAndValidate(finalBytes)
	if err != nil {
		t.Fatalf("decode final failed: %v", err)
	}
	if decodedFinal.Payload["is_final"] != true {
		t.Fatalf("expected is_final=true, got %v", decodedFinal.Payload["is_final"])
	}
	if decodedFinal.Payload["seq"] != float64(1) {
		t.Fatalf("expected seq=1, got %v", decodedFinal.Payload["seq"])
	}
	usageMap, ok := decodedFinal.Payload["usage"].(map[string]any)
	if !ok || usageMap["total_tokens"] != float64(125) {
		t.Fatalf("expected usage.total_tokens=125, got %v", decodedFinal.Payload["usage"])
	}
	if len(usageMap) != 3 {
		t.Fatalf("expected strictly 3 keys in payload.usage per events.schema.json ($defs.Usage additionalProperties: false), got %v", usageMap)
	}
}

func TestNewSysState_RoundTrip(t *testing.T) {
	env := NewSysState("core-go", "core-go/daemon", "ready", 42, map[string]any{
		"mode":  "read_only",
		"model": "jarvis-fast",
	})
	data, err := json.Marshal(env)
	if err != nil {
		t.Fatalf("marshal sys state failed: %v", err)
	}
	decoded, err := DecodeAndValidate(data)
	if err != nil {
		t.Fatalf("decode sys state failed: %v", err)
	}
	if decoded.Payload["service"] != "core-go" || decoded.Payload["status"] != "ready" {
		t.Fatalf("unexpected sys state payload: %+v", decoded.Payload)
	}
	if decoded.Payload["uptime_sec"] != float64(42) {
		t.Fatalf("expected uptime_sec=42, got %v", decoded.Payload["uptime_sec"])
	}
}

func TestConfirmRequestAndReply_RoundTrip(t *testing.T) {
	reqEnv := NewConfirmRequest("019af000-0000-7000-8000-000000000099", ConfirmRequestPayload{
		ConfirmID:  "019af000-0000-7000-8000-000000000100",
		Tool:       "create_note",
		Access:     "write",
		Arguments:  map[string]any{"path": "todo.md", "content": "hi"},
		TimeoutSec: 30,
		Summary:    "Create note todo.md",
	})
	reqBytes, err := json.Marshal(reqEnv)
	if err != nil {
		t.Fatalf("marshal confirm request: %v", err)
	}
	decodedReq, err := DecodeAndValidate(reqBytes)
	if err != nil {
		t.Fatalf("decode confirm request: %v", err)
	}
	if decodedReq.Priority != PriorityHigh || decodedReq.Payload["tool"] != "create_note" {
		t.Fatalf("unexpected confirm request: %+v", decodedReq)
	}

	replyEnv := NewEnvelope("019af000-0000-7000-8000-000000000099", "edge-rust/tui", PriorityHigh, map[string]any{
		"confirm_id": "019af000-0000-7000-8000-000000000100",
		"decision":   "approve",
		"reason":     "user pressed y",
	})
	replyBytes, _ := json.Marshal(replyEnv)
	parsed, err := ParseConfirmReply(replyBytes)
	if err != nil {
		t.Fatalf("ParseConfirmReply failed: %v", err)
	}
	if parsed.ConfirmID != "019af000-0000-7000-8000-000000000100" || parsed.Decision != "approve" {
		t.Fatalf("unexpected parsed reply: %+v", parsed)
	}

	badReply := NewEnvelope("trace-1", "edge-rust/tui", PriorityHigh, map[string]any{
		"confirm_id": "c1",
		"decision":   "maybe",
	})
	badBytes, _ := json.Marshal(badReply)
	if _, err := ParseConfirmReply(badBytes); err == nil {
		t.Fatal("expected ParseConfirmReply to reject invalid decision")
	}
}

func TestExtractCancel(t *testing.T) {
	for _, reason := range []string{"barge_in", "user_stop", "new_input"} {
		env := NewEnvelope("evt-1", "edge-rust/tui", PriorityHigh, map[string]any{
			"target_trace_id": "trace-target-1",
			"reason":          reason,
		})
		got, err := ExtractCancel(env)
		if err != nil {
			t.Fatalf("expected valid cancel for reason %q, got %v", reason, err)
		}
		if got.TargetTraceID != "trace-target-1" || got.Reason != reason {
			t.Fatalf("unexpected cancel payload: %+v", got)
		}
	}

	invalidCases := []map[string]any{
		{"reason": "barge_in"},
		{"target_trace_id": "   ", "reason": "barge_in"},
		{"target_trace_id": 123, "reason": "barge_in"},
		{"target_trace_id": "t1"},
		{"target_trace_id": "t1", "reason": true},
		{"target_trace_id": "t1", "reason": "timeout"},
	}
	for _, payload := range invalidCases {
		env := NewEnvelope("evt-bad", "edge-rust/tui", PriorityHigh, payload)
		if _, err := ExtractCancel(env); err == nil {
			t.Fatalf("expected ExtractCancel error for payload %+v", payload)
		}
	}
}

func TestExtractInputText_WithAndWithoutContext(t *testing.T) {
	// 1. Backward compatibility: missing context.
	plain := NewEnvelope("t1", "edge-rust/cli", PriorityNormal, map[string]any{"text": "  hello  "})
	text, hc, err := ExtractInputText(plain)
	if err != nil {
		t.Fatalf("expected valid plain input, got %v", err)
	}
	if text != "hello" || hc != nil {
		t.Fatalf("unexpected plain extraction: text=%q hc=%+v", text, hc)
	}
	if len(hc.SourceList()) != 0 || hc.ByteLen() != 0 || hc.IsTruncated() {
		t.Fatal("nil HostContext helpers must return empty/zero/false")
	}

	// 2. Explicit null context is rejected per events.schema.json (only omitted context is valid).
	nullCtx := NewEnvelope("t2", "ml-python/stt", PriorityNormal, map[string]any{"text": "voz", "context": nil, "language": "pt"})
	if _, _, err := ExtractInputText(nullCtx); err == nil {
		t.Fatal("expected explicit payload.context=null to be rejected")
	}

	// 2b. Omitted context with extra STT fields (ml-python compatibility) remains valid.
	sttPlain := NewEnvelope("t2b", "ml-python/stt", PriorityNormal, map[string]any{"text": "voz", "language": "pt", "duration_ms": 1200})
	text, hc, err = ExtractInputText(sttPlain)
	if err != nil || text != "voz" || hc != nil {
		t.Fatalf("expected STT payload without context to succeed cleanly, got text=%q hc=%+v err=%v", text, hc, err)
	}

	// 3. Full context round-trip.
	raw := []byte(`{
		"trace_id": "019af000-0000-7000-8000-000000000500",
		"timestamp": "2026-12-26T01:00:00Z",
		"source": "edge-rust/cli",
		"priority": "normal",
		"payload": {
			"text": "Explique",
			"context": {
				"sources": ["clipboard", "active_window", "ocr"],
				"clipboard": "abc",
				"active_window": {"class": "kitty", "title": "vim", "workspace": "2"},
				"ocr_text": "ERR",
				"truncated": true
			}
		}
	}`)
	env, err := DecodeAndValidate(raw)
	if err != nil {
		t.Fatalf("decode envelope: %v", err)
	}
	text, hc, err = ExtractInputText(env)
	if err != nil {
		t.Fatalf("ExtractInputText failed: %v", err)
	}
	if text != "Explique" || hc == nil {
		t.Fatalf("unexpected text/hc: %q %+v", text, hc)
	}
	if hc.ByteLen() != len("abc")+len("kitty")+len("vim")+len("2")+len("ERR") {
		t.Fatalf("unexpected ByteLen: %d", hc.ByteLen())
	}
	if !hc.IsTruncated() || len(hc.SourceList()) != 3 {
		t.Fatalf("unexpected metadata: sources=%v truncated=%v", hc.SourceList(), hc.IsTruncated())
	}
	// SourceList returns a defensive copy.
	copied := hc.SourceList()
	copied[0] = "tampered"
	if hc.Sources[0] != "clipboard" {
		t.Fatalf("SourceList mutated backing slice: %+v", hc.Sources)
	}

	// 3b. active_window with omitted workspace is valid.
	noWsEnv := NewEnvelope("t-nows", "edge-rust/cli", PriorityNormal, map[string]any{
		"text": "Janela",
		"context": map[string]any{
			"sources":       []string{"active_window"},
			"active_window": map[string]any{"class": "firefox", "title": "Docs"},
		},
	})
	_, noWsHC, err := ExtractInputText(noWsEnv)
	if err != nil || noWsHC.ActiveWindow == nil || noWsHC.ActiveWindow.Workspace != "" {
		t.Fatalf("expected active_window without workspace to succeed, got %+v err=%v", noWsHC, err)
	}

	// 4. Defensive UTF-8 cap on oversized fields (clipboard, ocr_text, active_window.*).
	oversized := strings.Repeat("é", (maxServerContextFieldBytes/2)+10)
	overEnv := NewEnvelope("t-over", "edge-rust/cli", PriorityNormal, map[string]any{
		"text": "Analise",
		"context": map[string]any{
			"sources":   []string{"clipboard", "ocr", "active_window"},
			"clipboard": oversized,
			"ocr_text":  oversized,
			"active_window": map[string]any{
				"class":     oversized,
				"title":     oversized,
				"workspace": oversized,
			},
		},
	})
	_, overHC, err := ExtractInputText(overEnv)
	if err != nil {
		t.Fatalf("expected oversized valid UTF-8 to truncate, got %v", err)
	}
	for name, val := range map[string]string{
		"clipboard": overHC.Clipboard,
		"ocr_text":  overHC.OCRText,
		"class":     overHC.ActiveWindow.Class,
		"title":     overHC.ActiveWindow.Title,
		"workspace": overHC.ActiveWindow.Workspace,
	} {
		if !overHC.IsTruncated() || len(val) > maxServerContextFieldBytes || !utf8.ValidString(val) {
			t.Fatalf("%s failed UTF-8 cap: len=%d valid=%v trunc=%v", name, len(val), utf8.ValidString(val), overHC.IsTruncated())
		}
	}

	if got, trunc := truncateUTF8Bytes("abc", 0); got != "" || !trunc {
		t.Fatalf("expected truncateUTF8Bytes(abc, 0) = ('', true), got (%q, %v)", got, trunc)
	}
	if got, trunc := truncateUTF8Bytes(string([]byte{'a', 'z', 0x80, 'b'}), 2); got != "a" || !trunc {
		t.Fatalf("expected invalid UTF-8 continuation byte to back up to rune start, got (%q, %v)", got, trunc)
	}
	if got, trunc := truncateUTF8Bytes("aé🚀z", 4); got != "aé" || !trunc {
		t.Fatalf("expected multi-byte UTF-8 truncation at 'aé', got (%q, %v)", got, trunc)
	}

	// 5. Reject malformed, null, case-mismatched, and source-inconsistent context payloads.
	invalidPayloads := []map[string]any{
		{"text": "   ", "context": map[string]any{"sources": []string{"clipboard"}, "clipboard": "ok"}},
		{"text": "hi", "context": "bad"},
		{"text": "hi", "context": map[string]any{}},
		{"text": "hi", "context": map[string]any{"sources": []string{}}},
		{"text": "hi", "context": map[string]any{"sources": []string{"webcam"}}},
		{"text": "hi", "context": map[string]any{"sources": []string{"clipboard", "clipboard"}, "clipboard": "x"}},
		{"text": "hi", "context": map[string]any{"sources": []string{"clipboard"}, "clipboard": "x", "extra": true}},
		{"text": "hi", "context": map[string]any{"SOURCES": []string{"clipboard"}, "clipboard": "x"}},
		{"text": "hi", "context": map[string]any{"sources": []string{"clipboard"}, "Clipboard": "x"}},
		{"text": "hi", "context": map[string]any{"sources": []string{"clipboard"}, "clipboard": nil}},
		{"text": "hi", "context": map[string]any{"sources": []string{"clipboard"}, "clipboard": "x", "ocr_text": nil}},
		{"text": "hi", "context": map[string]any{"sources": []string{"clipboard"}, "clipboard": "x", "truncated": nil}},
		{"text": "hi", "context": map[string]any{"sources": []string{"clipboard"}, "clipboard": "x", "truncated": "yes"}},
		{"text": "hi", "context": map[string]any{"sources": []string{"clipboard"}}},
		{"text": "hi", "context": map[string]any{"sources": []string{"clipboard"}, "clipboard": "x", "ocr_text": "y"}},
		{"text": "hi", "context": map[string]any{"sources": []string{"active_window"}, "active_window": "bad"}},
		{"text": "hi", "context": map[string]any{"sources": []string{"active_window"}, "active_window": []any{}}},
		{"text": "hi", "context": map[string]any{"sources": []string{"active_window"}, "active_window": map[string]any{"class": "kitty"}}},
		{"text": "hi", "context": map[string]any{"sources": []string{"active_window"}, "active_window": map[string]any{"class": "kitty", "title": "v", "workspace": nil}}},
		{"text": "hi", "context": map[string]any{"sources": []string{"active_window"}, "active_window": map[string]any{"class": "kitty", "title": "v", "extra": 1}}},
		{"text": "hi", "context": map[string]any{"sources": []string{"active_window"}, "active_window": map[string]any{"CLASS": "kitty", "title": "v"}}},
		{"text": "hi", "context": map[string]any{"sources": []string{"active_window"}, "active_window": map[string]any{"class": 123, "title": "v"}}},
	}
	for _, p := range invalidPayloads {
		badEnv := NewEnvelope("t-bad", "edge-rust/cli", PriorityNormal, p)
		if _, _, err := ExtractInputText(badEnv); err == nil {
			t.Fatalf("expected ExtractInputText error for payload %+v", p)
		}
	}
}

func TestExtractProactiveEvent_ValidAndInvalid(t *testing.T) {
	raw := []byte(`{
		"trace_id": "019af000-0000-7000-8000-000000000901",
		"timestamp": "2026-12-26T17:00:00Z",
		"source": "integrations-ts/gmail",
		"priority": "high",
		"payload": {
			"app": "gmail",
			"event_type": "email.received",
			"title": "Fatura vence hoje",
			"body": "Favor conferir anexo.",
			"sender": "financeiro@exemplo.com",
			"priority": "urgent",
			"metadata": {"thread_id": "t-42"}
		}
	}`)
	env, err := DecodeAndValidate(raw)
	if err != nil {
		t.Fatalf("decode envelope: %v", err)
	}
	ev, err := ExtractProactiveEvent("jarvis.events.in.gmail", env)
	if err != nil {
		t.Fatalf("ExtractProactiveEvent failed: %v", err)
	}
	if ev.App != "gmail" || ev.Priority != "urgent" || ev.Sender != "financeiro@exemplo.com" {
		t.Fatalf("unexpected proactive event: %+v", ev)
	}

	// Empty body is permitted by schema.
	emptyBodyEnv := NewEnvelope("t-empty", "n8n", PriorityLow, map[string]any{
		"app":        "n8n",
		"event_type": "cron.tick",
		"title":      "Ping",
		"body":       "",
		"priority":   "low",
	})
	if _, err := ExtractProactiveEvent("jarvis.events.in.n8n", emptyBodyEnv); err != nil {
		t.Fatalf("expected empty body to succeed, got %v", err)
	}

	badSubjects := []string{"jarvis.input.text", "jarvis.events.in.", "jarvis.events.in.   ", "jarvis.events.in.n8n..x", "jarvis.events.in.gmail"}
	for _, subj := range badSubjects {
		if _, err := ExtractProactiveEvent(subj, emptyBodyEnv); err == nil {
			t.Fatalf("expected error for subject %q", subj)
		}
	}

	// Sub-subject matching payload.app prefix is allowed.
	if _, err := ExtractProactiveEvent("jarvis.events.in.n8n.webhook", emptyBodyEnv); err != nil {
		t.Fatalf("expected sub-subject with matching app prefix to succeed, got %v", err)
	}

	// Control/bidi-only required fields and C1 controls must be rejected/stripped.
	controlOnlyPayloads := []map[string]any{
		{"app": "gmail", "event_type": "x", "title": "\u202e\x07\u009b", "body": "", "priority": "low"},
		{"app": "\u202e\x00", "event_type": "x", "title": "t", "body": "", "priority": "low"},
		{"app": "gmail", "event_type": "\x1b\u0085", "title": "t", "body": "", "priority": "low"},
		{"app": "gmail", "event_type": "x", "title": "t", "body": "", "priority": " urgent "},
	}
	for _, p := range controlOnlyPayloads {
		badEnv := NewEnvelope("t-ctrl", "n8n", PriorityNormal, p)
		if _, err := ExtractProactiveEvent("jarvis.events.in.gmail", badEnv); err == nil {
			t.Fatalf("expected control/bidi/enum error for payload %+v", p)
		}
	}

	invalidPayloads := []map[string]any{
		{"event_type": "x", "title": "t", "body": "", "priority": "low"},
		{"app": " ", "event_type": "x", "title": "t", "body": "", "priority": "low"},
		{"app": "gmail", "event_type": "", "title": "t", "body": "", "priority": "low"},
		{"app": "gmail", "event_type": "x", "title": " ", "body": "", "priority": "low"},
		{"app": "gmail", "event_type": "x", "title": "t", "body": 123, "priority": "low"},
		{"app": "gmail", "event_type": "x", "title": "t", "body": "", "priority": "critical"},
		{"app": "gmail", "event_type": "x", "title": "t", "body": "", "priority": "normal", "sender": nil},
		{"app": "gmail", "event_type": "x", "title": "t", "body": "", "priority": "normal", "metadata": nil},
		{"app": "gmail", "event_type": "x", "title": "t", "body": "", "priority": "normal", "metadata": "bad"},
	}
	for _, p := range invalidPayloads {
		badEnv := NewEnvelope("t-bad", "n8n", PriorityNormal, p)
		if _, err := ExtractProactiveEvent("jarvis.events.in.gmail", badEnv); err == nil {
			t.Fatalf("expected error for proactive payload %+v", p)
		}
	}

	// Cross-language parity with integrations-ts webhookIngest.ts output shape.
	for _, app := range []string{"n8n", "whatsapp", "gmail", "calendar"} {
		wireJSON := []byte(`{
			"trace_id": "019af000-0000-7000-8000-000000000999",
			"timestamp": "2026-12-26T20:15:30.123Z",
			"source": "integrations-ts/webhook",
			"priority": "high",
			"payload": {
				"app": "` + app + `",
				"event_type": "event.received",
				"title": "Aviso ` + app + `",
				"body": "Linha 1\u0000\u001b\u202e\r\nLinha 2\tOK",
				"priority": "urgent",
				"metadata": {"source": "webhook"}
			}
		}`)
		decoded, decErr := DecodeAndValidate(wireJSON)
		if decErr != nil {
			t.Fatalf("decode webhookIngest shape for %s: %v", app, decErr)
		}
		ev, extErr := ExtractProactiveEvent("jarvis.events.in."+app, decoded)
		if extErr != nil {
			t.Fatalf("extract webhookIngest shape for %s: %v", app, extErr)
		}
		if ev.App != app || ev.Priority != "urgent" || ev.Body != "Linha 1\nLinha 2\tOK" {
			t.Fatalf("unexpected sanitized event for %s: %+v", app, ev)
		}
	}
}

func TestExtractFocusCommand_AndNewAgentDigest(t *testing.T) {
	setEnv := NewEnvelope("t-f1", "edge-rust/tui", PriorityNormal, map[string]any{
		"action":       "set",
		"enabled":      true,
		"mode":         "manual",
		"reason":       "deep\nwork\u202e",
		"duration_min": float64(30),
	})
	cmd, err := ExtractFocusCommand(setEnv)
	if err != nil {
		t.Fatalf("ExtractFocusCommand failed: %v", err)
	}
	if cmd.Action != FocusActionSet || !cmd.HasEnabled || !cmd.Enabled || cmd.DurationMin != 30 {
		t.Fatalf("unexpected FocusCommand: %+v", cmd)
	}
	if strings.ContainsAny(cmd.Reason, "\n\u202e") {
		t.Fatalf("reason was not sanitized: %q", cmd.Reason)
	}

	digestCmdEnv := NewEnvelope("t-f2", "edge-rust/cli", PriorityNormal, map[string]any{
		"action": "digest",
		"mode":   "manual",
	})
	dcmd, err := ExtractFocusCommand(digestCmdEnv)
	if err != nil || dcmd.Action != FocusActionDigest || dcmd.HasEnabled {
		t.Fatalf("unexpected digest FocusCommand: %+v err=%v", dcmd, err)
	}

	invalidPayloads := []map[string]any{
		{"mode": "manual"},
		{"action": "pause", "mode": "manual"},
		{"action": "toggle"},
		{"action": "toggle", "mode": "schedule"},
		{"action": "set", "mode": "manual"},
		{"action": "set", "enabled": "true", "mode": "manual"},
		{"action": "set", "enabled": nil, "mode": "manual"},
		{"action": "toggle", "mode": "manual", "reason": nil},
		{"action": "toggle", "mode": "manual", "duration_min": float64(-1)},
		{"action": "toggle", "mode": "manual", "duration_min": float64(1.5)},
		{"action": "toggle", "mode": "manual", "duration_min": "30"},
		{"action": "toggle", "mode": "manual", "duration_min": nil},
		{"action": "toggle", "mode": "manual", "duration_min": float64(maxFocusDurationMin + 1)},
		{"action": "toggle", "mode": "manual", "duration_min": float64(1e30)},
		{"action": " set ", "enabled": true, "mode": "manual"},
		{"action": "toggle", "mode": " manual "},
	}
	for _, p := range invalidPayloads {
		badEnv := NewEnvelope("t-bad", "edge-rust/tui", PriorityNormal, p)
		if _, err := ExtractFocusCommand(badEnv); err == nil {
			t.Fatalf("expected ExtractFocusCommand error for payload %+v", p)
		}
	}

	// Verify NewAgentDigest round-trip and non-nil empty items slice.
	emptyDigest := NewAgentDigest("t-d0", DigestPayload{
		Kind:  DigestKindBatch,
		Count: 0,
		Items: nil,
	})
	data, err := json.Marshal(emptyDigest)
	if err != nil {
		t.Fatalf("marshal empty digest: %v", err)
	}
	if !strings.Contains(string(data), `"items":[]`) {
		t.Fatalf("expected empty items array in JSON, got %s", string(data))
	}
	decoded, err := DecodeAndValidate(data)
	if err != nil {
		t.Fatalf("decode digest envelope: %v", err)
	}
	if decoded.Priority != PriorityNormal || decoded.Payload["model"] != "deterministic-fallback" {
		t.Fatalf("unexpected decoded digest: %+v", decoded)
	}

	urgentDigest := NewAgentDigest("t-d1", DigestPayload{
		Kind:    DigestKindUrgent,
		Count:   1,
		Summary: "[URGENTE] n8n: Alerta",
		Items:   []DigestItem{{App: "n8n", Title: "Alerta", Priority: "urgent", Timestamp: "2026-12-26T17:00:00Z"}},
		Model:   "deterministic-fallback",
	})
	if urgentDigest.Priority != PriorityHigh {
		t.Fatalf("expected urgent_alert top-level priority=high, got %s", urgentDigest.Priority)
	}
}
