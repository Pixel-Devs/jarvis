import crypto from "node:crypto";
import fs from "node:fs/promises";
import http from "node:http";
import os from "node:os";
import path from "node:path";
import { afterEach, beforeEach, describe, expect, it } from "vitest";
import { Client } from "@modelcontextprotocol/sdk/client/index.js";
import { SSEClientTransport } from "@modelcontextprotocol/sdk/client/sse.js";
import { startIntegrationsServer } from "../src/mcpServer.js";
import {
  clampN8nTimeoutMs,
  MAX_N8N_RESPONSE_BYTES,
  N8nClient,
  scrubOutboundText,
} from "../src/n8nClient.js";
import { NotesStore } from "../src/notesStore.js";
import {
  generateUuidV7,
  MAX_WEBHOOK_BODY_BYTES,
  parseAllowedApps,
  WebhookIngestHandler,
} from "../src/webhookIngest.js";

const SECRET = "super-secret-ingest-token-12345";
const OUTBOUND_SECRET = "super-secret-n8n-outbound-98765";

function signBody(body: string, secret = SECRET): string {
  const mac = crypto.createHmac("sha256", Buffer.from(secret, "utf8")).update(body, "utf8").digest("hex");
  return `sha256=${mac}`;
}

describe("WebhookIngestHandler (POST /webhooks/in/:app)", () => {
  let tmpDir: string;
  let store: NotesStore;

  beforeEach(async () => {
    tmpDir = await fs.mkdtemp(path.join(os.tmpdir(), "jarvis-ingest-test-"));
    store = await NotesStore.create(tmpDir);
  });

  afterEach(async () => {
    await fs.rm(tmpDir, { recursive: true, force: true });
  });

  it("fails closed with 503 when WEBHOOK_INGEST_SECRET is unset", async () => {
    const published: Array<{ subject: string; data: Uint8Array; traceId: string }> = [];
    const srv = await startIntegrationsServer({
      store,
      host: "127.0.0.1",
      port: 0,
      webhookIngest: new WebhookIngestHandler({
        secret: "",
        allowedApps: parseAllowedApps(),
        publisher: {
          publish: async (subject, data, traceId) => {
            published.push({ subject, data, traceId });
          },
        },
      }),
    });

    try {
      const res = await fetch(`http://127.0.0.1:${srv.port}/webhooks/in/gmail`, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ event_type: "email.received", title: "Hi", body: "Text" }),
      });
      expect(res.status).toBe(503);
      expect(published).toHaveLength(0);
    } finally {
      await srv.close();
    }
  });

  it("supports X-Jarvis-Webhook-Secret, Bearer, and HMAC-SHA256 and logs metadata only", async () => {
    const published: Array<{ subject: string; envelope: Record<string, unknown>; traceId: string }> = [];
    const logs: Array<{ level: string; msg: string; extra?: Record<string, unknown> }> = [];
    const srv = await startIntegrationsServer({
      store,
      host: "127.0.0.1",
      port: 0,
      webhookIngest: new WebhookIngestHandler({
        secret: SECRET,
        allowedApps: parseAllowedApps("n8n,whatsapp,gmail,calendar"),
        publisher: {
          publish: async (subject, data, traceId) => {
            published.push({
              subject,
              envelope: JSON.parse(Buffer.from(data).toString("utf8")) as Record<string, unknown>,
              traceId,
            });
          },
        },
        logger: (level, msg, extra) => logs.push({ level, msg, extra }),
      }),
    });

    try {
      const sensitiveTitle = "PRIVATE_TITLE_TOKEN";
      const sensitiveBody = "PRIVATE_BODY_PASSWORD";
      const sensitiveSender = "boss-private@example.com";
      const bodyStr = JSON.stringify({
        event_type: "email.received",
        title: sensitiveTitle,
        body: sensitiveBody,
        sender: sensitiveSender,
        priority: "urgent",
        metadata: { thread: "PRIVATE_META_KEY" },
      });

      // 1. X-Jarvis-Webhook-Secret
      const r1 = await fetch(`http://127.0.0.1:${srv.port}/webhooks/in/Gmail`, {
        method: "POST",
        headers: {
          "Content-Type": "application/json",
          "X-Jarvis-Webhook-Secret": SECRET,
          "X-Jarvis-Trace-ID": "019af000-0000-7000-8000-000000000101",
        },
        body: bodyStr,
      });
      expect(r1.status).toBe(202);
      const j1 = (await r1.json()) as { status: string; trace_id: string; subject: string };
      expect(j1).toEqual({
        status: "accepted",
        trace_id: "019af000-0000-7000-8000-000000000101",
        subject: "jarvis.events.in.gmail",
      });
      expect(published[0]!.envelope.priority).toBe("high"); // urgent mapped to high at envelope level
      expect(published[0]!.envelope.source).toBe("integrations-ts/webhook");
      expect((published[0]!.envelope.payload as Record<string, unknown>).priority).toBe("urgent");
      expect((published[0]!.envelope.payload as Record<string, unknown>).app).toBe("gmail");

      // 2. Authorization: Bearer
      const r2 = await fetch(`http://127.0.0.1:${srv.port}/webhooks/in/whatsapp`, {
        method: "POST",
        headers: {
          "Content-Type": "application/json",
          Authorization: `Bearer ${SECRET}`,
        },
        body: JSON.stringify({ event_type: "message.received", title: "Ping", body: "Oi" }),
      });
      expect(r2.status).toBe(202);
      const j2 = (await r2.json()) as { trace_id: string; subject: string };
      expect(j2.subject).toBe("jarvis.events.in.whatsapp");
      expect(j2.trace_id).toMatch(/^[0-9a-f]{8}-[0-9a-f]{4}-7[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/);
      expect((published[1]!.envelope.payload as Record<string, unknown>).priority).toBe("normal");

      // 3. X-Jarvis-Signature-256 (HMAC-SHA256)
      const r3 = await fetch(`http://127.0.0.1:${srv.port}/webhooks/in/calendar`, {
        method: "POST",
        headers: {
          "Content-Type": "application/json",
          "X-Jarvis-Signature-256": signBody(bodyStr),
        },
        body: bodyStr,
      });
      expect(r3.status).toBe(202);
      expect(published[2]!.subject).toBe("jarvis.events.in.calendar");

      // Zero leakage in JSON logs
      const serializedLogs = JSON.stringify(logs);
      for (const forbidden of [
        SECRET,
        sensitiveTitle,
        sensitiveBody,
        sensitiveSender,
        "PRIVATE_META_KEY",
      ]) {
        expect(serializedLogs).not.toContain(forbidden);
      }
      expect(logs[0]!.extra).toEqual({
        trace_id: "019af000-0000-7000-8000-000000000101",
        app: "gmail",
        event_type: "email.received",
        priority: "urgent",
        subject: "jarvis.events.in.gmail",
        duplicate: false,
      });
    } finally {
      await srv.close();
    }
  });

  it("rejects unauthorized, multi-header mismatch, duplicate headers, bad apps, >64KiB, and invalid payloads", async () => {
    const srv = await startIntegrationsServer({
      store,
      host: "127.0.0.1",
      port: 0,
      webhookIngest: new WebhookIngestHandler({
        secret: SECRET,
        allowedApps: parseAllowedApps("n8n,whatsapp,gmail,calendar"),
        publisher: { publish: async () => {} },
      }),
    });

    const base = `http://127.0.0.1:${srv.port}`;
    const validBody = JSON.stringify({ event_type: "ping", title: "Hello", body: "" });

    try {
      // Missing auth
      expect((await fetch(`${base}/webhooks/in/gmail`, { method: "POST", body: validBody })).status).toBe(401);
      // Wrong secret
      expect(
        (
          await fetch(`${base}/webhooks/in/gmail`, {
            method: "POST",
            headers: { "X-Jarvis-Webhook-Secret": "wrong" },
            body: validBody,
          })
        ).status,
      ).toBe(401);
      // Bad HMAC
      expect(
        (
          await fetch(`${base}/webhooks/in/gmail`, {
            method: "POST",
            headers: { "X-Jarvis-Signature-256": signBody(validBody, "wrong-secret") },
            body: validBody,
          })
        ).status,
      ).toBe(401);
      // Multi-header: valid secret + invalid Bearer must fail closed (401)
      expect(
        (
          await fetch(`${base}/webhooks/in/gmail`, {
            method: "POST",
            headers: {
              "X-Jarvis-Webhook-Secret": SECRET,
              Authorization: "Bearer invalid",
            },
            body: validBody,
          })
        ).status,
      ).toBe(401);
      // Non-POST returns 405
      expect((await fetch(`${base}/webhooks/in/gmail`, { method: "GET" })).status).toBe(405);
      // Missing app param returns 400
      expect(
        (
          await fetch(`${base}/webhooks/in/`, {
            method: "POST",
            headers: { "X-Jarvis-Webhook-Secret": SECRET },
            body: validBody,
          })
        ).status,
      ).toBe(400);
      // Disallowed app returns 403
      expect(
        (
          await fetch(`${base}/webhooks/in/slack`, {
            method: "POST",
            headers: { "X-Jarvis-Webhook-Secret": SECRET },
            body: validBody,
          })
        ).status,
      ).toBe(403);
      // Malformed app returns 400
      expect(
        (
          await fetch(`${base}/webhooks/in/bad%20app!`, {
            method: "POST",
            headers: { "X-Jarvis-Webhook-Secret": SECRET },
            body: validBody,
          })
        ).status,
      ).toBe(400);
      // Invalid trace ID returns 400
      expect(
        (
          await fetch(`${base}/webhooks/in/gmail`, {
            method: "POST",
            headers: {
              "X-Jarvis-Webhook-Secret": SECRET,
              "X-Jarvis-Trace-ID": "bad!",
            },
            body: validBody,
          })
        ).status,
      ).toBe(400);
      // Body > 64 KiB returns 413
      const huge = JSON.stringify({
        event_type: "ping",
        title: "Big",
        body: "x".repeat(MAX_WEBHOOK_BODY_BYTES + 100),
      });
      expect(
        (
          await fetch(`${base}/webhooks/in/gmail`, {
            method: "POST",
            headers: { "X-Jarvis-Webhook-Secret": SECRET },
            body: huge,
          })
        ).status,
      ).toBe(413);
      // Invalid JSON
      expect(
        (
          await fetch(`${base}/webhooks/in/gmail`, {
            method: "POST",
            headers: { "X-Jarvis-Webhook-Secret": SECRET },
            body: "{not-json",
          })
        ).status,
      ).toBe(400);
      // Control/bidi-only title becomes empty after sanitization -> 400
      expect(
        (
          await fetch(`${base}/webhooks/in/gmail`, {
            method: "POST",
            headers: { "X-Jarvis-Webhook-Secret": SECRET },
            body: JSON.stringify({ event_type: "ping", title: "\u202e\x07\n\t", body: "ok" }),
          })
        ).status,
      ).toBe(400);
      // Unknown top-level field -> 400
      expect(
        (
          await fetch(`${base}/webhooks/in/gmail`, {
            method: "POST",
            headers: { "X-Jarvis-Webhook-Secret": SECRET },
            body: JSON.stringify({ event_type: "ping", title: "ok", body: "", extra: true }),
          })
        ).status,
      ).toBe(400);
      // Null optional sender / metadata / priority -> 400
      for (const badPayload of [
        { event_type: "ping", title: "ok", body: "", sender: null },
        { event_type: "ping", title: "ok", body: "", metadata: null },
        { event_type: "ping", title: "ok", body: "", priority: null },
        { event_type: "ping", title: "ok", body: "", app: "whatsapp" },
      ]) {
        expect(
          (
            await fetch(`${base}/webhooks/in/gmail`, {
              method: "POST",
              headers: { "X-Jarvis-Webhook-Secret": SECRET },
              body: JSON.stringify(badPayload),
            })
          ).status,
        ).toBe(400);
      }
      // Duplicate raw auth headers -> 401
      const dupStatus = await new Promise<number>((resolve, reject) => {
        const req = http.request(
          {
            hostname: "127.0.0.1",
            port: srv.port,
            path: "/webhooks/in/gmail",
            method: "POST",
            headers: {
              "X-Jarvis-Webhook-Secret": [SECRET, SECRET],
              "Content-Length": String(Buffer.byteLength(validBody)),
            },
          },
          (res) => {
            res.resume();
            res.on("end", () => resolve(res.statusCode ?? 0));
          },
        );
        req.on("error", reject);
        req.end(validBody);
      });
      expect(dupStatus).toBe(401);
    } finally {
      await srv.close();
    }
  });

  it("returns 503 when JetStream publishing fails or NATS is unavailable", async () => {
    const srv = await startIntegrationsServer({
      store,
      host: "127.0.0.1",
      port: 0,
      webhookIngest: new WebhookIngestHandler({
        secret: SECRET,
        allowedApps: parseAllowedApps(),
        publisher: {
          publish: async () => {
            throw new Error("jetstream down");
          },
        },
      }),
    });
    try {
      const res = await fetch(`http://127.0.0.1:${srv.port}/webhooks/in/n8n`, {
        method: "POST",
        headers: { "X-Jarvis-Webhook-Secret": SECRET },
        body: JSON.stringify({ event_type: "wf.done", title: "Done", body: "" }),
      });
      expect(res.status).toBe(503);
    } finally {
      await srv.close();
    }
  });

  it("generates valid RFC 9562 UUIDv7 values and parses empty INGEST_ALLOWED_APPS fail-closed", () => {
    const id = generateUuidV7(1766779200123);
    expect(id).toMatch(/^[0-9a-f]{8}-[0-9a-f]{4}-7[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/);
    expect(parseAllowedApps("").size).toBe(0);
    expect([...parseAllowedApps(undefined)].sort()).toEqual(["calendar", "gmail", "n8n", "whatsapp"]);
  });
});

describe("WebhookIngestHandler hardening regressions (V1.7 review)", () => {
  let tmpDir: string;
  let store: NotesStore;

  beforeEach(async () => {
    tmpDir = await fs.mkdtemp(path.join(os.tmpdir(), "jarvis-ingest-hard-"));
    store = await NotesStore.create(tmpDir);
  });

  afterEach(async () => {
    await fs.rm(tmpDir, { recursive: true, force: true });
  });

  it("never echoes raw body, bounds metadata, sanitizes body, enforces strict app/HMAC, and caps chunked bodies", async () => {
    const published: Array<Record<string, unknown>> = [];
    const srv = await startIntegrationsServer({
      store,
      host: "127.0.0.1",
      port: 0,
      webhookIngest: new WebhookIngestHandler({
        secret: SECRET,
        allowedApps: parseAllowedApps(),
        publisher: {
          publish: async (_subject, data) => {
            published.push(JSON.parse(Buffer.from(data).toString("utf8")) as Record<string, unknown>);
            return { duplicate: false };
          },
        },
      }),
    });
    const url = `http://127.0.0.1:${srv.port}/webhooks/in/gmail`;
    const post = async (body: string, headers: Record<string, string> = {}): Promise<Response> =>
      fetch(url, {
        method: "POST",
        headers: { "X-Jarvis-Webhook-Secret": SECRET, ...headers },
        body,
      });

    try {
      // Malformed JSON: static error, never the V8 SyntaxError snippet.
      const badJson = await post(`{"title":"LEAKY_TOKEN_123", oops}`);
      expect(badJson.status).toBe(400);
      const badJsonText = await badJson.text();
      expect(badJsonText).toBe(JSON.stringify({ error: "invalid JSON" }));

      // Invalid UTF-8 raw bytes.
      const badUtf8 = await fetch(url, {
        method: "POST",
        headers: { "X-Jarvis-Webhook-Secret": SECRET },
        body: Buffer.from([0x7b, 0xff, 0xfe, 0x7d]),
      });
      expect(badUtf8.status).toBe(400);

      // Unknown field error does not echo the key.
      const unk = await post(JSON.stringify({ event_type: "e", title: "t", body: "", SECRET_KEY_NAME: 1 }));
      expect(unk.status).toBe(400);
      expect(await unk.text()).not.toContain("SECRET_KEY_NAME");

      // Deeply nested metadata rejected with static message (no RangeError).
      let deep: unknown = 1;
      for (let i = 0; i < 40; i++) deep = { a: deep };
      const deepRes = await post(JSON.stringify({ event_type: "e", title: "t", body: "", metadata: deep }));
      expect(deepRes.status).toBe(400);
      expect(await deepRes.text()).toMatch(/nesting limit/);

      // Forbidden keys inside metadata are rejected (parity with top-level).
      const protoRes = await post(
        `{"event_type":"e","title":"t","body":"","metadata":{"__proto__":{"polluted":true}}}`,
      );
      expect(protoRes.status).toBe(400);
      expect(({} as Record<string, unknown>).polluted).toBeUndefined();

      // body.app must match strictly (no sanitization/truncation tricks).
      for (const badApp of ["gmail\u202e", "gmail\n", "g".repeat(70)]) {
        const r = await post(JSON.stringify({ app: badApp, event_type: "e", title: "t", body: "" }));
        expect(r.status).toBe(400);
      }

      // body: C0/C1/ANSI/bidi/zero-width stripped, CRLF normalized, \n and \t preserved.
      const ok = await post(
        JSON.stringify({
          app: " Gmail ",
          event_type: "email.received",
          title: "Ok",
          body: "L1\u0000\u001b[31m\u009b\u202e\u200b\r\nL2\tfim",
          sender: "",
        }),
      );
      expect(ok.status).toBe(202);
      const payload = published.at(-1)!.payload as Record<string, unknown>;
      expect(payload.body).toBe("L1[31m\nL2\tfim");
      expect(payload).not.toHaveProperty("sender");

      // Strict lowercase "sha256=" prefix only.
      const okBody = JSON.stringify({ event_type: "e", title: "t", body: "" });
      const upper = await fetch(url, {
        method: "POST",
        headers: { "X-Jarvis-Signature-256": signBody(okBody).replace("sha256=", "SHA256=") },
        body: okBody,
      });
      expect(upper.status).toBe(401);
      for (const badSig of ["sha1=abcd", "sha256=zz", `sha256=${"a".repeat(63)}`]) {
        const r = await fetch(url, {
          method: "POST",
          headers: { "X-Jarvis-Signature-256": badSig },
          body: okBody,
        });
        expect(r.status).toBe(401);
      }
      // Valid shared secret + invalid HMAC must still fail closed.
      const mixed = await fetch(url, {
        method: "POST",
        headers: {
          "X-Jarvis-Webhook-Secret": SECRET,
          "X-Jarvis-Signature-256": signBody(okBody, "wrong"),
        },
        body: okBody,
      });
      expect(mixed.status).toBe(401);

      // Chunked transfer (no Content-Length) above 64 KiB -> 413 via streaming cap.
      const chunkedStatus = await new Promise<number>((resolve, reject) => {
        const req = http.request(
          {
            hostname: "127.0.0.1",
            port: srv.port,
            path: "/webhooks/in/gmail",
            method: "POST",
            headers: { "X-Jarvis-Webhook-Secret": SECRET, "Transfer-Encoding": "chunked" },
          },
          (res) => {
            res.resume();
            res.on("end", () => resolve(res.statusCode ?? 0));
          },
        );
        req.on("error", (err: NodeJS.ErrnoException) => {
          // Server may close socket after 413 before the client finishes writing.
          if (err.code === "ECONNRESET" || err.code === "EPIPE") resolve(413);
          else reject(err);
        });
        const chunk = "x".repeat(8 * 1024);
        for (let i = 0; i < 10; i++) req.write(chunk);
        req.end();
      });
      expect(chunkedStatus).toBe(413);

      // Extra path segments -> 404.
      const extra = await fetch(`${url}/extra`, {
        method: "POST",
        headers: { "X-Jarvis-Webhook-Secret": SECRET },
        body: okBody,
      });
      expect(extra.status).toBe(404);
    } finally {
      await srv.close();
    }
  });

  it("returns 503 when publisher is null and 408 when the body stalls", async () => {
    const srv = await startIntegrationsServer({
      store,
      host: "127.0.0.1",
      port: 0,
      webhookIngest: new WebhookIngestHandler({
        secret: SECRET,
        allowedApps: parseAllowedApps(),
        publisher: null,
        bodyReadTimeoutMs: 200,
      }),
    });
    try {
      const res = await fetch(`http://127.0.0.1:${srv.port}/webhooks/in/gmail`, {
        method: "POST",
        headers: { "X-Jarvis-Webhook-Secret": SECRET },
        body: JSON.stringify({ event_type: "e", title: "t", body: "" }),
      });
      expect(res.status).toBe(503);

      const stalledStatus = await new Promise<number>((resolve, reject) => {
        const req = http.request(
          {
            hostname: "127.0.0.1",
            port: srv.port,
            path: "/webhooks/in/gmail",
            method: "POST",
            headers: { "X-Jarvis-Webhook-Secret": SECRET, "Content-Length": "100" },
          },
          (r) => {
            r.resume();
            r.on("end", () => resolve(r.statusCode ?? 0));
          },
        );
        req.on("error", reject);
        req.write("{");
        // Never finish the body: server must time out with 408 without crashing.
      });
      expect(stalledStatus).toBe(408);

      // Server still healthy after the stalled request.
      const health = await fetch(`http://127.0.0.1:${srv.port}/healthz`);
      expect(health.status).toBe(200);
    } finally {
      await srv.close();
    }
  });
});

describe("N8nClient allowlist, SSRF defense, and MCP connector tools", () => {
  it("parses JSON and CSV allowlists, clamps timeout, and rejects SSRF targets", () => {
    // Absolute external origins require explicit opt-in when a base URL is configured.
    expect(
      () =>
        new N8nClient({
          baseUrl: "http://n8n.local:5678",
          allowedWebhooks: { gmail_send: "https://hooks.example.org/gmail" },
        }),
    ).toThrow(/escapes N8N_WEBHOOK_BASE_URL/);
    const fromJson = new N8nClient({
      baseUrl: "http://n8n.local:5678",
      allowExternalOrigins: true,
      allowedWebhooks: JSON.stringify({
        whatsapp_send: "webhook/jarvis-whatsapp-send",
        gmail_send: "https://hooks.example.org/gmail",
      }),
    });
    expect(fromJson.listConnectors()).toEqual(["gmail_send", "whatsapp_send"]);
    // Absolute URL on the same origin/base path stays allowed without opt-in.
    expect(
      new N8nClient({
        baseUrl: "http://n8n.local:5678",
        allowedWebhooks: { sync: "http://n8n.local:5678/webhook/sync" },
      }).listConnectors(),
    ).toEqual(["sync"]);

    const fromCsv = new N8nClient({
      baseUrl: "http://n8n.local:5678/api",
      allowedWebhooks: "calendar_create=webhook/cal, custom_sync=/webhook/sync",
    });
    expect(fromCsv.listConnectors()).toEqual(["calendar_create", "custom_sync"]);

    expect(clampN8nTimeoutMs(undefined)).toBe(10_000);
    expect(clampN8nTimeoutMs(100)).toBe(1_000);
    expect(clampN8nTimeoutMs(999_999)).toBe(60_000);
    expect(clampN8nTimeoutMs("   ")).toBe(10_000);
    expect(clampN8nTimeoutMs("")).toBe(10_000);
    expect(clampN8nTimeoutMs("abc")).toBe(10_000);
    expect(clampN8nTimeoutMs("2500")).toBe(2_500);

    for (const badTarget of [
      "ftp://evil.example/hook",
      "file:///etc/passwd",
      "//evil.example/hook",
      "webhook/../admin",
      "webhook/%2e%2e/admin",
      "http://user:pass@evil.example/hook",
      "webhook/%252e%252e/admin",
      "webhook/%25252e%25252e/admin",
      "webhook/a%5cb",
      "webhook/a%23frag",
      "http:evil.example/hook",
      "http://169.254.169.254/latest/meta-data",
      "http://0.0.0.0/hook",
      "http://[fe80::1]/hook",
      "http://metadata.google.internal/computeMetadata",
    ]) {
      expect(
        () =>
          new N8nClient({
            baseUrl: "http://n8n.local:5678",
            allowedWebhooks: { test: badTarget },
          }),
      ).toThrow();
    }

    // Relative target without baseUrl rejected
    expect(
      () => new N8nClient({ allowedWebhooks: { test: "webhook/foo" } }),
    ).toThrow(/N8N_WEBHOOK_BASE_URL/);

    // Scrubbing strips secrets and URLs
    const scrubbed = scrubOutboundText(
      `oops ${OUTBOUND_SECRET} at https://internal.example/webhook/secret`,
      OUTBOUND_SECRET,
    );
    expect(scrubbed).not.toContain(OUTBOUND_SECRET);
    expect(scrubbed).not.toContain("https://internal.example");
    expect(scrubbed).toContain("[REDACTED]");
    expect(scrubbed).toContain("[REDACTED_URL]");

    // Bidi/zero-width injection cannot split and bypass redaction; also covers other schemes,
    // JSON-escaped URLs, basic-auth creds, and encoded secret variants.
    const tricky = scrubOutboundText(
      [
        `sup\u202eer-secret-n8n-outbound-98765`.replace("sup\u202eer", "sup\u202eer"),
        OUTBOUND_SECRET.slice(0, 5) + "\u200b" + OUTBOUND_SECRET.slice(5),
        "ht\u200etps://internal.example/hook",
        "nats://user:pw@nats:4222",
        "https:\\/\\/internal.example\\/webhook\\/x",
        "admin:hunter2@db.internal:5432",
        Buffer.from(OUTBOUND_SECRET).toString("base64"),
      ].join(" "),
      OUTBOUND_SECRET,
    );
    expect(tricky).not.toContain(OUTBOUND_SECRET);
    expect(tricky).not.toContain("internal.example");
    expect(tricky).not.toContain("nats:4222");
    expect(tricky).not.toContain("hunter2");
    expect(tricky).not.toContain(Buffer.from(OUTBOUND_SECRET).toString("base64"));

    // Configured origins/paths are redacted even without a scheme.
    const withLiterals = scrubOutboundText("Cannot POST /webhook/tok-123 on n8n.local:5678", "", [
      "n8n.local:5678",
      "/webhook/tok-123",
    ]);
    expect(withLiterals).not.toContain("tok-123");
    expect(withLiterals).not.toContain("n8n.local");

    // fromEnv falls back fail-closed (0 connectors) and warns without leaking URLs/secrets.
    const warnings: string[] = [];
    const failClosed = N8nClient.fromEnv(
      {
        N8N_WEBHOOK_BASE_URL: "ftp://secret-host.internal",
        N8N_ALLOWED_WEBHOOKS: "x=webhook/x",
        N8N_OUTBOUND_SECRET: OUTBOUND_SECRET,
      },
      (w) => warnings.push(w),
    );
    expect(failClosed.listConnectors()).toEqual([]);
    expect(warnings.join(" ")).toMatch(/fail-closed/);
    expect(warnings.join(" ")).not.toContain("secret-host.internal");
    expect(warnings.join(" ")).not.toContain(OUTBOUND_SECRET);
  });

  it("blocks redirects (302), enforces timeout, caps responses at 16 KiB, and redacts echoed secrets/URLs", async () => {
    const received: Array<{ path: string; secret: string | undefined; body: unknown }> = [];
    const mockN8n = http.createServer((req, res) => {
      const chunks: Buffer[] = [];
      req.on("data", (c: Buffer) => chunks.push(c));
      req.on("end", () => {
        const raw = Buffer.concat(chunks).toString("utf8");
        received.push({
          path: req.url ?? "",
          secret: req.headers["x-jarvis-secret"] as string | undefined,
          body: raw ? JSON.parse(raw) : null,
        });
        if (req.url === "/webhook/redirect") {
          res.writeHead(302, { Location: "http://127.0.0.1:9/evil" });
          res.end();
          return;
        }
        if (req.url === "/webhook/slow") {
          setTimeout(() => {
            res.writeHead(200, { "Content-Type": "application/json" });
            res.end(JSON.stringify({ ok: true }));
          }, 2500);
          return;
        }
        if (req.url === "/webhook/huge") {
          res.writeHead(200, { "Content-Type": "text/plain" });
          res.end("Z".repeat(MAX_N8N_RESPONSE_BYTES + 2048));
          return;
        }
        if (req.url === "/webhook/error") {
          res.writeHead(500, { "Content-Type": "text/plain" });
          res.end(`internal failure secret=${OUTBOUND_SECRET} at http://secret.internal/x`);
          return;
        }
        if (req.url === "/webhook/multibyte") {
          res.writeHead(200, { "Content-Type": "text/plain; charset=utf-8" });
          res.end("€".repeat(Math.ceil(MAX_N8N_RESPONSE_BYTES / 3) + 100));
          return;
        }
        if (req.url === "/webhook/echo-leak") {
          res.writeHead(200, { "Content-Type": "text/plain" });
          res.end(`ok secret=${OUTBOUND_SECRET} url=http://secret.internal/hook/123`);
          return;
        }
        res.writeHead(200, { "Content-Type": "application/json" });
        res.end(JSON.stringify({ accepted: true }));
      });
    });

    await new Promise<void>((resolve) => mockN8n.listen(0, "127.0.0.1", () => resolve()));
    const addr = mockN8n.address() as { port: number };
    const tmpDir = await fs.mkdtemp(path.join(os.tmpdir(), "jarvis-mcp-n8n-"));
    const store = await NotesStore.create(tmpDir);

    const n8nClient = new N8nClient({
      baseUrl: `http://127.0.0.1:${addr.port}`,
      allowedWebhooks: {
        calendar_create: "webhook/cal",
        gmail_send: "webhook/gmail",
        whatsapp_send: "webhook/whatsapp",
        redirect_hook: "webhook/redirect",
        slow_hook: "webhook/slow",
        huge_hook: "webhook/huge",
        echo_leak: "webhook/echo-leak",
        error_hook: "webhook/error",
        multibyte_hook: "webhook/multibyte",
      },
      outboundSecret: OUTBOUND_SECRET,
      timeoutMs: 1000,
    });
    const webhookIngest = new WebhookIngestHandler({
      secret: SECRET,
      allowedApps: parseAllowedApps("n8n,gmail"),
      publisher: null,
    });
    const srv = await startIntegrationsServer({
      store,
      host: "127.0.0.1",
      port: 0,
      n8nClient,
      webhookIngest,
    });

    try {
      // Unlisted connector rejected
      await expect(n8nClient.invoke("evil_hook", {})).rejects.toThrow(/not configured/);
      // Redirect blocked without exposing target URL
      await expect(n8nClient.invoke("redirect_hook", {})).rejects.toThrow(/redirect blocked/);
      // Timeout enforced (1000 ms clamp vs 2500 ms slow handler)
      await expect(n8nClient.invoke("slow_hook", {})).rejects.toThrow(/timed out/);
      // 16 KiB cap enforced
      const hugeRes = await n8nClient.invoke("huge_hook", {});
      expect(hugeRes.truncated).toBe(true);
      expect(Buffer.byteLength(hugeRes.body, "utf8")).toBe(MAX_N8N_RESPONSE_BYTES);
      // Multi-byte UTF-8 truncation never yields a replacement char at the cap boundary.
      const mbRes = await n8nClient.invoke("multibyte_hook", {});
      expect(mbRes.truncated).toBe(true);
      expect(mbRes.body).not.toContain("\uFFFD");
      expect(Buffer.byteLength(mbRes.body, "utf8")).toBeLessThanOrEqual(MAX_N8N_RESPONSE_BYTES);
      // Echoed secrets & URLs redacted
      const leakRes = await n8nClient.invoke("echo_leak", {});
      expect(leakRes.body).not.toContain(OUTBOUND_SECRET);
      expect(leakRes.body).not.toContain("http://secret.internal");

      // Exercise all 5 MCP connector tools over SSE
      const client = new Client({ name: "v17-test-client", version: "0.2.0" });
      const transport = new SSEClientTransport(new URL(`http://127.0.0.1:${srv.port}/sse`));
      await client.connect(transport);

      const listRes = await client.callTool({ name: "list_connectors", arguments: {} });
      const listJson = JSON.parse(
        ((listRes.content as Array<{ text?: string }>)[0]?.text ?? "{}"),
      ) as { n8n_connectors: string[]; webhook_ingest_enabled: boolean; ingest_allowed_apps: string[] };
      expect(listJson.webhook_ingest_enabled).toBe(true);
      expect(listJson.ingest_allowed_apps).toEqual(["gmail", "n8n"]);
      expect(listJson.n8n_connectors).toContain("whatsapp_send");
      expect(JSON.stringify(listJson)).not.toContain("127.0.0.1");
      expect(JSON.stringify(listJson)).not.toContain(OUTBOUND_SECRET);

      // Reserved typed aliases cannot be reached through the generic tool (any case/whitespace).
      for (const reserved of ["whatsapp_send", " GMAIL_SEND ", "Calendar_Create"]) {
        const reservedRes = await client.callTool({
          name: "trigger_n8n_webhook",
          arguments: { connector: reserved, payload: { ping: 1 } },
        });
        expect(reservedRes.isError).toBe(true);
        expect(JSON.stringify(reservedRes.content)).toMatch(/reserved/);
      }

      const trigRes = await client.callTool({
        name: "trigger_n8n_webhook",
        arguments: { connector: "echo_leak", payload: { ping: 1 } },
      });
      expect(trigRes.isError).toBeFalsy();
      expect(JSON.stringify(trigRes.content)).not.toContain(OUTBOUND_SECRET);
      expect(JSON.stringify(trigRes.content)).not.toContain("secret.internal");

      const badPayloadRes = await client.callTool({
        name: "trigger_n8n_webhook",
        arguments: { connector: "echo_leak", payload: [1, 2] },
      });
      expect(badPayloadRes.isError).toBe(true);

      // Upstream HTTP 5xx returns only alias + status, never the upstream body.
      await expect(n8nClient.invoke("error_hook", {})).rejects.toThrow(
        /^n8n connector "error_hook" returned HTTP 500$/,
      );

      const calRes = await client.callTool({
        name: "create_calendar_event",
        arguments: {
          title: "Daily Sync",
          start_iso: "2026-12-27T10:00:00-03:00",
          end_iso: "2026-12-27T10:30:00-03:00",
          attendees: ["dev@example.com"],
        },
      });
      expect(calRes.isError).toBeFalsy();

      // Inverted timestamps and impossible calendar dates/offsets rejected
      const badCalRes = await client.callTool({
        name: "create_calendar_event",
        arguments: {
          title: "Bad Sync",
          start_iso: "2026-12-27T12:00:00Z",
          end_iso: "2026-12-27T10:00:00Z",
        },
      });
      expect(badCalRes.isError).toBe(true);

      const badDateRes = await client.callTool({
        name: "create_calendar_event",
        arguments: {
          title: "Impossible Date",
          start_iso: "2026-02-30T10:00:00Z",
          end_iso: "2026-02-30T11:00:00Z",
        },
      });
      expect(badDateRes.isError).toBe(true);

      const badOffsetRes = await client.callTool({
        name: "create_calendar_event",
        arguments: {
          title: "Bad Offset",
          start_iso: "2026-12-27T10:00:00+25:00",
          end_iso: "2026-12-27T11:00:00+25:00",
        },
      });
      expect(badOffsetRes.isError).toBe(true);

      const mailRes = await client.callTool({
        name: "send_gmail_message",
        arguments: {
          to: "user@example.com",
          subject: "Status",
          body: "Everything is green.",
          cc: "",
        },
      });
      expect(mailRes.isError).toBeFalsy();

      // Leap day valid in 2024, invalid in 2026/2100.
      const leapOk = await client.callTool({
        name: "create_calendar_event",
        arguments: { title: "Leap", start_iso: "2024-02-29T10:00:00Z", end_iso: "2024-02-29T11:00:00Z" },
      });
      expect(leapOk.isError).toBeFalsy();
      for (const badLeap of ["2026-02-29T10:00:00Z", "2100-02-29T10:00:00Z"]) {
        const r = await client.callTool({
          name: "create_calendar_event",
          arguments: { title: "Leap", start_iso: badLeap, end_iso: badLeap },
        });
        expect(r.isError).toBe(true);
      }

      // Control/ANSI/bidi injection and malformed emails rejected.
      for (const badArgs of [
        { to: "user@example.com", subject: "Hi\x1b[31m", body: "x" },
        { to: "user@example.com", subject: "Hi\u202e", body: "x" },
        { to: "a..b@example.com", subject: "Hi", body: "x" },
        { to: ".a@example.com", subject: "Hi", body: "x" },
        { to: "user@example.com,,", subject: "Hi", body: "x" },
        { to: "user@example.com", subject: "Hi", body: "x", cc: "bad\u2028@example.com" },
      ]) {
        const r = await client.callTool({ name: "send_gmail_message", arguments: badArgs });
        expect(r.isError).toBe(true);
      }
      const badAttendee = await client.callTool({
        name: "create_calendar_event",
        arguments: {
          title: "Sync",
          start_iso: "2026-12-27T10:00:00Z",
          end_iso: "2026-12-27T11:00:00Z",
          attendees: ["ok@example.com\r\n"],
        },
      });
      expect(badAttendee.isError).toBe(true);

      // Notes tools reject non-string title and non-boolean create_if_missing.
      const badTitle = await client.callTool({
        name: "create_note",
        arguments: { path: "t.md", content: "x", title: 123 },
      });
      expect(badTitle.isError).toBe(true);
      const badFlag = await client.callTool({
        name: "append_note",
        arguments: { path: "t.md", content: "x", create_if_missing: "true" },
      });
      expect(badFlag.isError).toBe(true);

      // CRLF header injection rejected
      const badMailRes = await client.callTool({
        name: "send_gmail_message",
        arguments: {
          to: "user@example.com",
          subject: "Hello\r\nBcc: evil@example.com",
          body: "Nope",
        },
      });
      expect(badMailRes.isError).toBe(true);

      const waRes = await client.callTool({
        name: "send_whatsapp_message",
        arguments: { to: "+5511999999999", message: "Oi via Jarvis" },
      });
      expect(waRes.isError).toBeFalsy();

      // Valid WhatsApp JIDs accepted; invalid recipients rejected.
      for (const validJid of [
        "5511999999999@s.whatsapp.net",
        "123456789012345@lid",
        "120363012345678901@g.us",
      ]) {
        const okJid = await client.callTool({
          name: "send_whatsapp_message",
          arguments: { to: validJid, message: "JID test" },
        });
        expect(okJid.isError).toBeFalsy();
      }
      for (const badTo of ["+0123456789", "1234", "12345@invalid.net"]) {
        const badWa = await client.callTool({
          name: "send_whatsapp_message",
          arguments: { to: badTo, message: "nope" },
        });
        expect(badWa.isError).toBe(true);
      }

      await client.close();

      // Verify X-Jarvis-Secret reached mock n8n server on outbound calls
      const calCall = received.find((r) => r.path === "/webhook/cal");
      expect(calCall?.secret).toBe(OUTBOUND_SECRET);
      const waCall = received.find((r) => r.path === "/webhook/whatsapp" && (r.body as Record<string, unknown>)?.to === "+5511999999999");
      expect(waCall?.secret).toBe(OUTBOUND_SECRET);
      const gmailCall = received.find((r) => r.path === "/webhook/gmail");
      expect(gmailCall?.secret).toBe(OUTBOUND_SECRET);
    } finally {
      await srv.close();
      await new Promise<void>((resolve) => mockN8n.close(() => resolve()));
      await fs.rm(tmpDir, { recursive: true, force: true });
    }
  });

  it("blocks trailing-dot metadata hosts, hex IPv4-mapped IPv6, and preserves JSON emails during scrubbing", () => {
    for (const blockedUrl of [
      "http://metadata.google.internal./computeMetadata/v1/",
      "http://metadata.goog./computeMetadata/v1/",
      "http://[::ffff:0.0.0.0]/hook",
      "http://[::ffff:0.1.2.3]/hook",
      "http://[::ffff:169.254.169.254]/latest/meta-data/",
    ]) {
      expect(
        () =>
          new N8nClient({
            allowedWebhooks: { bad: blockedUrl },
            allowExternalOrigins: true,
          }),
      ).toThrow();
    }

    const scrubbed = scrubOutboundText(
      '{"accepted":true,"to":"alice@example.com","dsn":"admin:hunter2@db.internal:5432"}',
      "super-secret-value",
    );
    expect(scrubbed).toContain('"to":"alice@example.com"');
    expect(JSON.parse(scrubbed)).toEqual({
      accepted: true,
      to: "alice@example.com",
      dsn: "[REDACTED_CREDS]",
    });
  });
});
