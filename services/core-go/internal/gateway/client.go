package gateway

import (
	"bufio"
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"sort"
	"strings"
	"time"
)

// Message represents an OpenAI-compatible chat message.
type Message struct {
	Role       string     `json:"role"`
	Content    string     `json:"content,omitempty"`
	ToolCalls  []ToolCall `json:"tool_calls,omitempty"`
	ToolCallID string     `json:"tool_call_id,omitempty"`
	Name       string     `json:"name,omitempty"`
}

// ToolCall represents a model-requested tool invocation.
type ToolCall struct {
	ID       string       `json:"id"`
	Type     string       `json:"type"`
	Function ToolFunction `json:"function"`
}

// ToolFunction holds the tool name and JSON-encoded arguments.
type ToolFunction struct {
	Name      string `json:"name"`
	Arguments string `json:"arguments"`
}

// StreamOptions configures OpenAI-compatible SSE stream metadata.
type StreamOptions struct {
	IncludeUsage bool `json:"include_usage"`
}

// ChatRequest is the OpenAI-compatible /chat/completions request body.
type ChatRequest struct {
	Model         string         `json:"model"`
	Messages      []Message      `json:"messages"`
	Tools         []any          `json:"tools,omitempty"`
	Stream        bool           `json:"stream,omitempty"`
	StreamOptions *StreamOptions `json:"stream_options,omitempty"`
}

// ChatResponse is the OpenAI-compatible /chat/completions response body.
type ChatResponse struct {
	ID      string   `json:"id"`
	Model   string   `json:"model"`
	Choices []Choice `json:"choices"`
	Usage   Usage    `json:"usage,omitempty"`
}

// PromptTokensDetails reports token breakdowns (e.g. prompt caching) returned by OpenAI/LiteLLM gateways.
type PromptTokensDetails struct {
	CachedTokens int `json:"cached_tokens,omitempty"`
}

// Usage reports token consumption returned by OpenAI-compatible gateways.
type Usage struct {
	PromptTokens         int                  `json:"prompt_tokens"`
	CompletionTokens     int                  `json:"completion_tokens"`
	TotalTokens          int                  `json:"total_tokens"`
	PromptTokensDetails  *PromptTokensDetails `json:"prompt_tokens_details,omitempty"`
	CacheReadInputTokens int                  `json:"cache_read_input_tokens,omitempty"`
}

// CachedTokens returns cached prompt tokens from either prompt_tokens_details.cached_tokens
// or LiteLLM's alternative cache_read_input_tokens field.
func (u Usage) CachedTokens() int {
	if u.PromptTokensDetails != nil && u.PromptTokensDetails.CachedTokens > 0 {
		return u.PromptTokensDetails.CachedTokens
	}
	if u.CacheReadInputTokens > 0 {
		return u.CacheReadInputTokens
	}
	return 0
}

// Choice represents one completion candidate.
type Choice struct {
	Index        int     `json:"index"`
	Message      Message `json:"message"`
	FinishReason string  `json:"finish_reason"`
}

// Client calls the self-hosted AI Gateway (LiteLLM Proxy).
type Client struct {
	httpClient *http.Client
	baseURL    string
	apiKey     string
}

// NewClient creates an AI Gateway client targeting baseURL (e.g. http://ai-gateway:4000/v1).
func NewClient(baseURL, apiKey string, timeout time.Duration) *Client {
	return &Client{
		httpClient: &http.Client{Timeout: timeout},
		baseURL:    strings.TrimRight(baseURL, "/"),
		apiKey:     apiKey,
	}
}

// Chat sends a chat completion request to the AI Gateway.
func (c *Client) Chat(ctx context.Context, traceID string, req ChatRequest) (ChatResponse, error) {
	body, err := json.Marshal(req)
	if err != nil {
		return ChatResponse{}, fmt.Errorf("marshal chat request: %w", err)
	}

	endpoint := c.baseURL + "/chat/completions"
	httpReq, err := http.NewRequestWithContext(ctx, http.MethodPost, endpoint, bytes.NewReader(body))
	if err != nil {
		return ChatResponse{}, fmt.Errorf("build http request: %w", err)
	}

	httpReq.Header.Set("Content-Type", "application/json")
	if traceID != "" {
		httpReq.Header.Set("X-Jarvis-Trace-ID", traceID)
	}
	if c.apiKey != "" {
		httpReq.Header.Set("Authorization", "Bearer "+c.apiKey)
	}

	resp, err := c.httpClient.Do(httpReq)
	if err != nil {
		return ChatResponse{}, fmt.Errorf("call ai gateway: %w", err)
	}
	defer resp.Body.Close()

	respBytes, err := io.ReadAll(io.LimitReader(resp.Body, 2<<20))
	if err != nil {
		return ChatResponse{}, fmt.Errorf("read ai gateway response: %w", err)
	}

	if resp.StatusCode < 200 || resp.StatusCode >= 300 {
		return ChatResponse{}, fmt.Errorf("ai gateway returned status %d: %s", resp.StatusCode, strings.TrimSpace(string(respBytes)))
	}

	var chatResp ChatResponse
	if err := json.Unmarshal(respBytes, &chatResp); err != nil {
		return ChatResponse{}, fmt.Errorf("decode ai gateway response: %w", err)
	}
	if len(chatResp.Choices) == 0 {
		return ChatResponse{}, fmt.Errorf("ai gateway returned empty choices")
	}

	return chatResp, nil
}

type chatStreamChunk struct {
	ID      string              `json:"id"`
	Model   string              `json:"model"`
	Choices []chatStreamChoice  `json:"choices"`
	Usage   *Usage              `json:"usage,omitempty"`
}

type chatStreamChoice struct {
	Index        int             `json:"index"`
	Delta        chatStreamDelta `json:"delta"`
	FinishReason string          `json:"finish_reason"`
}

type chatStreamDelta struct {
	Role      string                `json:"role,omitempty"`
	Content   string                `json:"content,omitempty"`
	ToolCalls []chatStreamToolDelta `json:"tool_calls,omitempty"`
}

type chatStreamToolDelta struct {
	Index    int          `json:"index"`
	ID       string       `json:"id,omitempty"`
	Type     string       `json:"type,omitempty"`
	Function ToolFunction `json:"function"`
}

// ChatStream sends a streaming chat completion request (SSE) to the AI Gateway.
// It invokes onDelta for each non-empty text delta and returns the assembled ChatResponse.
func (c *Client) ChatStream(ctx context.Context, traceID string, req ChatRequest, onDelta func(string) error) (ChatResponse, error) {
	req.Stream = true
	req.StreamOptions = &StreamOptions{IncludeUsage: true}

	body, err := json.Marshal(req)
	if err != nil {
		return ChatResponse{}, fmt.Errorf("marshal chat stream request: %w", err)
	}

	endpoint := c.baseURL + "/chat/completions"
	httpReq, err := http.NewRequestWithContext(ctx, http.MethodPost, endpoint, bytes.NewReader(body))
	if err != nil {
		return ChatResponse{}, fmt.Errorf("build http request: %w", err)
	}

	httpReq.Header.Set("Content-Type", "application/json")
	httpReq.Header.Set("Accept", "text/event-stream")
	if traceID != "" {
		httpReq.Header.Set("X-Jarvis-Trace-ID", traceID)
	}
	if c.apiKey != "" {
		httpReq.Header.Set("Authorization", "Bearer "+c.apiKey)
	}

	resp, err := c.httpClient.Do(httpReq)
	if err != nil {
		return ChatResponse{}, fmt.Errorf("call ai gateway stream: %w", err)
	}
	defer resp.Body.Close()

	if resp.StatusCode < 200 || resp.StatusCode >= 300 {
		respBytes, _ := io.ReadAll(io.LimitReader(resp.Body, 64<<10))
		return ChatResponse{}, fmt.Errorf("ai gateway returned status %d: %s", resp.StatusCode, strings.TrimSpace(string(respBytes)))
	}

	// Graceful fallback if the gateway returns a non-streaming JSON payload.
	if strings.Contains(strings.ToLower(resp.Header.Get("Content-Type")), "application/json") {
		respBytes, err := io.ReadAll(io.LimitReader(resp.Body, 2<<20))
		if err != nil {
			return ChatResponse{}, fmt.Errorf("read ai gateway response: %w", err)
		}
		var chatResp ChatResponse
		if err := json.Unmarshal(respBytes, &chatResp); err != nil {
			return ChatResponse{}, fmt.Errorf("decode ai gateway response: %w", err)
		}
		if len(chatResp.Choices) == 0 {
			return ChatResponse{}, fmt.Errorf("ai gateway returned empty choices")
		}
		if err := ctx.Err(); err != nil {
			return ChatResponse{}, err
		}
		if onDelta != nil && len(chatResp.Choices[0].Message.ToolCalls) == 0 && chatResp.Choices[0].Message.Content != "" {
			if err := onDelta(chatResp.Choices[0].Message.Content); err != nil {
				return ChatResponse{}, err
			}
		}
		return chatResp, nil
	}

	var (
		respID       string
		respModel    string
		finishReason string
		usage        Usage
		contentBuf   strings.Builder
		toolCallsMap = make(map[int]*ToolCall)
		sawChunk     bool
	)

	partialResp := func() ChatResponse {
		return ChatResponse{
			ID:    respID,
			Model: respModel,
			Usage: usage,
		}
	}

	scanner := bufio.NewScanner(resp.Body)
	scanner.Buffer(make([]byte, 0, 64*1024), 2<<20)

	for scanner.Scan() {
		if err := ctx.Err(); err != nil {
			return partialResp(), err
		}
		line := strings.TrimSpace(scanner.Text())
		if line == "" || strings.HasPrefix(line, ":") {
			continue
		}
		if !strings.HasPrefix(line, "data:") {
			continue
		}
		data := strings.TrimSpace(strings.TrimPrefix(line, "data:"))
		if data == "[DONE]" {
			break
		}
		if data == "null" {
			continue
		}

		var chunk chatStreamChunk
		if err := json.Unmarshal([]byte(data), &chunk); err != nil {
			return partialResp(), fmt.Errorf("decode sse chunk: %w", err)
		}
		sawChunk = true

		if chunk.ID != "" {
			respID = chunk.ID
		}
		if chunk.Model != "" {
			respModel = chunk.Model
		}
		if chunk.Usage != nil {
			if chunk.Usage.PromptTokens > 0 {
				usage.PromptTokens = chunk.Usage.PromptTokens
			}
			if chunk.Usage.CompletionTokens > 0 {
				usage.CompletionTokens = chunk.Usage.CompletionTokens
			}
			if chunk.Usage.TotalTokens > 0 {
				usage.TotalTokens = chunk.Usage.TotalTokens
			}
			if sum := usage.PromptTokens + usage.CompletionTokens; sum > usage.TotalTokens {
				usage.TotalTokens = sum
			}
			if chunk.Usage.PromptTokensDetails != nil && chunk.Usage.PromptTokensDetails.CachedTokens > 0 {
				cp := *chunk.Usage.PromptTokensDetails
				usage.PromptTokensDetails = &cp
				usage.CacheReadInputTokens = 0
			} else if chunk.Usage.CacheReadInputTokens > 0 {
				usage.CacheReadInputTokens = chunk.Usage.CacheReadInputTokens
				usage.PromptTokensDetails = nil
			}
		}

		for _, ch := range chunk.Choices {
			if ch.Index != 0 {
				continue
			}
			if ch.FinishReason != "" {
				finishReason = ch.FinishReason
			}
			if ch.Delta.Content != "" {
				contentBuf.WriteString(ch.Delta.Content)
				if onDelta != nil {
					if err := onDelta(ch.Delta.Content); err != nil {
						return partialResp(), err
					}
				}
			}
			for _, td := range ch.Delta.ToolCalls {
				tc, exists := toolCallsMap[td.Index]
				if !exists {
					tc = &ToolCall{Type: "function"}
					toolCallsMap[td.Index] = tc
				}
				if td.ID != "" {
					tc.ID = td.ID
				}
				if td.Type != "" {
					tc.Type = td.Type
				}
				if td.Function.Name != "" {
					tc.Function.Name += td.Function.Name
				}
				if td.Function.Arguments != "" {
					tc.Function.Arguments += td.Function.Arguments
				}
			}
		}
	}

	if err := ctx.Err(); err != nil {
		return partialResp(), err
	}
	if err := scanner.Err(); err != nil {
		return partialResp(), fmt.Errorf("read ai gateway sse stream: %w", err)
	}
	if !sawChunk {
		return ChatResponse{}, fmt.Errorf("ai gateway returned empty sse stream")
	}

	var toolCalls []ToolCall
	if len(toolCallsMap) > 0 {
		indices := make([]int, 0, len(toolCallsMap))
		for idx := range toolCallsMap {
			indices = append(indices, idx)
		}
		sort.Ints(indices)
		toolCalls = make([]ToolCall, 0, len(indices))
		for _, idx := range indices {
			toolCalls = append(toolCalls, *toolCallsMap[idx])
		}
	}

	return ChatResponse{
		ID:    respID,
		Model: respModel,
		Choices: []Choice{
			{
				Index: 0,
				Message: Message{
					Role:      "assistant",
					Content:   contentBuf.String(),
					ToolCalls: toolCalls,
				},
				FinishReason: finishReason,
			},
		},
		Usage: usage,
	}, nil
}
