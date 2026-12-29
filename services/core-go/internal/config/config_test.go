package config

import (
	"testing"
	"time"
)

func TestLoad_FocusAndDigestSettings(t *testing.T) {
	t.Setenv("NATS_URL", "nats://127.0.0.1:4222")
	t.Setenv("AI_GATEWAY_URL", "http://127.0.0.1:4000/v1")
	t.Setenv("JARVIS_MODE", "")
	t.Setenv("FOCUS_SCHEDULE", "09:00-12:00, 22:00-07:00")
	t.Setenv("DIGEST_MODEL", "")
	t.Setenv("DIGEST_TIMEOUT_SEC", "")
	t.Setenv("AI_GATEWAY_TIMEOUT_SEC", "15")

	cfg, err := Load()
	if err != nil {
		t.Fatalf("expected valid config, got %v", err)
	}
	if cfg.Mode != ModeReadOnly {
		t.Fatalf("expected default read_only mode, got %q", cfg.Mode)
	}
	if cfg.MaxToolIterations != 6 {
		t.Fatalf("expected default MaxToolIterations=6, got %d", cfg.MaxToolIterations)
	}
	if cfg.DigestModel != "jarvis-local" {
		t.Fatalf("expected default DIGEST_MODEL=jarvis-local, got %q", cfg.DigestModel)
	}
	if cfg.DigestTimeout != 15*time.Second {
		t.Fatalf("expected DigestTimeout capped to GatewayTimeout=15s, got %s", cfg.DigestTimeout)
	}
	if cfg.FocusSchedule != "09:00-12:00, 22:00-07:00" {
		t.Fatalf("unexpected FocusSchedule: %q", cfg.FocusSchedule)
	}

	t.Setenv("FOCUS_SCHEDULE", "25:00-10:00")
	if _, err := Load(); err == nil {
		t.Fatal("expected invalid FOCUS_SCHEDULE to fail Load()")
	}

	t.Setenv("FOCUS_SCHEDULE", "")
	t.Setenv("DIGEST_TIMEOUT_SEC", "0")
	if _, err := Load(); err == nil {
		t.Fatal("expected DIGEST_TIMEOUT_SEC=0 to fail Load()")
	}

	t.Setenv("DIGEST_TIMEOUT_SEC", "181")
	if _, err := Load(); err == nil {
		t.Fatal("expected DIGEST_TIMEOUT_SEC=181 to fail Load()")
	}

	t.Setenv("DIGEST_TIMEOUT_SEC", "abc")
	if _, err := Load(); err == nil {
		t.Fatal("expected non-integer DIGEST_TIMEOUT_SEC to fail Load()")
	}

	// Whitespace DIGEST_TIMEOUT_SEC defaults cleanly, and explicit > GatewayTimeout is capped.
	t.Setenv("AI_GATEWAY_TIMEOUT_SEC", "15")
	t.Setenv("DIGEST_TIMEOUT_SEC", "   ")
	cfgWS, err := Load()
	if err != nil || cfgWS.DigestTimeout != 15*time.Second {
		t.Fatalf("expected whitespace DIGEST_TIMEOUT_SEC capped to 15s, got %+v err=%v", cfgWS, err)
	}

	t.Setenv("DIGEST_TIMEOUT_SEC", "60")
	cfgCap, err := Load()
	if err != nil || cfgCap.DigestTimeout != 15*time.Second {
		t.Fatalf("expected DIGEST_TIMEOUT_SEC=60 capped to GatewayTimeout=15s, got %s err=%v", cfgCap.DigestTimeout, err)
	}

	t.Setenv("AI_GATEWAY_TIMEOUT_SEC", "90")
	t.Setenv("DIGEST_TIMEOUT_SEC", "")
	t.Setenv("DIGEST_MODEL", "custom-local")
	cfgDef, err := Load()
	if err != nil || cfgDef.DigestTimeout != 20*time.Second || cfgDef.DigestModel != "custom-local" {
		t.Fatalf("expected default DigestTimeout=20s and custom model, got %+v err=%v", cfgDef, err)
	}
	if cfgDef.NATSAuthToken != "" {
		t.Fatalf("expected empty NATSAuthToken by default, got %q", cfgDef.NATSAuthToken)
	}

	t.Setenv("NATS_AUTH_TOKEN", "  homelab-secret-token  ")
	cfgTok, err := Load()
	if err != nil || cfgTok.NATSAuthToken != "homelab-secret-token" {
		t.Fatalf("expected trimmed NATSAuthToken, got %q err=%v", cfgTok.NATSAuthToken, err)
	}
}
