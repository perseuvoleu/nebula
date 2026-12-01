import { afterAll, beforeEach, expect, test } from "bun:test";
import { join } from "node:path";

const NH = join(import.meta.dir, "nh.ts");
let seen: { path: string; json?: any }[] = [];
const lineage = { items: [
  { type: "worktree", label: "main", host: "leaseweb", project: "nebula", dot: "running", is_main: true, children: [
    { type: "agent", id: "01A", label: "lead", kind: "claude", host: "leaseweb", project: "nebula", dot: "running", children: [
      { type: "agent", id: "01B", label: "worker", kind: "codex", host: "leaseweb", project: "nebula", dot: "needs", children: [] },
    ] },
    { type: "worktree", label: "feat-x", from: "main", host: "leaseweb", project: "nebula", dot: "off", children: [] },
  ] },
] };
const server = Bun.serve({
  port: 0,
  async fetch(req) {
    const url = new URL(req.url);
    seen.push({ path: req.method + " " + url.pathname + url.search, json: req.method === "GET" || req.method === "DELETE" ? undefined : await req.json() });
    if (url.searchParams.get("tree")) return Response.json(lineage);
    return Response.json({ ok: true, output: "screen" });
  },
});
afterAll(() => server.stop(true));
beforeEach(() => { seen = []; });

const nh = async (...args: string[]) => {
  const r = Bun.spawn(["bun", NH, ...args], {
    env: { ...process.env, NH_API_URL: `http://127.0.0.1:${server.port}`, NH_SSH_HOST: "", NEBULA_CARD_ID: "C1", NEBULA_NODE_ID: "N1", NEBULA_AGENT_ID: "01A" },
    stdout: "pipe", stderr: "pipe",
  });
  const [out, err, code] = await Promise.all([new Response(r.stdout).text(), new Response(r.stderr).text(), r.exited]);
  return { code, out, err };
};

test("agent verbs address the agent by id or name with the project/host filter", async () => {
  await nh("agent", "read", "lead", "--project", "nebula", "--lines", "40", "--json");
  await nh("agent", "send", "01B", "keep", "going", "--host", "findl");
  await nh("agent", "archive", "01B", "--unarchive");
  await nh("agent", "delete", "01B");
  await nh("agent", "wait", "01B", "01C", "--timeout", "30", "--any");
  expect(seen).toEqual([
    { path: "GET /api/v1/agents/lead/read?project=nebula&lines=40" },
    { path: "POST /api/v1/agents/01B/send?host=findl", json: { text: "keep going" } },
    { path: "POST /api/v1/agents/01B/archive", json: { unarchive: true } },
    { path: "DELETE /api/v1/agents/01B" },
    { path: "POST /api/v1/agents/wait", json: { agents: ["01B", "01C"], timeout: 30, any: true } },
  ]);
});

test("spawn carries the new worktree, its base, the kind and the caller's node and session", async () => {
  await nh("spawn", "--project", "vela", "--host", "findl", "--role", "orchestrator", "--new-worktree", "fix-login", "--from", "main", "--kind", "codex");
  expect(seen[0]).toEqual({ path: "POST /api/v1/spawn", json: {
    card_id: "C1", parent_node_id: "N1", parent_session_id: "01A", project: "vela", role: "orchestrator", host: "findl",
    new_worktree: "fix-login", from: "main", kind: "codex",
  } });
  expect((await nh("spawn", "--project", "vela", "--role", "worker", "--from", "main")).code).toBe(2);
});

test("worktree new and the listings hit the cross-host endpoints", async () => {
  await nh("worktree", "new", "fix", "login", "--project", "vela", "--host", "findl", "--from", "main");
  await nh("worktrees", "--project", "vela", "--archived");
  await nh("status");
  expect(seen.map((s) => s.path)).toEqual(["POST /api/v1/worktrees", "GET /api/v1/worktrees?project=vela&archived=1", "GET /api/v1/status"]);
  expect(seen[0]!.json).toEqual({ project: "vela", host: "findl", branch: "fix login", from: "main" });
});

test("--tree --pretty draws the TUI connectors with (wt) @host badges and from-lines", async () => {
  const { out } = await nh("agents", "--tree", "--pretty");
  expect(out.trimEnd().split("\n")).toEqual([
    "nebula@leaseweb",
    "└─ ● (wt) main [main] @leaseweb",
    "   ├─ ● lead · claude @leaseweb  01A",
    "   │  └─ ●! worker · codex @leaseweb  01B",
    "   └─ · (wt) feat-x @leaseweb",
    "         from main",
  ]);
});
