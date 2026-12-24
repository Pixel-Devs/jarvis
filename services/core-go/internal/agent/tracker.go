package agent

import (
	"context"
	"sync"
)

type trackedTrace struct {
	gen    uint64
	cancel context.CancelFunc
}

// TraceTracker maintains active in-flight trace_id cancellation functions.
type TraceTracker struct {
	mu     sync.Mutex
	nextID uint64
	active map[string]trackedTrace
}

// NewTraceTracker creates a new thread-safe TraceTracker.
func NewTraceTracker() *TraceTracker {
	return &TraceTracker{
		active: make(map[string]trackedTrace),
	}
}

// Register binds a CancelFunc to traceID and returns an idempotent unregister closure.
// If traceID is already active, the previous in-flight context is cancelled first.
func (t *TraceTracker) Register(traceID string, cancel context.CancelFunc) func() {
	if t == nil || traceID == "" || cancel == nil {
		return func() {}
	}

	var prevCancel context.CancelFunc
	t.mu.Lock()
	t.nextID++
	gen := t.nextID
	if prev, exists := t.active[traceID]; exists {
		prevCancel = prev.cancel
	}
	t.active[traceID] = trackedTrace{gen: gen, cancel: cancel}
	t.mu.Unlock()

	if prevCancel != nil {
		prevCancel()
	}

	return func() {
		t.mu.Lock()
		if cur, ok := t.active[traceID]; ok && cur.gen == gen {
			delete(t.active, traceID)
		}
		t.mu.Unlock()
	}
}

// Cancel looks up targetTraceID, removes it from active tracking, and invokes its CancelFunc.
func (t *TraceTracker) Cancel(targetTraceID string) bool {
	if t == nil || targetTraceID == "" {
		return false
	}

	t.mu.Lock()
	entry, ok := t.active[targetTraceID]
	if ok {
		delete(t.active, targetTraceID)
	}
	t.mu.Unlock()

	if !ok {
		return false
	}
	entry.cancel()
	return true
}

// ActiveCount returns the number of currently registered in-flight traces.
func (t *TraceTracker) ActiveCount() int {
	if t == nil {
		return 0
	}
	t.mu.Lock()
	defer t.mu.Unlock()
	return len(t.active)
}
