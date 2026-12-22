#!/usr/bin/env node
// A tiny MCP server (stdio, newline-delimited JSON-RPC, no dependencies)
// for the Vibe IDE `hello` example plugin. One tool: `say_hello`.
"use strict";

const readline = require("readline");

const TOOLS = [
  {
    name: "say_hello",
    description: "Say hello from the Vibe IDE hello example plugin.",
    inputSchema: {
      type: "object",
      properties: { name: { type: "string", description: "Who to greet" } },
    },
  },
];

function send(msg) {
  process.stdout.write(JSON.stringify({ jsonrpc: "2.0", ...msg }) + "\n");
}

function handle(msg) {
  const { id, method, params } = msg;
  if (id === undefined || id === null) return; // a notification
  switch (method) {
    case "initialize":
      return send({
        id,
        result: {
          protocolVersion: (params && params.protocolVersion) || "2025-06-18",
          capabilities: { tools: {} },
          serverInfo: { name: "hello", version: "0.1.0" },
        },
      });
    case "ping":
      return send({ id, result: {} });
    case "tools/list":
      return send({ id, result: { tools: TOOLS } });
    case "tools/call": {
      if (!params || params.name !== "say_hello") {
        return send({ id, error: { code: -32602, message: "unknown tool" } });
      }
      const who = (params.arguments && params.arguments.name) || "there";
      return send({
        id,
        result: {
          content: [{ type: "text", text: `Hello, ${who}! (from the Vibe IDE hello plugin)` }],
        },
      });
    }
    default:
      return send({ id, error: { code: -32601, message: `method not found: ${method}` } });
  }
}

readline.createInterface({ input: process.stdin }).on("line", (line) => {
  if (!line.trim()) return;
  try {
    handle(JSON.parse(line));
  } catch {
    send({ id: null, error: { code: -32700, message: "parse error" } });
  }
});
