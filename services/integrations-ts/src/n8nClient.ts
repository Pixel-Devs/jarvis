export const DEFAULT_N8N_TIMEOUT_MS = 10_000;
export const MIN_N8N_TIMEOUT_MS = 1_000;
export const MAX_N8N_TIMEOUT_MS = 60_000;
export const MAX_N8N_REQUEST_BYTES = 64 * 1024;
export const MAX_N8N_RESPONSE_BYTES = 16 * 1024;

const ALIAS_RE = /^[a-z0-9][a-z0-9_-]{0,63}$/;
const SCHEME_RE = /^[a-zA-Z][a-zA-Z0-9+.-]*:/;
const ABS_HTTP_RE = /^https?:\/\//i;
const ANY_URL_RE = /[a-z][a-z0-9+.-]*:(?:\/\/|\\\/\\\/)[^\s"'<>)\]}]+/gi;
const BASIC_AUTH_RE = /[^\s:@/"'{}\[\],]+:[^\s@/"'{}\[\],]+@[^\s"'<>)\]}]+/g;
const FORBIDDEN_OBJECT_KEYS = new Set(["__proto__", "constructor", "prototype"]);
const BLOCKED_METADATA_HOSTS = new Set(["metadata.google.internal", "metadata.goog"]);

export interface N8nClientOptions {
  baseUrl?: string;
  allowedWebhooks?: Record<string, string> | Map<string, string> | string;
  outboundSecret?: string;
  allowExternalOrigins?: boolean;
  timeoutMs?: number | string;
  maxResponseBytes?: number;
  fetchImpl?: typeof fetch;
}

export interface N8nInvokeResult {
  connector: string;
  status: number;
  body: string;
  truncated: boolean;
}

function isPlainObject(val: unknown): val is Record<string, unknown> {
  if (typeof val !== "object" || val === null || Array.isArray(val)) {
    return false;
  }
  const proto = Object.getPrototypeOf(val);
  return proto === Object.prototype || proto === null;
}

function isUnsafeControlOrBidi(cp: number, allowMultiline = false): boolean {
  if (allowMultiline && (cp === 0x0a || cp === 0x09)) return false;
  if (cp <= 0x1f || (cp >= 0x7f && cp <= 0x9f)) return true;
  if (cp === 0x061c || cp === 0x200e || cp === 0x200f) return true;
  if (cp >= 0x200b && cp <= 0x200d) return true;
  if (cp === 0xfeff || cp === 0x2028 || cp === 0x2029) return true;
  if (cp >= 0x202a && cp <= 0x202e) return true;
  if (cp >= 0x2066 && cp <= 0x2069) return true;
  return false;
}

function hasControlOrWhitespace(input: string): boolean {
  for (const ch of input) {
    const cp = ch.codePointAt(0);
    if (cp === undefined || cp <= 0x20 || (cp >= 0x7f && cp <= 0x9f)) {
      return true;
    }
  }
  return false;
}

function hasTraversalOrForbiddenChars(rawTarget: string): boolean {
  if (!rawTarget || hasControlOrWhitespace(rawTarget)) return true;
  if (rawTarget.includes("\\") || rawTarget.includes("#")) return true;
  if (rawTarget.startsWith("//")) return true;

  let decoded = rawTarget;
  for (let i = 0; i < 5; i++) {
    const lower = decoded.toLowerCase();
    if (
      lower.includes("%5c") ||
      lower.includes("%23") ||
      lower.includes("%00") ||
      lower.includes("%0a") ||
      lower.includes("%0d") ||
      decoded.includes("\\") ||
      decoded.includes("#")
    ) {
      return true;
    }
    const pathPart = decoded.split("?")[0] ?? decoded;
    if (hasControlOrWhitespace(pathPart)) return true;
    if (pathPart.split("/").some((seg) => seg === "..")) return true;

    let next: string;
    try {
      next = decodeURIComponent(decoded);
    } catch {
      return true;
    }
    if (next === decoded) {
      return false;
    }
    decoded = next;
  }
  // Still changing after 5 decode passes: fail closed against multi-encoding tricks.
  return true;
}

function isBlockedHost(hostname: string): boolean {
  const host = hostname
    .toLowerCase()
    .replace(/^\[|\]$/g, "")
    .replace(/\.+$/, "");
  if (!host) return true;
  if (BLOCKED_METADATA_HOSTS.has(host)) return true;

  // IPv4 literal check (link-local 169.254.0.0/16 & unspecified 0.0.0.0/8).
  const ipv4Match = /^(\d{1,3})\.(\d{1,3})\.(\d{1,3})\.(\d{1,3})$/.exec(host);
  if (ipv4Match) {
    const a = Number(ipv4Match[1]);
    const b = Number(ipv4Match[2]);
    if (a === 0) return true;
    if (a === 169 && b === 254) return true;
    return false;
  }

  // IPv6 literal checks: unspecified (::), link-local (fe80::/10), AWS IMDS (fd00:ec2::254),
  // and IPv4-mapped forms (dotted or hex-normalized ::ffff:x:y).
  if (host === "::" || host === "0:0:0:0:0:0:0:0") return true;
  if (host.startsWith("fe8") || host.startsWith("fe9") || host.startsWith("fea") || host.startsWith("feb")) {
    return true;
  }
  if (host === "fd00:ec2::254") return true;
  if (host.startsWith("::ffff:169.254.") || host.startsWith("::ffff:0.") || host.startsWith("::ffff:a9fe:")) {
    return true;
  }
  const mappedHex = /^::ffff:([0-9a-f]{1,4}):([0-9a-f]{1,4})$/.exec(host);
  if (mappedHex) {
    const hi = parseInt(mappedHex[1]!, 16);
    const a = (hi >> 8) & 0xff;
    const b = hi & 0xff;
    if (a === 0 || (a === 169 && b === 254)) return true;
  }
  return false;
}

export function clampN8nTimeoutMs(raw: string | number | undefined): number {
  if (raw === undefined) {
    return DEFAULT_N8N_TIMEOUT_MS;
  }
  if (typeof raw === "string" && raw.trim() === "") {
    return DEFAULT_N8N_TIMEOUT_MS;
  }
  const parsed = typeof raw === "number" ? raw : Number(raw.trim());
  if (!Number.isFinite(parsed)) {
    return DEFAULT_N8N_TIMEOUT_MS;
  }
  const rounded = Math.floor(parsed);
  if (rounded < MIN_N8N_TIMEOUT_MS) return MIN_N8N_TIMEOUT_MS;
  if (rounded > MAX_N8N_TIMEOUT_MS) return MAX_N8N_TIMEOUT_MS;
  return rounded;
}

function validateBaseUrl(rawBase: string): URL {
  const trimmed = rawBase.trim();
  if (hasControlOrWhitespace(trimmed) || trimmed.includes("\\") || trimmed.includes("#") || trimmed.includes("?")) {
    throw new Error("N8N_WEBHOOK_BASE_URL is invalid");
  }
  if (!ABS_HTTP_RE.test(trimmed)) {
    throw new Error("N8N_WEBHOOK_BASE_URL must use http:// or https://");
  }
  let parsed: URL;
  try {
    parsed = new URL(trimmed);
  } catch {
    throw new Error("N8N_WEBHOOK_BASE_URL is invalid");
  }
  if (parsed.protocol !== "http:" && parsed.protocol !== "https:") {
    throw new Error("N8N_WEBHOOK_BASE_URL must use http or https");
  }
  if (parsed.username || parsed.password) {
    throw new Error("N8N_WEBHOOK_BASE_URL must not contain credentials");
  }
  if (isBlockedHost(parsed.hostname)) {
    throw new Error("N8N_WEBHOOK_BASE_URL targets a blocked address");
  }
  if (!parsed.pathname.endsWith("/")) {
    parsed.pathname = `${parsed.pathname}/`;
  }
  return parsed;
}

function resolveAllowedTarget(
  alias: string,
  rawTarget: string,
  baseUrl: URL | null,
  allowExternalOrigins: boolean,
): URL {
  const target = rawTarget.trim();
  if (hasTraversalOrForbiddenChars(target)) {
    throw new Error(`webhook target for connector "${alias}" is invalid`);
  }

  if (SCHEME_RE.test(target)) {
    if (!ABS_HTTP_RE.test(target)) {
      throw new Error(`webhook target for connector "${alias}" must use http:// or https://`);
    }
    let parsed: URL;
    try {
      parsed = new URL(target);
    } catch {
      throw new Error(`webhook target for connector "${alias}" is invalid`);
    }
    if (parsed.protocol !== "http:" && parsed.protocol !== "https:") {
      throw new Error(`webhook target for connector "${alias}" must use http or https`);
    }
    if (parsed.username || parsed.password) {
      throw new Error(`webhook target for connector "${alias}" must not contain credentials`);
    }
    if (parsed.hash) {
      throw new Error(`webhook target for connector "${alias}" must not contain a fragment`);
    }
    if (parsed.pathname.split("/").some((seg) => seg === "..")) {
      throw new Error(`webhook target for connector "${alias}" escapes path`);
    }
    if (isBlockedHost(parsed.hostname)) {
      throw new Error(`webhook target for connector "${alias}" targets a blocked address`);
    }
    if (
      baseUrl &&
      !allowExternalOrigins &&
      (parsed.origin !== baseUrl.origin || !parsed.pathname.startsWith(baseUrl.pathname))
    ) {
      throw new Error(`webhook target for connector "${alias}" escapes N8N_WEBHOOK_BASE_URL`);
    }
    return parsed;
  }

  if (!baseUrl) {
    throw new Error(`connector "${alias}" uses a relative path without N8N_WEBHOOK_BASE_URL`);
  }

  const relativePath = target.replace(/^\/+/, "");
  if (!relativePath) {
    throw new Error(`webhook target for connector "${alias}" is empty`);
  }
  const resolved = new URL(relativePath, baseUrl);
  if (resolved.protocol !== "http:" && resolved.protocol !== "https:") {
    throw new Error(`webhook target for connector "${alias}" must use http or https`);
  }
  if (resolved.username || resolved.password) {
    throw new Error(`webhook target for connector "${alias}" must not contain credentials`);
  }
  if (isBlockedHost(resolved.hostname)) {
    throw new Error(`webhook target for connector "${alias}" targets a blocked address`);
  }
  if (resolved.origin !== baseUrl.origin || !resolved.pathname.startsWith(baseUrl.pathname)) {
    throw new Error(`webhook target for connector "${alias}" escapes N8N_WEBHOOK_BASE_URL`);
  }
  return resolved;
}

function parseRawWebhookMap(raw: Record<string, string> | Map<string, string> | string | undefined): Map<string, string> {
  const entries = new Map<string, string>();
  if (!raw) return entries;

  const insert = (rawKey: string, rawVal: unknown): void => {
    const alias = rawKey.trim().toLowerCase();
    if (!alias || FORBIDDEN_OBJECT_KEYS.has(alias) || !ALIAS_RE.test(alias)) {
      throw new Error("N8N_ALLOWED_WEBHOOKS contains an invalid connector alias");
    }
    if (entries.has(alias)) {
      throw new Error(`N8N_ALLOWED_WEBHOOKS contains duplicate alias "${alias}"`);
    }
    if (typeof rawVal !== "string" || !rawVal.trim()) {
      throw new Error(`N8N_ALLOWED_WEBHOOKS target for "${alias}" must be a non-empty string`);
    }
    entries.set(alias, rawVal.trim());
  };

  if (raw instanceof Map) {
    for (const [k, v] of raw.entries()) {
      insert(k, v);
    }
    return entries;
  }

  if (typeof raw === "string") {
    const trimmed = raw.trim();
    if (!trimmed) return entries;
    if (trimmed.startsWith("{")) {
      let parsed: unknown;
      try {
        parsed = JSON.parse(trimmed);
      } catch {
        throw new Error("N8N_ALLOWED_WEBHOOKS JSON is invalid");
      }
      if (!isPlainObject(parsed)) {
        throw new Error("N8N_ALLOWED_WEBHOOKS JSON must be an object");
      }
      for (const [k, v] of Object.entries(parsed)) {
        insert(k, v);
      }
      return entries;
    }

    for (const item of trimmed.split(",")) {
      const part = item.trim();
      if (!part) continue;
      const eq = part.indexOf("=");
      if (eq <= 0 || eq === part.length - 1) {
        throw new Error("N8N_ALLOWED_WEBHOOKS CSV entries must use alias=path format");
      }
      insert(part.slice(0, eq), part.slice(eq + 1));
    }
    return entries;
  }

  for (const [k, v] of Object.entries(raw)) {
    insert(k, v);
  }
  return entries;
}

function escapeRegExp(s: string): string {
  return s.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
}

function buildSecretPatterns(secret: string): Array<string | RegExp> {
  if (!secret) return [];
  const patterns: Array<string | RegExp> = [secret];
  const encoded = encodeURIComponent(secret);
  if (encoded && encoded !== secret) {
    patterns.push(new RegExp(escapeRegExp(encoded), "gi"));
  }
  const formEncoded = new URLSearchParams({ s: secret }).toString().slice(2);
  if (formEncoded && formEncoded !== secret && formEncoded !== encoded) {
    patterns.push(new RegExp(escapeRegExp(formEncoded), "gi"));
  }
  const jsonEscaped = JSON.stringify(secret).slice(1, -1);
  if (jsonEscaped && jsonEscaped !== secret) {
    patterns.push(jsonEscaped);
  }
  const slashEscaped = secret.replaceAll("/", "\\/");
  if (slashEscaped !== secret) {
    patterns.push(slashEscaped);
  }
  if (secret.length >= 8) {
    const b64 = Buffer.from(secret, "utf8").toString("base64");
    if (b64) patterns.push(b64);
  }
  return patterns;
}

export function scrubOutboundText(
  input: string,
  secret: string,
  extraRedactions: string[] = [],
): string {
  // Strip controls, ANSI/C1, zero-width, line separators, and bidi chars FIRST
  // so injected invisible code points cannot split and bypass secret/URL matching.
  let out = "";
  for (const ch of input) {
    const cp = ch.codePointAt(0);
    if (cp !== undefined && isUnsafeControlOrBidi(cp, true)) {
      continue;
    }
    out += ch;
  }

  for (const pat of buildSecretPatterns(secret)) {
    out = out.replaceAll(pat, "[REDACTED]");
  }
  for (const literal of extraRedactions) {
    if (!literal) continue;
    out = out.replaceAll(literal, "[REDACTED_URL]");
    const slashEscaped = literal.replaceAll("/", "\\/");
    if (slashEscaped !== literal) {
      out = out.replaceAll(slashEscaped, "[REDACTED_URL]");
    }
  }
  out = out.replace(ANY_URL_RE, "[REDACTED_URL]");
  out = out.replace(BASIC_AUTH_RE, "[REDACTED_CREDS]");
  return out;
}

function trimIncompleteUtf8Tail(buf: Buffer): Buffer {
  if (buf.length === 0) return buf;
  let end = buf.length;
  let cont = 0;
  while (end > 0 && (buf[end - 1]! & 0xc0) === 0x80 && cont < 3) {
    end--;
    cont++;
  }
  if (end === 0) {
    return buf.subarray(0, 0);
  }
  const lead = buf[end - 1]!;
  let expectedLen = 1;
  if ((lead & 0xe0) === 0xc0) expectedLen = 2;
  else if ((lead & 0xf0) === 0xe0) expectedLen = 3;
  else if ((lead & 0xf8) === 0xf0) expectedLen = 4;
  else if ((lead & 0x80) !== 0) return buf.subarray(0, end - 1);
  const actualLen = buf.length - (end - 1);
  if (actualLen < expectedLen) {
    return buf.subarray(0, end - 1);
  }
  return buf;
}

function truncateUtf8Str(input: string, maxBytes: number): string {
  if (Buffer.byteLength(input, "utf8") <= maxBytes) return input;
  let out = "";
  let bytes = 0;
  for (const ch of input) {
    const chBytes = Buffer.byteLength(ch, "utf8");
    if (bytes + chBytes > maxBytes) break;
    out += ch;
    bytes += chBytes;
  }
  return out;
}

async function readWithSignal<T>(promise: Promise<T>, signal: AbortSignal): Promise<T> {
  if (signal.aborted) {
    throw signal.reason ?? new Error("aborted");
  }
  return await new Promise<T>((resolve, reject) => {
    const onAbort = (): void => {
      reject(signal.reason ?? new Error("aborted"));
    };
    signal.addEventListener("abort", onAbort, { once: true });
    promise.then(
      (val) => {
        signal.removeEventListener("abort", onAbort);
        resolve(val);
      },
      (err) => {
        signal.removeEventListener("abort", onAbort);
        reject(err);
      },
    );
  });
}

async function cancelReaderSafely(reader: ReadableStreamDefaultReader<Uint8Array>): Promise<void> {
  let cancelTimer: ReturnType<typeof setTimeout> | undefined;
  try {
    await Promise.race([
      Promise.resolve(reader.cancel()).catch(() => {}),
      new Promise<void>((resolve) => {
        cancelTimer = setTimeout(resolve, 250);
        cancelTimer.unref?.();
      }),
    ]);
  } finally {
    if (cancelTimer !== undefined) clearTimeout(cancelTimer);
  }
}

async function readResponseCapped(
  res: Response,
  maxReadBytes: number,
  signal: AbortSignal,
): Promise<{ text: string; truncated: boolean }> {
  if (!res.body) {
    return { text: "", truncated: false };
  }
  const reader = res.body.getReader();
  const chunks: Buffer[] = [];
  let total = 0;
  let truncated = false;

  try {
    while (true) {
      const { done, value } = await readWithSignal(reader.read(), signal);
      if (done) break;
      if (!value || value.byteLength === 0) continue;
      const remaining = maxReadBytes - total;
      if (value.byteLength > remaining) {
        if (remaining > 0) {
          // Copy bytes so pooled/reused ArrayBuffers cannot mutate buffered chunks.
          chunks.push(Buffer.from(value.subarray(0, remaining)));
          total += remaining;
        }
        truncated = true;
        await cancelReaderSafely(reader);
        break;
      }
      chunks.push(Buffer.from(value));
      total += value.byteLength;
    }
  } catch (err) {
    await cancelReaderSafely(reader);
    throw err;
  } finally {
    reader.releaseLock();
  }

  const combined = Buffer.concat(chunks, total);
  const safeBuf = truncated ? trimIncompleteUtf8Tail(combined) : combined;
  return {
    text: safeBuf.toString("utf8"),
    truncated,
  };
}

function classifyFetchError(alias: string, err: unknown): Error {
  const queue: unknown[] = [err];
  const seen = new Set<unknown>();
  let steps = 0;

  while (queue.length > 0 && steps < 8) {
    steps++;
    const cur = queue.shift();
    if (!cur || typeof cur !== "object" || seen.has(cur)) continue;
    seen.add(cur);

    const rec = cur as {
      name?: unknown;
      message?: unknown;
      code?: unknown;
      cause?: unknown;
      errors?: unknown;
    };
    const name = typeof rec.name === "string" ? rec.name : "";
    const msg = typeof rec.message === "string" ? rec.message.toLowerCase() : "";
    const code = typeof rec.code === "string" ? rec.code.toUpperCase() : "";

    if (
      name === "TimeoutError" ||
      code === "UND_ERR_HEADERS_TIMEOUT" ||
      code === "UND_ERR_BODY_TIMEOUT" ||
      code === "UND_ERR_CONNECT_TIMEOUT" ||
      code === "ETIMEDOUT" ||
      msg.includes("timed out") ||
      msg.includes("timeout error")
    ) {
      return new Error(`n8n connector "${alias}" timed out`);
    }
    if (
      msg.includes("redirect") ||
      code.includes("REDIRECT")
    ) {
      return new Error(`n8n connector "${alias}" redirect blocked`);
    }
    if (name === "AbortError" || code === "UND_ERR_ABORTED") {
      return new Error(`n8n connector "${alias}" request aborted`);
    }

    if (rec.cause) queue.push(rec.cause);
    if (Array.isArray(rec.errors)) {
      for (const nested of rec.errors.slice(0, 4)) queue.push(nested);
    }
  }
  return new Error(`n8n connector "${alias}" request failed`);
}

export class N8nClient {
  private readonly webhooks: Map<string, URL>;
  private readonly outboundSecret: string;
  private readonly timeoutMs: number;
  private readonly maxResponseBytes: number;
  private readonly fetchImpl: typeof fetch;
  private readonly redactionLiterals: string[];

  constructor(opts: N8nClientOptions = {}) {
    const allowExternalOrigins = opts.allowExternalOrigins === true;
    const baseUrl = opts.baseUrl && opts.baseUrl.trim() ? validateBaseUrl(opts.baseUrl) : null;
    const rawMap = parseRawWebhookMap(opts.allowedWebhooks);
    const resolved = new Map<string, URL>();
    const literals = new Set<string>();
    if (baseUrl) {
      literals.add(baseUrl.origin);
      literals.add(baseUrl.host);
    }
    for (const [alias, target] of rawMap.entries()) {
      const url = resolveAllowedTarget(alias, target, baseUrl, allowExternalOrigins);
      resolved.set(alias, url);
      literals.add(url.origin);
      literals.add(url.host);
      if (url.pathname && url.pathname !== "/") {
        literals.add(url.pathname);
      }
    }

    this.webhooks = resolved;
    this.outboundSecret = (opts.outboundSecret ?? "").trim();
    this.timeoutMs = clampN8nTimeoutMs(opts.timeoutMs);
    this.maxResponseBytes = opts.maxResponseBytes ?? MAX_N8N_RESPONSE_BYTES;
    this.fetchImpl = opts.fetchImpl ?? fetch;
    // Longest literals first so full origins redact cleanly before bare hostnames/paths.
    this.redactionLiterals = [...literals].sort((a, b) => b.length - a.length);
  }

  static fromEnv(
    env: NodeJS.ProcessEnv = process.env,
    onWarn?: (msg: string) => void,
  ): N8nClient {
    try {
      const allowExternalOrigins =
        (env.N8N_ALLOW_EXTERNAL_ORIGINS ?? "").trim().toLowerCase() === "true";
      const client = new N8nClient({
        baseUrl: env.N8N_WEBHOOK_BASE_URL,
        allowedWebhooks: env.N8N_ALLOWED_WEBHOOKS,
        outboundSecret: env.N8N_OUTBOUND_SECRET,
        allowExternalOrigins,
        timeoutMs: env.N8N_TIMEOUT_MS,
      });
      if (client.listConnectors().length > 0 && !(env.N8N_OUTBOUND_SECRET ?? "").trim()) {
        onWarn?.("N8N_OUTBOUND_SECRET is empty; outbound n8n webhook requests will omit X-Jarvis-Secret");
      }
      return client;
    } catch (err) {
      const reason = err instanceof Error ? err.message : "invalid n8n configuration";
      onWarn?.(`disabling n8n outbound connectors (fail-closed): ${reason}`);
      return new N8nClient();
    }
  }

  listConnectors(): string[] {
    return [...this.webhooks.keys()].sort();
  }

  hasConnector(connector: string): boolean {
    return this.webhooks.has(connector.trim().toLowerCase());
  }

  async invoke(
    connector: string,
    payload: Record<string, unknown> = {},
  ): Promise<N8nInvokeResult> {
    const alias = connector.trim().toLowerCase();
    const safeAlias = ALIAS_RE.test(alias) ? alias : "invalid";
    const targetUrl = this.webhooks.get(alias);
    if (!targetUrl) {
      throw new Error(`connector "${safeAlias}" is not configured in N8N_ALLOWED_WEBHOOKS`);
    }

    if (!isPlainObject(payload)) {
      throw new Error("payload must be a JSON object");
    }

    const encodedBody = JSON.stringify(payload);
    if (Buffer.byteLength(encodedBody, "utf8") > MAX_N8N_REQUEST_BYTES) {
      throw new Error(`payload exceeds ${MAX_N8N_REQUEST_BYTES} bytes limit`);
    }

    const headers: Record<string, string> = {
      "Content-Type": "application/json",
      Accept: "application/json, text/plain",
    };
    if (this.outboundSecret) {
      headers["X-Jarvis-Secret"] = this.outboundSecret;
    }

    const controller = new AbortController();
    const timer = setTimeout(() => {
      const timeoutErr = new Error("Request timed out");
      timeoutErr.name = "TimeoutError";
      controller.abort(timeoutErr);
    }, this.timeoutMs);
    timer.unref?.();

    const overlapBytes = this.outboundSecret
      ? Math.min(4096, Buffer.byteLength(this.outboundSecret, "utf8") * 3)
      : 0;

    try {
      let res: Response;
      try {
        res = await this.fetchImpl(targetUrl, {
          method: "POST",
          headers,
          body: encodedBody,
          redirect: "error",
          signal: controller.signal,
        });
      } catch (err) {
        throw classifyFetchError(alias, err);
      }

      if (res.status < 200 || res.status >= 300) {
        if (res.body) {
          const reader = res.body.getReader();
          await cancelReaderSafely(reader);
          reader.releaseLock();
        }
        throw new Error(`n8n connector "${alias}" returned HTTP ${res.status}`);
      }

      let readResult: { text: string; truncated: boolean };
      try {
        readResult = await readResponseCapped(
          res,
          this.maxResponseBytes + overlapBytes,
          controller.signal,
        );
      } catch (err) {
        throw classifyFetchError(alias, err);
      }

      const scrubbed = scrubOutboundText(
        readResult.text,
        this.outboundSecret,
        this.redactionLiterals,
      );
      const exceededMax = Buffer.byteLength(scrubbed, "utf8") > this.maxResponseBytes;
      const body = exceededMax
        ? truncateUtf8Str(scrubbed, this.maxResponseBytes)
        : scrubbed;

      return {
        connector: alias,
        status: res.status,
        body,
        truncated: readResult.truncated || exceededMax,
      };
    } finally {
      clearTimeout(timer);
    }
  }
}
