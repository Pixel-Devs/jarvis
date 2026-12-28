import http, { type IncomingMessage, type ServerResponse } from "node:http";
import { Server } from "@modelcontextprotocol/sdk/server/index.js";
import { SSEServerTransport } from "@modelcontextprotocol/sdk/server/sse.js";
import {
  CallToolRequestSchema,
  ListToolsRequestSchema,
} from "@modelcontextprotocol/sdk/types.js";
import { N8nClient } from "./n8nClient.js";
import { NotesStore } from "./notesStore.js";
import {
  isUnsafeControlOrBidi,
  parseAllowedApps,
  sanitizeSingleLine,
  WebhookIngestHandler,
} from "./webhookIngest.js";

export const INTEGRATIONS_TOOLS = [
  "append_note",
  "create_calendar_event",
  "create_note",
  "list_connectors",
  "list_notes",
  "read_note",
  "send_gmail_message",
  "send_whatsapp_message",
  "trigger_n8n_webhook",
] as const;

const RESERVED_CONNECTOR_ALIASES = new Set([
  "calendar_create",
  "gmail_send",
  "whatsapp_send",
]);
const MAX_SSE_SESSIONS = 32;
const MAX_CONCURRENT_WEBHOOKS = 32;
const MAX_EMAIL_LEN = 254;
const MAX_RECIPIENTS = 50;

const EMAIL_RE =
  /^[A-Za-z0-9.!#$%&'*+/=?^_`{|}~-]+@[A-Za-z0-9](?:[A-Za-z0-9-]{0,61}[A-Za-z0-9])?(?:\.[A-Za-z0-9](?:[A-Za-z0-9-]{0,61}[A-Za-z0-9])?)+$/;
const ISO_DATETIME_RE =
  /^(\d{4})-(\d{2})-(\d{2})T(\d{2}):(\d{2})(?::(\d{2})(?:\.(\d+))?)?(Z|([+-])(\d{2}):(\d{2}))$/i;
const WHATSAPP_TO_RE =
  /^(?:\+?[1-9]\d{6,14}|[0-9]{5,24}@(?:s\.whatsapp\.net|lid)|[0-9]{5,24}(?:-[0-9]{5,20})?@g\.us)$/;
const CONNECTOR_ALIAS_RE = /^[a-z0-9][a-z0-9_-]{0,63}$/;

export interface IntegrationsHttpServer {
  server: http.Server;
  port: number;
  close: () => Promise<void>;
}

function isPlainObject(val: unknown): val is Record<string, unknown> {
  if (typeof val !== "object" || val === null || Array.isArray(val)) {
    return false;
  }
  const proto = Object.getPrototypeOf(val);
  return proto === Object.prototype || proto === null;
}

function rejectUnknownArgs(args: Record<string, unknown>, allowed: readonly string[]): void {
  const allowedSet = new Set(allowed);
  for (const key of Object.keys(args)) {
    if (!allowedSet.has(key)) {
      throw new Error(`unknown argument: ${sanitizeSingleLine(key, 32)}`);
    }
  }
}

function requireString(
  args: Record<string, unknown>,
  key: string,
  allowEmpty = false,
): string {
  const val = args[key];
  if (typeof val !== "string") {
    throw new Error(`argument ${key} must be a string`);
  }
  if (val.includes("\0")) {
    throw new Error(`argument ${key} must not contain null bytes`);
  }
  if (!allowEmpty && !val.trim()) {
    throw new Error(`argument ${key} is required`);
  }
  return val;
}

function assertCleanSingleLine(val: string, key: string): void {
  for (const ch of val) {
    const cp = ch.codePointAt(0);
    if (cp !== undefined && isUnsafeControlOrBidi(cp, false)) {
      throw new Error(`argument ${key} must be single-line without control characters`);
    }
  }
}

function requireSingleLine(
  args: Record<string, unknown>,
  key: string,
  allowEmpty = false,
): string {
  const val = requireString(args, key, allowEmpty);
  assertCleanSingleLine(val, key);
  return val.trim();
}

function validateSingleEmail(raw: string, field: string): string {
  assertCleanSingleLine(raw, field);
  const addr = raw.trim();
  if (!addr || addr.length > MAX_EMAIL_LEN || addr.includes("..") || !EMAIL_RE.test(addr)) {
    throw new Error(`argument ${field} contains an invalid email address`);
  }
  const atIdx = addr.indexOf("@");
  const local = addr.slice(0, atIdx);
  if (!local || local.startsWith(".") || local.endsWith(".") || local.length > 64) {
    throw new Error(`argument ${field} contains an invalid email address`);
  }
  return addr;
}

function validateEmailList(raw: string, field: string): string {
  assertCleanSingleLine(raw, field);
  const rawParts = raw.split(",");
  if (rawParts.length > MAX_RECIPIENTS) {
    throw new Error(`argument ${field} exceeds maximum recipient count`);
  }
  const validated: string[] = [];
  for (const part of rawParts) {
    validated.push(validateSingleEmail(part, field));
  }
  return validated.join(", ");
}

function validateIsoDateTime(raw: string, field: string): number {
  const trimmed = raw.trim();
  const match = ISO_DATETIME_RE.exec(trimmed);
  if (!match) {
    throw new Error(`argument ${field} must be an ISO-8601 timestamp with timezone`);
  }
  const year = Number(match[1]);
  const month = Number(match[2]);
  const day = Number(match[3]);
  const hour = Number(match[4]);
  const minute = Number(match[5]);
  const second = match[6] === undefined ? 0 : Number(match[6]);
  const frac = match[7] ?? "";
  if (frac.length > 9) {
    throw new Error(`argument ${field} has too many fractional second digits`);
  }
  if (year < 1 || month < 1 || month > 12 || hour > 23 || minute > 59 || second > 59) {
    throw new Error(`argument ${field} is not a valid ISO-8601 timestamp`);
  }
  const isLeap = (year % 4 === 0 && year % 100 !== 0) || year % 400 === 0;
  const daysInMonth = [
    31,
    isLeap ? 29 : 28,
    31,
    30,
    31,
    30,
    31,
    31,
    30,
    31,
    30,
    31,
  ][month - 1]!;
  if (day < 1 || day > daysInMonth) {
    throw new Error(`argument ${field} is not a valid ISO-8601 timestamp`);
  }
  if (match[9] !== undefined) {
    const offH = Number(match[10]);
    const offM = Number(match[11]);
    if (offH > 23 || offM > 59) {
      throw new Error(`argument ${field} is not a valid ISO-8601 timestamp`);
    }
  }
  const ms = Date.parse(trimmed);
  if (!Number.isFinite(ms)) {
    throw new Error(`argument ${field} is not a valid ISO-8601 timestamp`);
  }
  return ms;
}

function compareIsoInstants(
  aMs: number,
  aRaw: string,
  bMs: number,
  bRaw: string,
): number {
  if (aMs !== bMs) return aMs < bMs ? -1 : 1;
  const aFrac = (ISO_DATETIME_RE.exec(aRaw.trim())?.[7] ?? "").padEnd(9, "0");
  const bFrac = (ISO_DATETIME_RE.exec(bRaw.trim())?.[7] ?? "").padEnd(9, "0");
  if (aFrac === bFrac) return 0;
  return aFrac < bFrac ? -1 : 1;
}

function formatInvokeResponse(
  connector: string,
  status: number,
  body: string,
  truncated: boolean,
): string {
  const summary = {
    status: "ok",
    connector,
    http_status: status,
    truncated,
    ...(body ? { response: body } : {}),
  };
  return JSON.stringify(summary);
}

function logConnectorMetadata(
  level: "INFO" | "ERROR",
  msg: string,
  extra: Record<string, unknown>,
): void {
  const line = JSON.stringify({ level, msg, service: "integrations-ts", ...extra });
  if (level === "ERROR") {
    console.error(line);
  } else {
    console.log(line);
  }
}

function sanitizeToolError(err: unknown): string {
  const msg = err instanceof Error ? err.message : "tool execution failed";
  // Never propagate OS/filesystem error details containing host paths.
  if (typeof err === "object" && err !== null && "code" in err) {
    const code = String((err as { code?: unknown }).code ?? "");
    if (["EACCES", "ENOENT", "EPERM", "ELOOP", "EISDIR", "ENOTDIR", "ENOSPC"].includes(code)) {
      return `filesystem error (${code})`;
    }
  }
  return msg;
}

function sendStaticJson(
  res: ServerResponse,
  status: number,
  body: Record<string, unknown>,
  extraHeaders: Record<string, string> = {},
): void {
  if (res.headersSent || res.destroyed || res.writableEnded) return;
  const raw = JSON.stringify(body);
  res.writeHead(status, {
    "Content-Type": "application/json",
    "Content-Length": Buffer.byteLength(raw, "utf8"),
    "Cache-Control": "no-store",
    Connection: "close",
    ...extraHeaders,
  });
  res.end(raw);
}

function createMcpServer(
  store: NotesStore,
  n8nClient: N8nClient,
  webhookIngest: WebhookIngestHandler,
): Server {
  const mcp = new Server(
    { name: "jarvis-integrations-ts", version: "0.2.0" },
    { capabilities: { tools: {} } },
  );

  mcp.setRequestHandler(ListToolsRequestSchema, async () => ({
    tools: [
      {
        name: "append_note",
        description: "Append Markdown content to an existing .md note inside notes/.",
        inputSchema: {
          type: "object",
          properties: {
            content: {
              type: "string",
              description: "Markdown content to append",
            },
            create_if_missing: {
              type: "boolean",
              description: "Create the note if it does not exist yet (default: false)",
            },
            path: {
              type: "string",
              description: "Relative .md path inside notes/",
            },
          },
          required: ["content", "path"],
          additionalProperties: false,
        },
      },
      {
        name: "create_calendar_event",
        description: "Create a calendar event via the allowlisted n8n connector calendar_create.",
        inputSchema: {
          type: "object",
          properties: {
            attendees: {
              type: "array",
              items: { type: "string" },
              description: "Optional list of attendee email addresses",
            },
            description: {
              type: "string",
              description: "Optional event description",
            },
            end_iso: {
              type: "string",
              description: "Event end timestamp in ISO-8601 format with timezone",
            },
            start_iso: {
              type: "string",
              description: "Event start timestamp in ISO-8601 format with timezone",
            },
            title: {
              type: "string",
              description: "Single-line calendar event title",
            },
          },
          required: ["end_iso", "start_iso", "title"],
          additionalProperties: false,
        },
      },
      {
        name: "create_note",
        description: "Create or overwrite a Markdown (.md) note inside notes/.",
        inputSchema: {
          type: "object",
          properties: {
            content: {
              type: "string",
              description: "Markdown content to write",
            },
            path: {
              type: "string",
              description: "Relative .md path inside notes/",
            },
            title: {
              type: "string",
              description: "Optional H1 title prepended if content does not start with '# '",
            },
          },
          required: ["content", "path"],
          additionalProperties: false,
        },
      },
      {
        name: "list_connectors",
        description:
          "List configured n8n outbound connector aliases and allowed inbound webhook apps (no URLs or secrets).",
        inputSchema: {
          type: "object",
          properties: {},
          additionalProperties: false,
        },
      },
      {
        name: "list_notes",
        description: "List Markdown (.md) note files inside the sandboxed notes/ directory.",
        inputSchema: {
          type: "object",
          properties: {},
          additionalProperties: false,
        },
      },
      {
        name: "read_note",
        description: "Read a Markdown (.md) note by relative path inside notes/ (max 32 KB).",
        inputSchema: {
          type: "object",
          properties: {
            path: {
              type: "string",
              description: "Relative .md path inside notes/ (e.g. todo.md or work/plan.md)",
            },
          },
          required: ["path"],
          additionalProperties: false,
        },
      },
      {
        name: "send_gmail_message",
        description: "Send an email via the allowlisted n8n connector gmail_send.",
        inputSchema: {
          type: "object",
          properties: {
            body: {
              type: "string",
              description: "Plain-text email body",
            },
            cc: {
              type: "string",
              description: "Optional CC email address(es), comma-separated",
            },
            subject: {
              type: "string",
              description: "Single-line email subject",
            },
            to: {
              type: "string",
              description: "Recipient email address(es), comma-separated",
            },
          },
          required: ["body", "subject", "to"],
          additionalProperties: false,
        },
      },
      {
        name: "send_whatsapp_message",
        description: "Send a WhatsApp message via the allowlisted n8n connector whatsapp_send.",
        inputSchema: {
          type: "object",
          properties: {
            message: {
              type: "string",
              description: "Message body text",
            },
            to: {
              type: "string",
              description: "Recipient phone number (E.164/digits) or WhatsApp JID",
            },
          },
          required: ["message", "to"],
          additionalProperties: false,
        },
      },
      {
        name: "trigger_n8n_webhook",
        description:
          "Trigger an explicitly allowlisted generic n8n webhook alias (reserved typed aliases calendar_create, gmail_send, and whatsapp_send must use their dedicated tools).",
        inputSchema: {
          type: "object",
          properties: {
            connector: {
              type: "string",
              description: "Generic connector alias configured in N8N_ALLOWED_WEBHOOKS",
            },
            payload: {
              type: "object",
              description: "Optional JSON object payload sent to the webhook",
              additionalProperties: true,
            },
          },
          required: ["connector"],
          additionalProperties: false,
        },
      },
    ],
  }));

  const runN8n = async (connector: string, payload: Record<string, unknown>): Promise<string> => {
    try {
      const res = await n8nClient.invoke(connector, payload);
      logConnectorMetadata("INFO", "n8n connector invoked", {
        connector: res.connector,
        status: res.status,
        truncated: res.truncated,
      });
      return formatInvokeResponse(res.connector, res.status, res.body, res.truncated);
    } catch (err) {
      const normalized = connector.trim().toLowerCase();
      const safeConnector = CONNECTOR_ALIAS_RE.test(normalized) ? normalized : "invalid";
      logConnectorMetadata("ERROR", "n8n connector failed", {
        connector: safeConnector,
      });
      throw err;
    }
  };

  mcp.setRequestHandler(CallToolRequestSchema, async (request) => {
    const { name, arguments: rawArgs } = request.params;
    const args = isPlainObject(rawArgs) ? rawArgs : rawArgs === undefined ? {} : null;
    if (!args) {
      return {
        isError: true,
        content: [{ type: "text", text: "tool arguments must be a JSON object" }],
      };
    }

    try {
      switch (name) {
        case "list_notes": {
          rejectUnknownArgs(args, []);
          const files = await store.listNotes();
          return {
            content: [
              {
                type: "text",
                text: files.length === 0 ? "No Markdown notes found." : files.join("\n"),
              },
            ],
          };
        }
        case "read_note": {
          rejectUnknownArgs(args, ["path"]);
          const relPath = requireString(args, "path");
          const text = await store.readNote(relPath);
          return {
            content: [{ type: "text", text }],
          };
        }
        case "create_note": {
          rejectUnknownArgs(args, ["path", "content", "title"]);
          const relPath = requireString(args, "path");
          const content = requireString(args, "content", true);
          let title: string | undefined;
          if (args.title !== undefined) {
            title = requireSingleLine(args, "title", true) || undefined;
          }
          const savedPath = await store.createNote(relPath, content, title);
          return {
            content: [{ type: "text", text: `Created note ${savedPath}` }],
          };
        }
        case "append_note": {
          rejectUnknownArgs(args, ["path", "content", "create_if_missing"]);
          const relPath = requireString(args, "path");
          const content = requireString(args, "content", true);
          if (args.create_if_missing !== undefined && typeof args.create_if_missing !== "boolean") {
            throw new Error("argument create_if_missing must be a boolean");
          }
          const createIfMissing = args.create_if_missing === true;
          const savedPath = await store.appendNote(relPath, content, createIfMissing);
          return {
            content: [{ type: "text", text: `Appended to note ${savedPath}` }],
          };
        }
        case "list_connectors": {
          rejectUnknownArgs(args, []);
          return {
            content: [
              {
                type: "text",
                text: JSON.stringify({
                  n8n_connectors: n8nClient.listConnectors(),
                  webhook_ingest_enabled: webhookIngest.isEnabled(),
                  ingest_allowed_apps: webhookIngest.getAllowedApps(),
                }),
              },
            ],
          };
        }
        case "trigger_n8n_webhook": {
          rejectUnknownArgs(args, ["connector", "payload"]);
          const connector = requireSingleLine(args, "connector").toLowerCase();
          // Prevent bypassing typed validation or downgrading destructive tools via generic alias routing.
          if (RESERVED_CONNECTOR_ALIASES.has(connector)) {
            throw new Error(
              `connector "${connector}" is reserved; use its dedicated MCP tool`,
            );
          }
          let payload: Record<string, unknown> = {};
          if (args.payload !== undefined) {
            if (!isPlainObject(args.payload)) {
              throw new Error("argument payload must be a JSON object");
            }
            payload = args.payload;
          }
          const text = await runN8n(connector, payload);
          return { content: [{ type: "text", text }] };
        }
        case "create_calendar_event": {
          rejectUnknownArgs(args, ["title", "start_iso", "end_iso", "description", "attendees"]);
          const title = requireSingleLine(args, "title");
          const startIso = requireSingleLine(args, "start_iso");
          const endIso = requireSingleLine(args, "end_iso");
          const startMs = validateIsoDateTime(startIso, "start_iso");
          const endMs = validateIsoDateTime(endIso, "end_iso");
          if (compareIsoInstants(startMs, startIso, endMs, endIso) > 0) {
            throw new Error("argument start_iso must be earlier than or equal to end_iso");
          }
          const eventPayload: Record<string, unknown> = {
            title,
            start_iso: startIso,
            end_iso: endIso,
          };
          if (args.description !== undefined) {
            eventPayload.description = requireString(args, "description", true);
          }
          if (args.attendees !== undefined) {
            if (!Array.isArray(args.attendees)) {
              throw new Error("argument attendees must be an array of email strings");
            }
            if (args.attendees.length > MAX_RECIPIENTS) {
              throw new Error("argument attendees exceeds maximum count");
            }
            const validated: string[] = [];
            for (const entry of args.attendees) {
              if (typeof entry !== "string") {
                throw new Error("argument attendees entries must be strings");
              }
              validated.push(validateSingleEmail(entry, "attendees"));
            }
            eventPayload.attendees = validated;
          }
          const text = await runN8n("calendar_create", eventPayload);
          return { content: [{ type: "text", text }] };
        }
        case "send_gmail_message": {
          rejectUnknownArgs(args, ["to", "subject", "body", "cc"]);
          const to = validateEmailList(requireSingleLine(args, "to"), "to");
          const subject = requireSingleLine(args, "subject");
          const body = requireString(args, "body");
          const mailPayload: Record<string, unknown> = { to, subject, body };
          if (args.cc !== undefined) {
            const rawCc = requireSingleLine(args, "cc", true);
            if (rawCc) {
              mailPayload.cc = validateEmailList(rawCc, "cc");
            }
          }
          const text = await runN8n("gmail_send", mailPayload);
          return { content: [{ type: "text", text }] };
        }
        case "send_whatsapp_message": {
          rejectUnknownArgs(args, ["to", "message"]);
          const to = requireSingleLine(args, "to");
          if (!WHATSAPP_TO_RE.test(to)) {
            throw new Error("argument to must be a valid phone number or WhatsApp JID");
          }
          const message = requireString(args, "message");
          const text = await runN8n("whatsapp_send", { to, message });
          return { content: [{ type: "text", text }] };
        }
        default:
          return {
            isError: true,
            content: [{ type: "text", text: `unknown tool: ${sanitizeSingleLine(name, 64)}` }],
          };
      }
    } catch (err) {
      return {
        isError: true,
        content: [{ type: "text", text: sanitizeToolError(err) }],
      };
    }
  });

  return mcp;
}

export async function startIntegrationsServer(opts: {
  store: NotesStore;
  host?: string;
  port?: number;
  startedAtMs?: number;
  n8nClient?: N8nClient;
  webhookIngest?: WebhookIngestHandler;
  allowedHosts?: string[];
  maxSseSessions?: number;
  maxConcurrentWebhooks?: number;
}): Promise<IntegrationsHttpServer> {
  const host = opts.host ?? "0.0.0.0";
  const port = opts.port ?? 3001;
  const startedAtMs = opts.startedAtMs ?? Date.now();
  const maxSseSessions = opts.maxSseSessions ?? MAX_SSE_SESSIONS;
  const maxConcurrentWebhooks = opts.maxConcurrentWebhooks ?? MAX_CONCURRENT_WEBHOOKS;
  const n8nClient = opts.n8nClient ?? new N8nClient();
  const webhookIngest =
    opts.webhookIngest ??
    new WebhookIngestHandler({
      secret: "",
      allowedApps: parseAllowedApps(),
      publisher: null,
    });
  const allowedHosts = opts.allowedHosts?.filter((h) => h.trim().length > 0) ?? [];
  const sseTransportOpts =
    allowedHosts.length > 0
      ? { enableDnsRebindingProtection: true, allowedHosts }
      : { enableDnsRebindingProtection: false };

  const transports = new Map<string, SSEServerTransport>();
  const servers = new Set<Server>();
  const activeWebhooks = new Set<Promise<void>>();
  const activeMessages = new Set<Promise<void>>();
  let shuttingDown = false;

  const httpServer = http.createServer(async (req: IncomingMessage, res: ServerResponse) => {
    try {
      let reqUrl: URL;
      try {
        reqUrl = new URL(req.url ?? "/", `http://${req.headers.host ?? "localhost"}`);
      } catch {
        sendStaticJson(res, 400, { error: "invalid request URL or Host header" });
        req.resume();
        return;
      }

      if (req.method === "GET" && reqUrl.pathname === "/healthz") {
        const uptimeSec = Math.floor((Date.now() - startedAtMs) / 1000);
        res.writeHead(200, { "Content-Type": "application/json" });
        res.end(
          JSON.stringify({
            status: "ok",
            service: "integrations-ts",
            uptime_sec: Math.max(0, uptimeSec),
          }),
        );
        return;
      }

      if (reqUrl.pathname === "/webhooks/in" || reqUrl.pathname.startsWith("/webhooks/in/")) {
        if (shuttingDown) {
          sendStaticJson(res, 503, { error: "server shutting down" });
          req.resume();
          return;
        }
        if (req.method !== "POST") {
          sendStaticJson(res, 405, { error: "method not allowed" }, { Allow: "POST" });
          req.resume();
          return;
        }
        if (reqUrl.pathname === "/webhooks/in" || reqUrl.pathname === "/webhooks/in/") {
          sendStaticJson(res, 400, { error: "missing app name" });
          req.resume();
          return;
        }
        const suffix = reqUrl.pathname.slice("/webhooks/in/".length);
        if (suffix.includes("/")) {
          sendStaticJson(res, 404, { error: "not found" });
          req.resume();
          return;
        }
        if (activeWebhooks.size >= maxConcurrentWebhooks) {
          sendStaticJson(res, 503, { error: "too many concurrent webhook requests" });
          req.resume();
          return;
        }
        const task = webhookIngest.handle(req, res, suffix);
        activeWebhooks.add(task);
        try {
          await task;
        } finally {
          activeWebhooks.delete(task);
        }
        return;
      }

      if (req.method === "GET" && reqUrl.pathname === "/sse") {
        if (shuttingDown || transports.size >= maxSseSessions) {
          sendStaticJson(res, 503, { error: "sse unavailable" });
          return;
        }
        const transport = new SSEServerTransport("/messages", res, sseTransportOpts);
        const mcp = createMcpServer(opts.store, n8nClient, webhookIngest);
        transports.set(transport.sessionId, transport);
        servers.add(mcp);

        res.on("close", () => {
          transports.delete(transport.sessionId);
          servers.delete(mcp);
          void mcp.close().catch(() => {});
        });

        try {
          await mcp.connect(transport);
        } catch (err) {
          transports.delete(transport.sessionId);
          servers.delete(mcp);
          void mcp.close().catch(() => {});
          if (!res.headersSent) {
            res.writeHead(500).end("SSE connection failed");
          } else if (!res.destroyed && !res.writableEnded) {
            res.end();
          }
          console.error(
            JSON.stringify({
              level: "ERROR",
              msg: "failed to connect SSE MCP transport",
              service: "integrations-ts",
              error: err instanceof Error ? err.name : "connect_error",
            }),
          );
        }
        return;
      }

      if (req.method === "POST" && reqUrl.pathname === "/messages") {
        if (shuttingDown) {
          sendStaticJson(res, 503, { error: "server shutting down" });
          req.resume();
          return;
        }
        const sessionId = reqUrl.searchParams.get("sessionId");
        if (!sessionId) {
          sendStaticJson(res, 400, { error: "missing sessionId" });
          return;
        }
        const transport = transports.get(sessionId);
        if (!transport) {
          sendStaticJson(res, 404, { error: "unknown sessionId" });
          return;
        }
        const msgTask = Promise.resolve(transport.handlePostMessage(req, res));
        activeMessages.add(msgTask);
        try {
          await msgTask;
        } finally {
          activeMessages.delete(msgTask);
        }
        return;
      }

      res.writeHead(404).end("not found");
    } catch {
      if (!res.headersSent && !res.destroyed && !res.writableEnded) {
        res.writeHead(500, { "Content-Type": "application/json" });
        res.end(JSON.stringify({ error: "internal server error" }));
      } else if (!res.destroyed && !res.writableEnded) {
        res.end();
      }
    }
  });

  httpServer.headersTimeout = 10_000;
  httpServer.requestTimeout = 30_000;

  await new Promise<void>((resolve, reject) => {
    httpServer.once("error", reject);
    httpServer.listen(port, host, () => {
      httpServer.off("error", reject);
      resolve();
    });
  });

  const addr = httpServer.address();
  const actualPort = typeof addr === "object" && addr ? addr.port : port;

  return {
    server: httpServer,
    port: actualPort,
    close: async () => {
      shuttingDown = true;
      httpServer.closeIdleConnections?.();
      const closePromise = new Promise<void>((resolve) => httpServer.close(() => resolve()));

      // Allow brief grace window for in-flight webhook and MCP message handlers before closing sockets.
      const inFlight = [...activeWebhooks, ...activeMessages];
      if (inFlight.length > 0) {
        await Promise.race([
          Promise.allSettled(inFlight),
          new Promise<void>((resolve) => {
            const t = setTimeout(resolve, 5_000);
            t.unref?.();
          }),
        ]);
      }

      await Promise.allSettled([...servers].map((s) => s.close()));
      servers.clear();
      transports.clear();

      httpServer.closeAllConnections?.();
      await Promise.race([
        closePromise,
        new Promise<void>((resolve) => {
          const t = setTimeout(resolve, 3_000);
          t.unref?.();
        }),
      ]);
    },
  };
}
