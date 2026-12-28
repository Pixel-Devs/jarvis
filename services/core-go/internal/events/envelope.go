package events

import (
	"bytes"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"math"
	"strings"
	"time"
	"unicode"
	"unicode/utf8"
)

const (
	SubjectInputText         = "jarvis.input.text"
	SubjectAgentResponse     = "jarvis.agent.response"
	SubjectAgentConfirm      = "jarvis.agent.confirm"
	SubjectAgentConfirmReply = "jarvis.agent.confirm.reply"
	SubjectAudioWake         = "jarvis.audio.wake"
	SubjectAgentCancel       = "jarvis.agent.cancel"
	SubjectSysStateCore      = "jarvis.sys.state.core-go"
	SubjectEventsInPrefix    = "jarvis.events.in."
	SubjectEventsInWildcard  = "jarvis.events.in.>"
	SubjectSysFocus          = "jarvis.sys.focus"
	SubjectAgentDigest       = "jarvis.agent.digest"

	ContextSourceClipboard    = "clipboard"
	ContextSourceActiveWindow = "active_window"
	ContextSourceOCR          = "ocr"

	FocusActionSet    = "set"
	FocusActionToggle = "toggle"
	FocusActionDigest = "digest"

	FocusModeManual = "manual"
	FocusModeAuto   = "auto"

	DigestKindUrgent = "urgent_alert"
	DigestKindBatch  = "digest"

	maxServerContextFieldBytes = 256 * 1024
	maxEventAppBytes           = 64
	maxEventTypeBytes          = 128
	maxEventTitleBytes         = 512
	maxEventBodyBytes          = 8192
	maxEventSenderBytes        = 256
	maxFocusReasonBytes        = 128
	maxFocusDurationMin        = 10080
)

// Priority represents the allowed priority levels in contracts/schemas/events.schema.json.
type Priority string

const (
	PriorityLow    Priority = "low"
	PriorityNormal Priority = "normal"
	PriorityHigh   Priority = "high"
)

// Envelope matches contracts/schemas/events.schema.json.
type Envelope struct {
	TraceID   string         `json:"trace_id"`
	Timestamp string         `json:"timestamp"`
	Source    string         `json:"source"`
	Priority  Priority       `json:"priority"`
	Payload   map[string]any `json:"payload"`
}

// DecodeAndValidate decodes a JSON NATS message and enforces events.schema.json rules.
func DecodeAndValidate(data []byte) (Envelope, error) {
	var env Envelope
	dec := json.NewDecoder(bytes.NewReader(data))
	dec.DisallowUnknownFields()

	if err := dec.Decode(&env); err != nil {
		return Envelope{}, fmt.Errorf("decode envelope: %w", err)
	}

	// Ensure no trailing JSON tokens exist.
	if err := dec.Decode(&struct{}{}); err != io.EOF {
		return Envelope{}, errors.New("unexpected trailing data after JSON envelope")
	}

	env.TraceID = strings.TrimSpace(env.TraceID)
	if env.TraceID == "" {
		return Envelope{}, errors.New("trace_id is required")
	}
	env.Source = strings.TrimSpace(env.Source)
	if env.Source == "" {
		return Envelope{}, errors.New("source is required")
	}
	if !isValidTimestamp(env.Timestamp) {
		return Envelope{}, fmt.Errorf("invalid timestamp %q: must be RFC3339/ISO-8601", env.Timestamp)
	}
	if !isValidPriority(env.Priority) {
		return Envelope{}, fmt.Errorf("invalid priority %q: must be low, normal, or high", env.Priority)
	}
	if env.Payload == nil {
		return Envelope{}, errors.New("payload object is required")
	}

	return env, nil
}

// ActiveWindowContext represents optional active window metadata captured on-demand on the host.
type ActiveWindowContext struct {
	Class     string `json:"class"`
	Title     string `json:"title"`
	Workspace string `json:"workspace,omitempty"`
}

// HostContext represents optional opt-in desktop context attached to jarvis.input.text.
type HostContext struct {
	Sources      []string             `json:"sources"`
	Clipboard    string               `json:"clipboard,omitempty"`
	ActiveWindow *ActiveWindowContext `json:"active_window,omitempty"`
	OCRText      string               `json:"ocr_text,omitempty"`
	Truncated    bool                 `json:"truncated,omitempty"`
}

// SourceList returns a defensive copy of attached context sources (never nil for JSON logs).
func (hc *HostContext) SourceList() []string {
	if hc == nil || len(hc.Sources) == 0 {
		return []string{}
	}
	out := make([]string, len(hc.Sources))
	copy(out, hc.Sources)
	return out
}

// ByteLen returns the total UTF-8 byte length across all captured context fields.
func (hc *HostContext) ByteLen() int {
	if hc == nil {
		return 0
	}
	total := len(hc.Clipboard) + len(hc.OCRText)
	if hc.ActiveWindow != nil {
		total += len(hc.ActiveWindow.Class) + len(hc.ActiveWindow.Title) + len(hc.ActiveWindow.Workspace)
	}
	return total
}

// IsTruncated reports whether any field in the host context was truncated.
func (hc *HostContext) IsTruncated() bool {
	if hc == nil {
		return false
	}
	return hc.Truncated
}

func truncateUTF8Bytes(s string, maxBytes int) (string, bool) {
	if len(s) <= maxBytes {
		return s, false
	}
	if maxBytes <= 0 {
		return "", len(s) > 0
	}
	end := maxBytes
	for end > 0 && !utf8.RuneStart(s[end]) {
		end--
	}
	return strings.Clone(s[:end]), true
}

func truncateForErr(s string, maxRunes int) string {
	s = strings.ReplaceAll(strings.ReplaceAll(s, "\r", " "), "\n", " ")
	runes := []rune(s)
	if len(runes) <= maxRunes {
		return s
	}
	return string(runes[:maxRunes]) + "..."
}

// ExtractText returns the trimmed non-empty payload["text"] field from an Envelope.
func ExtractText(env Envelope) (string, error) {
	raw, ok := env.Payload["text"]
	if !ok {
		return "", errors.New("payload.text is required")
	}
	text, ok := raw.(string)
	if !ok {
		return "", errors.New("payload.text must be a string")
	}
	trimmed := strings.TrimSpace(text)
	if trimmed == "" {
		return "", errors.New("payload.text must not be empty")
	}
	return trimmed, nil
}

// ExtractInputText extracts payload["text"] and optional validated payload["context"]
// from a jarvis.input.text Envelope, matching contracts/schemas/events.schema.json strictly.
func ExtractInputText(env Envelope) (string, *HostContext, error) {
	text, err := ExtractText(env)
	if err != nil {
		return "", nil, err
	}

	rawCtx, exists := env.Payload["context"]
	if !exists {
		return text, nil, nil
	}
	if rawCtx == nil {
		return "", nil, errors.New("payload.context must be an object, not null")
	}

	rawCtxMap, ok := rawCtx.(map[string]any)
	if !ok {
		return "", nil, errors.New("payload.context must be an object")
	}

	// Enforce case-sensitive schema keys and reject explicit JSON nulls on optional keys.
	for k, v := range rawCtxMap {
		switch k {
		case "sources", "clipboard", "active_window", "ocr_text", "truncated":
		default:
			return "", nil, fmt.Errorf("unknown field %q in payload.context", truncateForErr(k, 48))
		}
		if v == nil {
			return "", nil, fmt.Errorf("payload.context.%s must not be null", k)
		}
	}

	if rawWin, hasWin := rawCtxMap["active_window"]; hasWin {
		winMap, ok := rawWin.(map[string]any)
		if !ok {
			return "", nil, errors.New("payload.context.active_window must be an object")
		}
		for k, v := range winMap {
			switch k {
			case "class", "title", "workspace":
			default:
				return "", nil, fmt.Errorf("unknown field %q in payload.context.active_window", truncateForErr(k, 48))
			}
			if v == nil {
				return "", nil, fmt.Errorf("payload.context.active_window.%s must not be null", k)
			}
		}
	}

	encoded, err := json.Marshal(rawCtxMap)
	if err != nil {
		return "", nil, fmt.Errorf("encode payload.context: %w", err)
	}

	type activeWindowDTO struct {
		Class     *string `json:"class"`
		Title     *string `json:"title"`
		Workspace *string `json:"workspace"`
	}
	type hostContextDTO struct {
		Sources      []string         `json:"sources"`
		Clipboard    *string          `json:"clipboard"`
		ActiveWindow *activeWindowDTO `json:"active_window"`
		OCRText      *string          `json:"ocr_text"`
		Truncated    *bool            `json:"truncated"`
	}

	var dto hostContextDTO
	dec := json.NewDecoder(bytes.NewReader(encoded))
	dec.DisallowUnknownFields()
	if err := dec.Decode(&dto); err != nil {
		return "", nil, fmt.Errorf("decode payload.context: %w", err)
	}
	if err := dec.Decode(&struct{}{}); err != io.EOF {
		return "", nil, errors.New("unexpected trailing data in payload.context")
	}

	if len(dto.Sources) == 0 {
		return "", nil, errors.New("payload.context.sources must be a non-empty array")
	}
	seen := make(map[string]struct{}, len(dto.Sources))
	sources := make([]string, 0, len(dto.Sources))
	for _, src := range dto.Sources {
		switch src {
		case ContextSourceClipboard, ContextSourceActiveWindow, ContextSourceOCR:
		default:
			return "", nil, fmt.Errorf("invalid payload.context.sources entry %q", truncateForErr(src, 48))
		}
		if _, dup := seen[src]; dup {
			return "", nil, fmt.Errorf("duplicate payload.context.sources entry %q", src)
		}
		seen[src] = struct{}{}
		sources = append(sources, src)
	}

	// Enforce consistency between declared sources and populated fields.
	if _, hasClip := seen[ContextSourceClipboard]; hasClip != (dto.Clipboard != nil) {
		return "", nil, errors.New("payload.context.clipboard presence must match payload.context.sources")
	}
	if _, hasWin := seen[ContextSourceActiveWindow]; hasWin != (dto.ActiveWindow != nil) {
		return "", nil, errors.New("payload.context.active_window presence must match payload.context.sources")
	}
	if _, hasOCR := seen[ContextSourceOCR]; hasOCR != (dto.OCRText != nil) {
		return "", nil, errors.New("payload.context.ocr_text presence must match payload.context.sources")
	}

	hc := &HostContext{
		Sources: sources,
	}
	if dto.Truncated != nil {
		hc.Truncated = *dto.Truncated
	}

	if dto.Clipboard != nil {
		val, trunc := truncateUTF8Bytes(*dto.Clipboard, maxServerContextFieldBytes)
		hc.Clipboard = val
		hc.Truncated = hc.Truncated || trunc
	}
	if dto.OCRText != nil {
		val, trunc := truncateUTF8Bytes(*dto.OCRText, maxServerContextFieldBytes)
		hc.OCRText = val
		hc.Truncated = hc.Truncated || trunc
	}
	if dto.ActiveWindow != nil {
		if dto.ActiveWindow.Class == nil || dto.ActiveWindow.Title == nil {
			return "", nil, errors.New("payload.context.active_window requires string class and title")
		}
		cls, cTrunc := truncateUTF8Bytes(*dto.ActiveWindow.Class, maxServerContextFieldBytes)
		title, tTrunc := truncateUTF8Bytes(*dto.ActiveWindow.Title, maxServerContextFieldBytes)
		ws := ""
		if dto.ActiveWindow.Workspace != nil {
			var wTrunc bool
			ws, wTrunc = truncateUTF8Bytes(*dto.ActiveWindow.Workspace, maxServerContextFieldBytes)
			hc.Truncated = hc.Truncated || wTrunc
		}
		hc.Truncated = hc.Truncated || cTrunc || tTrunc
		hc.ActiveWindow = &ActiveWindowContext{
			Class:     cls,
			Title:     title,
			Workspace: ws,
		}
	}

	return text, hc, nil
}

// CancelPayload represents a validated jarvis.agent.cancel payload.
type CancelPayload struct {
	TargetTraceID string
	Reason        string
}

// ExtractCancel extracts and validates target_trace_id and reason from a jarvis.agent.cancel Envelope.
func ExtractCancel(env Envelope) (CancelPayload, error) {
	rawTarget, ok := env.Payload["target_trace_id"]
	if !ok {
		return CancelPayload{}, errors.New("payload.target_trace_id is required")
	}
	target, ok := rawTarget.(string)
	if !ok {
		return CancelPayload{}, errors.New("payload.target_trace_id must be a string")
	}
	target = strings.TrimSpace(target)
	if target == "" {
		return CancelPayload{}, errors.New("payload.target_trace_id must not be empty")
	}

	rawReason, ok := env.Payload["reason"]
	if !ok {
		return CancelPayload{}, errors.New("payload.reason is required")
	}
	reason, ok := rawReason.(string)
	if !ok {
		return CancelPayload{}, errors.New("payload.reason must be a string")
	}
	reason = strings.TrimSpace(reason)
	switch reason {
	case "barge_in", "user_stop", "new_input":
		return CancelPayload{
			TargetTraceID: target,
			Reason:        reason,
		}, nil
	default:
		return CancelPayload{}, fmt.Errorf("invalid payload.reason %q: must be barge_in, user_stop, or new_input", reason)
	}
}

// NewEnvelope builds a valid Envelope with a UTC RFC3339Nano timestamp.
func NewEnvelope(traceID, source string, priority Priority, payload map[string]any) Envelope {
	if payload == nil {
		payload = map[string]any{}
	}
	return Envelope{
		TraceID:   traceID,
		Timestamp: time.Now().UTC().Format(time.RFC3339Nano),
		Source:    source,
		Priority:  priority,
		Payload:   payload,
	}
}

// UsagePayload reports token consumption for FinOps telemetry inside jarvis.agent.response.
type UsagePayload struct {
	PromptTokens     int `json:"prompt_tokens"`
	CompletionTokens int `json:"completion_tokens"`
	TotalTokens      int `json:"total_tokens"`
}

// NewResponseChunk constructs an incremental jarvis.agent.response Envelope for sentence streaming.
func NewResponseChunk(traceID, text, model string, seq, iterations int) Envelope {
	payload := map[string]any{
		"text":       text,
		"seq":        seq,
		"is_final":   false,
		"model":      model,
		"iterations": iterations,
	}
	return NewEnvelope(traceID, "core-go/agent", PriorityNormal, payload)
}

// NewResponseFinal constructs the final jarvis.agent.response Envelope preserving the original trace_id.
func NewResponseFinal(traceID, text, model string, seq, iterations int, usage *UsagePayload, errMsg string) Envelope {
	payload := map[string]any{
		"text":       text,
		"seq":        seq,
		"is_final":   true,
		"model":      model,
		"iterations": iterations,
	}
	if usage != nil {
		payload["usage"] = map[string]any{
			"prompt_tokens":     usage.PromptTokens,
			"completion_tokens": usage.CompletionTokens,
			"total_tokens":      usage.TotalTokens,
		}
	}
	if errMsg != "" {
		payload["error"] = errMsg
	}
	return NewEnvelope(traceID, "core-go/agent", PriorityNormal, payload)
}

// NewResponse constructs a final jarvis.agent.response Envelope preserving the original trace_id.
func NewResponse(traceID, text, model string, iterations int, errMsg string) Envelope {
	return NewResponseFinal(traceID, text, model, 0, iterations, nil, errMsg)
}

// NewSysState constructs a standardized heartbeat/state Envelope for jarvis.sys.state.<svc>.
func NewSysState(service, source, status string, uptimeSec int64, meta map[string]any) Envelope {
	if uptimeSec < 0 {
		uptimeSec = 0
	}
	payload := map[string]any{
		"status":     status,
		"service":    service,
		"uptime_sec": uptimeSec,
	}
	for k, v := range meta {
		payload[k] = v
	}
	return NewEnvelope(service+"-heartbeat", source, PriorityLow, payload)
}

// ConfirmRequestPayload defines the payload published on jarvis.agent.confirm.
type ConfirmRequestPayload struct {
	ConfirmID  string
	Tool       string
	Access     string
	Arguments  any
	TimeoutSec int
	Summary    string
}

// NewConfirmRequest constructs a jarvis.agent.confirm Envelope preserving traceID.
func NewConfirmRequest(traceID string, p ConfirmRequestPayload) Envelope {
	timeoutSec := p.TimeoutSec
	if timeoutSec <= 0 {
		timeoutSec = 30
	}
	args := p.Arguments
	if args == nil {
		args = map[string]any{}
	}
	return NewEnvelope(traceID, "core-go/guard", PriorityHigh, map[string]any{
		"confirm_id":  p.ConfirmID,
		"tool":        p.Tool,
		"access":      p.Access,
		"arguments":   args,
		"timeout_sec": timeoutSec,
		"summary":     p.Summary,
	})
}

// ConfirmReply represents a decoded jarvis.agent.confirm.reply message.
type ConfirmReply struct {
	TraceID   string
	ConfirmID string
	Decision  string
	Reason    string
}

// ParseConfirmReply decodes and validates a jarvis.agent.confirm.reply NATS message.
func ParseConfirmReply(data []byte) (ConfirmReply, error) {
	env, err := DecodeAndValidate(data)
	if err != nil {
		return ConfirmReply{}, err
	}
	confirmID, _ := env.Payload["confirm_id"].(string)
	confirmID = strings.TrimSpace(confirmID)
	if confirmID == "" {
		return ConfirmReply{}, errors.New("confirm_id is required")
	}
	decision, _ := env.Payload["decision"].(string)
	decision = strings.ToLower(strings.TrimSpace(decision))
	if decision != "approve" && decision != "deny" {
		return ConfirmReply{}, fmt.Errorf("invalid decision %q: must be approve or deny", decision)
	}
	reason, _ := env.Payload["reason"].(string)
	return ConfirmReply{
		TraceID:   env.TraceID,
		ConfirmID: confirmID,
		Decision:  decision,
		Reason:    strings.TrimSpace(reason),
	}, nil
}

func isValidTimestamp(ts string) bool {
	if strings.TrimSpace(ts) == "" {
		return false
	}
	if _, err := time.Parse(time.RFC3339Nano, ts); err == nil {
		return true
	}
	_, err := time.Parse(time.RFC3339, ts)
	return err == nil
}

func isValidPriority(p Priority) bool {
	switch p {
	case PriorityLow, PriorityNormal, PriorityHigh:
		return true
	default:
		return false
	}
}

func isValidProactivePriority(p string) bool {
	switch p {
	case "low", "normal", "high", "urgent":
		return true
	default:
		return false
	}
}

func isBidiOrControl(r rune) bool {
	if unicode.IsControl(r) {
		return true
	}
	switch {
	case r == 0x061C || r == 0x200E || r == 0x200F:
		return true
	case r >= 0x200B && r <= 0x200D:
		return true
	case r == 0xFEFF || r == 0x2028 || r == 0x2029:
		return true
	case r >= 0x202A && r <= 0x202E:
		return true
	case r >= 0x2066 && r <= 0x2069:
		return true
	default:
		return false
	}
}

func sanitizeMultilineField(s string, maxBytes int) string {
	normalized := strings.ReplaceAll(strings.ReplaceAll(s, "\r\n", "\n"), "\r", "\n")
	var b strings.Builder
	b.Grow(len(normalized))
	for _, r := range normalized {
		if r == '\n' || r == '\t' {
			b.WriteRune(r)
			continue
		}
		if isBidiOrControl(r) {
			continue
		}
		b.WriteRune(r)
	}
	capped, _ := truncateUTF8Bytes(b.String(), maxBytes)
	return capped
}

func sanitizeSingleLineField(s string, maxBytes int) string {
	var b strings.Builder
	b.Grow(len(s))
	for _, r := range s {
		if r == '\n' || r == '\r' || r == '\t' {
			b.WriteByte(' ')
			continue
		}
		if isBidiOrControl(r) {
			continue
		}
		b.WriteRune(r)
	}
	trimmed := strings.TrimSpace(b.String())
	capped, _ := truncateUTF8Bytes(trimmed, maxBytes)
	return strings.TrimSpace(capped)
}

// ProactiveEvent represents a validated jarvis.events.in.<app> notification.
type ProactiveEvent struct {
	TraceID   string
	Timestamp string
	App       string
	EventType string
	Title     string
	Body      string
	Sender    string
	Priority  string
	Metadata  map[string]any
}

// ExtractProactiveEvent validates a jarvis.events.in.<app> Envelope matching events.schema.json.
func ExtractProactiveEvent(subject string, env Envelope) (ProactiveEvent, error) {
	if !strings.HasPrefix(subject, SubjectEventsInPrefix) {
		return ProactiveEvent{}, fmt.Errorf("invalid proactive event subject %q", truncateForErr(subject, 64))
	}
	suffix := strings.TrimPrefix(subject, SubjectEventsInPrefix)
	if suffix == "" || strings.ContainsAny(suffix, " \t\r\n") {
		return ProactiveEvent{}, fmt.Errorf("invalid proactive event subject %q", truncateForErr(subject, 64))
	}
	tokens := strings.Split(suffix, ".")
	for _, tok := range tokens {
		if tok == "" {
			return ProactiveEvent{}, fmt.Errorf("invalid proactive event subject %q", truncateForErr(subject, 64))
		}
	}
	subjectApp := tokens[0]

	reqString := func(key string, allowEmpty bool, singleLine bool, maxBytes int) (string, error) {
		raw, ok := env.Payload[key]
		if !ok {
			return "", fmt.Errorf("payload.%s is required", key)
		}
		val, ok := raw.(string)
		if !ok {
			return "", fmt.Errorf("payload.%s must be a string", key)
		}
		if singleLine {
			val = sanitizeSingleLineField(val, maxBytes)
		} else {
			val = sanitizeMultilineField(val, maxBytes)
		}
		if !allowEmpty && strings.TrimSpace(val) == "" {
			return "", fmt.Errorf("payload.%s must not be empty", key)
		}
		return val, nil
	}

	app, err := reqString("app", false, true, maxEventAppBytes)
	if err != nil {
		return ProactiveEvent{}, err
	}
	if app != subjectApp {
		return ProactiveEvent{}, fmt.Errorf("payload.app %q does not match subject app %q", truncateForErr(app, 32), truncateForErr(subjectApp, 32))
	}
	eventType, err := reqString("event_type", false, true, maxEventTypeBytes)
	if err != nil {
		return ProactiveEvent{}, err
	}
	title, err := reqString("title", false, true, maxEventTitleBytes)
	if err != nil {
		return ProactiveEvent{}, err
	}
	body, err := reqString("body", true, false, maxEventBodyBytes)
	if err != nil {
		return ProactiveEvent{}, err
	}
	priority, err := reqString("priority", false, false, 16)
	if err != nil {
		return ProactiveEvent{}, err
	}
	if !isValidProactivePriority(priority) {
		return ProactiveEvent{}, fmt.Errorf("invalid payload.priority %q: must be low, normal, high, or urgent", truncateForErr(priority, 24))
	}

	sender := ""
	if rawSender, exists := env.Payload["sender"]; exists {
		if rawSender == nil {
			return ProactiveEvent{}, errors.New("payload.sender must not be null")
		}
		s, ok := rawSender.(string)
		if !ok {
			return ProactiveEvent{}, errors.New("payload.sender must be a string")
		}
		sender = sanitizeSingleLineField(s, maxEventSenderBytes)
	}

	var meta map[string]any
	if rawMeta, exists := env.Payload["metadata"]; exists {
		if rawMeta == nil {
			return ProactiveEvent{}, errors.New("payload.metadata must not be null")
		}
		m, ok := rawMeta.(map[string]any)
		if !ok {
			return ProactiveEvent{}, errors.New("payload.metadata must be an object")
		}
		meta = m
	}

	return ProactiveEvent{
		TraceID:   env.TraceID,
		Timestamp: env.Timestamp,
		App:       app,
		EventType: eventType,
		Title:     title,
		Body:      body,
		Sender:    sender,
		Priority:  priority,
		Metadata:  meta,
	}, nil
}

// FocusCommand represents a validated jarvis.sys.focus payload.
type FocusCommand struct {
	Action      string
	HasEnabled  bool
	Enabled     bool
	Mode        string
	Reason      string
	DurationMin int
}

// ExtractFocusCommand validates a jarvis.sys.focus Envelope matching events.schema.json.
func ExtractFocusCommand(env Envelope) (FocusCommand, error) {
	rawAction, ok := env.Payload["action"]
	if !ok {
		return FocusCommand{}, errors.New("payload.action is required")
	}
	action, ok := rawAction.(string)
	if !ok {
		return FocusCommand{}, errors.New("payload.action must be a string")
	}
	switch action {
	case FocusActionSet, FocusActionToggle, FocusActionDigest:
	default:
		return FocusCommand{}, fmt.Errorf("invalid payload.action %q: must be set, toggle, or digest", truncateForErr(action, 24))
	}

	rawMode, ok := env.Payload["mode"]
	if !ok {
		return FocusCommand{}, errors.New("payload.mode is required")
	}
	mode, ok := rawMode.(string)
	if !ok {
		return FocusCommand{}, errors.New("payload.mode must be a string")
	}
	switch mode {
	case FocusModeManual, FocusModeAuto:
	default:
		return FocusCommand{}, fmt.Errorf("invalid payload.mode %q: must be manual or auto", truncateForErr(mode, 24))
	}

	cmd := FocusCommand{
		Action: action,
		Mode:   mode,
	}

	if rawEnabled, exists := env.Payload["enabled"]; exists {
		if rawEnabled == nil {
			return FocusCommand{}, errors.New("payload.enabled must not be null")
		}
		enabled, ok := rawEnabled.(bool)
		if !ok {
			return FocusCommand{}, errors.New("payload.enabled must be a boolean")
		}
		cmd.HasEnabled = true
		cmd.Enabled = enabled
	}
	if cmd.Action == FocusActionSet && !cmd.HasEnabled {
		return FocusCommand{}, errors.New("payload.enabled is required when payload.action is set")
	}

	if rawReason, exists := env.Payload["reason"]; exists {
		if rawReason == nil {
			return FocusCommand{}, errors.New("payload.reason must not be null")
		}
		reason, ok := rawReason.(string)
		if !ok {
			return FocusCommand{}, errors.New("payload.reason must be a string")
		}
		cmd.Reason = sanitizeSingleLineField(reason, maxFocusReasonBytes)
	}

	if rawDur, exists := env.Payload["duration_min"]; exists {
		if rawDur == nil {
			return FocusCommand{}, errors.New("payload.duration_min must not be null")
		}
		durFloat, ok := rawDur.(float64)
		if !ok || math.IsNaN(durFloat) || math.IsInf(durFloat, 0) || math.Trunc(durFloat) != durFloat {
			return FocusCommand{}, errors.New("payload.duration_min must be an integer")
		}
		if durFloat < 0 || durFloat > float64(maxFocusDurationMin) {
			return FocusCommand{}, fmt.Errorf("payload.duration_min must be between 0 and %d", maxFocusDurationMin)
		}
		cmd.DurationMin = int(durFloat)
	}

	return cmd, nil
}

// DigestItem represents a compact event summary entry inside jarvis.agent.digest.
type DigestItem struct {
	App       string `json:"app"`
	Title     string `json:"title"`
	Priority  string `json:"priority"`
	Timestamp string `json:"timestamp"`
}

// DigestPayload represents the payload emitted on jarvis.agent.digest.
type DigestPayload struct {
	Kind    string
	Count   int
	Summary string
	Items   []DigestItem
	Model   string
}

// NewAgentDigest builds a schema-compliant jarvis.agent.digest Envelope.
func NewAgentDigest(traceID string, p DigestPayload) Envelope {
	priority := PriorityNormal
	if p.Kind == DigestKindUrgent {
		priority = PriorityHigh
	}
	items := make([]DigestItem, len(p.Items))
	copy(items, p.Items)
	summary := strings.TrimSpace(p.Summary)
	if summary == "" {
		summary = "Nenhuma notificação pendente no momento."
	}
	model := strings.TrimSpace(p.Model)
	if model == "" {
		model = "deterministic-fallback"
	}
	return NewEnvelope(traceID, "core-go/focus", priority, map[string]any{
		"kind":    p.Kind,
		"count":   p.Count,
		"summary": summary,
		"items":   items,
		"model":   model,
	})
}
