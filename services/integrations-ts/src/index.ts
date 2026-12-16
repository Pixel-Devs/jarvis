import { connect, StringCodec, type NatsConnection } from "nats";
import { INTEGRATIONS_TOOLS, startIntegrationsServer } from "./mcpServer.js";
import { NotesStore } from "./notesStore.js";

const HEARTBEAT_INTERVAL_MS = 10_000;
const SUBJECT_SYS_STATE = "jarvis.sys.state.integrations-ts";

function logJson(level: string, msg: string, extra: Record<string, unknown> = {}): void {
  console.log(JSON.stringify({ level, msg, service: "integrations-ts", ...extra }));
}

async function main(): Promise<void> {
  const startedAtMs = Date.now();
  const port = Number(process.env.PORT ?? "3001");
  const host = process.env.HOST ?? "0.0.0.0";
  const notesRoot = process.env.NOTES_ROOT ?? "/data/notes";
  const natsUrl = (process.env.NATS_URL ?? "").trim();

  const store = await NotesStore.create(notesRoot);
  const srv = await startIntegrationsServer({
    store,
    host,
    port,
    startedAtMs,
  });

  logJson("INFO", "integrations-ts MCP server listening", {
    host,
    port: srv.port,
    notes_root: store.getRoot(),
    tools: [...INTEGRATIONS_TOOLS],
  });

  let nc: NatsConnection | null = null;
  let hbTimer: NodeJS.Timeout | null = null;
  const sc = StringCodec();

  const publishHeartbeat = (): void => {
    if (!nc) return;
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
      },
    };
    nc.publish(SUBJECT_SYS_STATE, sc.encode(JSON.stringify(envelope)));
  };

  if (natsUrl) {
    try {
      nc = await connect({
        servers: natsUrl,
        name: "jarvis-integrations-ts",
        maxReconnectAttempts: -1,
        reconnectTimeWait: 2000,
      });
      publishHeartbeat();
      hbTimer = setInterval(publishHeartbeat, HEARTBEAT_INTERVAL_MS);
      logJson("INFO", "connected to NATS for heartbeats", { nats_url: natsUrl });
    } catch (err) {
      logJson("WARN", "failed to connect to NATS; continuing without heartbeats", {
        nats_url: natsUrl,
        error: err instanceof Error ? err.message : String(err),
      });
    }
  }

  let shuttingDown = false;
  const shutdown = async (sig: string): Promise<void> => {
    if (shuttingDown) return;
    shuttingDown = true;
    logJson("INFO", "shutting down integrations-ts", { signal: sig });
    if (hbTimer) clearInterval(hbTimer);
    if (nc) {
      await nc.drain().catch(() => {});
    }
    await srv.close();
    process.exit(0);
  };

  process.on("SIGINT", () => void shutdown("SIGINT"));
  process.on("SIGTERM", () => void shutdown("SIGTERM"));
}

void main().catch((err) => {
  logJson("ERROR", "fatal error in integrations-ts", {
    error: err instanceof Error ? err.message : String(err),
  });
  process.exit(1);
});
