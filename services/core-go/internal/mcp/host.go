package mcp

import (
	"context"
	"encoding/json"
	"fmt"
	"strings"

	"github.com/mark3labs/mcp-go/client"
	mcptypes "github.com/mark3labs/mcp-go/mcp"

	"jarvis/services/core-go/internal/agent"
)

var toolAccessPolicy = map[string]agent.ToolAccess{
	"list_docs":             agent.ToolReadOnly,
	"read_doc":              agent.ToolReadOnly,
	"list_notes":            agent.ToolReadOnly,
	"read_note":             agent.ToolReadOnly,
	"list_connectors":       agent.ToolReadOnly,
	"create_note":           agent.ToolWrite,
	"append_note":           agent.ToolWrite,
	"trigger_n8n_webhook":   agent.ToolWrite,
	"create_calendar_event": agent.ToolWrite,
	"send_gmail_message":    agent.ToolDestructive,
	"send_whatsapp_message": agent.ToolDestructive,
}

// ClassifyTool enforces a fail-closed policy: unknown tools default to ToolDestructive.
func ClassifyTool(name string) agent.ToolAccess {
	if access, ok := toolAccessPolicy[name]; ok {
		return access
	}
	return agent.ToolDestructive
}

// Host wraps an mcp-go client (stdio or SSE) and implements agent.ToolExecutor.
type Host struct {
	client    *client.Client
	toolDefs  []any
	toolNames []string
}

// NewStdioHost spawns a stdio MCP server, initializes the protocol, and caches its tool definitions.
func NewStdioHost(ctx context.Context, binPath string, env []string, args ...string) (*Host, error) {
	c, err := client.NewStdioMCPClient(binPath, env, args...)
	if err != nil {
		return nil, fmt.Errorf("start stdio mcp client %q: %w", binPath, err)
	}
	return initMCPClient(ctx, c)
}

// NewSSEHost connects to an HTTP SSE MCP server, starts its transport using runCtx,
// and initializes it using initCtx.
func NewSSEHost(runCtx, initCtx context.Context, sseURL string) (*Host, error) {
	c, err := client.NewSSEMCPClient(sseURL)
	if err != nil {
		return nil, fmt.Errorf("create sse mcp client %q: %w", sseURL, err)
	}
	if err := c.Start(runCtx); err != nil {
		_ = c.Close()
		return nil, fmt.Errorf("start sse mcp client %q: %w", sseURL, err)
	}
	return initMCPClient(initCtx, c)
}

func initMCPClient(ctx context.Context, c *client.Client) (*Host, error) {
	initReq := mcptypes.InitializeRequest{}
	initReq.Params.ProtocolVersion = mcptypes.LATEST_PROTOCOL_VERSION
	initReq.Params.ClientInfo = mcptypes.Implementation{
		Name:    "jarvis-core-go",
		Version: "0.2.0",
	}

	if _, err := c.Initialize(ctx, initReq); err != nil {
		_ = c.Close()
		return nil, fmt.Errorf("initialize mcp client: %w", err)
	}

	toolsRes, err := c.ListTools(ctx, mcptypes.ListToolsRequest{})
	if err != nil {
		_ = c.Close()
		return nil, fmt.Errorf("list mcp tools: %w", err)
	}

	rawDefs := make([]any, 0, len(toolsRes.Tools))
	for _, t := range toolsRes.Tools {
		var rawSchema any = t.InputSchema
		if len(t.RawInputSchema) > 0 {
			rawSchema = t.RawInputSchema
		}
		params, err := canonicalizeParameters(rawSchema)
		if err != nil {
			_ = c.Close()
			return nil, fmt.Errorf("canonicalize mcp tool %q: %w", t.Name, err)
		}
		rawDefs = append(rawDefs, ToolDefinition{
			Type: "function",
			Function: FunctionDefinition{
				Name:        t.Name,
				Description: t.Description,
				Parameters:  params,
			},
		})
	}
	defs, names, err := canonicalizeAndSortTools(rawDefs)
	if err != nil {
		_ = c.Close()
		return nil, fmt.Errorf("validate mcp tools: %w", err)
	}

	return &Host{
		client:    c,
		toolDefs:  defs,
		toolNames: names,
	}, nil
}

// ListTools returns OpenAI-compatible tool definitions for chat completion requests.
func (h *Host) ListTools() []any {
	return cloneToolDefs(h.toolDefs)
}

// ToolNames returns the discovered MCP tool names.
func (h *Host) ToolNames() []string {
	out := make([]string, len(h.toolNames))
	copy(out, h.toolNames)
	return out
}

// Classify enforces a fail-closed whitelist via ClassifyTool.
func (h *Host) Classify(name string) agent.ToolAccess {
	return ClassifyTool(name)
}

// Execute invokes the named MCP tool with JSON-encoded arguments.
func (h *Host) Execute(ctx context.Context, _ string, name, argsJSON string) (string, error) {
	args := map[string]any{}
	if strings.TrimSpace(argsJSON) != "" {
		if err := json.Unmarshal([]byte(argsJSON), &args); err != nil {
			return "", fmt.Errorf("invalid tool arguments JSON for %q: %w", name, err)
		}
	}

	callReq := mcptypes.CallToolRequest{}
	callReq.Params.Name = name
	callReq.Params.Arguments = args

	res, err := h.client.CallTool(ctx, callReq)
	if err != nil {
		return "", fmt.Errorf("mcp call %q failed: %w", name, err)
	}

	parts := make([]string, 0, len(res.Content))
	for _, item := range res.Content {
		switch tc := item.(type) {
		case mcptypes.TextContent:
			parts = append(parts, tc.Text)
		case *mcptypes.TextContent:
			if tc != nil {
				parts = append(parts, tc.Text)
			}
		}
	}

	joined := strings.Join(parts, "\n")
	if res.IsError {
		if joined == "" {
			joined = "mcp tool returned an error"
		}
		return "", fmt.Errorf("%s", joined)
	}
	return joined, nil
}

// Close shuts down the underlying stdio MCP client process.
func (h *Host) Close() error {
	if h.client == nil {
		return nil
	}
	return h.client.Close()
}
