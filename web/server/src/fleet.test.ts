import { afterAll, beforeEach, describe, expect, test } from "bun:test";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { openDb, Store } from "./db";
import { createApp } from "./index";
import { buildLineage, chatLines, Fleet, homeLinks, type AgentRow, type LineageNode, type WorktreeRow } from "./fleet";
import { HostOffline } from "./hosts";
import { NebulaError } from "./nebula";
import type { HostInfo } from "./term";
import type { Storage } from "./r2";

const storage: Storage = { remote: false, put: async () => {}, get: async () => null };
const HOSTS: HostInfo[] = [
  { name: "leaseweb", label: "leaseweb (local)", ssh: null, online: true, local: true },
  { name: "findl", label: "findl", ssh: "findl", online: true, local: false },
  { name: "laptop", label: "laptop", ssh: "laptop", online: false, local: false },
];

const agent = (over: Partial<AgentRow> & { id: string }): Record<string, unknown> => ({
  name: over.id, kind: "claude", status: "running", project: "nebula", worktree: "main", archived: false, spawned_by: null, session_id: "native", ...over,
});
const tree = (over: Partial<WorktreeRow> & { branch: string }): Record<string, unknown> => ({
  id: `wt-${over.branch}`, path: `/p/${over.branch}`, project: "nebula", is_main: over.branch === "main", created_from: null, sessions: [], ...over,
});

type Side = { agents: Record<string, unknown>[]; trees: Record<string, unknown>[]; treesFail?: boolean };
let local: Side;
let remote: Side;
let calls: { host: string; args: string[] }[];
let fleet: Fleet;
/** Checkout paths this machine (leaseweb) lacks; a relay lists them all the same. */
let missing: Set<string>;
const makeFleet = (chatTtlMs?: number) => new Fleet(async () => HOSTS, async (args) => reply("leaseweb", args, local), async (host, args) => {
  if (host === "laptop") throw new HostOffline("laptop");
  return reply(host, args, remote);
}, 0, { pathExists: (p) => !missing.has(p), chatTtlMs });

const reply = (host: string, args: string[], side: typeof local) => {
  calls.push({ host, args });
  const [verb, sub] = args;
  if (verb === "agent" && sub === "list") return JSON.stringify(side.agents);
  if (verb === "worktree" && sub === "list") {
    if (side.treesFail) throw new NebulaError("worktree list failed", 1);
    return JSON.stringify(side.trees);
  }
  if (verb === "agent" && sub === "show") return JSON.stringify(side.agents.find((a) => a.id === args.at(-1)));
  const gone = side.agents.find((a) => a.id === args.at(-1) && a.gone);
  if (verb === "agent" && (sub === "read" || sub === "send") && gone) throw new NebulaError(`no agent named "${gone.id}" in ${gone.project}`, 1);
  if (verb === "agent" && sub === "send" && side.agents.some((a) => a.id === args.at(-2) && a.gone)) throw new NebulaError(`no agent named "${args.at(-2)}"`, 1);
  if (verb === "agent" && sub === "read") return `screen of ${args.at(-1)}`;
  if (verb === "agent" && sub === "wait") return JSON.stringify(side.agents.filter((a) => args.includes(a.id as string)).map((a) => ({ ...a, status: "finished" })));
  if (verb === "worktree" && sub === "new") {
    const row = tree({ branch: args.at(-1)!, created_from: args.includes("--from") ? args[args.indexOf("--from") + 1]! : null });
    side.trees.push(row);
    return JSON.stringify(row);
  }
  return "ok";
};

beforeEach(() => {
  calls = [];
  missing = new Set();
  local = {
    agents: [agent({ id: "01A", name: "lead" }), agent({ id: "01B", name: "worker", worktree: "feat-x", spawned_by: "01A" }),
      agent({ id: "01OLD", name: "old", archived: true, status: "finished" })],
    trees: [tree({ branch: "main" }), tree({ branch: "feat-x", created_from: "main" }), tree({ branch: "feat-x-2", created_from: "origin/feat-x" })],
  };
  remote = {
    agents: [agent({ id: "01R", name: "remote one", project: "vela", status: "needs_feedback" }), agent({ id: "01A", name: "lead" })],
    trees: [tree({ branch: "main", project: "vela", id: "wt-vela" })],
  };
  fleet = makeFleet();
});

const app = (store = new Store(openDb(":memory:"))) => ({ store, app: createApp(store, storage, { fleet }) });
const get = async (a: ReturnType<typeof createApp>, path: string) => {
  const res = await a.request(`/api/v1${path}`);
  return { status: res.status, body: (await res.json()) as any };
};
const post = async (a: ReturnType<typeof createApp>, path: string, body: unknown = {}) => {
  const res = await a.request(`/api/v1${path}`, { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify(body) });
  return { status: res.status, body: (await res.json()) as any };
};
const labels = (ns: LineageNode[], depth = 0): string[] => ns.flatMap((n) => [`${"  ".repeat(depth)}${n.type === "worktree" ? "wt " : ""}${n.label}@${n.host} ${n.dot}`, ...labels(n.children, depth + 1)]);

describe("cross-host listings", () => {
  test("agents from every reachable host, a peer's mirror of a local id dropped, archived hidden unless asked", async () => {
    const { app: a } = app();
    const { body } = await get(a, "/agents");
    expect(body.items.map((r: AgentRow) => `${r.id}@${r.host}`).sort()).toEqual(["01A@leaseweb", "01B@leaseweb", "01R@findl"]);
    expect(body.items.find((r: AgentRow) => r.id === "01R").session_id).toBeUndefined();
    expect(body.hosts.find((h: { name: string }) => h.name === "laptop")).toMatchObject({ reachable: false, error: "offline" });
    expect((await get(a, "/agents?archived=1&host=local")).body.items.map((r: AgentRow) => r.id)).toEqual(["01A", "01B", "01OLD"]);
  });

  test("status counts needs and running per host and lists the active agents needs-first", async () => {
    const { app: a } = app();
    const { body } = await get(a, "/status");
    expect(body.agents).toEqual({ total: 3, running: 2, needs: 1 });
    expect(body.active[0]).toMatchObject({ id: "01R", host: "findl", dot: "needs" });
    expect(body.hosts.find((h: { name: string }) => h.name === "findl").agents).toEqual({ total: 1, running: 0, needs: 1 });
    expect(body.projects.map((p: { name: string; hosts: string[] }) => `${p.name}:${p.hosts.join(",")}`)).toEqual(["nebula:leaseweb", "vela:findl"]);
  });

  test("POST /worktrees creates on the named host with --from", async () => {
    const { app: a } = app();
    const res = await post(a, "/worktrees", { project: "vela", host: "findl", branch: "fix-login", from: "main" });
    expect(res.status).toBe(201);
    expect(res.body.worktree).toMatchObject({ branch: "fix-login", host: "findl", created_from: "main" });
    expect(calls.find((c) => c.args[1] === "new")).toEqual({ host: "findl", args: ["worktree", "new", "--project", "vela", "--from", "main", "fix-login"] });
  });

  test("a worktree on an offline host is refused before anything runs", async () => {
    const { app: a } = app();
    const res = await post(a, "/worktrees", { project: "vela", host: "laptop", branch: "x" });
    expect(res.status).toBe(503);
    expect(calls.some((c) => c.args[1] === "new")).toBe(false);
  });
});

describe("agent control", () => {
  test("read, send, approve, archive and delete run on the agent's own host", async () => {
    const { app: a } = app();
    expect((await get(a, "/agents/01R/read?lines=50")).body.output).toBe("screen of 01R");
    await post(a, "/agents/remote%20one/send", { text: "go on" });
    await post(a, "/agents/01R/approve");
    await post(a, "/agents/01R/archive");
    await a.request("/api/v1/agents/01R", { method: "DELETE" });
    expect(calls.filter((c) => c.args[0] === "agent" && c.args[1] !== "list").map((c) => `${c.host} ${c.args.join(" ")}`)).toEqual([
      "findl agent read --project vela --lines 50 -- 01R",
      "findl agent send --project vela -- 01R go on",
      "findl agent key --project vela 01R Enter",
      "findl agent archive --project vela -- 01R",
      "findl agent delete-id --project vela 01R",
    ]);
  });

  test("a relay mirror keeps its owner's host and gives way to the owner's own row", async () => {
    local.agents.push(agent({ id: "01R", name: "remote one", project: "vela", status: "running", host: "findl" }),
      agent({ id: "01L", name: "laptop one", host: "laptop" }), agent({ id: "01Q", name: "stray", host: "nowhere" }));
    const { app: a } = app();
    const rows: AgentRow[] = (await get(a, "/agents")).body.items;
    expect(rows.map((r) => `${r.id}@${r.host}:${r.dot}`).sort()).toEqual(["01A@leaseweb:running", "01B@leaseweb:running", "01L@laptop:running", "01Q@leaseweb:running", "01R@findl:needs"]);
    expect(rows.find((r) => r.id === "01L")).toMatchObject({ relay: "leaseweb" });
    expect(rows.find((r) => r.id === "01L")!.session_id).toBeUndefined();
    expect((await get(a, "/agents?host=findl")).body.items.map((r: AgentRow) => r.id).sort()).toEqual(["01R"]);
    expect((await get(a, "/agents/01R/read?host=findl&project=vela")).body).toMatchObject({ host: "findl", output: "screen of 01R" });
    expect((await a.request("/api/v1/agents/01L?host=laptop", { method: "DELETE" })).status).toBe(503);
    expect(calls.filter((c) => c.args[1] === "read" || c.args[1] === "delete-id").map((c) => c.host)).toEqual(["findl"]);
  });

  test("an older CLI's hostless mirror gives way to the host whose checkout holds the session's path", async () => {
    local.agents.push(agent({ id: "01M", name: "mac lead", path: "/Users/me/nebula" }));
    remote.agents.push(agent({ id: "01M", name: "mac lead", path: "/Users/me/nebula" }));
    remote.trees.push(tree({ branch: "main", id: "wt-mac", path: "/Users/me/nebula" }));
    const { app: a } = app();
    const rows: AgentRow[] = (await get(a, "/agents")).body.items;
    expect(rows.filter((r) => r.id === "01M").map((r) => r.host)).toEqual(["findl"]);
    expect((await get(a, "/agents/01M/read")).body).toMatchObject({ host: "findl", output: "screen of 01M" });
    expect(rows.find((r) => r.id === "01A")!.host).toBe("leaseweb");
  });

  test("a relay host's mirrored checkout gives way to the peer that holds it, though the relay lists the same path and id", async () => {
    local.agents.push(agent({ id: "01M", name: "mac lead", path: "/Users/me/nebula" }));
    local.trees.push(tree({ branch: "main", id: "wt-mac", path: "/Users/me/nebula" }));
    remote.agents.push(agent({ id: "01M", name: "mac lead", path: "/Users/me/nebula" }));
    remote.trees.push(tree({ branch: "main", id: "wt-mac", path: "/Users/me/nebula" }));
    missing.add("/Users/me/nebula");
    const { app: a } = app();
    expect((await get(a, "/agents")).body.items.filter((r: AgentRow) => r.id === "01M").map((r: AgentRow) => r.host)).toEqual(["findl"]);
    expect((await get(a, "/worktrees")).body.items.filter((w: WorktreeRow) => w.id === "wt-mac").map((w: WorktreeRow) => w.host)).toEqual(["findl"]);
    expect((await get(a, "/agents/01M/read")).body).toMatchObject({ host: "findl", output: "screen of 01M" });
  });

  test("a session whose path this machine lacks belongs to the peer that lists it, even when no checkout names the path", async () => {
    local.agents.push(agent({ id: "01M", name: "mac lead", path: "/Users/me/elsewhere" }));
    remote.agents.push(agent({ id: "01M", name: "mac lead", path: "/Users/me/elsewhere" }));
    missing.add("/Users/me/elsewhere");
    const { app: a } = app();
    expect((await get(a, "/agents")).body.items.filter((r: AgentRow) => r.id === "01M").map((r: AgentRow) => r.host)).toEqual(["findl"]);
  });

  test("this machine with an unknown checkout list never outranks a peer whose checkout holds the session's path", async () => {
    local.treesFail = true;
    local.agents.push(agent({ id: "01M", name: "mac lead", path: "/srv/shared" }));
    remote.agents.push(agent({ id: "01M", name: "mac lead", path: "/srv/shared" }));
    remote.trees.push(tree({ branch: "main", id: "wt-shared", path: "/srv/shared" }));
    const { app: a } = app();
    expect((await get(a, "/agents")).body.items.filter((r: AgentRow) => r.id === "01M").map((r: AgentRow) => r.host)).toEqual(["findl"]);
  });

  test("a retry after a stale host runs on the refreshed owner's host and project", async () => {
    local.agents.push(agent({ id: "01M", name: "mac lead", project: "nebula", gone: true }));
    remote.agents.push(agent({ id: "01M", name: "mac lead", project: "vela" }));
    const { app: a } = app();
    expect((await get(a, "/agents/01M/read?host=leaseweb&project=nebula")).body).toMatchObject({ host: "findl", project: "vela" });
    expect(calls.filter((c) => c.args[1] === "read").map((c) => `${c.host} ${c.args.join(" ")}`)).toEqual([
      "leaseweb agent read --project nebula -- 01M", "findl agent read --project vela -- 01M"]);
  });

  test("a host that no longer knows the session hands read and send to the host that still lists it", async () => {
    local.agents.push(agent({ id: "01M", name: "mac lead", gone: true }));
    remote.agents.push(agent({ id: "01M", name: "mac lead" }));
    const { app: a } = app();
    expect((await get(a, "/agents/01M/read?host=leaseweb")).body).toMatchObject({ host: "findl", output: "screen of 01M" });
    const sent = await post(a, "/agents/01M/send?host=leaseweb", { text: "hi" });
    expect(sent).toMatchObject({ status: 200, body: { host: "findl" } });
    expect(calls.filter((c) => c.args[1] === "send").map((c) => c.host)).toEqual(["leaseweb", "findl"]);
  });

  test("a poll naming the exact id, host and project reads that host without listing any host", async () => {
    const { app: a } = app();
    expect((await get(a, "/agents/01R/read?host=findl&project=vela&exact=1&lines=120")).body).toMatchObject({ id: "01R", host: "findl", output: "screen of 01R" });
    expect(calls.map((c) => `${c.host} ${c.args.join(" ")}`)).toEqual(["findl agent read --project vela --lines 120 -- 01R"]);
  });

  test("an exact poll whose host no longer knows the id falls back to the session's real host", async () => {
    local.agents.push(agent({ id: "01M", name: "mac lead", gone: true }));
    remote.agents.push(agent({ id: "01M", name: "mac lead" }));
    const { app: a } = app();
    expect((await get(a, "/agents/01M/read?host=leaseweb&project=nebula&exact=1")).body).toMatchObject({ host: "findl", output: "screen of 01M" });
  });

  test("a send keeps the host's cached listing, so the next poll lists no host again", async () => {
    fleet = new Fleet(async () => HOSTS, async (args) => reply("leaseweb", args, local), async (host, args) => reply(host, args, remote), 60_000);
    const { app: a } = app();
    await get(a, "/agents/01R/read");
    await post(a, "/agents/01R/send", { text: "go on" });
    await get(a, "/agents/01R/read");
    expect(calls.filter((c) => c.host === "findl" && c.args.join(" ") === "agent list --all")).toHaveLength(1);
  });

  test("a stale host in the request still finds the session by id on its real host", async () => {
    const { app: a } = app();
    expect((await get(a, "/agents/01R/read?host=leaseweb&project=vela")).body).toMatchObject({ host: "findl", output: "screen of 01R" });
    expect((await get(a, "/agents/remote%20one/read?host=leaseweb")).status).toBe(404);
  });

  test("approve, archive and delete under a stale host are 404 and leave the session alone on its owner", async () => {
    const { app: a } = app();
    expect((await post(a, "/agents/01R/approve?host=leaseweb")).status).toBe(404);
    expect((await post(a, "/agents/01R/archive?host=leaseweb")).status).toBe(404);
    expect((await a.request("/api/v1/agents/01R?host=leaseweb&exact=1", { method: "DELETE" })).status).toBe(404);
    expect(calls.filter((c) => ["key", "archive", "delete-id"].includes(c.args[1]!))).toEqual([]);
  });

  test("a card delete needs the exact id, never a name", async () => {
    const { app: a } = app();
    expect((await a.request("/api/v1/agents/remote%20one?exact=1", { method: "DELETE" })).status).toBe(404);
    expect((await a.request("/api/v1/agents/01R?exact=1&host=findl", { method: "DELETE" })).status).toBe(200);
    expect(calls.filter((c) => c.args[1] === "delete-id").map((c) => `${c.host} ${c.args.at(-1)}`)).toEqual(["findl 01R"]);
  });

  test("an unknown agent is 404 and an ambiguous name is 409", async () => {
    local.agents.push(agent({ id: "01C", name: "worker", project: "other" }));
    const { app: a } = app();
    expect((await get(a, "/agents/nobody")).status).toBe(404);
    expect((await get(a, "/agents/worker")).status).toBe(409);
    expect((await get(a, "/agents/worker?project=other")).body.agent.id).toBe("01C");
  });

  test("wait groups agents per host and returns the settled rows", async () => {
    const { app: a } = app();
    const { body } = await post(a, "/agents/wait", { agents: ["01B", "01R"], timeout: 5 });
    expect(body.settled.map((r: AgentRow) => `${r.id}@${r.host}:${r.dot}`).sort()).toEqual(["01B@leaseweb:done", "01R@findl:done"]);
    expect(calls.filter((c) => c.args[1] === "wait").map((c) => c.args.join(" ")).sort()).toEqual([
      "agent wait --project nebula --timeout 5 -- 01B", "agent wait --project vela --timeout 5 -- 01R"]);
  });
});

describe("lineage", () => {
  test("worktrees nest by created_from, agents by spawner then worktree, dots bubble up", async () => {
    const { app: a } = app();
    expect(labels((await get(a, "/lineage")).body.items)).toEqual([
      "wt main@leaseweb running",
      "  lead@leaseweb running",
      "    worker@leaseweb running",
      "  wt feat-x@leaseweb off",
      "    wt feat-x-2@leaseweb off",
      "wt main@findl needs",
      "  remote one@findl needs",
    ]);
  });

  test("an agent joins the checkout at its path when two checkouts of a project share a branch name", () => {
    const trees = [tree({ branch: "main", id: "a", path: "/a" }), tree({ branch: "main", id: "b", path: "/b" })].map((w) => ({ ...w, host: "h" }) as WorktreeRow);
    const out = buildLineage(trees, [{ ...agent({ id: "01X", path: "/a" }), host: "h", dot: "running" } as AgentRow], { parent: new Map(), home: new Map() });
    expect(out.map((r) => `${r.path}:${r.children.length}`)).toEqual(["/a:1", "/b:0"]);
  });

  test("a cycle in created_from never loops", () => {
    const trees = [tree({ branch: "a", created_from: "b" }), tree({ branch: "b", created_from: "a" })].map((w) => ({ ...w, host: "h" }) as WorktreeRow);
    const out = buildLineage(trees, [], { parent: new Map(), home: new Map() });
    expect(labels(out)).toEqual(["wt b@h off", "  wt a@h off"]);
  });

  test("home.db links a cross-host child under its parent node and the card endpoint shows it", async () => {
    const { store, app: a } = app();
    const k = store.createCard({ project: "nebula", title: "lead card", stage: "doing" });
    const lead = store.createNode(k.id, { kind: "session", title: "lead", status: "running", session_id: "01A" });
    const other = store.createCard({ project: "vela", title: "child card", stage: "doing" });
    store.createNode(other.id, { kind: "session", parent_id: lead.id, title: "remote one", status: "running", session_id: "01R", session_host: "findl" });
    const links = homeLinks(store.sessionNodes(), (id) => store.getNode(id));
    expect(links.parent.get("01R")).toBe("01A");

    const { body } = await get(a, `/lineage/card/${k.id}`);
    expect(labels(body.items)).toEqual(["lead@leaseweb running", "  remote one@findl needs", "  worker@leaseweb running"]);
    expect(body.items[0].children[0]).toMatchObject({ project: "vela", home: { card_id: other.id } });
  });

  test("each session carries the Home nodes it wrote, and other kinds only once published", async () => {
    const { store, app: a } = app();
    const byLead = { kind: "agent" as const, name: "01A" };
    const k = store.createCard({ project: "nebula", title: "lead card", stage: "doing", created_by: byLead });
    store.createNode(k.id, { kind: "recap", title: "Recap", status: "review", created_by: byLead, artifact_url: "/a/recap" });
    store.createNode(k.id, { kind: "ticket", title: "T1", status: "done", created_by: { kind: "agent", name: "01B" } });
    store.createNode(k.id, { kind: "ticket", title: "T2", status: "todo" });
    store.createNode(k.id, { kind: "note", title: "scratch", created_by: byLead });
    store.createNode(k.id, { kind: "diagram", title: "Flow", created_by: byLead, artifact_url: "/a/flow" });
    store.createNode(k.id, { kind: "session", title: "lead", status: "running", session_id: "01A" });
    const items: LineageNode[] = (await get(a, "/lineage")).body.items;
    const lead = items[0]!.children[0]!;
    expect(lead.links?.map((l) => [l.kind, l.title, l.status])).toEqual([["recap", "Recap", "review"], ["ticket", "T2", "todo"], ["artifact", "Flow", "todo"]]);
    expect(lead.children[0]!.links?.map((l) => l.title)).toEqual(["T1"]);
    expect(items.find((n) => n.host === "findl")!.children[0]!.links).toBeUndefined();
  });

  test("an agent's subtree comes from its home node, or from spawned_by when home.db never saw it", async () => {
    const { store, app: a } = app();
    expect(labels((await get(a, "/lineage/agent/01A")).body.items)).toEqual(["worker@leaseweb running"]);
    const k = store.createCard({ project: "nebula", title: "lead card", stage: "doing" });
    const lead = store.createNode(k.id, { kind: "session", title: "lead", status: "running", session_id: "01A" });
    store.createNode(k.id, { kind: "session", parent_id: lead.id, title: "remote one", status: "running", session_id: "01R", session_host: "findl" });
    expect(labels((await get(a, "/lineage/agent/lead?host=leaseweb")).body.items)).toEqual(["remote one@findl needs", "worker@leaseweb running"]);
    expect((await get(a, "/lineage/agent/ghost")).body).toEqual({ agent: null, items: [] });
  });
});

describe("chat preview", () => {
  test("keeps the last real messages of a Claude screen and drops tool calls, borders, prompts and status bars", () => {
    const screen = [
      "\x1b[1m╭───────────────────────────╮\x1b[0m",
      "│ ✻ Welcome to Claude Code! │",
      "╰───────────────────────────╯",
      "> Fix the login redirect and run the tests",
      "",
      "⏺ I'll look at the router first.",
      "",
      "⏺ Read(src/router.ts)",
      "  ⎿  Read 120 lines",
      "",
      "⏺ The redirect drops the next param. I fixed it in",
      "  src/router.ts and all 42 tests pass.",
      "",
      "✻ Cogitating… (12s · ↑ 1.2k tokens · esc to interrupt)",
      "╭───────────────────────────╮",
      "│ >                         │",
      "╰───────────────────────────╯",
      "  ⏵⏵ accept edits on (shift+tab to cycle)",
      "  Tip: Use /memory to edit your memory",
    ].join("\n");
    expect(chatLines(screen)).toEqual([
      "Fix the login redirect and run the tests",
      "I'll look at the router first.",
      "The redirect drops the next param. I fixed it in src/router.ts and all 42 tests pass.",
    ]);
    expect(chatLines("────\n$ \n")).toEqual([]);
  });

  test("Claude's ghost suggestion inside the bottom composer box is not a message", () => {
    const screen = ["❯ Add the dependency", "", "⏺ Should I install it?", "", "──────────", "❯ install it", "──────────",
      "  -- INSERT -- ⏵⏵ bypass permissions on (shift+tab to cycle)"].join("\n");
    expect(chatLines(screen)).toEqual(["Add the dependency", "Should I install it?"]);
  });

  test("Claude's banner, effort spinner and turn duration are not messages", () => {
    const screen = [" ▐▛███▜▌   Claude Code v2.1.333", "▝▜█████▛▘  Opus 4.5 · Claude Max", "  ▘▘ ▝▝    ~/Projects/nebula", "",
      "❯ Go", "", "⏺ Done.", "", "Churning… ◐ medium · /effort", "Cogitated for 5s · done 1:43 PM", "✻ Baked for 9m 23s · done 4:19 PM"].join("\n");
    expect(chatLines(screen, 5)).toEqual(["Go", "Done."]);
  });

  test("a marked turn keeps a one-word reply", () => {
    expect(chatLines(["❯ Merge?", "", "⏺ OK", "", "› Gata?", "", "• Da"].join("\n"), 4)).toEqual(["Merge?", "OK", "Gata?", "Da"]);
  });

  test("Codex table borders, its empty composer hint and its model status bar are not messages", () => {
    const screen = ["┬────────────┬──────┼────┴", "  Ask Codex to do anything", "GPT-6.2-Astra high · ~/Projects/asiguraris"].join("\n");
    expect(chatLines(screen)).toEqual([]);
  });

  test("a Codex or Claude screen of only chrome has no chat", () => {
    const screen = [
      "╭──────────────────────────────────────╮",
      "│ >_ OpenAI Codex (v0.46.0)            │",
      "│ model:     gpt-5-codex high          │",
      "│ directory: ~/Projects/nebula         │",
      "╰──────────────────────────────────────╯",
      "  Tip: Start a fresh idea with /new",
      "  warnings: 2 MCP servers failed to start",
      "  Context 61% left · ? for shortcuts",
      "  Weekly limit: 40% used",
      "-- INSERT --",
      "  ⏵⏵ bypass permissions on (shift+tab to cycle)",
    ].join("\n");
    expect(chatLines(screen)).toEqual([]);
  });

  test("lineage with chat=1 fills each orchestrator's chat from its screen without waiting for the read", async () => {
    const { app: a } = app();
    const lead = async () => ((await get(a, "/lineage?chat=1")).body.items as LineageNode[])[0]!.children[0]! as LineageNode & { chat?: string[] };
    expect((await lead()).chat).toBeUndefined();
    await Bun.sleep(20);
    const warm = await lead();
    expect(warm.chat).toEqual(["screen of 01A"]);
    expect((warm.children[0] as { chat?: string[] }).chat).toBeUndefined();
    expect(((await get(a, "/lineage")).body.items[0].children[0]).chat).toBeUndefined();
  });

  test("every one of 16 orchestrators gets its chat across consecutive polls", async () => {
    const ids = Array.from({ length: 16 }, (_, i) => `01L${String(i).padStart(2, "0")}`);
    local.agents = ids.map((id) => agent({ id }));
    fleet = makeFleet(0);
    const { app: a } = app();
    const chatted = async () => {
      const items: LineageNode[] = (await get(a, "/lineage?chat=1")).body.items;
      return items.flatMap((n) => n.children).filter((n) => n.id.startsWith("01L") && n.chat?.length).map((n) => n.id);
    };
    for (let poll = 0; poll < 5; poll++) { await chatted(); await Bun.sleep(5); }
    expect((await chatted()).sort()).toEqual(ids);
  });

  test("a failed preview read keeps the last good chat", async () => {
    fleet = makeFleet(0);
    const { app: a } = app();
    const lead = async () => ((await get(a, "/lineage?chat=1")).body.items as LineageNode[])[0]!.children[0]!;
    await lead();
    await Bun.sleep(5);
    expect((await lead()).chat).toEqual(["screen of 01A"]);
    local.agents[0]!.gone = true;
    await Bun.sleep(5);
    await lead();
    await Bun.sleep(5);
    expect((await lead()).chat).toEqual(["screen of 01A"]);
  });
});

describe("spawn", () => {
  const dir = mkdtempSync(join(tmpdir(), "fleet-spawn-"));
  const log = join(dir, "args.log");
  const bin = join(dir, "nebula");
  writeFileSync(bin, `#!/bin/sh\nprintf '%s\\n' "$NEBULA_AGENT_ID" >> ${log}.parent\nprintf '%s\\037' "$@" >> ${log}\nprintf '\\036' >> ${log}\nif [ "$2" = new ] && [ "$1" = worktree ]; then echo '{"branch":"feat-y"}'; else echo '{"id":"01NEW"}'; fi\n`, { mode: 0o755 });
  const spawned = () => readFileSync(log, "utf8").split("\x1e").filter(Boolean).map((l) => l.split("\x1f").filter(Boolean));
  beforeEach(() => { writeFileSync(log, ""); writeFileSync(`${log}.parent`, ""); process.env.NH_NEBULA_BIN = bin; });
  afterAll(() => { delete process.env.NH_NEBULA_BIN; rmSync(dir, { recursive: true, force: true }); });

  test("the parent session id finds the parent node and its card; a blank prompt spawns a blank session", async () => {
    const { store, app: a } = app();
    const k = store.createCard({ project: "nebula", title: "lead card", stage: "doing" });
    const lead = store.createNode(k.id, { kind: "session", title: "lead", status: "running", session_id: "01A" });
    const { body } = await post(a, "/spawn", { project: "nebula", role: "worker", parent_session_id: "01A", host: "leaseweb" });
    expect(body.node).toMatchObject({ card_id: k.id, parent_id: lead.id, title: "worker · nebula", session_id: "01NEW", session_host: "local" });
    expect(spawned()).toEqual([["agent", "new", "--project", "nebula", "--worktree", "primary", "--role", "worker"]]);
    expect(readFileSync(`${log}.parent`, "utf8")).toBe("01A\n");
  });

  test("this host's own name never becomes a name@host project; --new-worktree creates it from the base first", async () => {
    const { app: a } = app();
    const { body } = await post(a, "/spawn", { project: "nebula", role: "orchestrator", host: "leaseweb", prompt: "go", kind: "codex", new_worktree: "feat y", from: "main" });
    expect(body.session).toMatchObject({ id: "01NEW", created_worktree: { branch: "feat-y" } });
    const [wt, agentNew] = spawned();
    expect(wt).toEqual(["worktree", "new", "--project", "nebula", "--from", "main", "--", "feat y"]);
    expect(agentNew!.slice(0, 6)).toEqual(["agent", "new", "--project", "nebula", "--worktree", "feat-y"]);
    expect(agentNew).toContain("codex");
    expect(agentNew!.find((x) => x.startsWith("[nebula-home]"))).toContain(`NEBULA_NODE_ID=${body.node.id}`);
  });

  test("a spawn with only a prompt keeps the default name, so the agent titles itself, and replies with the host it runs on", async () => {
    const { app: a } = app();
    const { body } = await post(a, "/spawn", { project: "nebula", role: "orchestrator", host: "local", prompt: "ce faci" });
    expect(body.session).toEqual({ id: "01NEW", host: "leaseweb", project: "nebula" });
    expect(spawned()[0]).not.toContain("--name");
    await post(a, "/spawn", { project: "nebula", role: "orchestrator", prompt: "ce faci", title: "Chosen" });
    expect(spawned()[1]!.slice(-2)).toEqual(["--name", "Chosen"]);
  });
});
