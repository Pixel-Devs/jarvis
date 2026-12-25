package gateway

import (
	"context"
	"encoding/json"
	"errors"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"
)

func TestClient_Chat_Success(t *testing.T) {
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path != "/v1/chat/completions" {
			t.Fatalf("unexpected path: %s", r.URL.Path)
		}
		if got := r.Header.Get("Authorization"); got != "Bearer sk-test" {
			t.Fatalf("unexpected Authorization header: %q", got)
		}
		if got := r.Header.Get("X-Jarvis-Trace-ID"); got != "trace-abc" {
			t.Fatalf("unexpected X-Jarvis-Trace-ID header: %q", got)
		}

		var req ChatRequest
		if err := json.NewDecoder(r.Body).Decode(&req); err != nil {
			t.Fatalf("decode request: %v", err)
		}
		if req.Model != "jarvis-fast" {
			t.Fatalf("expected model jarvis-fast, got %q", req.Model)
		}

		w.Header().Set("Content-Type", "application/json")
		_, _ = w.Write([]byte(`{
			"id": "chatcmpl-1",
			"model": "ollama/qwen3:4b",
			"choices": [{"index": 0, "message": {"role": "assistant", "content": "Hello!"}, "finish_reason": "stop"}],
			"usage": {"prompt_tokens": 42, "completion_tokens": 13, "total_tokens": 55}
		}`))
	}))
	defer srv.Close()

	client := NewClient(srv.URL+"/v1", "sk-test", 5*time.Second)
	resp, err := client.Chat(context.Background(), "trace-abc", ChatRequest{
		Model:    "jarvis-fast",
		Messages: []Message{{Role: "user", Content: "Hi"}},
	})
	if err != nil {
		t.Fatalf("expected no error, got %v", err)
	}
	if resp.Model != "ollama/qwen3:4b" {
		t.Fatalf("unexpected model: %q", resp.Model)
	}
	if resp.Choices[0].Message.Content != "Hello!" {
		t.Fatalf("unexpected content: %q", resp.Choices[0].Message.Content)
	}
	if resp.Usage.PromptTokens != 42 || resp.Usage.CompletionTokens != 13 || resp.Usage.TotalTokens != 55 {
		t.Fatalf("unexpected usage: %+v", resp.Usage)
	}
}

func TestClient_Chat_WithoutUsage(t *testing.T) {
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		_, _ = w.Write([]byte(`{
			"id": "chatcmpl-2",
			"model": "gemini/gemini-3.5-flash-lite",
			"choices": [{"index": 0, "message": {"role": "assistant", "content": "Hi"}, "finish_reason": "stop"}]
		}`))
	}))
	defer srv.Close()

	client := NewClient(srv.URL+"/v1", "sk-test", 5*time.Second)
	resp, err := client.Chat(context.Background(), "trace-no-usage", ChatRequest{
		Model:    "jarvis-fast",
		Messages: []Message{{Role: "user", Content: "Hi"}},
	})
	if err != nil {
		t.Fatalf("expected no error, got %v", err)
	}
	if resp.Usage != (Usage{}) {
		t.Fatalf("expected zero usage, got %+v", resp.Usage)
	}
}

func TestClient_Chat_Non200(t *testing.T) {
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		http.Error(w, "upstream error", http.StatusBadGateway)
	}))
	defer srv.Close()

	client := NewClient(srv.URL+"/v1", "sk-test", 5*time.Second)
	_, err := client.Chat(context.Background(), "trace-err", ChatRequest{
		Model:    "jarvis-fast",
		Messages: []Message{{Role: "user", Content: "Hi"}},
	})
	if err == nil || !strings.Contains(err.Error(), "status 502") {
		t.Fatalf("expected status 502 error, got %v", err)
	}
}

func TestClient_ChatStream_TextAndUsage(t *testing.T) {
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if got := r.Header.Get("X-Jarvis-Trace-ID"); got != "trace-stream-1" {
			t.Fatalf("unexpected X-Jarvis-Trace-ID: %q", got)
		}
		var req ChatRequest
		if err := json.NewDecoder(r.Body).Decode(&req); err != nil {
			t.Fatalf("decode request: %v", err)
		}
		if !req.Stream || req.StreamOptions == nil || !req.StreamOptions.IncludeUsage {
			t.Fatalf("expected stream=true and stream_options.include_usage=true, got %+v", req)
		}

		w.Header().Set("Content-Type", "text/event-stream")
		chunks := []string{
			`data: {"id":"cmpl-1","model":"gemini/gemini-3.5-flash-lite","choices":[{"index":0,"delta":{"role":"assistant","content":"Hello "}}]}`,
			`data: {"id":"cmpl-1","model":"gemini/gemini-3.5-flash-lite","choices":[{"index":0,"delta":{"content":"world!"}}]}`,
			`data: {"id":"cmpl-1","model":"gemini/gemini-3.5-flash-lite","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}`,
			`data: {"id":"cmpl-1","model":"gemini/gemini-3.5-flash-lite","choices":[],"usage":{"prompt_tokens":30,"completion_tokens":12,"total_tokens":42}}`,
			`data: [DONE]`,
		}
		for _, c := range chunks {
			_, _ = w.Write([]byte(c + "\n\n"))
		}
	}))
	defer srv.Close()

	client := NewClient(srv.URL+"/v1", "sk-test", 5*time.Second)
	var deltas []string
	resp, err := client.ChatStream(context.Background(), "trace-stream-1", ChatRequest{
		Model:    "jarvis-fast",
		Messages: []Message{{Role: "user", Content: "Hi"}},
	}, func(delta string) error {
		deltas = append(deltas, delta)
		return nil
	})
	if err != nil {
		t.Fatalf("expected no error, got %v", err)
	}
	if strings.Join(deltas, "") != "Hello world!" {
		t.Fatalf("unexpected deltas: %v", deltas)
	}
	if resp.Choices[0].Message.Content != "Hello world!" {
		t.Fatalf("unexpected assembled content: %q", resp.Choices[0].Message.Content)
	}
	if resp.Model != "gemini/gemini-3.5-flash-lite" {
		t.Fatalf("unexpected model: %q", resp.Model)
	}
	if resp.Usage.PromptTokens != 30 || resp.Usage.CompletionTokens != 12 || resp.Usage.TotalTokens != 42 {
		t.Fatalf("unexpected usage: %+v", resp.Usage)
	}
}

func TestClient_ChatStream_ToolCalls(t *testing.T) {
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "text/event-stream")
		chunks := []string{
			`data: {"id":"cmpl-tc","model":"jarvis-fast","choices":[{"index":0,"delta":{"role":"assistant","tool_calls":[{"index":0,"id":"call-1","type":"function","function":{"name":"read_doc","arguments":"{\"path\":"}}]}}]}`,
			`data: {"id":"cmpl-tc","model":"jarvis-fast","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"ROADMAP.md\"}"}}]}}]}`,
			`data: {"id":"cmpl-tc","model":"jarvis-fast","choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":20,"completion_tokens":10,"total_tokens":30}}`,
			`data: [DONE]`,
		}
		for _, c := range chunks {
			_, _ = w.Write([]byte(c + "\n\n"))
		}
	}))
	defer srv.Close()

	client := NewClient(srv.URL+"/v1", "sk-test", 5*time.Second)
	resp, err := client.ChatStream(context.Background(), "trace-tc", ChatRequest{
		Model:    "jarvis-fast",
		Messages: []Message{{Role: "user", Content: "Read roadmap"}},
	}, nil)
	if err != nil {
		t.Fatalf("expected no error, got %v", err)
	}
	if len(resp.Choices[0].Message.ToolCalls) != 1 {
		t.Fatalf("expected 1 tool call, got %d", len(resp.Choices[0].Message.ToolCalls))
	}
	tc := resp.Choices[0].Message.ToolCalls[0]
	if tc.ID != "call-1" || tc.Function.Name != "read_doc" || tc.Function.Arguments != `{"path":"ROADMAP.md"}` {
		t.Fatalf("unexpected reassembled tool call: %+v", tc)
	}
}

func TestClient_ChatStream_CancelsStalledStream(t *testing.T) {
	started := make(chan struct{})
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "text/event-stream")
		flusher, _ := w.(http.Flusher)
		_, _ = w.Write([]byte(`data: {"id":"cmpl-c","model":"jarvis-fast","choices":[{"index":0,"delta":{"content":"Hi"}}]}` + "\n\n"))
		if flusher != nil {
			flusher.Flush()
		}
		close(started)
		<-r.Context().Done()
	}))
	defer srv.Close()

	client := NewClient(srv.URL+"/v1", "sk-test", 5*time.Second)
	ctx, cancel := context.WithCancel(context.Background())
	go func() {
		<-started
		cancel()
	}()

	_, err := client.ChatStream(ctx, "trace-cancel-sse", ChatRequest{
		Model:    "jarvis-fast",
		Messages: []Message{{Role: "user", Content: "Stream"}},
	}, nil)
	if !errors.Is(err, context.Canceled) {
		t.Fatalf("expected context.Canceled, got %v", err)
	}
}
