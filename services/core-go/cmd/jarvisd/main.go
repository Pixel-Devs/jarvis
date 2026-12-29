package main

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"log/slog"
	"math"
	"os"
	"os/signal"
	"sync"
	"syscall"
	"time"

	"github.com/google/uuid"
	"github.com/nats-io/nats.go"

	"jarvis/services/core-go/internal/agent"
	"jarvis/services/core-go/internal/config"
	"jarvis/services/core-go/internal/events"
	"jarvis/services/core-go/internal/focus"
	"jarvis/services/core-go/internal/gateway"
	jmcp "jarvis/services/core-go/internal/mcp"
)

const (
	maxConcurrentRequests = 8
	heartbeatInterval     = 10 * time.Second
	focusTickInterval     = 1 * time.Second
	inProgressInterval    = 10 * time.Second
	eventsStreamName      = "JARVIS_EVENTS_IN"
	eventsConsumerName    = "core-go-events"
	eventsAckWait         = 30 * time.Second
	eventsMaxAge          = 24 * time.Hour
	eventsMaxMsgs         = 1000
	eventsMaxBytes        = 64 * 1024 * 1024
	eventsPullBatchSize   = 10
	eventsPullTimeout     = 2 * time.Second
	flushRetryBackoff     = 5 * time.Second
	nakRetryDelay         = 2 * time.Second
)

type jetStreamMsg struct {
	msg *nats.Msg
	seq uint64
}

func newJetStreamMsg(msg *nats.Msg) (jetStreamMsg, error) {
	if msg == nil {
		return jetStreamMsg{}, errors.New("nil jetstream message")
	}
	meta, err := msg.Metadata()
	if err != nil {
		return jetStreamMsg{}, fmt.Errorf("read jetstream metadata: %w", err)
	}
	if meta == nil || meta.Sequence.Stream == 0 {
		return jetStreamMsg{}, errors.New("jetstream message missing stream sequence")
	}
	return jetStreamMsg{msg: msg, seq: meta.Sequence.Stream}, nil
}

func (m jetStreamMsg) AckSync() error    { return m.msg.AckSync() }
func (m jetStreamMsg) Nak() error        { return m.msg.Nak() }
func (m jetStreamMsg) InProgress() error { return m.msg.InProgress() }
func (m jetStreamMsg) StreamSeq() uint64 { return m.seq }

func main() {
	startedAt := time.Now()
	logger := slog.New(slog.NewJSONHandler(os.Stdout, &slog.HandlerOptions{
		Level: slog.LevelInfo,
	}))

	cfg, err := config.Load()
	if err != nil {
		logger.Error("invalid configuration", "error", err)
		os.Exit(1)
	}

	natsOpts := []nats.Option{
		nats.Name("jarvis-core-go"),
		nats.MaxReconnects(-1),
		nats.ReconnectWait(2 * time.Second),
		nats.DisconnectErrHandler(func(_ *nats.Conn, err error) {
			logger.Warn("nats disconnected", "error", err)
		}),
		nats.ReconnectHandler(func(c *nats.Conn) {
			logger.Info("nats reconnected", "url", c.ConnectedUrl())
		}),
	}
	if cfg.NATSAuthToken != "" {
		natsOpts = append(natsOpts, nats.Token(cfg.NATSAuthToken))
	}

	nc, err := nats.Connect(cfg.NATSURL, natsOpts...)
	if err != nil {
		logger.Error("failed to connect to nats", "nats_url", cfg.NATSURL, "error", err)
		os.Exit(1)
	}
	defer nc.Close()

	rootCtx, stop := signal.NotifyContext(context.Background(), syscall.SIGINT, syscall.SIGTERM)
	defer stop()

	registry := jmcp.NewRegistry()
	defer func() { _ = registry.Close() }()

	if cfg.MCPDocsBin != "" {
		initCtx, initCancel := context.WithTimeout(rootCtx, 15*time.Second)
		mcpHost, mcpErr := jmcp.NewStdioHost(initCtx, cfg.MCPDocsBin, nil, "--root", cfg.MCPDocsRoot)
		initCancel()
		if mcpErr != nil {
			logger.Error("failed to initialize mcp docs host", "bin", cfg.MCPDocsBin, "docs_root", cfg.MCPDocsRoot, "error", mcpErr)
			os.Exit(1)
		}
		if regErr := registry.Register("mcp-docs", mcpHost); regErr != nil {
			logger.Error("failed to register mcp docs host", "error", regErr)
			os.Exit(1)
		}
		logger.Info("mcp docs host initialized", "tools", mcpHost.ToolNames(), "docs_root", cfg.MCPDocsRoot)
	}

	if cfg.MCPIntegrationsURL != "" {
		var sseHost *jmcp.Host
		var sseErr error
		for attempt := 1; attempt <= 3; attempt++ {
			initCtx, initCancel := context.WithTimeout(rootCtx, 5*time.Second)
			sseHost, sseErr = jmcp.NewSSEHost(rootCtx, initCtx, cfg.MCPIntegrationsURL)
			initCancel()
			if sseErr == nil {
				break
			}
			if attempt < 3 {
				select {
				case <-rootCtx.Done():
					break
				case <-time.After(1 * time.Second):
				}
			}
		}
		if sseErr != nil {
			logger.Warn("integrations-ts mcp unavailable; continuing with graceful degradation",
				"url", cfg.MCPIntegrationsURL,
				"error", sseErr,
			)
		} else if regErr := registry.Register("integrations-ts", sseHost); regErr != nil {
			logger.Warn("failed to register integrations-ts mcp tools", "error", regErr)
			_ = sseHost.Close()
		} else {
			logger.Info("integrations-ts mcp initialized", "url", cfg.MCPIntegrationsURL, "tools", sseHost.ToolNames())
		}
	}

	var toolExec agent.ToolExecutor
	mcpTools := registry.ToolNames()
	if len(mcpTools) > 0 {
		toolExec = registry
	}

	confirmer, err := agent.NewNATSConfirmer(nc, cfg.ConfirmTimeout, logger)
	if err != nil {
		logger.Error("failed to initialize approval gate confirmer", "error", err)
		os.Exit(1)
	}
	defer func() { _ = confirmer.Close() }()

	gwClient := gateway.NewClient(cfg.AIGatewayURL, cfg.AIGatewayKey, cfg.GatewayTimeout)
	guard := agent.NewGuard(cfg.Mode, cfg.MaxToolIterations)
	orch := agent.NewOrchestrator(gwClient, toolExec, guard, cfg.Model, logger).
		WithConfirmer(confirmer)

	focusSched, err := focus.ParseSchedule(cfg.FocusSchedule)
	if err != nil {
		logger.Error("invalid focus schedule", "error", err)
		os.Exit(1)
	}
	focusCtrl := focus.NewController(focusSched, time.Now)
	digestGen := focus.NewDigestGenerator(gwClient, cfg.DigestModel, cfg.DigestTimeout)

	js, err := nc.JetStream()
	if err != nil {
		logger.Error("failed to initialize jetstream context", "error", err)
		os.Exit(1)
	}
	var pullSub *nats.Subscription
	for attempt := 1; attempt <= 5; attempt++ {
		pullSub, err = ensureEventsStreamAndConsumer(js, logger)
		if err == nil {
			break
		}
		if attempt < 5 {
			select {
			case <-rootCtx.Done():
				os.Exit(1)
			case <-time.After(1 * time.Second):
			}
		}
	}
	if err != nil {
		logger.Error("failed to initialize jetstream events stream", "stream", eventsStreamName, "error", err)
		os.Exit(1)
	}

	var (
		wg             sync.WaitGroup
		pullWG         sync.WaitGroup
		flushMu        sync.Mutex
		flushRetryMu   sync.Mutex
		nextFlushRetry time.Time
		stateMu        sync.Mutex
		shutdownMu     sync.Mutex
		shuttingDown   bool
	)
	sem := make(chan struct{}, maxConcurrentRequests)
	tracker := agent.NewTraceTracker()

	emitState := func() {
		stateMu.Lock()
		defer stateMu.Unlock()
		st, pendingCount := focusCtrl.Snapshot()
		uptimeSec := int64(time.Since(startedAt).Seconds())
		publishSysState(nc, logger, cfg, mcpTools, st, pendingCount, uptimeSec)
	}

	publishDigest := func(traceID string, payload events.DigestPayload) error {
		env := events.NewAgentDigest(traceID, payload)
		data, marshalErr := json.Marshal(env)
		if marshalErr != nil {
			return marshalErr
		}
		if pubErr := nc.Publish(events.SubjectAgentDigest, data); pubErr != nil {
			return pubErr
		}
		return nc.FlushTimeout(2 * time.Second)
	}

	flushPendingDigest := func(ctx context.Context, traceID string, forceEmpty bool) {
		flushMu.Lock()
		defer flushMu.Unlock()

		sentAny := false
		for {
			if ctx.Err() != nil {
				return
			}
			batch := focusCtrl.BeginFlush()
			if batch == nil {
				if forceEmpty && !sentAny {
					digest := digestGen.GenerateBatchDigest(ctx, traceID, nil)
					if ctx.Err() != nil {
						return
					}
					if pubErr := publishDigest(traceID, digest); pubErr != nil {
						logger.Error("failed to publish empty agent digest", "trace_id", traceID, "error", pubErr)
						return
					}
					logger.Info("published agent digest", digestLogAttrs(traceID, digest)...)
				}
				flushRetryMu.Lock()
				nextFlushRetry = time.Time{}
				flushRetryMu.Unlock()
				return
			}

			digest := digestGen.GenerateBatchDigest(ctx, traceID, batch.Events())
			if ctx.Err() != nil {
				focusCtrl.RollbackFlush(batch)
				return
			}
			if pubErr := publishDigest(traceID, digest); pubErr != nil {
				focusCtrl.RollbackFlush(batch)
				flushRetryMu.Lock()
				nextFlushRetry = time.Now().Add(flushRetryBackoff)
				flushRetryMu.Unlock()
				logger.Error("failed to publish agent digest; retained items rolled back",
					"trace_id", traceID,
					"count", digest.Count,
					"error", pubErr,
				)
				return
			}
			sentAny = true
			if ackErrs := focusCtrl.CommitFlush(batch); len(ackErrs) > 0 {
				logger.Warn("some retained jetstream messages failed AckSync",
					"trace_id", traceID,
					"failed_acks", len(ackErrs),
				)
			}
			logger.Info("published agent digest", digestLogAttrs(traceID, digest)...)
			emitState()
		}
	}

	spawnFlush := func(traceID string, forceEmpty bool) {
		shutdownMu.Lock()
		if shuttingDown {
			shutdownMu.Unlock()
			return
		}
		wg.Add(1)
		shutdownMu.Unlock()

		go func() {
			defer wg.Done()
			flushPendingDigest(rootCtx, traceID, forceEmpty)
		}()
	}

	focusSub, err := nc.Subscribe(events.SubjectSysFocus, func(msg *nats.Msg) {
		env, decErr := events.DecodeAndValidate(msg.Data)
		if decErr != nil {
			logger.Warn("rejected invalid nats envelope", "subject", msg.Subject, "error", decErr)
			return
		}
		cmd, cmdErr := events.ExtractFocusCommand(env)
		if cmdErr != nil {
			logger.Warn("rejected invalid sys.focus payload", "trace_id", env.TraceID, "error", cmdErr)
			return
		}
		out := focusCtrl.ApplyCommand(cmd)
		if out.StateChanged {
			_, pending := focusCtrl.Snapshot()
			logger.Info("focus state updated",
				focusStateLogAttrs(env.TraceID, out.State, cmd.Mode, cmd.DurationMin, pending)...,
			)
			emitState()
		}
		if out.ShouldFlush {
			spawnFlush(env.TraceID, out.ForceDigest)
		}
	})
	if err != nil {
		logger.Error("failed to subscribe to nats subject", "subject", events.SubjectSysFocus, "error", err)
		os.Exit(1)
	}
	defer func() { _ = focusSub.Unsubscribe() }()

	cancelSub, err := nc.Subscribe(events.SubjectAgentCancel, func(msg *nats.Msg) {
		env, decErr := events.DecodeAndValidate(msg.Data)
		if decErr != nil {
			logger.Warn("rejected invalid nats envelope", "subject", msg.Subject, "error", decErr)
			return
		}
		cancelReq, extErr := events.ExtractCancel(env)
		if extErr != nil {
			logger.Warn("rejected invalid agent.cancel payload", "trace_id", env.TraceID, "error", extErr)
			return
		}
		cancelled := tracker.Cancel(cancelReq.TargetTraceID)
		logger.Info("processed agent cancel",
			"trace_id", env.TraceID,
			"target_trace_id", cancelReq.TargetTraceID,
			"reason", cancelReq.Reason,
			"cancelled", cancelled,
		)
	})
	if err != nil {
		logger.Error("failed to subscribe to nats subject", "subject", events.SubjectAgentCancel, "error", err)
		os.Exit(1)
	}
	defer func() { _ = cancelSub.Unsubscribe() }()

	sub, err := nc.Subscribe(events.SubjectInputText, func(msg *nats.Msg) {
		env, decErr := events.DecodeAndValidate(msg.Data)
		if decErr != nil {
			logger.Warn("rejected invalid nats envelope", "subject", msg.Subject, "error", decErr)
			return
		}

		userText, hostCtx, textErr := events.ExtractInputText(env)
		if textErr != nil {
			logger.Warn("rejected envelope without valid text or context", "trace_id", env.TraceID, "error", textErr)
			return
		}

		ctxAttrs := hostContextLogAttrs(hostCtx)
		logger.Info("received input text",
			append([]any{
				"trace_id", env.TraceID,
				"source", env.Source,
				"priority", env.Priority,
			}, ctxAttrs...)...,
		)

		shutdownMu.Lock()
		if shuttingDown {
			shutdownMu.Unlock()
			return
		}
		wg.Add(1)
		shutdownMu.Unlock()

		// Register cancellation synchronously before entering the worker goroutine/semaphore
		// so early or queued jarvis.agent.cancel events are never lost.
		baseCtx, baseCancel := context.WithCancel(rootCtx)
		unregister := tracker.Register(env.TraceID, baseCancel)

		go func(e events.Envelope, text string, hCtx *events.HostContext) {
			defer func() {
				unregister()
				baseCancel()
				wg.Done()
			}()

			hCtxAttrs := hostContextLogAttrs(hCtx)

			if baseCtx.Err() != nil {
				if errors.Is(baseCtx.Err(), context.Canceled) {
					logger.Info("agent request cancelled before dispatch", append([]any{"trace_id", e.TraceID}, hCtxAttrs...)...)
				}
				return
			}

			select {
			case sem <- struct{}{}:
				defer func() { <-sem }()
			case <-baseCtx.Done():
				if errors.Is(baseCtx.Err(), context.Canceled) {
					logger.Info("agent request cancelled while queued", append([]any{"trace_id", e.TraceID}, hCtxAttrs...)...)
				}
				return
			}

			reqTimeout := cfg.GatewayTimeout * time.Duration(cfg.MaxToolIterations+1)
			if reqTimeout > 10*time.Minute {
				reqTimeout = 10 * time.Minute
			}
			reqCtx, timeoutCancel := context.WithTimeout(baseCtx, reqTimeout)
			defer timeoutCancel()

			res, handleErr := orch.HandleTextStreamWithContext(reqCtx, e.TraceID, text, hCtx, func(seq int, sentence, chunkModel string, iterations int) {
				if reqCtx.Err() != nil {
					return
				}
				if chunkModel == "" {
					chunkModel = cfg.Model
				}
				chunkEnv := events.NewResponseChunk(e.TraceID, sentence, chunkModel, seq, iterations)
				chunkBytes, marshalErr := json.Marshal(chunkEnv)
				if marshalErr != nil {
					logger.Error("failed to marshal agent response chunk", "trace_id", e.TraceID, "seq", seq, "error", marshalErr)
					return
				}
				if pubErr := nc.Publish(events.SubjectAgentResponse, chunkBytes); pubErr != nil {
					logger.Error("failed to publish agent response chunk", "trace_id", e.TraceID, "seq", seq, "error", pubErr)
				}
			})

			model := res.Model
			if model == "" {
				model = cfg.Model
			}
			usagePayload := &events.UsagePayload{
				PromptTokens:     res.Usage.PromptTokens,
				CompletionTokens: res.Usage.CompletionTokens,
				TotalTokens:      res.Usage.TotalTokens,
			}

			cacheHitRatio := math.Round(res.CacheHitRatio*10000) / 10000
			finOpsAttrs := append([]any{
				"trace_id", e.TraceID,
				"model", model,
				"iterations", res.Iterations,
				"chunks", res.NextSeq,
				"prompt_tokens", res.Usage.PromptTokens,
				"completion_tokens", res.Usage.CompletionTokens,
				"total_tokens", res.Usage.TotalTokens,
				"cached_tokens", res.CachedTokens,
				"cache_hit_ratio", cacheHitRatio,
				"ttft_ms", res.TTFTMs,
			}, hCtxAttrs...)

			if errors.Is(reqCtx.Err(), context.Canceled) || errors.Is(handleErr, context.Canceled) {
				logger.Info("agent request cancelled cleanly", finOpsAttrs...)
				return
			}

			var outEnv events.Envelope
			if handleErr != nil {
				logger.Error("failed to process input text", append(finOpsAttrs, "error", handleErr)...)
				outEnv = events.NewResponseFinal(e.TraceID, "", model, res.NextSeq, res.Iterations, usagePayload, handleErr.Error())
			} else {
				logger.Info("publishing agent response", finOpsAttrs...)
				outEnv = events.NewResponseFinal(e.TraceID, res.RemainingText, model, res.NextSeq, res.Iterations, usagePayload, "")
			}

			payload, marshalErr := json.Marshal(outEnv)
			if marshalErr != nil {
				logger.Error("failed to marshal agent response", "trace_id", e.TraceID, "error", marshalErr)
				return
			}

			if pubErr := nc.Publish(events.SubjectAgentResponse, payload); pubErr != nil {
				logger.Error("failed to publish agent response", "trace_id", e.TraceID, "error", pubErr)
			}
		}(env, userText, hostCtx)
	})
	if err != nil {
		logger.Error("failed to subscribe to nats subject", "subject", events.SubjectInputText, "error", err)
		os.Exit(1)
	}
	defer func() { _ = sub.Unsubscribe() }()

	emitState()

	pullWG.Add(1)
	go func() {
		defer pullWG.Done()
		sub := pullSub
		recoverBackoff := 500 * time.Millisecond
		for {
			if rootCtx.Err() != nil {
				return
			}
			fetchCtx, fetchCancel := context.WithTimeout(rootCtx, eventsPullTimeout)
			msgs, fetchErr := sub.Fetch(eventsPullBatchSize, nats.Context(fetchCtx))
			fetchCancel()
			if fetchErr != nil && len(msgs) == 0 {
				if errors.Is(fetchErr, context.Canceled) || errors.Is(fetchErr, nats.ErrConnectionClosed) || errors.Is(fetchErr, nats.ErrConnectionDraining) || rootCtx.Err() != nil {
					return
				}
				if errors.Is(fetchErr, context.DeadlineExceeded) || errors.Is(fetchErr, nats.ErrTimeout) {
					continue
				}
				if errors.Is(fetchErr, nats.ErrConsumerDeleted) || errors.Is(fetchErr, nats.ErrStreamNotFound) || errors.Is(fetchErr, nats.ErrNoResponders) || errors.Is(fetchErr, nats.ErrBadSubscription) {
					logger.Warn("jetstream subscription disrupted; recreating stream/consumer", "stream", eventsStreamName, "error", fetchErr)
					_ = sub.Unsubscribe()
					if newSub, recErr := ensureEventsStreamAndConsumer(js, logger); recErr == nil {
						sub = newSub
						recoverBackoff = 500 * time.Millisecond
						continue
					} else {
						logger.Warn("jetstream recovery attempt failed", "error", recErr)
					}
				} else {
					logger.Warn("jetstream fetch error", "stream", eventsStreamName, "error", fetchErr)
				}
				select {
				case <-rootCtx.Done():
					return
				case <-time.After(recoverBackoff):
				}
				if recoverBackoff < 5*time.Second {
					recoverBackoff *= 2
				}
				continue
			}
			recoverBackoff = 500 * time.Millisecond

			for i, rawMsg := range msgs {
				if rootCtx.Err() != nil {
					for _, rem := range msgs[i:] {
						if nakErr := rem.Nak(); nakErr != nil {
							logger.Warn("failed to nak jetstream message on shutdown", "error", nakErr)
						}
					}
					return
				}

				env, decErr := events.DecodeAndValidate(rawMsg.Data)
				if decErr != nil {
					logger.Warn("terminated invalid jetstream envelope", "subject", rawMsg.Subject, "error", decErr)
					if termErr := rawMsg.Term(); termErr != nil {
						logger.Warn("failed to terminate invalid jetstream envelope", "error", termErr)
					}
					continue
				}
				ev, evErr := events.ExtractProactiveEvent(rawMsg.Subject, env)
				if evErr != nil {
					logger.Warn("terminated invalid proactive event payload", "trace_id", env.TraceID, "subject", rawMsg.Subject, "error", evErr)
					if termErr := rawMsg.Term(); termErr != nil {
						logger.Warn("failed to terminate invalid proactive event", "trace_id", env.TraceID, "error", termErr)
					}
					continue
				}

				jsMsg, metaErr := newJetStreamMsg(rawMsg)
				if metaErr != nil {
					logger.Warn("rejected jetstream message without valid metadata", "trace_id", env.TraceID, "error", metaErr)
					if termErr := rawMsg.Term(); termErr != nil {
						logger.Warn("failed to terminate jetstream message without metadata", "trace_id", env.TraceID, "error", termErr)
					}
					continue
				}

				outcome := focusCtrl.Ingest(ev, jsMsg)
				expiryTraceID := ""
				if outcome.StateChanged || outcome.ShouldFlush {
					expiryTraceID = newTraceID()
				}
				if outcome.StateChanged {
					st, pending := focusCtrl.Snapshot()
					logger.Info("focus state updated",
						focusStateLogAttrs(expiryTraceID, st, st.Mode, 0, pending)...,
					)
					emitState()
				}
				if outcome.ShouldFlush {
					if outcome.Route == focus.RouteImmediate {
						// Flush previously retained batch before publishing the new immediate event to preserve ordering.
						flushPendingDigest(rootCtx, expiryTraceID, false)
					} else {
						spawnFlush(expiryTraceID, false)
					}
				}

				switch outcome.Route {
				case focus.RouteUrgentImmediate:
					digest := focus.BuildUrgentDigest(ev)
					if pubErr := publishDigest(ev.TraceID, digest); pubErr != nil {
						logger.Error("failed to publish urgent alert; naking message", "trace_id", ev.TraceID, "error", pubErr)
						if nakErr := rawMsg.NakWithDelay(nakRetryDelay); nakErr != nil {
							logger.Warn("failed to nak urgent alert message", "trace_id", ev.TraceID, "error", nakErr)
						}
						continue
					}
					if ackErr := rawMsg.AckSync(); ackErr != nil {
						logger.Warn("failed to ack urgent alert message", "trace_id", ev.TraceID, "error", ackErr)
					}
					_, pending := focusCtrl.Snapshot()
					logger.Info("ingested proactive event",
						proactiveEventLogAttrs(ev, "urgent_alert", pending)...,
					)
					logger.Info("published agent digest", digestLogAttrs(ev.TraceID, digest)...)
				case focus.RouteImmediate:
					digest := focus.BuildImmediateDigest(ev)
					if pubErr := publishDigest(ev.TraceID, digest); pubErr != nil {
						logger.Error("failed to publish immediate digest; naking message", "trace_id", ev.TraceID, "error", pubErr)
						if nakErr := rawMsg.NakWithDelay(nakRetryDelay); nakErr != nil {
							logger.Warn("failed to nak immediate digest message", "trace_id", ev.TraceID, "error", nakErr)
						}
						continue
					}
					if ackErr := rawMsg.AckSync(); ackErr != nil {
						logger.Warn("failed to ack immediate digest message", "trace_id", ev.TraceID, "error", ackErr)
					}
					_, pending := focusCtrl.Snapshot()
					logger.Info("ingested proactive event",
						proactiveEventLogAttrs(ev, "immediate_digest", pending)...,
					)
					logger.Info("published agent digest", digestLogAttrs(ev.TraceID, digest)...)
				case focus.RouteRetained:
					_, pending := focusCtrl.Snapshot()
					if outcome.Duplicate {
						logger.Info("deduplicated redelivered jetstream event",
							proactiveEventLogAttrs(ev, "focus_queue_duplicate", pending)...,
						)
						continue
					}
					logger.Info("ingested proactive event",
						proactiveEventLogAttrs(ev, "focus_queue", pending)...,
					)
					emitState()
				}
			}
		}
	}()

	wg.Add(1)
	go func() {
		defer wg.Done()
		hbTicker := time.NewTicker(heartbeatInterval)
		focusTicker := time.NewTicker(focusTickInterval)
		inProgTicker := time.NewTicker(inProgressInterval)
		defer hbTicker.Stop()
		defer focusTicker.Stop()
		defer inProgTicker.Stop()
		for {
			select {
			case <-rootCtx.Done():
				return
			case <-hbTicker.C:
				emitState()
			case <-focusTicker.C:
				stateChanged, shouldFlush := focusCtrl.Tick()
				if stateChanged {
					st, pending := focusCtrl.Snapshot()
					tid := newTraceID()
					logger.Info("focus state updated",
						focusStateLogAttrs(tid, st, st.Mode, 0, pending)...,
					)
					emitState()
					if shouldFlush {
						spawnFlush(tid, false)
					}
				} else if shouldFlush {
					flushRetryMu.Lock()
					ready := nextFlushRetry.IsZero() || !time.Now().Before(nextFlushRetry)
					flushRetryMu.Unlock()
					if ready {
						spawnFlush(newTraceID(), false)
					}
				}
			case <-inProgTicker.C:
				focusCtrl.SendInProgress()
			}
		}
	}()

	logger.Info("core-go daemon started",
		"nats_url", cfg.NATSURL,
		"ai_gateway_url", cfg.AIGatewayURL,
		"model", cfg.Model,
		"digest_model", cfg.DigestModel,
		"mode", cfg.Mode,
		"max_tool_iterations", cfg.MaxToolIterations,
	)

	<-rootCtx.Done()
	logger.Info("shutting down core-go daemon")

	shutdownMu.Lock()
	shuttingDown = true
	shutdownMu.Unlock()

	_ = focusSub.Unsubscribe()
	_ = sub.Unsubscribe()

	pullWG.Wait()

	done := make(chan struct{})
	go func() {
		wg.Wait()
		close(done)
	}()

	select {
	case <-done:
		focusCtrl.NakAll()
		if drainErr := nc.Drain(); drainErr != nil {
			logger.Warn("nats drain error", "error", drainErr)
		}
		logger.Info("core-go daemon stopped cleanly")
	case <-time.After(10 * time.Second):
		focusCtrl.NakAll()
		if drainErr := nc.Drain(); drainErr != nil {
			logger.Warn("nats drain error", "error", drainErr)
		}
		logger.Warn("shutdown timeout reached with in-flight handlers")
	}
}

func ensureEventsStreamAndConsumer(js nats.JetStreamContext, logger *slog.Logger) (*nats.Subscription, error) {
	streamCfg := &nats.StreamConfig{
		Name:     eventsStreamName,
		Subjects: []string{events.SubjectEventsInWildcard},
		MaxAge:   eventsMaxAge,
		MaxMsgs:  eventsMaxMsgs,
		MaxBytes: eventsMaxBytes,
		Storage:  nats.FileStorage,
		Discard:  nats.DiscardOld,
	}
	if info, err := js.StreamInfo(eventsStreamName); err != nil {
		if errors.Is(err, nats.ErrStreamNotFound) {
			if _, addErr := js.AddStream(streamCfg); addErr != nil {
				return nil, addErr
			}
			logger.Info("created jetstream stream", "stream", eventsStreamName, "subject", events.SubjectEventsInWildcard)
		} else {
			return nil, err
		}
	} else {
		merged := info.Config
		changed := false
		if len(merged.Subjects) != 1 || merged.Subjects[0] != events.SubjectEventsInWildcard {
			merged.Subjects = streamCfg.Subjects
			changed = true
		}
		if merged.MaxAge != streamCfg.MaxAge {
			merged.MaxAge = streamCfg.MaxAge
			changed = true
		}
		if merged.MaxMsgs != streamCfg.MaxMsgs {
			merged.MaxMsgs = streamCfg.MaxMsgs
			changed = true
		}
		if merged.MaxBytes != streamCfg.MaxBytes {
			merged.MaxBytes = streamCfg.MaxBytes
			changed = true
		}
		if merged.Discard != streamCfg.Discard {
			merged.Discard = streamCfg.Discard
			changed = true
		}
		if changed {
			if _, updErr := js.UpdateStream(&merged); updErr != nil {
				return nil, updErr
			}
		}
	}

	consumerCfg := &nats.ConsumerConfig{
		Durable:       eventsConsumerName,
		AckPolicy:     nats.AckExplicitPolicy,
		AckWait:       eventsAckWait,
		FilterSubject: events.SubjectEventsInWildcard,
		MaxDeliver:    -1,
		MaxAckPending: eventsMaxMsgs,
	}
	if cinfo, err := js.ConsumerInfo(eventsStreamName, eventsConsumerName); err != nil {
		if errors.Is(err, nats.ErrConsumerNotFound) {
			if _, addErr := js.AddConsumer(eventsStreamName, consumerCfg); addErr != nil {
				return nil, addErr
			}
			logger.Info("created jetstream consumer", "stream", eventsStreamName, "consumer", eventsConsumerName)
		} else {
			return nil, err
		}
	} else {
		if cinfo.Config.AckPolicy != nats.AckExplicitPolicy {
			return nil, fmt.Errorf("existing consumer %s has AckPolicy %v (expected AckExplicit)", eventsConsumerName, cinfo.Config.AckPolicy)
		}
		if cinfo.Config.DeliverSubject != "" {
			return nil, fmt.Errorf("existing consumer %s is push-based (expected pull consumer)", eventsConsumerName)
		}
		if cinfo.Config.FilterSubject != events.SubjectEventsInWildcard {
			return nil, fmt.Errorf("existing consumer %s FilterSubject=%q (expected %q)", eventsConsumerName, cinfo.Config.FilterSubject, events.SubjectEventsInWildcard)
		}
		merged := cinfo.Config
		changed := false
		if merged.AckWait != consumerCfg.AckWait {
			merged.AckWait = consumerCfg.AckWait
			changed = true
		}
		if merged.MaxDeliver != consumerCfg.MaxDeliver {
			merged.MaxDeliver = consumerCfg.MaxDeliver
			changed = true
		}
		if merged.MaxAckPending != consumerCfg.MaxAckPending {
			merged.MaxAckPending = consumerCfg.MaxAckPending
			changed = true
		}
		if changed {
			if _, updErr := js.UpdateConsumer(eventsStreamName, &merged); updErr != nil {
				return nil, updErr
			}
		}
	}

	return js.PullSubscribe(
		events.SubjectEventsInWildcard,
		eventsConsumerName,
		nats.Bind(eventsStreamName, eventsConsumerName),
		nats.ManualAck(),
	)
}

func newTraceID() string {
	id, err := uuid.NewV7()
	if err != nil {
		return uuid.NewString()
	}
	return id.String()
}

func publishSysState(nc *nats.Conn, logger *slog.Logger, cfg config.Config, mcpTools []string, focusState focus.FocusState, pendingCount int, uptimeSec int64) {
	stateEnv := events.NewSysState("core-go", "core-go/daemon", "ready", uptimeSec, map[string]any{
		"mode":                 cfg.Mode,
		"model":                cfg.Model,
		"max_tool_iterations":  cfg.MaxToolIterations,
		"mcp_tools":            mcpTools,
		"focus_mode":           focusState.Enabled,
		"focus_reason":         focusState.Reason,
		"pending_digest_count": pendingCount,
	})
	data, err := json.Marshal(stateEnv)
	if err != nil {
		logger.Warn("failed to marshal sys state", "error", err)
		return
	}
	if err := nc.Publish(events.SubjectSysStateCore, data); err != nil {
		logger.Warn("failed to publish sys state", "error", err)
	}
}

// hostContextLogAttrs emits only privacy-safe metadata for structured JSON logs,
// never raw clipboard, active window title, or OCR contents.
func hostContextLogAttrs(hc *events.HostContext) []any {
	return []any{
		"context_sources", hc.SourceList(),
		"context_bytes", hc.ByteLen(),
		"context_truncated", hc.IsTruncated(),
	}
}

// proactiveEventLogAttrs emits only routing metadata, never title, body, sender, or metadata contents.
func proactiveEventLogAttrs(ev events.ProactiveEvent, routedTo string, pendingCount int) []any {
	return []any{
		"trace_id", ev.TraceID,
		"app", ev.App,
		"priority", ev.Priority,
		"routed_to", routedTo,
		"pending_digest_count", pendingCount,
	}
}

func focusStateLogAttrs(traceID string, st focus.FocusState, mode string, durationMin, pendingCount int) []any {
	return []any{
		"trace_id", traceID,
		"focus_mode", st.Enabled,
		"mode", mode,
		"focus_reason", st.Reason,
		"duration_min", durationMin,
		"pending_digest_count", pendingCount,
	}
}

func digestLogAttrs(traceID string, d events.DigestPayload) []any {
	return []any{
		"trace_id", traceID,
		"kind", d.Kind,
		"count", d.Count,
		"model", d.Model,
	}
}
