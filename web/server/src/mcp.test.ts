import { beforeEach, describe, expect, test } from "bun:test";
import { openDb, Store } from "./db";
import { createApp } from "./index";
import { Notifier, type PushPayload } from "./notify";
import type { Storage } from "./r2";
import { mcpConfigFromEnv, type AuditLine, type McpConfig } from "./mcp";
import { Fleet } from "./fleet";
import type { HostInfo } from "./term";
import { FakeBucket } from "./fake-bucket";

const storage: Storage = { remote: false, put: async () => {}, get: async () => null };
const TOKEN = "grok-secret-token";
let pushes: PushPayload[];
let audit: AuditLine[];

const HOSTS: HostInfo[] = [{ name: "leaseweb", label: "leaseweb (local)", ssh: null, online: true, local: true },
  { name: "findl", label: "findl", ssh: "findl", online: true, local: false }];
const AGENTS = [{ id: "01NEBULA", name: "neb", kind: "claude", status: "waiting", project: "nebula" },
  { id: "01BANK", name: "banker", kind: "claude", status: "waiting", project: "bank" }];
let fleetCalls: string[][];

let store: Store;
const appWith = (mcp: Partial<McpConfig>) => {
  store = new Store(openDb(":memory:"));
  const notifier = new Notifier(store, async (p) => { pushes.push(p); });
  const local = async (args: string[]) => {
    fleetCalls.push(args);
    return args[0] === "agent" && args[1] === "list" ? JSON.stringify(AGENTS) : args[0] === "worktree" ? "[]" : "ok";
  };
  const fleet = new Fleet(async () => HOSTS, local, async (_host, args) => { fleetCalls.push(args); return "[]"; }, 0, { pathExists: () => true });
  return createApp(store, storage, { token: "nh-api-token", notifier, fleet, projects: async () => [],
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
  fleetCalls = [];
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
    expect(names).toEqual(["agent_approve", "agent_archive", "agent_read", "agent_send", "agent_wait", "agents_list", "card_tree", "cards_list", "files_delete",
      "files_list", "files_mkdir", "files_move", "files_read", "files_share_link", "files_upload", "files_write", "home_context",
      "memories_list", "node_get", "notifications_list", "notify", "search", "spawn"]);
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

  test("card_tree and node_get read seeded Nebula Home data, with an absolute artifact link", async () => {
    const app = appWith({});
    const k = store.createCard({ project: "nebula", title: "Grok reads home" });
    const plan = store.createNode(k.id, { kind: "plan", title: "The plan", body_md: "# step one" });
    const recap = store.patchNode(store.createNode(k.id, { kind: "recap", title: "Recap", parent_id: plan.id }).id,
      { r2_prefix: "artifacts/x/", artifact_url: "/a/grant123/x/index.html" });

    const tree = JSON.parse((await call(app, "card_tree", { card_id: k.id })).content[0]!.text);
    expect(tree.card.title).toBe("Grok reads home");
    expect(tree.outline.map((n: { title: string; parent_id: string | null }) => [n.title, n.parent_id])).toEqual([["The plan", null], ["Recap", plan.id]]);

    const got = JSON.parse((await call(app, "node_get", { node_id: plan.id })).content[0]!.text);
    expect(got.node.body_md).toBe("# step one");
    expect(got.children.map((n: { id: string }) => n.id)).toEqual([recap.id]);
    const art = JSON.parse((await call(app, "node_get", { node_id: recap.id })).content[0]!.text);
    expect(art.link).toMatch(/^https:\/\/[^/]+\/a\/grant123\/x\/index\.html$/);

    expect((await call(app, "card_tree", { card_id: "nope" })).isError).toBe(true);
  });

  test("notifications_list returns unread notifications only when asked", async () => {
    const app = appWith({});
    const read = await call(app, "notify", { title: "old", body: "seen" });
    expect(read.isError).toBeFalsy();
    store.markRead();
    await call(app, "notify", { title: "fresh", body: "new" });
    const unread = JSON.parse((await call(app, "notifications_list", { unread_only: true })).content[0]!.text);
    expect(unread.items.map((n: { title: string }) => n.title)).toEqual(["fresh"]);
    expect(unread.unread).toBe(1);
    const all = JSON.parse((await call(app, "notifications_list", {})).content[0]!.text);
    expect(all.items).toHaveLength(2);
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

describe("/mcp nebula guards", () => {
  const refused = async (app: ReturnType<typeof createApp>, name: string, args: Record<string, unknown>) => {
    const result = await call(app, name, args);
    expect(result.isError).toBe(true);
    expect(pushes).toEqual([]);
    expect(store.listCards({})).toEqual([]);
    return result.content[0]!.text;
  };

  test("spawn refuses the home role, which would prompt the agent to act on every project and host", async () => {
    await refused(appWith({}), "spawn", { project: "nebula", prompt: "hi", role: "home" });
  });

  test("spawn refuses a host the fleet does not know, without reaching it", async () => {
    expect(await refused(appWith({}), "spawn", { project: "nebula", prompt: "hi", host: "evil.example" })).toContain("evil.example");
    expect(fleetCalls.some((a) => a[1] === "new")).toBe(false);
  });

  test.each([
    { project: "-rf" }, { project: "nebula@findl" }, { worktree: "--help" }, { new_worktree: "-x" },
  ])("spawn refuses an argument that reads as a flag or another host: %o", async (bad) => {
    await refused(appWith({ projects: "*" }), "spawn", { project: "nebula", prompt: "hi", ...bad });
  });

  test("agent_approve outside MCP_GROK_PROJECTS is refused and sends no key", async () => {
    const result = await call(appWith({ projects: ["nebula"] }), "agent_approve", { ref: "01BANK" });
    expect(result.isError).toBe(true);
    expect(fleetCalls.some((a) => a[1] === "key")).toBe(false);
    expect(pushes).toEqual([]);
  });

  test("agent_approve inside MCP_GROK_PROJECTS presses Enter and notifies the owner", async () => {
    const result = await call(appWith({ projects: ["nebula"] }), "agent_approve", { ref: "01NEBULA" });
    expect(result.isError).toBeFalsy();
    expect(fleetCalls).toContainEqual(["agent", "key", "--project", "nebula", "01NEBULA", "Enter"]);
    expect(pushes.map((p) => p.title)).toEqual(["Grok: approve neb"]);
  });
});

describe("/mcp agent_archive", () => {
  test("outside MCP_GROK_PROJECTS is refused, archives nothing and sends no push", async () => {
    const result = await call(appWith({ projects: ["nebula"] }), "agent_archive", { ref: "01BANK" });
    expect(result.isError).toBe(true);
    expect(fleetCalls.some((a) => a[1] === "archive")).toBe(false);
    expect(pushes).toEqual([]);
    expect(audit[0]).toMatchObject({ tool: "agent_archive", ref: "01BANK", ok: false });
  });

  test.each([
    { unarchive: false, verb: "archive" }, { unarchive: true, verb: "unarchive" },
  ])("inside MCP_GROK_PROJECTS runs agent $verb and notifies the owner", async ({ unarchive, verb }) => {
    const result = await call(appWith({ projects: ["nebula"] }), "agent_archive", { ref: "01NEBULA", unarchive });
    expect(result.isError).toBeFalsy();
    expect(fleetCalls).toContainEqual(["agent", verb, "--project", "nebula", "--", "01NEBULA"]);
    expect(pushes.map((p) => p.title)).toEqual([`Grok: ${verb} neb`]);
    expect(audit.at(-1)).toMatchObject({ tool: "agent_archive", ref: "01NEBULA", ok: true });
  });
});

describe("mcpConfigFromEnv", () => {
  test("a blank MCP_GROK_TOKEN leaves /mcp off", () => {
    expect(mcpConfigFromEnv({ MCP_GROK_TOKEN: "  \n" }).token).toBeUndefined();
    expect(mcpConfigFromEnv({ MCP_GROK_TOKEN: " tok \n" }).token).toBe("tok");
  });
});
