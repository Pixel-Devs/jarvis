import { connect, StringCodec, type JetStreamClient, type NatsConnection } from "nats";
import { INTEGRATIONS_TOOLS, startIntegrationsServer } from "./mcpServer.js";
import { N8nClient } from "./n8nClient.js";
import { NotesStore } from "./notesStore.js";
import {
  JETSTREAM_PUBLISH_TIMEOUT_MS,
  WebhookIngestHandler,
  type JetStreamPublisher,
} from "./webhookIngest.js";

const HEARTBEAT_INTERVAL_MS = 10_000;
const SUBJECT_SYS_STATE = "jarvis.sys.state.integrations-ts";

function logJson(level: string, msg: string, extra: Record<string, unknown> = {}): void {
  const line = JSON.stringify({ level, msg, service: "integrations-ts", ...extra });
  if (level === "ERROR" || level === "WARN") {
    console.error(line);
  } else {
    console.log(line);
  }
}

async function main(): Promise<void> {
  const startedAtMs = Date.now();
  const port = Number(process.env.PORT ?? "3001");
  const host = process.env.HOST ?? "0.0.0.0";
  const notesRoot = process.env.NOTES_ROOT ?? "/data/notes";
  const natsUrl = (process.env.NATS_URL ?? "").trim();
  const natsAuthToken = (process.env.NATS_AUTH_TOKEN ?? "").trim();
  const allowedHosts = (process.env.MCP_ALLOWED_HOSTS ?? "")
    .split(",")
    .map((h) => h.trim())
    .filter(Boolean);

  let nc: NatsConnection | null = null;
  let js: JetStreamClient | null = null;
  let hbTimer: NodeJS.Timeout | null = null;
  let reconnectTimer: NodeJS.Timeout | null = null;
  let shuttingDown = false;
  const sc = StringCodec();

  const jetStreamPublisher: JetStreamPublisher = {
    publish: async (subject: string, data: Uint8Array, traceId: string) => {
      if (!nc || !js || nc.isClosed() || nc.isDraining()) {
        throw new Error("nats unavailable");
      }
      // Scope msgID by subject so cross-app correlated X-Jarvis-Trace-ID values never collide.
      const pubAck = await js.publish(subject, data, {
        msgID: `${subject}:${traceId}`,
        timeout: JETSTREAM_PUBLISH_TIMEOUT_MS,
      });
      return { duplicate: pubAck.duplicate };
    },
  };

  const n8nClient = N8nClient.fromEnv(process.env, (warn) => {
    logJson("WARN", warn);
  });
  const webhookIngest = WebhookIngestHandler.fromEnv(
    jetStreamPublisher,
    process.env,
    (level, msg, extra) => logJson(level, msg, extra),
  );

  const store = await NotesStore.create(notesRoot);
  const srv = await startIntegrationsServer({
    store,
    host,
    port,
    startedAtMs,
    n8nClient,
    webhookIngest,
    allowedHosts,
  });

  logJson("INFO", "integrations-ts MCP server listening", {
    host,
    port: srv.port,
    tools: [...INTEGRATIONS_TOOLS],
    webhook_ingest_enabled: webhookIngest.isEnabled(),
    ingest_allowed_apps: webhookIngest.getAllowedApps(),
    n8n_connectors: n8nClient.listConnectors(),
  });

  const publishHeartbeat = (): void => {
    if (!nc || nc.isClosed() || nc.isDraining()) return;
    const uptimeSec = Math.max(0, Math.floor((Date.now() - startedAtMs) / 1000));
    const envelope = {
      trace_id: "integrations-ts-heartbeat",
      timestamp: new Date().toISOString(),
      source: "integrations-ts/mcp",
      priority: "low",
      payload: {
        status: "ready",
        service: "integrations-ts",
        uptime_sec: uptimeSec,
        mcp_tools: [...INTEGRATIONS_TOOLS],
        notes_root: store.getRoot(),
        webhook_ingest_enabled: webhookIngest.isEnabled(),
        ingest_allowed_apps: webhookIngest.getAllowedApps(),
        n8n_connectors: n8nClient.listConnectors(),
      },
    };
    try {
      nc.publish(SUBJECT_SYS_STATE, sc.encode(JSON.stringify(envelope)));
    } catch {
      logJson("WARN", "failed to publish heartbeat to NATS");
    }
  };

  let retryDelayMs = 1_000;
  const connectNatsWithRetry = async (): Promise<void> => {
    if (!natsUrl || shuttingDown) return;
    try {
      const conn = await connect({
        servers: natsUrl,
        name: "jarvis-integrations-ts",
        maxReconnectAttempts: -1,
        reconnectTimeWait: 2000,
        ...(natsAuthToken ? { token: natsAuthToken } : {}),
      });
      if (shuttingDown) {
        await conn.close().catch(() => {});
        return;
      }
      nc = conn;
      js = conn.jetstream();
      retryDelayMs = 1_000;
      publishHeartbeat();
      hbTimer = setInterval(publishHeartbeat, HEARTBEAT_INTERVAL_MS);
      hbTimer.unref?.();
      // Never log raw NATS_URL or connection errors that could embed credentials.
      logJson("INFO", "connected to NATS for heartbeats and JetStream ingest", {
        nats_configured: true,
      });
    } catch {
      if (shuttingDown) return;
      logJson("WARN", "failed to connect to NATS; retrying with backoff", {
        retry_in_ms: retryDelayMs,
      });
      const waitMs = retryDelayMs;
      retryDelayMs = Math.min(30_000, retryDelayMs * 2);
      reconnectTimer = setTimeout(() => {
        void connectNatsWithRetry();
      }, waitMs);
      reconnectTimer.unref?.();
    }
  };

  const shutdown = async (sig: string): Promise<void> => {
    if (shuttingDown) return;
    shuttingDown = true;
    logJson("INFO", "shutting down integrations-ts", { signal: sig });
    if (reconnectTimer) clearTimeout(reconnectTimer);
    if (hbTimer) clearInterval(hbTimer);
    // Stop accepting new HTTP webhooks/messages and let in-flight handlers finish before draining NATS.
    await srv.close();
    if (nc) {
      await Promise.race([
        nc.drain().catch(() => {}),
        new Promise<void>((resolve) => {
          const t = setTimeout(resolve, 5_000);
          t.unref?.();
        }),
      ]);
    }
    process.exit(0);
  };

  process.on("SIGINT", () => void shutdown("SIGINT"));
  process.on("SIGTERM", () => void shutdown("SIGTERM"));

  if (natsUrl) {
    await connectNatsWithRetry();
  }
}

void main().catch(() => {
  logJson("ERROR", "fatal error in integrations-ts");
  process.exit(1);
});
