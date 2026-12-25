package mcp

import (
	"bytes"
	"context"
	"encoding/json"
	"reflect"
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

type schemaStubProvider struct {
	defs  []any
	names []string
}

func (s *schemaStubProvider) ListTools() []any    { return s.defs }
func (s *schemaStubProvider) ToolNames() []string { return s.names }
func (s *schemaStubProvider) Execute(_ context.Context, _, name, argsJSON string) (string, error) {
	return name + ":" + argsJSON, nil
}
func (s *schemaStubProvider) Close() error { return nil }

func TestRegistry_ListToolsDeterministicOrderAndCanonicalJSON(t *testing.T) {
	makeDocs := func(reverse bool) *schemaStubProvider {
		listDoc := map[string]any{
			"type": "function",
			"function": map[string]any{
				"description": "List docs",
				"name":        "list_docs",
				"parameters": map[string]any{
					"type":       "object",
					"properties": map[string]any{},
				},
			},
		}
		readDoc := map[string]any{
			"function": map[string]any{
				"parameters": map[string]any{
					"required": []string{"path"},
					"properties": map[string]any{
						"path": map[string]any{"type": "string", "description": "doc path"},
					},
					"type": "object",
				},
				"name":        "read_doc",
				"description": "Read doc",
			},
			"type": "function",
		}
		if reverse {
			return &schemaStubProvider{defs: []any{readDoc, listDoc}, names: []string{"read_doc", "list_docs"}}
		}
		return &schemaStubProvider{defs: []any{listDoc, readDoc}, names: []string{"list_docs", "read_doc"}}
	}

	makeNotes := func(reverse bool) *schemaStubProvider {
		listNotes := map[string]any{
			"type":     "function",
			"function": map[string]any{"name": "list_notes", "description": "List notes"},
		}
		readNote := map[string]any{
			"type":     "function",
			"function": map[string]any{"name": "read_note", "description": "Read note"},
		}
		createNote := map[string]any{
			"type": "function",
			"function": map[string]any{
				"name":        "create_note",
				"description": "Create note",
				"parameters": map[string]any{
					"type":     "object",
					"required": []string{"path", "content"},
					"properties": map[string]any{
						"content": map[string]any{"type": "string"},
						"path":    map[string]any{"type": "string"},
					},
				},
			},
		}
		appendNote := map[string]any{
			"type": "function",
			"function": map[string]any{
				"name":        "append_note",
				"description": "Append note",
				"parameters": map[string]any{
					"required": []string{"content", "path"},
					"type":     "object",
					"properties": map[string]any{
						"path":    map[string]any{"type": "string"},
						"content": map[string]any{"type": "string"},
					},
				},
			},
		}
		if reverse {
			return &schemaStubProvider{
				defs:  []any{appendNote, createNote, readNote, listNotes},
				names: []string{"append_note", "create_note", "read_note", "list_notes"},
			}
		}
		return &schemaStubProvider{
			defs:  []any{listNotes, readNote, createNote, appendNote},
			names: []string{"list_notes", "read_note", "create_note", "append_note"},
		}
	}

	reg1 := NewRegistry()
	if err := reg1.Register("mcp-docs", makeDocs(false)); err != nil {
		t.Fatalf("reg1 register docs: %v", err)
	}
	if err := reg1.Register("integrations-ts", makeNotes(false)); err != nil {
		t.Fatalf("reg1 register notes: %v", err)
	}

	reg2 := NewRegistry()
	if err := reg2.Register("integrations-ts", makeNotes(true)); err != nil {
		t.Fatalf("reg2 register notes: %v", err)
	}
	if err := reg2.Register("mcp-docs", makeDocs(true)); err != nil {
		t.Fatalf("reg2 register docs: %v", err)
	}

	wantOrder := []string{"append_note", "create_note", "list_docs", "list_notes", "read_doc", "read_note"}
	if !reflect.DeepEqual(reg1.ToolNames(), wantOrder) {
		t.Fatalf("reg1 order mismatch: got %v want %v", reg1.ToolNames(), wantOrder)
	}
	if !reflect.DeepEqual(reg2.ToolNames(), wantOrder) {
		t.Fatalf("reg2 order mismatch: got %v want %v", reg2.ToolNames(), wantOrder)
	}

	b1, err := json.Marshal(reg1.ListTools())
	if err != nil {
		t.Fatalf("marshal reg1 tools: %v", err)
	}
	b2, err := json.Marshal(reg2.ListTools())
	if err != nil {
		t.Fatalf("marshal reg2 tools: %v", err)
	}
	b1Again, err := json.Marshal(reg1.ListTools())
	if err != nil {
		t.Fatalf("marshal reg1 tools again: %v", err)
	}
	if !bytes.Equal(b1, b2) || !bytes.Equal(b1, b1Again) {
		t.Fatalf("expected byte-for-byte identical tool schemas:\nreg1: %s\nreg2: %s", string(b1), string(b2))
	}

	// Verify create_note's required array is sorted lexicographically ("content","path").
	if !bytes.Contains(b1, []byte(`"required":["content","path"]`)) {
		t.Fatalf("expected canonical sorted required array in JSON: %s", string(b1))
	}
}
