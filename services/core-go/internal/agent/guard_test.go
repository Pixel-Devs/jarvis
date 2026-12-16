package agent

import (
	"errors"
	"testing"
)

func TestGuard_AuthorizeTool_ReadOnlyMode(t *testing.T) {
	g := NewGuard("read_only", 6)

	if err := g.AuthorizeTool("read_file", ToolReadOnly); err != nil {
		t.Fatalf("expected read_only tool to be allowed, got %v", err)
	}
	if err := g.AuthorizeTool("write_file", ToolWrite); !errors.Is(err, ErrReadOnlyMode) {
		t.Fatalf("expected ErrReadOnlyMode for write tool, got %v", err)
	}
	if err := g.AuthorizeTool("delete_file", ToolDestructive); !errors.Is(err, ErrReadOnlyMode) {
		t.Fatalf("expected ErrReadOnlyMode for destructive tool, got %v", err)
	}
}

func TestGuard_AuthorizeTool_ReadWriteMode(t *testing.T) {
	g := NewGuard("read_write", 6)

	if err := g.AuthorizeTool("read_note", ToolReadOnly); err != nil {
		t.Fatalf("expected read_only tool to be allowed in read_write mode, got %v", err)
	}
	if err := g.AuthorizeTool("write_file", ToolWrite); !errors.Is(err, ErrConfirmationRequired) {
		t.Fatalf("expected ErrConfirmationRequired for write tool without confirmer, got %v", err)
	}
	if err := g.AuthorizeTool("delete_file", ToolDestructive); !errors.Is(err, ErrConfirmationRequired) {
		t.Fatalf("expected ErrConfirmationRequired for destructive tool, got %v", err)
	}

	needsConfirm, err := g.RequiresConfirmation("create_note", ToolWrite)
	if err != nil || !needsConfirm {
		t.Fatalf("expected RequiresConfirmation=true for write tool in read_write mode, got (%v, %v)", needsConfirm, err)
	}
}

func TestTraceBreaker_TripsAfterMax(t *testing.T) {
	g := NewGuard("read_only", 6)
	tb := g.NewTraceBreaker("trace-123")

	for i := 1; i <= 6; i++ {
		n, err := tb.Next()
		if err != nil {
			t.Fatalf("iteration %d should not trip breaker: %v", i, err)
		}
		if n != i {
			t.Fatalf("expected count %d, got %d", i, n)
		}
	}

	if _, err := tb.Next(); !errors.Is(err, ErrCircuitBreakerOpen) {
		t.Fatalf("expected ErrCircuitBreakerOpen on 7th iteration, got %v", err)
	}
}
