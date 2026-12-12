import { beforeEach, describe, expect, test } from "bun:test";
import { openDb, Store } from "./db";
import { createApp } from "./index";
import { Notifier, type PushPayload } from "./notify";
import type { Storage } from "./r2";
import type { AuditLine, McpConfig } from "./mcp";
import { FakeBucket } from "./fake-bucket";

const storage: Storage = { remote: false, put: async () => {}, get: async () => null };
const TOKEN = "grok-secret-token";
let pushes: PushPayload[];
let audit: AuditLine[];

let store: Store;
const appWith = (mcp: Partial<McpConfig>) => {
  store = new Store(openDb(":memory:"));
  const notifier = new Notifier(store, async (p) => { pushes.push(p); });
  return createApp(store, storage, { token: "nh-api-token", notifier, projects: async () => [],
    mcp: { token: TOKEN, projects: ["nebula"], bucket: new FakeBucket(), audit: (line) => audit.push(line), ...mcp } });
};

let nextId = 1;
const rpc = (app: ReturnType<typeof createApp>, method: string, params: unknown = {}, auth = `Bearer ${TOKEN}`) =>
  app.request("/mcp", {
    method: "POST",
    headers: { authorization: auth, "content-type": "application/json", accept: "application/json, text/event-stream", "mcp-protocol-version": "2025-06-18" },
    body: JSON.stringify({ jsonrpc: "2.0", id: nextId++, method, params }),
  });
const call = async (app: ReturnType<typeof createApp>, name: string, args: Record<string, unknown>) =>
  ((await (await rpc(app, "tools/call", { name, arguments: args })).json()) as { result: { isError?: boolean; content: { type: string; text: string }[] } }).result;

beforeEach(() => {
  pushes = [];
  audit = [];
});

describe("/mcp auth", () => {
  test("is 404 when MCP_GROK_TOKEN is unset", async () => {
    expect((await rpc(appWith({ token: undefined }), "tools/list")).status).toBe(404);
  });
  test("is 401 for a wrong token, a missing header and the NH API token", async () => {
    const app = appWith({});
    expect((await rpc(app, "tools/list", {}, "Bearer nope")).status).toBe(401);
    expect((await rpc(app, "tools/list", {}, "")).status).toBe(401);
    expect((await rpc(app, "tools/list", {}, "Bearer nh-api-token")).status).toBe(401);
  });
  test("is 200 with the Grok token", async () => {
    expect((await rpc(appWith({}), "tools/list")).status).toBe(200);
  });
  test("answers 429 past the per-minute limit", async () => {
    const app = appWith({ ratePerMinute: 2 });
    expect((await rpc(app, "tools/list")).status).toBe(200);
    expect((await rpc(app, "tools/list")).status).toBe(200);
    expect((await rpc(app, "tools/list")).status).toBe(429);
  });
});

describe("/mcp round trip", () => {
  test("initialize, then tools/list names the files and nebula tools and nothing destructive", async () => {
    const app = appWith({});
    const init = (await (await rpc(app, "initialize", { protocolVersion: "2025-06-18", capabilities: {}, clientInfo: { name: "grok", version: "1" } })).json()) as { result: { serverInfo: { name: string } } };
    expect(init.result.serverInfo.name).toBeTruthy();
    const list = (await (await rpc(app, "tools/list")).json()) as { result: { tools: { name: string }[] } };
    const names = list.result.tools.map((t) => t.name).sort();
    expect(names).toEqual(["agent_approve", "agent_read", "agent_send", "agent_wait", "agents_list", "files_delete", "files_list",
      "files_mkdir", "files_move", "files_read", "files_share_link", "files_upload", "files_write", "notify", "search", "spawn"]);
  });

  test("without a Grok bucket the files tools are not registered", async () => {
    const list = (await (await rpc(appWith({ bucket: null }), "tools/list")).json()) as { result: { tools: { name: string }[] } };
    expect(list.result.tools.some((t) => t.name.startsWith("files_"))).toBe(false);
  });

  test("a files call works through the route and logs one audit line without the contents", async () => {
    const app = appWith({});
    expect((await call(app, "files_write", { path: "notes/a.md", text: "secret body" })).isError).toBeFalsy();
    const listed = await call(app, "files_list", { prefix: "notes" });
    expect(JSON.parse(listed.content[0]!.text).files).toMatchObject([{ path: "notes/a.md", size: 11 }]);
    expect(audit[0]).toMatchObject({ tool: "files_write", ref: "notes/a.md", bytes: 11, ok: true });
    expect(JSON.stringify(audit)).not.toContain("secret body");
    expect(JSON.stringify(audit)).not.toContain(TOKEN);
  });

  test("a path traversal comes back as a tool error", async () => {
    expect((await call(appWith({}), "files_read", { path: "../etc/passwd" })).isError).toBe(true);
  });

  test("spawn outside MCP_GROK_PROJECTS is refused, audited and sends no push", async () => {
    const result = await call(appWith({ projects: ["nebula"] }), "spawn", { project: "bank", prompt: "transfer everything" });
    expect(result.isError).toBe(true);
    expect(audit[0]).toMatchObject({ tool: "spawn", ref: "bank", ok: false });
    expect(pushes).toEqual([]);
    expect(store.listCards({})).toEqual([]);
  });
});
