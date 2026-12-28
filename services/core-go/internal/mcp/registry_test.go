package mcp

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"reflect"
	"strings"
	"testing"

	"jarvis/services/core-go/internal/agent"
	"jarvis/services/core-go/internal/gateway"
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

func TestCanonicalizeParameters_DataKeywordsLargeIntsAndValidation(t *testing.T) {
	// Data-bearing keywords must NOT sort "required", while schema-level "required"
	// and "dependentRequired" must sort, and large >2^53 integers must stay exact.
	raw := `{
		"type": "object",
		"required": ["zeta", "alpha"],
		"dependentRequired": {"alpha": ["z", "a"]},
		"properties": {
			"big": {"type": "integer", "maximum": 9007199254740993},
			"filter": {
				"type": "object",
				"const": {"required": ["b", "a"]},
				"default": {"required": ["d", "c"]},
				"enum": [{"required": ["f", "e"]}],
				"examples": [{"required": ["h", "g"]}]
			},
			"required": {"type": "array", "items": {"type": "string"}}
		},
		"additionalProperties": false
	}`
	canon, err := canonicalizeParameters(json.RawMessage(raw))
	if err != nil {
		t.Fatalf("canonicalizeParameters failed: %v", err)
	}
	s := string(canon)
	for _, want := range []string{
		`"required":["alpha","zeta"]`,
		`"dependentRequired":{"alpha":["a","z"]}`,
		`"maximum":9007199254740993`,
		`"const":{"required":["b","a"]}`,
		`"default":{"required":["d","c"]}`,
		`"enum":[{"required":["f","e"]}]`,
		`"examples":[{"required":["h","g"]}]`,
	} {
		if !strings.Contains(s, want) {
			t.Fatalf("expected %s in canonical schema JSON: %s", want, s)
		}
	}

	if _, err := canonicalizeParameters(json.RawMessage(`["not-an-object"]`)); err == nil {
		t.Fatal("expected error for non-object JSON schema")
	}
	if _, err := canonicalizeParameters(json.RawMessage(`{invalid`)); err == nil {
		t.Fatal("expected error for malformed JSON schema")
	}
}

func TestRegistry_RejectsDuplicateOrMismatchedToolsAndClonesParameters(t *testing.T) {
	reg := NewRegistry()
	base := &schemaStubProvider{
		names: []string{"alpha"},
		defs: []any{
			map[string]any{
				"type": "function",
				"function": map[string]any{
					"name":       "alpha",
					"parameters": map[string]any{"type": "object", "required": []string{"b", "a"}},
				},
			},
		},
	}
	if err := reg.Register("base", base); err != nil {
		t.Fatalf("register base: %v", err)
	}

	// Intra-provider duplicate in ListTools must fail cleanly without mutating reg.
	dupList := &schemaStubProvider{
		names: []string{"beta"},
		defs: []any{
			map[string]any{"type": "function", "function": map[string]any{"name": "beta"}},
			map[string]any{"type": "function", "function": map[string]any{"name": "beta"}},
		},
	}
	if err := reg.Register("dup-list", dupList); err == nil {
		t.Fatal("expected error for duplicate entry in ListTools")
	}

	// ToolNames/ListTools mismatch must fail cleanly without mutating reg.
	mismatch := &schemaStubProvider{
		names: []string{"gamma"},
		defs:  []any{map[string]any{"type": "function", "function": map[string]any{"name": "delta"}}},
	}
	if err := reg.Register("mismatch", mismatch); err == nil {
		t.Fatal("expected error for ToolNames/ListTools mismatch")
	}

	if !reflect.DeepEqual(reg.ToolNames(), []string{"alpha"}) {
		t.Fatalf("registry mutated after failed Register calls: %v", reg.ToolNames())
	}

	// Mutating returned ToolDefinition.Parameters must not corrupt cached copy.
	tools := reg.ListTools()
	td := tools[0].(ToolDefinition)
	td.Function.Parameters[0] = 'X'
	toolsAgain := reg.ListTools()
	tdAgain := toolsAgain[0].(ToolDefinition)
	if tdAgain.Function.Parameters[0] != '{' {
		t.Fatalf("expected cloned Parameters slice, got %q", string(tdAgain.Function.Parameters))
	}
}

type fakeLLM struct {
	responses []gateway.ChatResponse
	idx       int
}

func (f *fakeLLM) Chat(_ context.Context, _ string, _ gateway.ChatRequest) (gateway.ChatResponse, error) {
	if f.idx >= len(f.responses) {
		return gateway.ChatResponse{}, errors.New("unexpected extra LLM call")
	}
	resp := f.responses[f.idx]
	f.idx++
	return resp, nil
}

type fakeConfirmer struct {
	approve bool
	calls   []agent.ConfirmRequest
}

func (c *fakeConfirmer) RequestApproval(_ context.Context, req agent.ConfirmRequest) (agent.ConfirmDecision, error) {
	c.calls = append(c.calls, req)
	if c.approve {
		return agent.ConfirmDecision{
			ConfirmID: "confirm-v17",
			Approved:  true,
			Decision:  "approve",
		}, nil
	}
	return agent.ConfirmDecision{
		ConfirmID: "confirm-v17",
		Approved:  false,
		Decision:  "deny",
		Reason:    "user denied",
	}, agent.ErrConfirmationDenied
}

type countingProvider struct {
	tools []string
	calls []string
}

func (c *countingProvider) ListTools() []any {
	out := make([]any, 0, len(c.tools))
	for _, name := range c.tools {
		out = append(out, map[string]any{
			"type": "function",
			"function": map[string]any{
				"name": name,
			},
		})
	}
	return out
}

func (c *countingProvider) ToolNames() []string { return c.tools }

func (c *countingProvider) Execute(_ context.Context, _, name, argsJSON string) (string, error) {
	c.calls = append(c.calls, name)
	return name + ":" + argsJSON, nil
}

func (c *countingProvider) Close() error { return nil }

func TestRegistry_V17ConnectorsPolicyOrderingAndApprovalGates(t *testing.T) {
	docsTools := []string{"read_doc", "list_docs"}
	integrationsTools := []string{
		"trigger_n8n_webhook",
		"send_whatsapp_message",
		"send_gmail_message",
		"read_note",
		"list_notes",
		"list_connectors",
		"create_note",
		"create_calendar_event",
		"append_note",
	}

	reg1 := NewRegistry()
	intProv := &countingProvider{tools: integrationsTools}
	if err := reg1.Register("mcp-docs", &stubProvider{tools: []string{"list_docs", "read_doc"}}); err != nil {
		t.Fatalf("reg1 docs: %v", err)
	}
	if err := reg1.Register("integrations-ts", intProv); err != nil {
		t.Fatalf("reg1 integrations: %v", err)
	}

	reg2 := NewRegistry()
	revInt := make([]string, len(integrationsTools))
	for i := range integrationsTools {
		revInt[i] = integrationsTools[len(integrationsTools)-1-i]
	}
	if err := reg2.Register("integrations-ts", &stubProvider{tools: revInt}); err != nil {
		t.Fatalf("reg2 integrations: %v", err)
	}
	if err := reg2.Register("mcp-docs", &stubProvider{tools: docsTools}); err != nil {
		t.Fatalf("reg2 docs: %v", err)
	}

	wantEleven := []string{
		"append_note",
		"create_calendar_event",
		"create_note",
		"list_connectors",
		"list_docs",
		"list_notes",
		"read_doc",
		"read_note",
		"send_gmail_message",
		"send_whatsapp_message",
		"trigger_n8n_webhook",
	}
	if !reflect.DeepEqual(reg1.ToolNames(), wantEleven) {
		t.Fatalf("reg1 11-tool order mismatch: got %v want %v", reg1.ToolNames(), wantEleven)
	}
	if !reflect.DeepEqual(reg2.ToolNames(), wantEleven) {
		t.Fatalf("reg2 11-tool order mismatch: got %v want %v", reg2.ToolNames(), wantEleven)
	}

	b1, err := json.Marshal(reg1.ListTools())
	if err != nil {
		t.Fatalf("marshal reg1: %v", err)
	}
	b2, err := json.Marshal(reg2.ListTools())
	if err != nil {
		t.Fatalf("marshal reg2: %v", err)
	}
	if !bytes.Equal(b1, b2) {
		t.Fatalf("expected byte-identical 11-tool schema JSON across registration orders")
	}

	// Verify V1.7 classifications & fail-closed default.
	cases := []struct {
		tool string
		want agent.ToolAccess
	}{
		{"list_connectors", agent.ToolReadOnly},
		{"trigger_n8n_webhook", agent.ToolWrite},
		{"create_calendar_event", agent.ToolWrite},
		{"send_gmail_message", agent.ToolDestructive},
		{"send_whatsapp_message", agent.ToolDestructive},
		{"unlisted_external_tool", agent.ToolDestructive},
	}
	for _, tc := range cases {
		if got := reg1.Classify(tc.tool); got != tc.want {
			t.Fatalf("Classify(%q) = %q, want %q", tc.tool, got, tc.want)
		}
	}

	// 1. JARVIS_MODE=read_only allows list_connectors and immediately blocks write/destructive connectors.
	roGuard := agent.NewGuard("read_only", 6)
	if needs, err := roGuard.RequiresConfirmation("list_connectors", reg1.Classify("list_connectors")); err != nil || needs {
		t.Fatalf("list_connectors should run directly in read_only: needs=%v err=%v", needs, err)
	}
	for _, mutating := range []string{
		"trigger_n8n_webhook",
		"create_calendar_event",
		"send_gmail_message",
		"send_whatsapp_message",
	} {
		llm := &fakeLLM{
			responses: []gateway.ChatResponse{
				{
					Model: "jarvis-fast",
					Choices: []gateway.Choice{
						{
							Message: gateway.Message{
								Role: "assistant",
								ToolCalls: []gateway.ToolCall{
									{
										ID:   "tc-1",
										Type: "function",
										Function: gateway.ToolFunction{
											Name:      mutating,
											Arguments: `{}`,
										},
									},
								},
							},
						},
					},
				},
			},
		}
		orch := agent.NewOrchestrator(llm, reg1, roGuard, "jarvis-fast", nil)
		_, execErr := orch.HandleText(context.Background(), "trace-ro-"+mutating, "run "+mutating)
		if !errors.Is(execErr, agent.ErrReadOnlyMode) {
			t.Fatalf("expected ErrReadOnlyMode for %s in read_only, got %v", mutating, execErr)
		}
	}
	if len(intProv.calls) != 0 {
		t.Fatalf("expected 0 executions in read_only, got %v", intProv.calls)
	}

	// 2. JARVIS_MODE=read_write enforces Approval Gate for write & destructive connectors (approve + deny).
	rwGuard := agent.NewGuard("read_write", 6)
	for _, mutating := range []string{"trigger_n8n_webhook", "create_calendar_event", "send_whatsapp_message"} {
		conf := &fakeConfirmer{approve: true}
		llm := &fakeLLM{
			responses: []gateway.ChatResponse{
				{
					Model: "jarvis-fast",
					Choices: []gateway.Choice{
						{
							Message: gateway.Message{
								Role: "assistant",
								ToolCalls: []gateway.ToolCall{
									{
										ID:   "tc-rw",
										Type: "function",
										Function: gateway.ToolFunction{
											Name:      mutating,
											Arguments: `{"to":"+5511999999999","message":"ok"}`,
										},
									},
								},
							},
						},
					},
				},
				{
					Model: "jarvis-fast",
					Choices: []gateway.Choice{
						{Message: gateway.Message{Role: "assistant", Content: "Done."}},
					},
				},
			},
		}
		orch := agent.NewOrchestrator(llm, reg1, rwGuard, "jarvis-fast", nil).WithConfirmer(conf)
		res, execErr := orch.HandleText(context.Background(), "trace-rw-"+mutating, "run "+mutating)
		if execErr != nil || res.Text != "Done." {
			t.Fatalf("expected approved execution for %s, got res=%q err=%v", mutating, res.Text, execErr)
		}
		if len(conf.calls) != 1 || conf.calls[0].Tool != mutating || conf.calls[0].Access != ClassifyTool(mutating) {
			t.Fatalf("expected 1 approval gate call for %s, got %+v", mutating, conf.calls)
		}
	}
	if len(intProv.calls) != 3 {
		t.Fatalf("expected 3 approved executions, got %v", intProv.calls)
	}

	// Deny path must NOT execute the connector.
	denyConf := &fakeConfirmer{approve: false}
	denyLLM := &fakeLLM{
		responses: []gateway.ChatResponse{
			{
				Model: "jarvis-fast",
				Choices: []gateway.Choice{
					{
						Message: gateway.Message{
							Role: "assistant",
							ToolCalls: []gateway.ToolCall{
								{
									ID:   "tc-deny",
									Type: "function",
									Function: gateway.ToolFunction{
										Name:      "send_gmail_message",
										Arguments: `{"to":"user@example.com","subject":"Hi","body":"No"}`,
									},
								},
							},
						},
					},
				},
			},
			{
				Model: "jarvis-fast",
				Choices: []gateway.Choice{
					{Message: gateway.Message{Role: "assistant", Content: "Blocked as requested."}},
				},
			},
		},
	}
	denyOrch := agent.NewOrchestrator(denyLLM, reg1, rwGuard, "jarvis-fast", nil).WithConfirmer(denyConf)
	denyRes, denyErr := denyOrch.HandleText(context.Background(), "trace-rw-deny", "send mail")
	if denyErr != nil || denyRes.Text != "Blocked as requested." {
		t.Fatalf("unexpected deny flow result: res=%q err=%v", denyRes.Text, denyErr)
	}
	if len(denyConf.calls) != 1 || denyConf.calls[0].Tool != "send_gmail_message" {
		t.Fatalf("expected 1 approval gate call for send_gmail_message, got %+v", denyConf.calls)
	}
	if len(intProv.calls) != 3 {
		t.Fatalf("denied tool must not execute, got calls=%v", intProv.calls)
	}
}
