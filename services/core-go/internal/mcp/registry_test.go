package mcp

import (
	"context"
	"strings"
	"testing"

	"jarvis/services/core-go/internal/agent"
)

type stubProvider struct {
	tools  []string
	closed bool
}

func (s *stubProvider) ListTools() []any {
	out := make([]any, 0, len(s.tools))
	for _, name := range s.tools {
		out = append(out, map[string]any{
			"type": "function",
			"function": map[string]any{
				"name": name,
			},
		})
	}
	return out
}

func (s *stubProvider) ToolNames() []string { return s.tools }

func (s *stubProvider) Execute(_ context.Context, _, name, argsJSON string) (string, error) {
	return name + ":" + argsJSON, nil
}

func (s *stubProvider) Close() error {
	s.closed = true
	return nil
}

func TestRegistry_MultiProviderAndClassification(t *testing.T) {
	reg := NewRegistry()
	docs := &stubProvider{tools: []string{"list_docs", "read_doc"}}
	notes := &stubProvider{tools: []string{"list_notes", "read_note", "create_note", "append_note"}}

	if err := reg.Register("mcp-docs", docs); err != nil {
		t.Fatalf("register docs: %v", err)
	}
	if err := reg.Register("integrations-ts", notes); err != nil {
		t.Fatalf("register notes: %v", err)
	}

	if got := len(reg.ListTools()); got != 6 {
		t.Fatalf("expected 6 tools, got %d", got)
	}

	if reg.Classify("list_docs") != agent.ToolReadOnly || reg.Classify("read_note") != agent.ToolReadOnly {
		t.Fatal("expected read_only classification for list_docs/read_note")
	}
	if reg.Classify("create_note") != agent.ToolWrite || reg.Classify("append_note") != agent.ToolWrite {
		t.Fatal("expected write classification for create_note/append_note")
	}
	if reg.Classify("exec_shell") != agent.ToolDestructive {
		t.Fatal("expected fail-closed ToolDestructive for unknown tool")
	}

	out, err := reg.Execute(context.Background(), "trace-1", "create_note", `{"path":"a.md"}`)
	if err != nil || !strings.HasPrefix(out, "create_note:") {
		t.Fatalf("unexpected execute result: out=%q err=%v", out, err)
	}

	if err := reg.Register("dup", &stubProvider{tools: []string{"read_doc"}}); err == nil {
		t.Fatal("expected error for duplicate tool name")
	}

	if err := reg.Close(); err != nil {
		t.Fatalf("close failed: %v", err)
	}
	if !docs.closed || !notes.closed {
		t.Fatal("expected all providers to be closed")
	}
}
