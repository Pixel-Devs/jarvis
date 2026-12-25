package agent

import (
	"context"
	"fmt"
	"log/slog"
	"strings"
	"sync"

	"jarvis/services/core-go/internal/gateway"
)

// DefaultSystemPrompt is the static prefix used for all V1 interactions to enable prompt caching.
const DefaultSystemPrompt = `You are Jarvis, a concise, accurate, local-first personal AI assistant running in a terminal environment.
Never claim to modify files or execute actions that were blocked or denied by the safety guard or approval gate. If a tool is blocked or denied, clearly inform the user and do not retry it automatically.
When documentation or notes tools (list_docs, read_doc, list_notes, read_note) are available, inspect the relevant files before answering instead of guessing.
Always reply in the same language as the user's message. Keep spoken responses concise and avoid excessive Markdown symbols (like ** or backticks) so text-to-speech sounds natural.
Keep answers direct, helpful, and easy to read in a terminal.`

// LLMClient abstracts the AI Gateway chat client.
type LLMClient interface {
	Chat(ctx context.Context, traceID string, req gateway.ChatRequest) (gateway.ChatResponse, error)
}

// StreamingLLMClient is optionally implemented by LLM clients that support SSE streaming.
type StreamingLLMClient interface {
	ChatStream(ctx context.Context, traceID string, req gateway.ChatRequest, onDelta func(string) error) (gateway.ChatResponse, error)
}

// SentenceCallback is invoked as soon as a complete sentence is ready during streaming.
type SentenceCallback func(seq int, sentence, model string, iterations int)

// ToolExecutor abstracts MCP tool discovery, access classification, and execution.
type ToolExecutor interface {
	ListTools() []any
	Classify(name string) ToolAccess
	Execute(ctx context.Context, traceID, name, argsJSON string) (string, error)
}

// Result contains the final agent response and execution metadata.
type Result struct {
	Text          string
	RemainingText string
	NextSeq       int
	Model         string
	Iterations    int
	Usage         gateway.Usage
}

// Orchestrator coordinates LLM calls, tool execution, and safety guards.
type Orchestrator struct {
	llm       LLMClient
	tools     ToolExecutor
	guard     *Guard
	confirmer Confirmer
	model     string
	logger    *slog.Logger
}

// NewOrchestrator constructs an Orchestrator. tools may be nil when no MCP servers are attached.
func NewOrchestrator(llm LLMClient, tools ToolExecutor, guard *Guard, model string, logger *slog.Logger) *Orchestrator {
	if logger == nil {
		logger = slog.Default()
	}
	return &Orchestrator{
		llm:    llm,
		tools:  tools,
		guard:  guard,
		model:  model,
		logger: logger,
	}
}

// WithConfirmer attaches an Approval Gate Confirmer for write/destructive tools in read_write mode.
func (o *Orchestrator) WithConfirmer(c Confirmer) *Orchestrator {
	o.confirmer = c
	return o
}

// HandleText processes a user text prompt under a per-trace circuit breaker and read-only guard.
func (o *Orchestrator) HandleText(ctx context.Context, traceID, userText string) (Result, error) {
	return o.HandleTextStream(ctx, traceID, userText, nil)
}

// HandleTextStream processes a user text prompt, streaming complete sentences via onSentence when supported.
func (o *Orchestrator) HandleTextStream(ctx context.Context, traceID, userText string, onSentence SentenceCallback) (Result, error) {
	messages := []gateway.Message{
		{Role: "system", Content: DefaultSystemPrompt},
		{Role: "user", Content: userText},
	}

	var toolDefs []any
	if o.tools != nil {
		toolDefs = o.tools.ListTools()
	}

	breaker := o.guard.NewTraceBreaker(traceID)
	var totalUsage gateway.Usage
	lastModel := o.model
	seq := 0
	streamClient, canStream := o.llm.(StreamingLLMClient)

	for {
		req := gateway.ChatRequest{
			Model:    o.model,
			Messages: messages,
			Tools:    toolDefs,
		}

		var (
			resp     gateway.ChatResponse
			err      error
			splitter *SentenceSplitter
		)

		if onSentence != nil && canStream {
			splitter = NewSentenceSplitter()
			resp, err = streamClient.ChatStream(ctx, traceID, req, func(delta string) error {
				if ctxErr := ctx.Err(); ctxErr != nil {
					return ctxErr
				}
				for _, sentence := range splitter.Push(delta) {
					if ctxErr := ctx.Err(); ctxErr != nil {
						return ctxErr
					}
					onSentence(seq, sentence, lastModel, breaker.Count())
					seq++
				}
				return nil
			})
		} else {
			resp, err = o.llm.Chat(ctx, traceID, req)
		}

		if err != nil {
			return Result{Model: lastModel, NextSeq: seq, Iterations: breaker.Count(), Usage: totalUsage}, err
		}
		if ctxErr := ctx.Err(); ctxErr != nil {
			return Result{Model: lastModel, NextSeq: seq, Iterations: breaker.Count(), Usage: totalUsage}, ctxErr
		}

		totalUsage.PromptTokens += resp.Usage.PromptTokens
		totalUsage.CompletionTokens += resp.Usage.CompletionTokens
		if resp.Usage.TotalTokens > 0 {
			totalUsage.TotalTokens += resp.Usage.TotalTokens
		} else {
			totalUsage.TotalTokens += resp.Usage.PromptTokens + resp.Usage.CompletionTokens
		}
		if resp.Model != "" {
			lastModel = resp.Model
		}

		msg := resp.Choices[0].Message

		if len(msg.ToolCalls) == 0 {
			clean := stripThinking(msg.Content)
			rem := clean
			if splitter != nil {
				rem = splitter.Flush()
			}
			return Result{
				Text:          clean,
				RemainingText: rem,
				NextSeq:       seq,
				Model:         lastModel,
				Iterations:    breaker.Count(),
				Usage:         totalUsage,
			}, nil
		}

		iter, err := breaker.Next()
		if err != nil {
			o.logger.Warn("circuit breaker tripped", "trace_id", traceID, "iterations", iter, "error", err)
			return Result{Model: lastModel, NextSeq: seq, Iterations: iter, Usage: totalUsage}, err
		}

		messages = append(messages, msg)

		if o.tools == nil {
			return Result{Model: lastModel, NextSeq: seq, Iterations: iter, Usage: totalUsage}, fmt.Errorf("model requested tool execution without configured MCP tools")
		}

		type plannedCall struct {
			tc           gateway.ToolCall
			access       ToolAccess
			needsConfirm bool
		}

		planned := make([]plannedCall, len(msg.ToolCalls))
		for i, tc := range msg.ToolCalls {
			access := o.tools.Classify(tc.Function.Name)
			needsConfirm, authErr := o.guard.RequiresConfirmation(tc.Function.Name, access)
			if authErr != nil {
				o.logger.Warn("tool blocked by guard", "trace_id", traceID, "tool", tc.Function.Name, "access", access, "error", authErr)
				return Result{Model: lastModel, NextSeq: seq, Iterations: iter, Usage: totalUsage}, authErr
			}
			if needsConfirm && o.confirmer == nil {
				o.logger.Warn("tool blocked: no approval gate configured", "trace_id", traceID, "tool", tc.Function.Name, "access", access)
				return Result{Model: lastModel, NextSeq: seq, Iterations: iter, Usage: totalUsage}, fmt.Errorf("%w (%s)", ErrConfirmationRequired, tc.Function.Name)
			}
			planned[i] = plannedCall{
				tc:           tc,
				access:       access,
				needsConfirm: needsConfirm,
			}
		}

		if ctxErr := ctx.Err(); ctxErr != nil {
			return Result{Model: lastModel, NextSeq: seq, Iterations: iter, Usage: totalUsage}, ctxErr
		}

		outputs := make([]string, len(planned))
		var roWG sync.WaitGroup

		for i, item := range planned {
			if item.needsConfirm {
				continue
			}
			idx := i
			tc := item.tc
			roWG.Add(1)
			go func() {
				defer roWG.Done()
				o.logger.Info("executing mcp tool", "trace_id", traceID, "tool", tc.Function.Name, "access", item.access, "iteration", iter)
				out, execErr := o.tools.Execute(ctx, traceID, tc.Function.Name, tc.Function.Arguments)
				if execErr != nil {
					out = fmt.Sprintf("tool error: %v", execErr)
				}
				outputs[idx] = out
			}()
		}

		for i, item := range planned {
			if !item.needsConfirm {
				continue
			}
			if ctxErr := ctx.Err(); ctxErr != nil {
				roWG.Wait()
				return Result{Model: lastModel, NextSeq: seq, Iterations: iter, Usage: totalUsage}, ctxErr
			}
			tc := item.tc
			dec, confErr := o.confirmer.RequestApproval(ctx, ConfirmRequest{
				TraceID:  traceID,
				Tool:     tc.Function.Name,
				Access:   item.access,
				ArgsJSON: tc.Function.Arguments,
			})
			o.logger.Info("approval gate resolved",
				"trace_id", traceID,
				"confirm_id", dec.ConfirmID,
				"tool", tc.Function.Name,
				"access", item.access,
				"decision", dec.Decision,
				"iteration", iter,
			)
			if confErr != nil || !dec.Approved {
				if ctx.Err() != nil {
					roWG.Wait()
					return Result{Model: lastModel, NextSeq: seq, Iterations: iter, Usage: totalUsage}, ctx.Err()
				}
				reason := dec.Reason
				if reason == "" && confErr != nil {
					reason = confErr.Error()
				}
				outputs[i] = fmt.Sprintf("tool blocked by approval gate (%s): %s. Do not retry this tool call.", dec.Decision, reason)
				continue
			}

			if ctxErr := ctx.Err(); ctxErr != nil {
				roWG.Wait()
				return Result{Model: lastModel, NextSeq: seq, Iterations: iter, Usage: totalUsage}, ctxErr
			}

			o.logger.Info("executing gated mcp tool",
				"trace_id", traceID,
				"confirm_id", dec.ConfirmID,
				"tool", tc.Function.Name,
				"access", item.access,
				"decision", dec.Decision,
				"iteration", iter,
			)
			out, execErr := o.tools.Execute(ctx, traceID, tc.Function.Name, tc.Function.Arguments)
			if execErr != nil {
				if ctxErr := ctx.Err(); ctxErr != nil {
					roWG.Wait()
					return Result{Model: lastModel, NextSeq: seq, Iterations: iter, Usage: totalUsage}, ctxErr
				}
				out = fmt.Sprintf("tool error: %v", execErr)
			}
			outputs[i] = out
		}

		roWG.Wait()

		if err := ctx.Err(); err != nil {
			return Result{Model: lastModel, NextSeq: seq, Iterations: iter, Usage: totalUsage}, err
		}

		for i, tc := range msg.ToolCalls {
			messages = append(messages, gateway.Message{
				Role:       "tool",
				ToolCallID: tc.ID,
				Name:       tc.Function.Name,
				Content:    outputs[i],
			})
		}
	}
}

func stripThinking(s string) string {
	if idx := strings.LastIndex(s, "</think>"); idx != -1 {
		return strings.TrimSpace(s[idx+len("</think>"):])
	}
	return strings.TrimSpace(s)
}
