package mcp

import (
	"bytes"
	"encoding/json"
	"sort"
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
// keys and any "required" string arrays are sorted lexicographically.
func canonicalizeParameters(raw any) json.RawMessage {
	if raw == nil {
		return nil
	}
	encoded, err := json.Marshal(raw)
	if err != nil {
		return nil
	}
	trimmed := bytes.TrimSpace(encoded)
	if len(trimmed) == 0 || bytes.Equal(trimmed, []byte("null")) {
		return nil
	}

	var generic any
	if err := json.Unmarshal(trimmed, &generic); err != nil {
		return json.RawMessage(trimmed)
	}
	normalizeSchemaNode(generic)

	normalized, err := json.Marshal(generic)
	if err != nil {
		return json.RawMessage(trimmed)
	}
	return json.RawMessage(normalized)
}

func normalizeSchemaNode(node any) {
	switch v := node.(type) {
	case map[string]any:
		for key, child := range v {
			if key == "required" {
				if arr, ok := child.([]any); ok {
					allStrings := true
					strs := make([]string, len(arr))
					for i, item := range arr {
						s, ok := item.(string)
						if !ok {
							allStrings = false
							break
						}
						strs[i] = s
					}
					if allStrings {
						sort.Strings(strs)
						for i, s := range strs {
							arr[i] = s
						}
					}
				}
			}
			normalizeSchemaNode(child)
		}
	case []any:
		for _, item := range v {
			normalizeSchemaNode(item)
		}
	}
}

func toToolDefinition(raw any) (ToolDefinition, bool) {
	if td, ok := raw.(ToolDefinition); ok {
		if td.Type == "" {
			td.Type = "function"
		}
		if len(td.Function.Parameters) > 0 {
			td.Function.Parameters = canonicalizeParameters(td.Function.Parameters)
		}
		return td, td.Function.Name != ""
	}
	if td, ok := raw.(*ToolDefinition); ok && td != nil {
		cp := *td
		if cp.Type == "" {
			cp.Type = "function"
		}
		if len(cp.Function.Parameters) > 0 {
			cp.Function.Parameters = canonicalizeParameters(cp.Function.Parameters)
		}
		return cp, cp.Function.Name != ""
	}

	encoded, err := json.Marshal(raw)
	if err != nil {
		return ToolDefinition{}, false
	}

	var td ToolDefinition
	if err := json.Unmarshal(encoded, &td); err != nil {
		return ToolDefinition{}, false
	}
	if td.Type == "" {
		td.Type = "function"
	}
	if len(td.Function.Parameters) > 0 {
		td.Function.Parameters = canonicalizeParameters(td.Function.Parameters)
	}
	return td, td.Function.Name != ""
}

// canonicalizeAndSortTools converts tool definitions into canonical ToolDefinition values,
// sorts them lexicographically by function.name, and returns aligned (defs, names) slices.
func canonicalizeAndSortTools(rawDefs []any) ([]any, []string) {
	if len(rawDefs) == 0 {
		return nil, nil
	}

	typed := make([]ToolDefinition, 0, len(rawDefs))
	for _, raw := range rawDefs {
		if td, ok := toToolDefinition(raw); ok {
			typed = append(typed, td)
		}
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
	return defs, names
}
