package main

import (
	"context"
	"encoding/json"
	"errors"
	"log/slog"
	"math"
	"os"
	"os/signal"
	"sync"
	"syscall"
	"time"

	"github.com/nats-io/nats.go"

	"jarvis/services/core-go/internal/agent"
	"jarvis/services/core-go/internal/config"
	"jarvis/services/core-go/internal/events"
	"jarvis/services/core-go/internal/gateway"
	jmcp "jarvis/services/core-go/internal/mcp"
)

const (
	maxConcurrentRequests = 8
	heartbeatInterval     = 10 * time.Second
)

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

	nc, err := nats.Connect(
		cfg.NATSURL,
		nats.Name("jarvis-core-go"),
		nats.MaxReconnects(-1),
		nats.ReconnectWait(2*time.Second),
		nats.DisconnectErrHandler(func(_ *nats.Conn, err error) {
			logger.Warn("nats disconnected", "error", err)
		}),
		nats.ReconnectHandler(func(c *nats.Conn) {
			logger.Info("nats reconnected", "url", c.ConnectedUrl())
		}),
	)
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

	var (
		wg           sync.WaitGroup
		shutdownMu   sync.Mutex
		shuttingDown bool
	)
	sem := make(chan struct{}, maxConcurrentRequests)
	tracker := agent.NewTraceTracker()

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

		userText, textErr := events.ExtractText(env)
		if textErr != nil {
			logger.Warn("rejected envelope without valid text", "trace_id", env.TraceID, "error", textErr)
			return
		}

		logger.Info("received input text",
			"trace_id", env.TraceID,
			"source", env.Source,
			"priority", env.Priority,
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

		go func(e events.Envelope, text string) {
			defer func() {
				unregister()
				baseCancel()
				wg.Done()
			}()

			if baseCtx.Err() != nil {
				if errors.Is(baseCtx.Err(), context.Canceled) {
					logger.Info("agent request cancelled before dispatch", "trace_id", e.TraceID)
				}
				return
			}

			select {
			case sem <- struct{}{}:
				defer func() { <-sem }()
			case <-baseCtx.Done():
				if errors.Is(baseCtx.Err(), context.Canceled) {
					logger.Info("agent request cancelled while queued", "trace_id", e.TraceID)
				}
				return
			}

			reqTimeout := cfg.GatewayTimeout * time.Duration(cfg.MaxToolIterations+1)
			if reqTimeout > 10*time.Minute {
				reqTimeout = 10 * time.Minute
			}
			reqCtx, timeoutCancel := context.WithTimeout(baseCtx, reqTimeout)
			defer timeoutCancel()

			res, handleErr := orch.HandleTextStream(reqCtx, e.TraceID, text, func(seq int, sentence, chunkModel string, iterations int) {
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
			if errors.Is(reqCtx.Err(), context.Canceled) || errors.Is(handleErr, context.Canceled) {
				logger.Info("agent request cancelled cleanly",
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
				)
				return
			}

			var outEnv events.Envelope
			if handleErr != nil {
				logger.Error("failed to process input text",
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
					"error", handleErr,
				)
				outEnv = events.NewResponseFinal(e.TraceID, "", model, res.NextSeq, res.Iterations, usagePayload, handleErr.Error())
			} else {
				logger.Info("publishing agent response",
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
				)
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
		}(env, userText)
	})
	if err != nil {
		logger.Error("failed to subscribe to nats subject", "subject", events.SubjectInputText, "error", err)
		os.Exit(1)
	}
	defer func() { _ = sub.Unsubscribe() }()

	publishSysState(nc, logger, cfg, mcpTools, 0)

	wg.Add(1)
	go func() {
		defer wg.Done()
		ticker := time.NewTicker(heartbeatInterval)
		defer ticker.Stop()
		for {
			select {
			case <-rootCtx.Done():
				return
			case <-ticker.C:
				uptimeSec := int64(time.Since(startedAt).Seconds())
				publishSysState(nc, logger, cfg, mcpTools, uptimeSec)
			}
		}
	}()

	logger.Info("core-go daemon started",
		"nats_url", cfg.NATSURL,
		"ai_gateway_url", cfg.AIGatewayURL,
		"model", cfg.Model,
		"mode", cfg.Mode,
		"max_tool_iterations", cfg.MaxToolIterations,
	)

	<-rootCtx.Done()
	logger.Info("shutting down core-go daemon")

	shutdownMu.Lock()
	shuttingDown = true
	shutdownMu.Unlock()

	if drainErr := nc.Drain(); drainErr != nil {
		logger.Warn("nats drain error", "error", drainErr)
	}

	done := make(chan struct{})
	go func() {
		wg.Wait()
		close(done)
	}()

	select {
	case <-done:
		logger.Info("core-go daemon stopped cleanly")
	case <-time.After(10 * time.Second):
		logger.Warn("shutdown timeout reached with in-flight handlers")
	}
}

func publishSysState(nc *nats.Conn, logger *slog.Logger, cfg config.Config, mcpTools []string, uptimeSec int64) {
	stateEnv := events.NewSysState("core-go", "core-go/daemon", "ready", uptimeSec, map[string]any{
		"mode":                cfg.Mode,
		"model":               cfg.Model,
		"max_tool_iterations": cfg.MaxToolIterations,
		"mcp_tools":           mcpTools,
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
