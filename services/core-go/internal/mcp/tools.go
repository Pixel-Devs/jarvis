package mcp

import (
	"bytes"
	"encoding/json"
	"fmt"
	"sort"
	"strings"
)

// ToolDefinition is a typed OpenAI-compatible tool schema whose field order is fixed
// to keep prompt prefixes byte-for-byte deterministic across calls and restarts.
type ToolDefinition struct {
	Type     string             `json:"type"`
	Function FunctionDefinition `json:"function"`
}

// FunctionDefinition holds the canonical function metadata for a ToolDefinition.
type FunctionDefinition struct {
	Name        string          `json:"name"`
	Description string          `json:"description,omitempty"`
	Parameters  json.RawMessage `json:"parameters,omitempty"`
}

// canonicalizeParameters encodes raw schema data as deterministic JSON where all object
// keys and schema-level "required" string arrays are sorted lexicographically.
// Numbers are decoded with UseNumber() to preserve integers > 2^53.
// Data-bearing keywords ("const", "default", "enum", "examples") and map-of-subschemas
// keys ("properties", "patternProperties", "$defs", "definitions") are handled safely.
func canonicalizeParameters(raw any) (json.RawMessage, error) {
	if raw == nil {
		return nil, nil
	}
	encoded, err := json.Marshal(raw)
	if err != nil {
		return nil, fmt.Errorf("marshal tool parameters: %w", err)
	}
	trimmed := bytes.TrimSpace(encoded)
	if len(trimmed) == 0 || bytes.Equal(trimmed, []byte("null")) {
		return nil, nil
	}

	var generic any
	dec := json.NewDecoder(bytes.NewReader(trimmed))
	dec.UseNumber()
	if err := dec.Decode(&generic); err != nil {
		return nil, fmt.Errorf("decode tool parameters: %w", err)
	}
	if _, isObj := generic.(map[string]any); !isObj {
		return nil, fmt.Errorf("tool parameters schema must be a JSON object")
	}

	normalizeSchemaNode(generic)

	normalized, err := json.Marshal(generic)
	if err != nil {
		return nil, fmt.Errorf("re-encode canonical tool parameters: %w", err)
	}
	return json.RawMessage(normalized), nil
}

func isDataBearingKeyword(key string) bool {
	switch key {
	case "const", "default", "enum", "examples":
		return true
	default:
		return false
	}
}

func isSubschemaMapKeyword(key string) bool {
	switch key {
	case "properties", "patternProperties", "$defs", "definitions":
		return true
	default:
		return false
	}
}

func normalizeSchemaNode(node any) {
	switch v := node.(type) {
	case map[string]any:
		for key, child := range v {
			if isDataBearingKeyword(key) {
				continue
			}
			if isSubschemaMapKeyword(key) {
				if m, ok := child.(map[string]any); ok {
					for _, sub := range m {
						normalizeSchemaNode(sub)
					}
				}
				continue
			}
			if key == "required" {
				if arr, ok := child.([]any); ok {
					sortStringSliceInPlace(arr)
				}
				continue
			}
			if key == "dependentRequired" {
				if depMap, ok := child.(map[string]any); ok {
					for _, depVal := range depMap {
						if arr, ok := depVal.([]any); ok {
							sortStringSliceInPlace(arr)
						}
					}
				}
				continue
			}
			normalizeSchemaNode(child)
		}
	case []any:
		for _, item := range v {
			normalizeSchemaNode(item)
		}
	}
}

func sortStringSliceInPlace(arr []any) {
	strs := make([]string, len(arr))
	for i, item := range arr {
		s, ok := item.(string)
		if !ok {
			return
		}
		strs[i] = s
	}
	sort.Strings(strs)
	for i, s := range strs {
		arr[i] = s
	}
}

func toToolDefinition(raw any) (ToolDefinition, error) {
	if raw == nil {
		return ToolDefinition{}, fmt.Errorf("tool definition is nil")
	}

	var td ToolDefinition
	switch v := raw.(type) {
	case ToolDefinition:
		td = v
	case *ToolDefinition:
		if v == nil {
			return ToolDefinition{}, fmt.Errorf("tool definition pointer is nil")
		}
		td = *v
	default:
		encoded, err := json.Marshal(raw)
		if err != nil {
			return ToolDefinition{}, fmt.Errorf("marshal tool definition: %w", err)
		}
		if err := json.Unmarshal(encoded, &td); err != nil {
			return ToolDefinition{}, fmt.Errorf("unmarshal tool definition: %w", err)
		}
	}

	td.Function.Name = strings.TrimSpace(td.Function.Name)
	if td.Function.Name == "" {
		return ToolDefinition{}, fmt.Errorf("tool definition missing function.name")
	}
	if td.Type == "" {
		td.Type = "function"
	}
	if len(td.Function.Parameters) > 0 {
		canon, err := canonicalizeParameters(td.Function.Parameters)
		if err != nil {
			return ToolDefinition{}, fmt.Errorf("tool %q: %w", td.Function.Name, err)
		}
		td.Function.Parameters = canon
	}
	return td, nil
}

// canonicalizeAndSortTools validates, canonicalizes, rejects empty/duplicate tool names,
// sorts tools lexicographically by function.name, and returns aligned (defs, names) slices.
func canonicalizeAndSortTools(rawDefs []any) ([]any, []string, error) {
	if len(rawDefs) == 0 {
		return []any{}, []string{}, nil
	}

	typed := make([]ToolDefinition, 0, len(rawDefs))
	seen := make(map[string]struct{}, len(rawDefs))
	for _, raw := range rawDefs {
		td, err := toToolDefinition(raw)
		if err != nil {
			return nil, nil, err
		}
		if _, dup := seen[td.Function.Name]; dup {
			return nil, nil, fmt.Errorf("duplicate mcp tool %q", td.Function.Name)
		}
		seen[td.Function.Name] = struct{}{}
		typed = append(typed, td)
	}

	sort.SliceStable(typed, func(i, j int) bool {
		return typed[i].Function.Name < typed[j].Function.Name
	})

	defs := make([]any, len(typed))
	names := make([]string, len(typed))
	for i, td := range typed {
		defs[i] = td
		names[i] = td.Function.Name
	}
	return defs, names, nil
}

func cloneToolDefs(defs []any) []any {
	out := make([]any, len(defs))
	for i, def := range defs {
		if td, ok := def.(ToolDefinition); ok {
			td.Function.Parameters = bytes.Clone(td.Function.Parameters)
			out[i] = td
			continue
		}
		out[i] = def
	}
	return out
}
