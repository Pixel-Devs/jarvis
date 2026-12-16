package gateway

import (
	"context"
	"encoding/json"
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
