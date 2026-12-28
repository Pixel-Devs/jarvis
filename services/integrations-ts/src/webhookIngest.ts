import crypto from "node:crypto";
import type { IncomingMessage, ServerResponse } from "node:http";

export const DEFAULT_INGEST_ALLOWED_APPS = "n8n,whatsapp,gmail,calendar";
export const MAX_WEBHOOK_BODY_BYTES = 64 * 1024;
export const WEBHOOK_BODY_READ_TIMEOUT_MS = 10_000;
export const JETSTREAM_PUBLISH_TIMEOUT_MS = 5_000;
export const MAX_METADATA_DEPTH = 16;
export const MAX_METADATA_NODES = 512;

const MAX_EVENT_APP_BYTES = 64;
const MAX_EVENT_TYPE_BYTES = 128;
const MAX_EVENT_TITLE_BYTES = 512;
const MAX_EVENT_BODY_BYTES = 8192;
const MAX_EVENT_SENDER_BYTES = 256;

const APP_RE = /^[a-z0-9_-]{1,64}$/;
const TRACE_ID_RE = /^[A-Za-z0-9][A-Za-z0-9_-]{7,127}$/;
const BEARER_RE = /^Bearer\s+(\S+)$/i;
const SHA256_SIG_RE = /^sha256=([0-9a-fA-F]{64})$/;

const ALLOWED_PRIORITIES = new Set(["low", "normal", "high", "urgent"]);
const ALLOWED_TOP_LEVEL_KEYS = new Set([
  "app",
  "event_type",
  "title",
  "body",
  "priority",
  "sender",
  "metadata",
]);
const FORBIDDEN_OBJECT_KEYS = new Set(["__proto__", "constructor", "prototype"]);

const COMPARE_KEY = crypto.randomBytes(32);
const UTF8_DECODER = new TextDecoder("utf-8", { fatal: true });

export type ProactivePriority = "low" | "normal" | "high" | "urgent";
export type EnvelopePriority = "low" | "normal" | "high";

export interface EventsInPayload {
  app: string;
  event_type: string;
  title: string;
  body: string;
  priority: ProactivePriority;
  sender?: string;
  metadata?: Record<string, unknown>;
}

export interface JarvisEnvelope<TPayload> {
  trace_id: string;
  timestamp: string;
  source: string;
  priority: EnvelopePriority;
  payload: TPayload;
}

export interface JetStreamPublishResult {
  duplicate?: boolean;
}

export interface JetStreamPublisher {
  publish: (
    subject: string,
    data: Uint8Array,
    traceId: string,
  ) => Promise<JetStreamPublishResult | void>;
}

export type WebhookLogger = (
  level: "INFO" | "WARN" | "ERROR",
  msg: string,
  extra?: Record<string, unknown>,
) => void;

export interface WebhookIngestOptions {
  secret: string;
  allowedApps: Set<string>;
  publisher: JetStreamPublisher | null;
  maxBodyBytes?: number;
  bodyReadTimeoutMs?: number;
  logger?: WebhookLogger;
}

function defaultLogger(
  level: "INFO" | "WARN" | "ERROR",
  msg: string,
  extra: Record<string, unknown> = {},
): void {
  const line = JSON.stringify({ level, msg, service: "integrations-ts", ...extra });
  if (level === "ERROR" || level === "WARN") {
    console.error(line);
  } else {
    console.log(line);
  }
}

export function generateUuidV7(nowMs: number = Date.now()): string {
  const bytes = crypto.randomBytes(16);
  const ts = BigInt(Math.max(0, Math.floor(nowMs)));
  bytes[0] = Number((ts >> 40n) & 0xffn);
  bytes[1] = Number((ts >> 32n) & 0xffn);
  bytes[2] = Number((ts >> 24n) & 0xffn);
  bytes[3] = Number((ts >> 16n) & 0xffn);
  bytes[4] = Number((ts >> 8n) & 0xffn);
  bytes[5] = Number(ts & 0xffn);
  bytes[6] = (bytes[6]! & 0x0f) | 0x70; // version 7
  bytes[8] = (bytes[8]! & 0x3f) | 0x80; // RFC 9562 variant
  const hex = bytes.toString("hex");
  return `${hex.slice(0, 8)}-${hex.slice(8, 12)}-${hex.slice(12, 16)}-${hex.slice(16, 20)}-${hex.slice(20)}`;
}

export function parseAllowedApps(raw?: string, onWarn?: (msg: string) => void): Set<string> {
  const effective = raw === undefined ? DEFAULT_INGEST_ALLOWED_APPS : raw;
  const result = new Set<string>();
  for (const part of effective.split(",")) {
    const normalized = part.trim().toLowerCase();
    if (!normalized) continue;
    if (APP_RE.test(normalized)) {
      result.add(normalized);
    } else {
      onWarn?.("ignoring invalid entry in INGEST_ALLOWED_APPS");
    }
  }
  return result;
}

export function isUnsafeControlOrBidi(cp: number, allowMultiline = false): boolean {
  if (allowMultiline && (cp === 0x0a || cp === 0x09)) {
    return false;
  }
  if (cp <= 0x1f || (cp >= 0x7f && cp <= 0x9f)) return true;
  if (cp === 0x061c || cp === 0x200e || cp === 0x200f) return true;
  if (cp >= 0x200b && cp <= 0x200d) return true;
  if (cp === 0xfeff || cp === 0x2028 || cp === 0x2029) return true;
  if (cp >= 0x202a && cp <= 0x202e) return true;
  if (cp >= 0x2066 && cp <= 0x2069) return true;
  return false;
}

export function truncateUtf8(input: string, maxBytes: number): string {
  if (maxBytes <= 0) return "";
  let out = "";
  let bytes = 0;
  for (const ch of input) {
    if (ch === "\0") continue;
    const chBytes = Buffer.byteLength(ch, "utf8");
    if (bytes + chBytes > maxBytes) {
      break;
    }
    out += ch;
    bytes += chBytes;
  }
  return out;
}

export function sanitizeSingleLine(input: string, maxBytes: number): string {
  let cleaned = "";
  for (const ch of input) {
    if (ch === "\n" || ch === "\r" || ch === "\t") {
      cleaned += " ";
      continue;
    }
    const cp = ch.codePointAt(0);
    if (cp !== undefined && isUnsafeControlOrBidi(cp, false)) {
      continue;
    }
    cleaned += ch;
  }
  return truncateUtf8(cleaned.trim(), maxBytes).trim();
}

export function sanitizeMultiline(input: string, maxBytes: number): string {
  let cleaned = "";
  const normalized = input.replaceAll("\r\n", "\n").replaceAll("\r", "\n");
  for (const ch of normalized) {
    const cp = ch.codePointAt(0);
    if (cp !== undefined && isUnsafeControlOrBidi(cp, true)) {
      continue;
    }
    cleaned += ch;
  }
  return truncateUtf8(cleaned, maxBytes);
}

function isPlainObject(val: unknown): val is Record<string, unknown> {
  if (typeof val !== "object" || val === null || Array.isArray(val)) {
    return false;
  }
  const proto = Object.getPrototypeOf(val);
  return proto === Object.prototype || proto === null;
}

function sanitizePlainValue(
  val: unknown,
  depth: number,
  budget: { nodes: number },
): unknown {
  budget.nodes++;
  if (budget.nodes > MAX_METADATA_NODES) {
    throw new Error("metadata size limit exceeded");
  }
  if (Array.isArray(val)) {
    if (depth >= MAX_METADATA_DEPTH) {
      throw new Error("metadata nesting limit exceeded");
    }
    return val.map((item) => sanitizePlainValue(item, depth + 1, budget));
  }
  if (isPlainObject(val)) {
    if (depth >= MAX_METADATA_DEPTH) {
      throw new Error("metadata nesting limit exceeded");
    }
    const out: Record<string, unknown> = {};
    for (const [k, v] of Object.entries(val)) {
      if (FORBIDDEN_OBJECT_KEYS.has(k)) {
        throw new Error("metadata contains forbidden key");
      }
      Object.defineProperty(out, k, {
        value: sanitizePlainValue(v, depth + 1, budget),
        enumerable: true,
        writable: true,
        configurable: true,
      });
    }
    return out;
  }
  if (
    val === null ||
    typeof val === "string" ||
    typeof val === "boolean" ||
    (typeof val === "number" && Number.isFinite(val))
  ) {
    return val;
  }
  throw new Error("metadata contains unsupported value type");
}

function constantTimeStringEqual(candidate: string, expected: string): boolean {
  const candidateDigest = crypto
    .createHmac("sha256", COMPARE_KEY)
    .update(candidate, "utf8")
    .digest();
  const expectedDigest = crypto
    .createHmac("sha256", COMPARE_KEY)
    .update(expected, "utf8")
    .digest();
  return crypto.timingSafeEqual(candidateDigest, expectedDigest);
}

function verifyHmacSignature(secret: string, rawBody: Buffer, headerValue: string): boolean {
  const match = SHA256_SIG_RE.exec(headerValue.trim());
  if (!match) return false;
  const provided = Buffer.from(match[1]!, "hex");
  if (provided.length !== 32) return false;
  const expected = crypto
    .createHmac("sha256", Buffer.from(secret, "utf8"))
    .update(rawBody)
    .digest();
  return crypto.timingSafeEqual(provided, expected);
}

interface HeaderLookup {
  present: boolean;
  duplicate: boolean;
  value: string;
}

function getRawHeader(rawHeaders: string[], targetLower: string): HeaderLookup {
  let count = 0;
  let value = "";
  for (let i = 0; i + 1 < rawHeaders.length; i += 2) {
    if (rawHeaders[i]!.toLowerCase() === targetLower) {
      count++;
      value = rawHeaders[i + 1]!;
    }
  }
  return {
    present: count > 0,
    duplicate: count > 1,
    value,
  };
}

class HttpPayloadError extends Error {
  readonly status: number;
  readonly closeConnection: boolean;

  constructor(status: number, message: string, closeConnection = false) {
    super(message);
    this.status = status;
    this.closeConnection = closeConnection;
  }
}

async function readRawBodyWithLimit(
  req: IncomingMessage,
  maxBytes: number,
  timeoutMs: number,
): Promise<Buffer> {
  const cl = getRawHeader(req.rawHeaders, "content-length");
  if (cl.duplicate) {
    throw new HttpPayloadError(400, "duplicate content-length header", true);
  }
  let declaredLen: number | null = null;
  if (cl.present) {
    const trimmed = cl.value.trim();
    if (!/^\d+$/.test(trimmed)) {
      throw new HttpPayloadError(400, "invalid content-length header", true);
    }
    const parsedLen = Number(trimmed);
    if (!Number.isSafeInteger(parsedLen) || parsedLen > maxBytes) {
      throw new HttpPayloadError(413, "payload too large", true);
    }
    declaredLen = parsedLen;
  }

  return await new Promise<Buffer>((resolve, reject) => {
    const chunks: Buffer[] = [];
    let total = 0;
    let settled = false;

    const cleanup = (): void => {
      clearTimeout(timer);
      req.removeListener("data", onData);
      req.removeListener("end", onEnd);
      req.removeListener("error", onError);
      req.removeListener("close", onClose);
    };

    const finishErr = (err: Error): void => {
      if (settled) return;
      settled = true;
      req.pause();
      cleanup();
      // Keep a no-op error handler on the request stream until teardown so a late RST never crashes Node.
      req.once("error", () => {});
      reject(err);
    };

    const timer = setTimeout(() => {
      finishErr(new HttpPayloadError(408, "request body read timeout", true));
    }, timeoutMs);
    timer.unref?.();

    const onData = (chunk: Buffer | string): void => {
      const buf = typeof chunk === "string" ? Buffer.from(chunk, "utf8") : chunk;
      total += buf.length;
      if (total > maxBytes) {
        finishErr(new HttpPayloadError(413, "payload too large", true));
        return;
      }
      chunks.push(buf);
    };

    const onEnd = (): void => {
      if (settled) return;
      if (declaredLen !== null && total !== declaredLen) {
        finishErr(new HttpPayloadError(400, "content-length mismatch", true));
        return;
      }
      settled = true;
      cleanup();
      resolve(Buffer.concat(chunks, total));
    };

    const onError = (): void => {
      finishErr(new HttpPayloadError(400, "failed to read request body", true));
    };

    const onClose = (): void => {
      if (!req.complete) {
        finishErr(new HttpPayloadError(400, "request aborted", true));
      }
    };

    req.on("data", onData);
    req.once("end", onEnd);
    req.once("error", onError);
    req.once("close", onClose);
  });
}

function sendJson(
  res: ServerResponse,
  status: number,
  body: Record<string, unknown>,
  closeConnection = false,
): void {
  if (res.headersSent || res.destroyed || res.writableEnded) return;
  const raw = JSON.stringify(body);
  const headers: Record<string, string | number> = {
    "Content-Type": "application/json",
    "Content-Length": Buffer.byteLength(raw, "utf8"),
    "Cache-Control": "no-store",
  };
  if (closeConnection) {
    headers["Connection"] = "close";
  }
  res.writeHead(status, headers);
  res.end(raw);
}

function teardownAfterResponse(req: IncomingMessage, res: ServerResponse): void {
  req.pause();
  let tornDown = false;
  const destroy = (): void => {
    if (tornDown) return;
    tornDown = true;
    res.removeListener("finish", destroy);
    res.removeListener("close", destroy);
    const socket = req.socket;
    if (socket && !socket.destroyed) {
      socket.end();
      const killTimer = setTimeout(() => {
        if (!socket.destroyed) socket.destroy();
      }, 250);
      killTimer.unref?.();
    }
  };
  if (res.destroyed || res.writableFinished) {
    destroy();
    return;
  }
  res.once("finish", destroy);
  res.once("close", destroy);
}

export class WebhookIngestHandler {
  private readonly secret: string;
  private readonly allowedApps: Set<string>;
  private readonly publisher: JetStreamPublisher | null;
  private readonly maxBodyBytes: number;
  private readonly bodyReadTimeoutMs: number;
  private readonly logger: WebhookLogger;

  constructor(opts: WebhookIngestOptions) {
    const maxBodyBytes = opts.maxBodyBytes ?? MAX_WEBHOOK_BODY_BYTES;
    const bodyReadTimeoutMs = opts.bodyReadTimeoutMs ?? WEBHOOK_BODY_READ_TIMEOUT_MS;
    if (!Number.isFinite(maxBodyBytes) || maxBodyBytes <= 0) {
      throw new Error("maxBodyBytes must be a positive number");
    }
    if (!Number.isFinite(bodyReadTimeoutMs) || bodyReadTimeoutMs <= 0) {
      throw new Error("bodyReadTimeoutMs must be a positive number");
    }
    this.secret = opts.secret.trim();
    this.allowedApps = new Set(opts.allowedApps);
    this.publisher = opts.publisher;
    this.maxBodyBytes = Math.floor(maxBodyBytes);
    this.bodyReadTimeoutMs = Math.floor(bodyReadTimeoutMs);
    this.logger = opts.logger ?? defaultLogger;
  }

  static fromEnv(
    publisher: JetStreamPublisher | null,
    env: NodeJS.ProcessEnv = process.env,
    logger: WebhookLogger = defaultLogger,
  ): WebhookIngestHandler {
    return new WebhookIngestHandler({
      secret: env.WEBHOOK_INGEST_SECRET ?? "",
      allowedApps: parseAllowedApps(env.INGEST_ALLOWED_APPS, (warn) => logger("WARN", warn)),
      publisher,
      logger,
    });
  }

  isEnabled(): boolean {
    return this.secret.length > 0;
  }

  getAllowedApps(): string[] {
    return [...this.allowedApps].sort();
  }

  async handle(req: IncomingMessage, res: ServerResponse, rawAppParam: string): Promise<void> {
    if (!this.isEnabled()) {
      sendJson(res, 503, { error: "webhook ingestion disabled" }, true);
      teardownAfterResponse(req, res);
      return;
    }

    const secretHeader = getRawHeader(req.rawHeaders, "x-jarvis-webhook-secret");
    const authHeader = getRawHeader(req.rawHeaders, "authorization");
    const sigHeader = getRawHeader(req.rawHeaders, "x-jarvis-signature-256");

    if (secretHeader.duplicate || authHeader.duplicate || sigHeader.duplicate) {
      sendJson(res, 401, { error: "unauthorized" }, true);
      teardownAfterResponse(req, res);
      return;
    }

    if (!secretHeader.present && !authHeader.present && !sigHeader.present) {
      sendJson(res, 401, { error: "unauthorized" }, true);
      teardownAfterResponse(req, res);
      return;
    }

    // Fail closed if any supplied auth header is malformed or invalid.
    if (secretHeader.present) {
      if (!constantTimeStringEqual(secretHeader.value.trim(), this.secret)) {
        sendJson(res, 401, { error: "unauthorized" }, true);
        teardownAfterResponse(req, res);
        return;
      }
    }

    if (authHeader.present) {
      const match = BEARER_RE.exec(authHeader.value.trim());
      if (!match || !constantTimeStringEqual(match[1]!, this.secret)) {
        sendJson(res, 401, { error: "unauthorized" }, true);
        teardownAfterResponse(req, res);
        return;
      }
    }

    if (sigHeader.present && !SHA256_SIG_RE.test(sigHeader.value.trim())) {
      sendJson(res, 401, { error: "unauthorized" }, true);
      teardownAfterResponse(req, res);
      return;
    }

    let rawBody: Buffer;
    try {
      rawBody = await readRawBodyWithLimit(req, this.maxBodyBytes, this.bodyReadTimeoutMs);
    } catch (err) {
      const status = err instanceof HttpPayloadError ? err.status : 400;
      const msg = err instanceof HttpPayloadError ? err.message : "invalid request body";
      const closeConn = err instanceof HttpPayloadError ? err.closeConnection : true;
      sendJson(res, status, { error: msg }, closeConn);
      if (closeConn) {
        teardownAfterResponse(req, res);
      }
      return;
    }

    if (sigHeader.present && !verifyHmacSignature(this.secret, rawBody, sigHeader.value)) {
      sendJson(res, 401, { error: "unauthorized" }, true);
      teardownAfterResponse(req, res);
      return;
    }

    let app: string;
    try {
      app = decodeURIComponent(rawAppParam).toLowerCase();
    } catch {
      sendJson(res, 400, { error: "invalid app name" });
      return;
    }
    if (!APP_RE.test(app)) {
      sendJson(res, 400, { error: "invalid app name" });
      return;
    }
    if (!this.allowedApps.has(app)) {
      sendJson(res, 403, { error: "app not allowed" });
      return;
    }

    const traceHeader = getRawHeader(req.rawHeaders, "x-jarvis-trace-id");
    if (traceHeader.duplicate) {
      sendJson(res, 400, { error: "duplicate trace id header" });
      return;
    }
    let traceId: string;
    if (traceHeader.present) {
      const candidate = traceHeader.value.trim();
      if (!TRACE_ID_RE.test(candidate)) {
        sendJson(res, 400, { error: "invalid x-jarvis-trace-id header" });
        return;
      }
      traceId = candidate;
    } else {
      traceId = generateUuidV7();
    }

    let decoded: string;
    try {
      decoded = UTF8_DECODER.decode(rawBody);
    } catch {
      sendJson(res, 400, { error: "invalid utf-8" });
      return;
    }

    let parsed: unknown;
    try {
      parsed = JSON.parse(decoded);
    } catch {
      // Never echo V8 SyntaxError message (it may contain raw body snippets/secrets).
      sendJson(res, 400, { error: "invalid JSON" });
      return;
    }

    let parsedPayload: EventsInPayload;
    try {
      parsedPayload = validateEventsInPayload(app, parsed);
    } catch (err) {
      sendJson(res, 400, {
        error: err instanceof Error ? err.message : "invalid payload",
      });
      return;
    }

    const subject = `jarvis.events.in.${app}`;
    const envelopePriority: EnvelopePriority =
      parsedPayload.priority === "urgent" ? "high" : parsedPayload.priority;
    const envelope: JarvisEnvelope<EventsInPayload> = {
      trace_id: traceId,
      timestamp: new Date().toISOString(),
      source: "integrations-ts/webhook",
      priority: envelopePriority,
      payload: parsedPayload,
    };

    if (!this.publisher) {
      this.logger("ERROR", "webhook ingest rejected: nats unavailable", {
        trace_id: traceId,
        app,
        event_type: parsedPayload.event_type,
        priority: parsedPayload.priority,
        subject,
      });
      sendJson(res, 503, { error: "event bus unavailable" });
      return;
    }

    let duplicate = false;
    try {
      const encoded = Buffer.from(JSON.stringify(envelope), "utf8");
      const ack = await this.publisher.publish(subject, encoded, traceId);
      duplicate = ack?.duplicate === true;
    } catch {
      this.logger("ERROR", "webhook ingest jetstream publish failed", {
        trace_id: traceId,
        app,
        event_type: parsedPayload.event_type,
        priority: parsedPayload.priority,
        subject,
      });
      sendJson(res, 503, { error: "event bus unavailable" });
      return;
    }

    // Strictly metadata only: never log title, body, sender, metadata, or secrets.
    this.logger("INFO", "webhook event ingested", {
      trace_id: traceId,
      app,
      event_type: parsedPayload.event_type,
      priority: parsedPayload.priority,
      subject,
      duplicate,
    });

    sendJson(res, 202, {
      status: "accepted",
      trace_id: traceId,
      subject,
    });
  }
}

export function validateEventsInPayload(app: string, raw: unknown): EventsInPayload {
  if (!isPlainObject(raw)) {
    throw new Error("payload must be a JSON object");
  }

  for (const key of Object.keys(raw)) {
    if (!ALLOWED_TOP_LEVEL_KEYS.has(key)) {
      throw new Error("unknown field in payload");
    }
  }

  if (Object.prototype.hasOwnProperty.call(raw, "app")) {
    if (typeof raw.app !== "string") {
      throw new Error("app must be a string");
    }
    if (Buffer.byteLength(raw.app, "utf8") > MAX_EVENT_APP_BYTES) {
      throw new Error("payload app exceeds max length");
    }
    for (const ch of raw.app) {
      const cp = ch.codePointAt(0);
      if (cp !== undefined && isUnsafeControlOrBidi(cp, false)) {
        throw new Error("payload app contains invalid control characters");
      }
    }
    if (raw.app.trim().toLowerCase() !== app) {
      throw new Error("payload app does not match route app");
    }
  }

  if (typeof raw.event_type !== "string") {
    throw new Error("event_type must be a non-empty string");
  }
  const eventType = sanitizeSingleLine(raw.event_type, MAX_EVENT_TYPE_BYTES);
  if (!eventType) {
    throw new Error("event_type must be a non-empty string");
  }

  if (typeof raw.title !== "string") {
    throw new Error("title must be a non-empty string");
  }
  const title = sanitizeSingleLine(raw.title, MAX_EVENT_TITLE_BYTES);
  if (!title) {
    throw new Error("title must be a non-empty string");
  }

  if (typeof raw.body !== "string") {
    throw new Error("body must be a string");
  }
  const body = sanitizeMultiline(raw.body, MAX_EVENT_BODY_BYTES);

  let priority: ProactivePriority = "normal";
  if (Object.prototype.hasOwnProperty.call(raw, "priority")) {
    if (typeof raw.priority !== "string") {
      throw new Error("priority must be low, normal, high, or urgent");
    }
    const normalizedPrio = raw.priority.trim().toLowerCase();
    if (!ALLOWED_PRIORITIES.has(normalizedPrio)) {
      throw new Error("priority must be low, normal, high, or urgent");
    }
    priority = normalizedPrio as ProactivePriority;
  }

  const out: EventsInPayload = {
    app,
    event_type: eventType,
    title,
    body,
    priority,
  };

  if (Object.prototype.hasOwnProperty.call(raw, "sender")) {
    if (typeof raw.sender !== "string") {
      throw new Error("sender must be a string");
    }
    const sender = sanitizeSingleLine(raw.sender, MAX_EVENT_SENDER_BYTES);
    if (sender) {
      out.sender = sender;
    }
  }

  if (Object.prototype.hasOwnProperty.call(raw, "metadata")) {
    if (!isPlainObject(raw.metadata)) {
      throw new Error("metadata must be an object");
    }
    out.metadata = sanitizePlainValue(raw.metadata, 0, { nodes: 0 }) as Record<string, unknown>;
  }

  return out;
}
