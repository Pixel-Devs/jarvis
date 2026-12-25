package agent

import (
	"context"
	"encoding/json"
	"fmt"
	"log/slog"
	"strings"
	"sync"
	"time"

	"github.com/google/uuid"
	"github.com/nats-io/nats.go"

	"jarvis/services/core-go/internal/events"
)

// ConfirmRequest describes an action pending human approval via jarvis.agent.confirm.
type ConfirmRequest struct {
	TraceID  string
	Tool     string
	Access   ToolAccess
	ArgsJSON string
	Summary  string
}

// ConfirmDecision holds the outcome of an Approval Gate request.
type ConfirmDecision struct {
	ConfirmID string
	Approved  bool
	Decision  string // "approve", "deny", "timeout", "error"
	Reason    string
}

// Confirmer requests explicit human confirmation before executing write/destructive tools.
type Confirmer interface {
	RequestApproval(ctx context.Context, req ConfirmRequest) (ConfirmDecision, error)
}

type pendingConfirm struct {
	traceID string
	ch      chan events.ConfirmReply
}

type publisher interface {
	Publish(subj string, data []byte) error
}

// NATSConfirmer implements Confirmer over NATS jarvis.agent.confirm / jarvis.agent.confirm.reply.
type NATSConfirmer struct {
	pub     publisher
	sub     *nats.Subscription
	timeout time.Duration
	logger  *slog.Logger

	mu      sync.Mutex
	waiters map[string]pendingConfirm
}

// NewNATSConfirmer subscribes to jarvis.agent.confirm.reply and manages approval requests.
func NewNATSConfirmer(nc *nats.Conn, timeout time.Duration, logger *slog.Logger) (*NATSConfirmer, error) {
	if timeout <= 0 {
		timeout = 30 * time.Second
	}
	if logger == nil {
		logger = slog.Default()
	}

	c := &NATSConfirmer{
		pub:     nc,
		timeout: timeout,
		logger:  logger,
		waiters: make(map[string]pendingConfirm),
	}

	sub, err := nc.Subscribe(events.SubjectAgentConfirmReply, func(msg *nats.Msg) {
		c.HandleReplyMessage(msg.Data)
	})
	if err != nil {
		return nil, fmt.Errorf("subscribe %s: %w", events.SubjectAgentConfirmReply, err)
	}
	c.sub = sub
	return c, nil
}

// Close unsubscribes from jarvis.agent.confirm.reply.
func (c *NATSConfirmer) Close() error {
	if c.sub == nil {
		return nil
	}
	return c.sub.Unsubscribe()
}

// HandleReplyMessage parses a reply envelope and routes it to the matching pending confirmation.
func (c *NATSConfirmer) HandleReplyMessage(data []byte) {
	reply, err := events.ParseConfirmReply(data)
	if err != nil {
		c.logger.Warn("ignored invalid confirm reply", "error", err)
		return
	}

	c.mu.Lock()
	waiter, ok := c.waiters[reply.ConfirmID]
	if ok && waiter.traceID != reply.TraceID {
		c.mu.Unlock()
		c.logger.Warn("confirm reply trace_id mismatch",
			"confirm_id", reply.ConfirmID,
			"expected_trace_id", waiter.traceID,
			"got_trace_id", reply.TraceID,
		)
		return
	}
	if ok {
		delete(c.waiters, reply.ConfirmID)
	}
	c.mu.Unlock()

	if ok {
		select {
		case waiter.ch <- reply:
		default:
		}
	}
}

// RequestApproval publishes a confirmation request on jarvis.agent.confirm and blocks
// until approved, denied, or timed out (fail-closed).
func (c *NATSConfirmer) RequestApproval(ctx context.Context, req ConfirmRequest) (ConfirmDecision, error) {
	if err := ctx.Err(); err != nil {
		return ConfirmDecision{
			Approved: false,
			Decision: "error",
			Reason:   err.Error(),
		}, err
	}

	confirmUUID, err := uuid.NewV7()
	if err != nil {
		confirmUUID = uuid.New()
	}
	confirmID := confirmUUID.String()

	summary := strings.TrimSpace(req.Summary)
	if summary == "" {
		summary = fmt.Sprintf("Execute %s (%s)", req.Tool, req.Access)
	}

	var argsVal any = map[string]any{}
	if trimmed := strings.TrimSpace(req.ArgsJSON); trimmed != "" {
		var parsed any
		if json.Unmarshal([]byte(trimmed), &parsed) == nil {
			argsVal = parsed
		} else {
			argsVal = trimmed
		}
	}

	timeoutSec := int(c.timeout.Seconds())
	if timeoutSec <= 0 {
		timeoutSec = 30
	}

	env := events.NewConfirmRequest(req.TraceID, events.ConfirmRequestPayload{
		ConfirmID:  confirmID,
		Tool:       req.Tool,
		Access:     string(req.Access),
		Arguments:  argsVal,
		TimeoutSec: timeoutSec,
		Summary:    summary,
	})
	payload, err := json.Marshal(env)
	if err != nil {
		return ConfirmDecision{ConfirmID: confirmID, Decision: "error", Reason: err.Error()}, err
	}

	replyCh := make(chan events.ConfirmReply, 1)
	c.mu.Lock()
	c.waiters[confirmID] = pendingConfirm{traceID: req.TraceID, ch: replyCh}
	c.mu.Unlock()

	cleanup := func() {
		c.mu.Lock()
		delete(c.waiters, confirmID)
		c.mu.Unlock()
	}

	if err := c.pub.Publish(events.SubjectAgentConfirm, payload); err != nil {
		cleanup()
		return ConfirmDecision{
			ConfirmID: confirmID,
			Approved:  false,
			Decision:  "error",
			Reason:    fmt.Sprintf("failed to publish confirmation request: %v", err),
		}, err
	}

	c.logger.Info("awaiting approval gate",
		"trace_id", req.TraceID,
		"confirm_id", confirmID,
		"tool", req.Tool,
		"access", req.Access,
		"timeout_sec", timeoutSec,
	)

	timer := time.NewTimer(c.timeout)
	defer timer.Stop()

	select {
	case reply := <-replyCh:
		if err := ctx.Err(); err != nil {
			return ConfirmDecision{
				ConfirmID: confirmID,
				Approved:  false,
				Decision:  "error",
				Reason:    err.Error(),
			}, err
		}
		if reply.Decision == "approve" {
			return ConfirmDecision{
				ConfirmID: confirmID,
				Approved:  true,
				Decision:  "approve",
				Reason:    reply.Reason,
			}, nil
		}
		reason := reply.Reason
		if reason == "" {
			reason = "denied by user"
		}
		return ConfirmDecision{
			ConfirmID: confirmID,
			Approved:  false,
			Decision:  "deny",
			Reason:    reason,
		}, fmt.Errorf("%w: %s", ErrConfirmationDenied, reason)

	case <-timer.C:
		cleanup()
		return ConfirmDecision{
			ConfirmID: confirmID,
			Approved:  false,
			Decision:  "timeout",
			Reason:    fmt.Sprintf("no confirmation received within %s", c.timeout),
		}, fmt.Errorf("%w (%s)", ErrConfirmationTimeout, c.timeout)

	case <-ctx.Done():
		cleanup()
		return ConfirmDecision{
			ConfirmID: confirmID,
			Approved:  false,
			Decision:  "error",
			Reason:    ctx.Err().Error(),
		}, ctx.Err()
	}
}
