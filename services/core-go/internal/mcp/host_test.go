package mcp

import (
	"context"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"jarvis/services/core-go/internal/agent"
)

func TestHost_StdioDocsRoundTrip(t *testing.T) {
	tmp := t.TempDir()
	binPath := filepath.Join(tmp, "jarvis-mcp-docs")

	buildCmd := exec.Command("go", "build", "-o", binPath, "../../cmd/mcp-docs")
	if out, err := buildCmd.CombinedOutput(); err != nil {
		t.Fatalf("failed to build mcp-docs binary: %v\n%s", err, string(out))
	}

	docsRoot := filepath.Join(tmp, "docs")
	if err := os.MkdirAll(docsRoot, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(docsRoot, "sample.md"), []byte("# Sample Doc\nRead-only MCP works."), 0o644); err != nil {
		t.Fatal(err)
	}

	ctx, cancel := context.WithTimeout(context.Background(), 15*time.Second)
	defer cancel()

	host, err := NewStdioHost(ctx, binPath, nil, "--root", docsRoot)
	if err != nil {
		t.Fatalf("NewStdioHost failed: %v", err)
	}
	defer host.Close()

	if len(host.ListTools()) != 2 {
		t.Fatalf("expected 2 tools, got %d", len(host.ListTools()))
	}
	names := host.ToolNames()
	if len(names) != 2 || names[0] != "list_docs" || names[1] != "read_doc" {
		t.Fatalf("expected sorted Host.ToolNames() [list_docs read_doc], got %v", names)
	}
	if got := host.Classify("read_doc"); got != agent.ToolReadOnly {
		t.Fatalf("expected ToolReadOnly for read_doc, got %q", got)
	}
	if got := host.Classify("rm_rf"); got != agent.ToolDestructive {
		t.Fatalf("expected ToolDestructive for unknown tool, got %q", got)
	}

	listed, err := host.Execute(ctx, "trace-1", "list_docs", "")
	if err != nil {
		t.Fatalf("list_docs failed: %v", err)
	}
	if strings.TrimSpace(listed) != "sample.md" {
		t.Fatalf("unexpected list_docs output: %q", listed)
	}

	content, err := host.Execute(ctx, "trace-1", "read_doc", `{"path":"sample.md"}`)
	if err != nil {
		t.Fatalf("read_doc failed: %v", err)
	}
	if !strings.Contains(content, "Read-only MCP works.") {
		t.Fatalf("unexpected read_doc content: %q", content)
	}
}
