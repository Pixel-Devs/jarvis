package agent

import (
	"errors"
	"fmt"
)

// ToolAccess classifies the side-effect level of an MCP tool.
type ToolAccess string

const (
	ToolReadOnly    ToolAccess = "read_only"
	ToolWrite       ToolAccess = "write"
	ToolDestructive ToolAccess = "destructive"
)

var (
	ErrReadOnlyMode         = errors.New("tool blocked: JARVIS_MODE=read_only forbids non-read-only tools")
	ErrConfirmationRequired = errors.New("tool blocked: action requires explicit confirmation via jarvis.agent.confirm")
	ErrConfirmationDenied   = errors.New("tool blocked: confirmation denied by user")
	ErrConfirmationTimeout  = errors.New("tool blocked: confirmation timed out")
	ErrCircuitBreakerOpen   = errors.New("circuit breaker tripped: MAX_TOOL_ITERATIONS exceeded for trace_id")
)

// Guard enforces read-only mode, approval gates, and per-trace circuit breaking.
type Guard struct {
	mode              string
	maxToolIterations int
}

// NewGuard constructs a Guard with the configured mode and max tool iterations.
func NewGuard(mode string, maxToolIterations int) *Guard {
	return &Guard{
		mode:              mode,
		maxToolIterations: maxToolIterations,
	}
}

// RequiresConfirmation determines whether a tool is allowed to execute directly,
// requires explicit human approval via jarvis.agent.confirm, or is strictly forbidden.
func (g *Guard) RequiresConfirmation(toolName string, access ToolAccess) (bool, error) {
	if g.mode == "read_only" && access != ToolReadOnly {
		return false, fmt.Errorf("%w (%s)", ErrReadOnlyMode, toolName)
	}
	if access == ToolReadOnly {
		return false, nil
	}
	return true, nil
}

// AuthorizeTool verifies whether a tool with the given access level can run directly without an Approval Gate.
func (g *Guard) AuthorizeTool(toolName string, access ToolAccess) error {
	needsConfirm, err := g.RequiresConfirmation(toolName, access)
	if err != nil {
		return err
	}
	if needsConfirm {
		return fmt.Errorf("%w (%s)", ErrConfirmationRequired, toolName)
	}
	return nil
}

// TraceBreaker tracks tool-calling iterations for a single trace_id.
type TraceBreaker struct {
	traceID string
	max     int
	count   int
}

// NewTraceBreaker creates a per-trace iteration limiter.
func (g *Guard) NewTraceBreaker(traceID string) *TraceBreaker {
	return &TraceBreaker{
		traceID: traceID,
		max:     g.maxToolIterations,
	}
}

// Next advances the iteration count and trips the breaker if it exceeds max.
func (tb *TraceBreaker) Next() (int, error) {
	tb.count++
	if tb.count > tb.max {
		return tb.count, fmt.Errorf("%w (trace_id=%s, max=%d)", ErrCircuitBreakerOpen, tb.traceID, tb.max)
	}
	return tb.count, nil
}

// Count returns the number of tool-calling iterations consumed so far.
func (tb *TraceBreaker) Count() int {
	return tb.count
}
