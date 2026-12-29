package config

import (
	"errors"
	"fmt"
	"net/url"
	"os"
	"strconv"
	"strings"
	"time"

	"jarvis/services/core-go/internal/focus"
)

const (
	ModeReadOnly  = "read_only"
	ModeReadWrite = "read_write"
)

var forbiddenDirectLLMHosts = map[string]struct{}{
	"api.openai.com":                    {},
	"generativelanguage.googleapis.com": {},
	"api.anthropic.com":                 {},
}

// Config holds runtime settings for the core-go daemon.
type Config struct {
	NATSURL            string
	NATSAuthToken      string
	AIGatewayURL       string
	AIGatewayKey       string
	Model              string
	Mode               string
	MaxToolIterations  int
	GatewayTimeout     time.Duration
	ConfirmTimeout     time.Duration
	FocusSchedule      string
	DigestModel        string
	DigestTimeout      time.Duration
	MCPDocsBin         string
	MCPDocsRoot        string
	MCPIntegrationsURL string
}

// Load reads configuration from environment variables and enforces core-go invariants.
func Load() (Config, error) {
	cfg := Config{
		NATSURL:            envOrDefault("NATS_URL", "nats://nats:4222"),
		NATSAuthToken:      strings.TrimSpace(os.Getenv("NATS_AUTH_TOKEN")),
		AIGatewayURL:       strings.TrimRight(envOrDefault("AI_GATEWAY_URL", "http://ai-gateway:4000/v1"), "/"),
		AIGatewayKey:       os.Getenv("AI_GATEWAY_KEY"),
		Model:              envOrDefault("AI_MODEL", "jarvis-fast"),
		Mode:               envOrDefault("JARVIS_MODE", ModeReadOnly),
		MaxToolIterations:  6,
		GatewayTimeout:     90 * time.Second,
		ConfirmTimeout:     30 * time.Second,
		FocusSchedule:      strings.TrimSpace(os.Getenv("FOCUS_SCHEDULE")),
		DigestModel:        envOrDefault("DIGEST_MODEL", focus.DefaultDigestModel),
		DigestTimeout:      20 * time.Second,
		MCPDocsBin:         strings.TrimSpace(os.Getenv("MCP_DOCS_BIN")),
		MCPDocsRoot:        envOrDefault("MCP_DOCS_ROOT", "/data/docs"),
		MCPIntegrationsURL: strings.TrimSpace(os.Getenv("MCP_INTEGRATIONS_URL")),
	}

	if raw := os.Getenv("MAX_TOOL_ITERATIONS"); raw != "" {
		n, err := strconv.Atoi(raw)
		if err != nil {
			return Config{}, fmt.Errorf("invalid MAX_TOOL_ITERATIONS %q: %w", raw, err)
		}
		cfg.MaxToolIterations = n
	}

	if raw := os.Getenv("AI_GATEWAY_TIMEOUT_SEC"); raw != "" {
		sec, err := strconv.Atoi(raw)
		if err != nil {
			return Config{}, fmt.Errorf("invalid AI_GATEWAY_TIMEOUT_SEC %q: %w", raw, err)
		}
		cfg.GatewayTimeout = time.Duration(sec) * time.Second
	}

	if raw := os.Getenv("CONFIRM_TIMEOUT_SEC"); raw != "" {
		sec, err := strconv.Atoi(raw)
		if err != nil {
			return Config{}, fmt.Errorf("invalid CONFIRM_TIMEOUT_SEC %q: %w", raw, err)
		}
		cfg.ConfirmTimeout = time.Duration(sec) * time.Second
	}

	if raw := strings.TrimSpace(os.Getenv("DIGEST_TIMEOUT_SEC")); raw != "" {
		sec, err := strconv.Atoi(raw)
		if err != nil {
			return Config{}, fmt.Errorf("invalid DIGEST_TIMEOUT_SEC %q: %w", raw, err)
		}
		cfg.DigestTimeout = time.Duration(sec) * time.Second
	}

	if err := cfg.validate(); err != nil {
		return Config{}, err
	}

	if cfg.DigestTimeout > cfg.GatewayTimeout {
		cfg.DigestTimeout = cfg.GatewayTimeout
	}

	return cfg, nil
}

func (c Config) validate() error {
	if c.NATSURL == "" {
		return errors.New("NATS_URL must not be empty")
	}

	parsed, err := url.Parse(c.AIGatewayURL)
	if err != nil || parsed.Scheme == "" || parsed.Host == "" {
		return fmt.Errorf("invalid AI_GATEWAY_URL %q", c.AIGatewayURL)
	}

	host := strings.ToLower(parsed.Hostname())
	if _, forbidden := forbiddenDirectLLMHosts[host]; forbidden {
		return fmt.Errorf("AI_GATEWAY_URL host %q violates AGENTS.md: core-go must route all LLM traffic through AI Gateway", host)
	}

	if c.Mode != ModeReadOnly && c.Mode != ModeReadWrite {
		return fmt.Errorf("invalid JARVIS_MODE %q: must be %q or %q", c.Mode, ModeReadOnly, ModeReadWrite)
	}

	if c.MaxToolIterations < 1 || c.MaxToolIterations > 20 {
		return fmt.Errorf("MAX_TOOL_ITERATIONS must be between 1 and 20, got %d", c.MaxToolIterations)
	}

	if c.GatewayTimeout <= 0 {
		return fmt.Errorf("AI_GATEWAY_TIMEOUT_SEC must be > 0, got %s", c.GatewayTimeout)
	}

	if c.ConfirmTimeout < time.Second || c.ConfirmTimeout > 300*time.Second {
		return fmt.Errorf("CONFIRM_TIMEOUT_SEC must be between 1 and 300, got %s", c.ConfirmTimeout)
	}

	if c.DigestTimeout <= 0 || c.DigestTimeout > 180*time.Second {
		return fmt.Errorf("DIGEST_TIMEOUT_SEC must be between 1 and 180, got %s", c.DigestTimeout)
	}

	if _, err := focus.ParseSchedule(c.FocusSchedule); err != nil {
		return err
	}

	if c.MCPIntegrationsURL != "" {
		mcpURL, err := url.Parse(c.MCPIntegrationsURL)
		if err != nil || (mcpURL.Scheme != "http" && mcpURL.Scheme != "https") || mcpURL.Host == "" {
			return fmt.Errorf("invalid MCP_INTEGRATIONS_URL %q", c.MCPIntegrationsURL)
		}
	}

	return nil
}

func envOrDefault(key, fallback string) string {
	if val := strings.TrimSpace(os.Getenv(key)); val != "" {
		return val
	}
	return fallback
}
