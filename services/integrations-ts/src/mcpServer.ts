import http, { type IncomingMessage, type ServerResponse } from "node:http";
import { Server } from "@modelcontextprotocol/sdk/server/index.js";
import { SSEServerTransport } from "@modelcontextprotocol/sdk/server/sse.js";
import {
  CallToolRequestSchema,
  ListToolsRequestSchema,
} from "@modelcontextprotocol/sdk/types.js";
import { NotesStore } from "./notesStore.js";

export const INTEGRATIONS_TOOLS = [
  "list_notes",
  "read_note",
  "create_note",
  "append_note",
] as const;

export interface IntegrationsHttpServer {
  server: http.Server;
  port: number;
  close: () => Promise<void>;
}

function createMcpServer(store: NotesStore): Server {
  const mcp = new Server(
    { name: "jarvis-integrations-ts", version: "0.1.0" },
    { capabilities: { tools: {} } },
  );

  mcp.setRequestHandler(ListToolsRequestSchema, async () => ({
    tools: [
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
        name: "create_note",
        description: "Create or overwrite a Markdown (.md) note inside notes/.",
        inputSchema: {
          type: "object",
          properties: {
            path: {
              type: "string",
              description: "Relative .md path inside notes/",
            },
            content: {
              type: "string",
              description: "Markdown content to write",
            },
            title: {
              type: "string",
              description: "Optional H1 title prepended if content does not start with '# '",
            },
          },
          required: ["path", "content"],
          additionalProperties: false,
        },
      },
      {
        name: "append_note",
        description: "Append Markdown content to an existing .md note inside notes/.",
        inputSchema: {
          type: "object",
          properties: {
            path: {
              type: "string",
              description: "Relative .md path inside notes/",
            },
            content: {
              type: "string",
              description: "Markdown content to append",
            },
            create_if_missing: {
              type: "boolean",
              description: "Create the note if it does not exist yet (default: false)",
            },
          },
          required: ["path", "content"],
          additionalProperties: false,
        },
      },
    ],
  }));

  mcp.setRequestHandler(CallToolRequestSchema, async (request) => {
    const { name, arguments: rawArgs } = request.params;
    const args = (rawArgs ?? {}) as Record<string, unknown>;

    try {
      switch (name) {
        case "list_notes": {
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
          const relPath = requireString(args, "path");
          const text = await store.readNote(relPath);
          return {
            content: [{ type: "text", text }],
          };
        }
        case "create_note": {
          const relPath = requireString(args, "path");
          const content = requireString(args, "content", true);
          const title = typeof args.title === "string" ? args.title : undefined;
          const savedPath = await store.createNote(relPath, content, title);
          return {
            content: [{ type: "text", text: `Created note ${savedPath}` }],
          };
        }
        case "append_note": {
          const relPath = requireString(args, "path");
          const content = requireString(args, "content", true);
          const createIfMissing = args.create_if_missing === true;
          const savedPath = await store.appendNote(relPath, content, createIfMissing);
          return {
            content: [{ type: "text", text: `Appended to note ${savedPath}` }],
          };
        }
        default:
          return {
            isError: true,
            content: [{ type: "text", text: `unknown tool: ${name}` }],
          };
      }
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      return {
        isError: true,
        content: [{ type: "text", text: msg }],
      };
    }
  });

  return mcp;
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
  if (!allowEmpty && !val.trim()) {
    throw new Error(`argument ${key} is required`);
  }
  return val;
}

export async function startIntegrationsServer(opts: {
  store: NotesStore;
  host?: string;
  port?: number;
  startedAtMs?: number;
}): Promise<IntegrationsHttpServer> {
  const host = opts.host ?? "0.0.0.0";
  const port = opts.port ?? 3001;
  const startedAtMs = opts.startedAtMs ?? Date.now();
  const transports = new Map<string, SSEServerTransport>();
  const servers = new Set<Server>();

  const httpServer = http.createServer(async (req: IncomingMessage, res: ServerResponse) => {
    const reqUrl = new URL(req.url ?? "/", `http://${req.headers.host ?? "localhost"}`);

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

    if (req.method === "GET" && reqUrl.pathname === "/sse") {
      const transport = new SSEServerTransport("/messages", res);
      const mcp = createMcpServer(opts.store);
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
        if (!res.headersSent) {
          res.writeHead(500).end("SSE connection failed");
        }
        console.error(
          JSON.stringify({
            level: "ERROR",
            msg: "failed to connect SSE MCP transport",
            error: err instanceof Error ? err.message : String(err),
          }),
        );
      }
      return;
    }

    if (req.method === "POST" && reqUrl.pathname === "/messages") {
      const sessionId = reqUrl.searchParams.get("sessionId");
      if (!sessionId) {
        res.writeHead(400).end("missing sessionId");
        return;
      }
      const transport = transports.get(sessionId);
      if (!transport) {
        res.writeHead(404).end("unknown sessionId");
        return;
      }
      await transport.handlePostMessage(req, res);
      return;
    }

    res.writeHead(404).end("not found");
  });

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
      for (const s of servers) {
        await s.close().catch(() => {});
      }
      servers.clear();
      transports.clear();
      await new Promise<void>((resolve) => httpServer.close(() => resolve()));
    },
  };
}
