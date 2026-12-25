package agent

import (
	"context"
	"strings"
	"sync"
)

const defaultMaxCancelledTombstones = 64

type trackedTrace struct {
	gen    uint64
	cancel context.CancelFunc
}

// TraceTracker maintains active in-flight trace_id cancellation functions
// along with a bounded FIFO tombstone set so early cancellations arriving
// before Register are never lost.
type TraceTracker struct {
	mu           sync.Mutex
	nextID       uint64
	active       map[string]trackedTrace
	maxCancelled int
	cancelled    map[string]struct{}
	cancelOrder  []string
}

// NewTraceTracker creates a new thread-safe TraceTracker.
func NewTraceTracker() *TraceTracker {
	return &TraceTracker{
		active:       make(map[string]trackedTrace),
		maxCancelled: defaultMaxCancelledTombstones,
		cancelled:    make(map[string]struct{}),
	}
}

// Register binds a CancelFunc to traceID and returns an idempotent unregister closure.
// If traceID was already canceled early (tombstoned), cancel is invoked immediately.
// If traceID is already active, the previous in-flight context is cancelled first.
func (t *TraceTracker) Register(traceID string, cancel context.CancelFunc) func() {
	traceID = strings.TrimSpace(traceID)
	if t == nil || traceID == "" || cancel == nil {
		return func() {}
	}

	var prevCancel context.CancelFunc
	var preCancelled bool

	t.mu.Lock()
	if _, ok := t.cancelled[traceID]; ok {
		delete(t.cancelled, traceID)
		t.removeFromCancelOrderLocked(traceID)
		preCancelled = true
	} else {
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
	t.mu.Unlock()

	if preCancelled {
		cancel()
	}
	return func() {}
}

// Cancel looks up targetTraceID, removes it from active tracking, and invokes its CancelFunc.
// If targetTraceID is not currently registered, a bounded tombstone is recorded so a racing
// Register for the same traceID cancels immediately.
func (t *TraceTracker) Cancel(targetTraceID string) bool {
	targetTraceID = strings.TrimSpace(targetTraceID)
	if t == nil || targetTraceID == "" {
		return false
	}

	t.mu.Lock()
	entry, ok := t.active[targetTraceID]
	if ok {
		delete(t.active, targetTraceID)
		t.mu.Unlock()
		entry.cancel()
		return true
	}

	if _, exists := t.cancelled[targetTraceID]; !exists {
		t.cancelled[targetTraceID] = struct{}{}
		t.cancelOrder = append(t.cancelOrder, targetTraceID)
		limit := t.maxCancelled
		if limit <= 0 {
			limit = defaultMaxCancelledTombstones
		}
		for len(t.cancelOrder) > limit {
			oldest := t.cancelOrder[0]
			t.cancelOrder[0] = ""
			t.cancelOrder = t.cancelOrder[1:]
			delete(t.cancelled, oldest)
		}
	}
	t.mu.Unlock()
	return false
}

func (t *TraceTracker) removeFromCancelOrderLocked(traceID string) {
	for i, id := range t.cancelOrder {
		if id == traceID {
			copy(t.cancelOrder[i:], t.cancelOrder[i+1:])
			t.cancelOrder[len(t.cancelOrder)-1] = ""
			t.cancelOrder = t.cancelOrder[:len(t.cancelOrder)-1]
			return
		}
	}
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
