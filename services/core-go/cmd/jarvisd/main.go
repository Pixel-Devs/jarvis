package main

import (
	"context"
	"encoding/json"
	"log/slog"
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

const maxConcurrentRequests = 8

func main() {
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

	var toolExec agent.ToolExecutor
	var mcpTools []string
	if cfg.MCPDocsBin != "" {
		initCtx, initCancel := context.WithTimeout(context.Background(), 15*time.Second)
		mcpHost, mcpErr := jmcp.NewStdioHost(initCtx, cfg.MCPDocsBin, nil, "--root", cfg.MCPDocsRoot)
		initCancel()
		if mcpErr != nil {
			logger.Error("failed to initialize mcp docs host", "bin", cfg.MCPDocsBin, "docs_root", cfg.MCPDocsRoot, "error", mcpErr)
			os.Exit(1)
		}
		defer func() { _ = mcpHost.Close() }()
		toolExec = mcpHost
		mcpTools = mcpHost.ToolNames()
		logger.Info("mcp host initialized", "tools", mcpTools, "docs_root", cfg.MCPDocsRoot)
	}

	gwClient := gateway.NewClient(cfg.AIGatewayURL, cfg.AIGatewayKey, cfg.GatewayTimeout)
	guard := agent.NewGuard(cfg.Mode, cfg.MaxToolIterations)
	orch := agent.NewOrchestrator(gwClient, toolExec, guard, cfg.Model, logger)

	rootCtx, stop := signal.NotifyContext(context.Background(), syscall.SIGINT, syscall.SIGTERM)
	defer stop()

	var wg sync.WaitGroup
	sem := make(chan struct{}, maxConcurrentRequests)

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

		wg.Add(1)
		go func(e events.Envelope, text string) {
			defer wg.Done()

			select {
			case sem <- struct{}{}:
				defer func() { <-sem }()
			case <-rootCtx.Done():
				return
			}

			reqTimeout := cfg.GatewayTimeout * time.Duration(cfg.MaxToolIterations+1)
			if reqTimeout > 10*time.Minute {
				reqTimeout = 10 * time.Minute
			}
			reqCtx, cancel := context.WithTimeout(rootCtx, reqTimeout)
			defer cancel()

			res, handleErr := orch.HandleText(reqCtx, e.TraceID, text)
			model := res.Model
			if model == "" {
				model = cfg.Model
			}

			var outEnv events.Envelope
			if handleErr != nil {
				logger.Error("failed to process input text",
					"trace_id", e.TraceID,
					"model", model,
					"iterations", res.Iterations,
					"prompt_tokens", res.Usage.PromptTokens,
					"completion_tokens", res.Usage.CompletionTokens,
					"total_tokens", res.Usage.TotalTokens,
					"error", handleErr,
				)
				outEnv = events.NewResponse(e.TraceID, "", model, res.Iterations, handleErr.Error())
			} else {
				logger.Info("publishing agent response",
					"trace_id", e.TraceID,
					"model", model,
					"iterations", res.Iterations,
					"prompt_tokens", res.Usage.PromptTokens,
					"completion_tokens", res.Usage.CompletionTokens,
					"total_tokens", res.Usage.TotalTokens,
				)
				outEnv = events.NewResponse(e.TraceID, res.Text, model, res.Iterations, "")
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

	publishStartupState(nc, logger, cfg, mcpTools)

	logger.Info("core-go daemon started",
		"nats_url", cfg.NATSURL,
		"ai_gateway_url", cfg.AIGatewayURL,
		"model", cfg.Model,
		"mode", cfg.Mode,
		"max_tool_iterations", cfg.MaxToolIterations,
	)

	<-rootCtx.Done()
	logger.Info("shutting down core-go daemon")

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

func publishStartupState(nc *nats.Conn, logger *slog.Logger, cfg config.Config, mcpTools []string) {
	stateEnv := events.NewEnvelope("core-go-startup", "core-go/daemon", events.PriorityLow, map[string]any{
		"status":              "ready",
		"mode":                cfg.Mode,
		"model":               cfg.Model,
		"max_tool_iterations": cfg.MaxToolIterations,
		"mcp_tools":           mcpTools,
	})
	data, err := json.Marshal(stateEnv)
	if err != nil {
		logger.Warn("failed to marshal startup state", "error", err)
		return
	}
	if err := nc.Publish(events.SubjectSysStateCore, data); err != nil {
		logger.Warn("failed to publish startup state", "error", err)
	}
}
