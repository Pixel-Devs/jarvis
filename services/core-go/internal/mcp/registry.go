package mcp

import (
	"context"
	"errors"
	"fmt"
	"sync"

	"jarvis/services/core-go/internal/agent"
)

// Provider is an MCP server connection that exposes tools and executes tool calls.
type Provider interface {
	ListTools() []any
	ToolNames() []string
	Execute(ctx context.Context, traceID, name, argsJSON string) (string, error)
	Close() error
}

// Registry aggregates multiple MCP Providers behind a single agent.ToolExecutor.
type Registry struct {
	mu        sync.RWMutex
	providers []Provider
	byTool    map[string]Provider
	toolDefs  []any
	toolNames []string
}

// NewRegistry creates an empty multi-MCP Registry.
func NewRegistry() *Registry {
	return &Registry{
		byTool: make(map[string]Provider),
	}
}

// Register adds an MCP provider and indexes its tool definitions.
func (r *Registry) Register(serverName string, p Provider) error {
	if p == nil {
		return fmt.Errorf("mcp provider %q is nil", serverName)
	}

	r.mu.Lock()
	defer r.mu.Unlock()

	names := p.ToolNames()
	for _, n := range names {
		if _, exists := r.byTool[n]; exists {
			return fmt.Errorf("duplicate mcp tool %q from server %q", n, serverName)
		}
	}

	for _, n := range names {
		r.byTool[n] = p
	}
	r.providers = append(r.providers, p)
	r.toolDefs = append(r.toolDefs, p.ListTools()...)
	r.toolDefs, r.toolNames = canonicalizeAndSortTools(r.toolDefs)
	return nil
}

// ListTools returns OpenAI-compatible tool definitions across all registered MCP servers.
func (r *Registry) ListTools() []any {
	r.mu.RLock()
	defer r.mu.RUnlock()
	out := make([]any, len(r.toolDefs))
	copy(out, r.toolDefs)
	return out
}

// ToolNames returns all registered tool names across all providers.
func (r *Registry) ToolNames() []string {
	r.mu.RLock()
	defer r.mu.RUnlock()
	out := make([]string, len(r.toolNames))
	copy(out, r.toolNames)
	return out
}

// Classify enforces a fail-closed access policy across all registered tools.
func (r *Registry) Classify(name string) agent.ToolAccess {
	return ClassifyTool(name)
}

// Execute routes a tool invocation to the owning MCP provider.
func (r *Registry) Execute(ctx context.Context, traceID, name, argsJSON string) (string, error) {
	r.mu.RLock()
	p, ok := r.byTool[name]
	r.mu.RUnlock()
	if !ok {
		return "", fmt.Errorf("unknown mcp tool %q", name)
	}
	return p.Execute(ctx, traceID, name, argsJSON)
}

// Close closes every registered MCP provider.
func (r *Registry) Close() error {
	r.mu.Lock()
	defer r.mu.Unlock()
	var errs []error
	for _, p := range r.providers {
		if err := p.Close(); err != nil {
			errs = append(errs, err)
		}
	}
	return errors.Join(errs...)
}
