package agent

import (
	"context"
	"encoding/json"
	"errors"
	"log/slog"
	"testing"
	"time"

	"jarvis/services/core-go/internal/events"
)

type stubPublisher struct {
	onPublish func(subj string, data []byte) error
}

func (s *stubPublisher) Publish(subj string, data []byte) error {
	if s.onPublish != nil {
		return s.onPublish(subj, data)
	}
	return nil
}

func TestNATSConfirmer_ApproveDenyAndTimeout(t *testing.T) {
	t.Run("approve", func(t *testing.T) {
		var c *NATSConfirmer
		pub := &stubPublisher{
			onPublish: func(subj string, data []byte) error {
				if subj != events.SubjectAgentConfirm {
					t.Fatalf("unexpected subject: %s", subj)
				}
				env, err := events.DecodeAndValidate(data)
				if err != nil {
					t.Fatalf("invalid confirm envelope: %v", err)
				}
				cid, _ := env.Payload["confirm_id"].(string)
				go func() {
					reply := events.NewEnvelope(env.TraceID, "edge-rust/tui", events.PriorityHigh, map[string]any{
						"confirm_id": cid,
						"decision":   "approve",
						"reason":     "ok",
					})
					b, _ := json.Marshal(reply)
					c.HandleReplyMessage(b)
				}()
				return nil
			},
		}
		c = &NATSConfirmer{
			pub:     pub,
			timeout: 2 * time.Second,
			logger:  slog.Default(),
			waiters: make(map[string]pendingConfirm),
		}

		dec, err := c.RequestApproval(context.Background(), ConfirmRequest{
			TraceID:  "trace-approve",
			Tool:     "create_note",
			Access:   ToolWrite,
			ArgsJSON: `{"path":"a.md"}`,
		})
		if err != nil || !dec.Approved || dec.Decision != "approve" {
			t.Fatalf("expected approval, got dec=%+v err=%v", dec, err)
		}
	})

	t.Run("deny", func(t *testing.T) {
		var c *NATSConfirmer
		pub := &stubPublisher{
			onPublish: func(_ string, data []byte) error {
				env, _ := events.DecodeAndValidate(data)
				cid, _ := env.Payload["confirm_id"].(string)
				go func() {
					// First send mismatched trace_id (must be ignored), then matching deny.
					bad := events.NewEnvelope("wrong-trace", "edge-rust/tui", events.PriorityHigh, map[string]any{
						"confirm_id": cid,
						"decision":   "approve",
					})
					bBad, _ := json.Marshal(bad)
					c.HandleReplyMessage(bBad)

					good := events.NewEnvelope(env.TraceID, "edge-rust/tui", events.PriorityHigh, map[string]any{
						"confirm_id": cid,
						"decision":   "deny",
						"reason":     "not now",
					})
					bGood, _ := json.Marshal(good)
					c.HandleReplyMessage(bGood)
				}()
				return nil
			},
		}
		c = &NATSConfirmer{
			pub:     pub,
			timeout: 2 * time.Second,
			logger:  slog.Default(),
			waiters: make(map[string]pendingConfirm),
		}

		dec, err := c.RequestApproval(context.Background(), ConfirmRequest{
			TraceID: "trace-deny",
			Tool:    "create_note",
			Access:  ToolWrite,
		})
		if !errors.Is(err, ErrConfirmationDenied) || dec.Approved || dec.Decision != "deny" {
			t.Fatalf("expected ErrConfirmationDenied, got dec=%+v err=%v", dec, err)
		}
	})

	t.Run("timeout fail-closed", func(t *testing.T) {
		c := &NATSConfirmer{
			pub:     &stubPublisher{},
			timeout: 30 * time.Millisecond,
			logger:  slog.Default(),
			waiters: make(map[string]pendingConfirm),
		}

		dec, err := c.RequestApproval(context.Background(), ConfirmRequest{
			TraceID: "trace-timeout",
			Tool:    "create_note",
			Access:  ToolWrite,
		})
		if !errors.Is(err, ErrConfirmationTimeout) || dec.Approved || dec.Decision != "timeout" {
			t.Fatalf("expected ErrConfirmationTimeout, got dec=%+v err=%v", dec, err)
		}
	})

	t.Run("cancelled context fails closed before publish and cleans waiter on cancel", func(t *testing.T) {
		pubCalls := 0
		pub := &stubPublisher{
			onPublish: func(_ string, _ []byte) error {
				pubCalls++
				return nil
			},
		}
		c := &NATSConfirmer{
			pub:     pub,
			timeout: 2 * time.Second,
			logger:  slog.Default(),
			waiters: make(map[string]pendingConfirm),
		}

		preCtx, preCancel := context.WithCancel(context.Background())
		preCancel()
		dec, err := c.RequestApproval(preCtx, ConfirmRequest{
			TraceID: "trace-precancel",
			Tool:    "create_note",
			Access:  ToolWrite,
		})
		if !errors.Is(err, context.Canceled) || dec.Approved || pubCalls != 0 {
			t.Fatalf("expected immediate context.Canceled with 0 publishes, got dec=%+v err=%v pubCalls=%d", dec, err, pubCalls)
		}

		liveCtx, liveCancel := context.WithCancel(context.Background())
		go func() {
			time.Sleep(15 * time.Millisecond)
			liveCancel()
		}()
		dec, err = c.RequestApproval(liveCtx, ConfirmRequest{
			TraceID: "trace-livecancel",
			Tool:    "create_note",
			Access:  ToolWrite,
		})
		if !errors.Is(err, context.Canceled) || dec.Approved {
			t.Fatalf("expected context.Canceled on live cancel, got dec=%+v err=%v", dec, err)
		}
		c.mu.Lock()
		remaining := len(c.waiters)
		c.mu.Unlock()
		if remaining != 0 {
			t.Fatalf("expected waiters map to be empty after cancel, got %d", remaining)
		}
	})
}
