package events

import (
	"bytes"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"strings"
	"time"
)

const (
	SubjectInputText         = "jarvis.input.text"
	SubjectAgentResponse     = "jarvis.agent.response"
	SubjectAgentConfirm      = "jarvis.agent.confirm"
	SubjectAgentConfirmReply = "jarvis.agent.confirm.reply"
	SubjectAudioWake         = "jarvis.audio.wake"
	SubjectAgentCancel       = "jarvis.agent.cancel"
	SubjectSysStateCore      = "jarvis.sys.state.core-go"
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
