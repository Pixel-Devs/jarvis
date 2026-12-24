package agent

import (
	"context"
	"encoding/json"
	"testing"

	"jarvis/services/core-go/internal/events"
)

func TestTraceTracker_CancelTargetsOnlyRequestedTrace(t *testing.T) {
	tracker := NewTraceTracker()

	ctx1, cancel1 := context.WithCancel(context.Background())
	defer cancel1()
	unreg1 := tracker.Register("trace-1", cancel1)
	defer unreg1()

	ctx2, cancel2 := context.WithCancel(context.Background())
	defer cancel2()
	unreg2 := tracker.Register("trace-2", cancel2)
	defer unreg2()

	if tracker.ActiveCount() != 2 {
		t.Fatalf("expected 2 active traces, got %d", tracker.ActiveCount())
	}

	cancelMsg := events.NewEnvelope("cancel-evt-1", "edge-rust/tui", events.PriorityHigh, map[string]any{
		"target_trace_id": "trace-1",
		"reason":          "barge_in",
	})
	raw, err := json.Marshal(cancelMsg)
	if err != nil {
		t.Fatalf("marshal cancel event: %v", err)
	}
	decoded, err := events.DecodeAndValidate(raw)
	if err != nil {
		t.Fatalf("decode cancel event: %v", err)
	}
	cancelReq, err := events.ExtractCancel(decoded)
	if err != nil {
		t.Fatalf("extract cancel event: %v", err)
	}

	if !tracker.Cancel(cancelReq.TargetTraceID) {
		t.Fatal("expected tracker.Cancel(trace-1) to return true")
	}

	if ctx1.Err() != context.Canceled {
		t.Fatalf("expected trace-1 context to be canceled, got %v", ctx1.Err())
	}
	if ctx2.Err() != nil {
		t.Fatalf("expected trace-2 context to remain active, got %v", ctx2.Err())
	}
	if tracker.ActiveCount() != 1 {
		t.Fatalf("expected 1 active trace remaining, got %d", tracker.ActiveCount())
	}
	if tracker.Cancel("trace-1") {
		t.Fatal("expected second cancel for trace-1 to return false")
	}
	if tracker.Cancel("unknown-trace") {
		t.Fatal("expected cancel for unknown trace to return false")
	}

	unreg2()
	if tracker.ActiveCount() != 0 {
		t.Fatalf("expected 0 active traces after unregister, got %d", tracker.ActiveCount())
	}
}
