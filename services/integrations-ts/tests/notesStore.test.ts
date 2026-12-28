import fs from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { afterEach, beforeEach, describe, expect, it } from "vitest";
import { Client } from "@modelcontextprotocol/sdk/client/index.js";
import { SSEClientTransport } from "@modelcontextprotocol/sdk/client/sse.js";
import { startIntegrationsServer } from "../src/mcpServer.js";
import { MAX_READ_BYTES, NotesStore } from "../src/notesStore.js";

describe("NotesStore sandbox & operations", () => {
  let tmpDir: string;
  let notesRoot: string;
  let outsideDir: string;
  let store: NotesStore;

  beforeEach(async () => {
    tmpDir = await fs.mkdtemp(path.join(os.tmpdir(), "jarvis-notes-test-"));
    notesRoot = path.join(tmpDir, "notes");
    outsideDir = path.join(tmpDir, "outside");
    await fs.mkdir(notesRoot, { recursive: true });
    await fs.mkdir(outsideDir, { recursive: true });
    await fs.writeFile(path.join(outsideDir, "secret.md"), "# Secret\nDo not leak", "utf8");
    store = await NotesStore.create(notesRoot);
  });

  afterEach(async () => {
    await fs.rm(tmpDir, { recursive: true, force: true });
  });

  it("creates, lists, reads, and appends markdown notes", async () => {
    const created = await store.createNote("daily/plan.md", "First item", "Daily Plan");
    expect(created).toBe("daily/plan.md");

    const listed = await store.listNotes();
    expect(listed).toEqual(["daily/plan.md"]);

    const initial = await store.readNote("daily/plan.md");
    expect(initial).toBe("# Daily Plan\n\nFirst item");

    await store.appendNote("daily/plan.md", "Second item");
    const updated = await store.readNote("daily/plan.md");
    expect(updated).toBe("# Daily Plan\n\nFirst item\nSecond item");

    await expect(store.appendNote("missing.md", "hello", false)).rejects.toThrow(/does not exist/);
    await store.appendNote("missing.md", "created on append", true);
    expect(await store.readNote("missing.md")).toBe("created on append");
  });

  it("truncates reads exceeding 32 KB", async () => {
    const oversized = "A".repeat(MAX_READ_BYTES + 200);
    await store.createNote("big.md", oversized);
    const content = await store.readNote("big.md");
    expect(content).toContain(`[truncated at ${MAX_READ_BYTES} bytes]`);

    // Multi-byte content must not produce U+FFFD at the 32 KB cut.
    await store.createNote("big-utf8.md", "A" + "€".repeat(Math.ceil(MAX_READ_BYTES / 3) + 50));
    const utf8Content = await store.readNote("big-utf8.md");
    expect(utf8Content).not.toContain("\uFFFD");
  });

  it("blocks path traversal, absolute paths, non-.md extensions, and symlink escapes", async () => {
    await expect(store.readNote("../outside/secret.md")).rejects.toThrow(/escapes notes root/);
    await expect(store.createNote("../outside/pwn.md", "nope")).rejects.toThrow(/escapes notes root/);
    await expect(store.readNote("/etc/passwd")).rejects.toThrow(/absolute paths/);
    await expect(store.createNote("script.sh", "echo hi")).rejects.toThrow(/only \.md/);

    // Symlink file pointing outside NOTES_ROOT
    await fs.symlink(path.join(outsideDir, "secret.md"), path.join(notesRoot, "leak.md"));
    await expect(store.readNote("leak.md")).rejects.toThrow(/escapes notes root/);
    await expect(store.createNote("leak.md", "overwrite")).rejects.toThrow(/escapes notes root/);
    await expect(store.appendNote("leak.md", "append")).rejects.toThrow(/escapes notes root/);
    expect(await store.listNotes()).toEqual([]);

    // Symlink directory pointing outside NOTES_ROOT
    await fs.symlink(outsideDir, path.join(notesRoot, "escape-dir"));
    await expect(store.readNote("escape-dir/secret.md")).rejects.toThrow(/escapes notes root/);
    await expect(store.createNote("escape-dir/new.md", "nope")).rejects.toThrow(/escapes notes root/);
  });
});

describe("MCP SSE HTTP server", () => {
  it("serves /healthz and exposes all 9 integrations tools over SSE", async () => {
    const tmpDir = await fs.mkdtemp(path.join(os.tmpdir(), "jarvis-mcp-sse-"));
    const store = await NotesStore.create(tmpDir);
    const srv = await startIntegrationsServer({ store, host: "127.0.0.1", port: 0 });

    try {
      const healthRes = await fetch(`http://127.0.0.1:${srv.port}/healthz`);
      expect(healthRes.status).toBe(200);
      const healthJson = (await healthRes.json()) as { status: string; service: string };
      expect(healthJson.status).toBe("ok");
      expect(healthJson.service).toBe("integrations-ts");

      const client = new Client({ name: "test-client", version: "0.1.0" });
      const transport = new SSEClientTransport(new URL(`http://127.0.0.1:${srv.port}/sse`));
      await client.connect(transport);

      const toolsRes = await client.listTools();
      const names = toolsRes.tools.map((t) => t.name);
      expect(names).toEqual([
        "append_note",
        "create_calendar_event",
        "create_note",
        "list_connectors",
        "list_notes",
        "read_note",
        "send_gmail_message",
        "send_whatsapp_message",
        "trigger_n8n_webhook",
      ]);

      await client.callTool({
        name: "create_note",
        arguments: { path: "sse-test.md", content: "Hello via SSE", title: "SSE Note" },
      });
      const readRes = await client.callTool({
        name: "read_note",
        arguments: { path: "sse-test.md" },
      });
      const content = readRes.content as Array<{ type: string; text?: string }>;
      expect(content[0]?.text).toBe("# SSE Note\n\nHello via SSE");

      await client.close();
    } finally {
      await srv.close();
      await fs.rm(tmpDir, { recursive: true, force: true });
    }
  });
});
