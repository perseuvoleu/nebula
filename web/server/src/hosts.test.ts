import { afterAll, beforeEach, describe, expect, test } from "bun:test";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { openDb, Store } from "./db";
import { createApp } from "./index";
import { HostSessions, RemoteError, sshArgs } from "./hosts";
import type { HostInfo } from "./term";
import type { Storage } from "./r2";

const storage: Storage = { remote: false, put: async () => {}, get: async () => null };
const localRow = { id: "01LOCAL0000000000000000000", name: "local one", kind: "claude", status: "running", project: "nebula", worktree: "main", path: "/home/andrei/nebula", archived: false };
const legacy = Bun.serve({ port: 0, fetch: (req) => Response.json({ sessions: [localRow], legacy: new URL(req.url).pathname }) });
process.env.NH_LEGACY_UPSTREAM = `http://127.0.0.1:${legacy.port}`;
const binDir = mkdtempSync(join(tmpdir(), "hosts-test-"));
let fakes = 0;
const fakeNebula = (script: string) => {
  const path = join(binDir, `nebula-${fakes++}`);
  writeFileSync(path, `#!/bin/sh\n${script}\n`, { mode: 0o755 });
  return path;
};
const listsLocalRow = fakeNebula(`echo '${JSON.stringify([localRow])}'`);
afterAll(() => {
  legacy.stop(true);
  rmSync(binDir, { recursive: true, force: true });
});

const findlRow = (over: Record<string, unknown> = {}) => ({ id: "01FINDL0000000000000000000", name: "fix login", kind: "pi", status: "running", project: "nebula",
  worktree: "main", path: "/home/andrei/nebula", archived: false, session_id: "native-secret", ...over });

let online: Record<string, boolean>;
let calls: { host: string; args: string[] }[];
let listing: Record<string, unknown>[];
let refuseIds: boolean;
let idReadFailure: string | null;
let showReply: (() => string) | undefined;
let app: ReturnType<typeof createApp>;

beforeEach(() => {
  process.env.NEBULA_WEB_BINARY = listsLocalRow;
  process.env.NH_NEBULA_BIN = join(binDir, "not-the-gateway-binary");
  online = { findl: true, "apples-macbook-pro": false };
  calls = [];
  refuseIds = false;
  idReadFailure = null;
  showReply = undefined;
  listing = [findlRow(), findlRow({ id: "01FINDL0000000000000000001", project: "logistica" }), findlRow({ id: "01FINDL0000000000000000002", name: "old login", archived: true })];
  const hosts = async (): Promise<HostInfo[]> => [
    { name: "leaseweb", label: "leaseweb (local)", ssh: null, online: true, local: true },
    ...Object.entries(online).map(([name, on]) => ({ name, label: name, ssh: name, online: on, local: false })),
  ];
  const remote = async (host: string, args: string[]) => {
    calls.push({ host, args });
    if (!online[host]) throw new Error("ssh: connect timed out");
    if (args[0] === "agent" && args[1] === "list") return JSON.stringify(listing);
    if (args[0] === "agent" && args[1] === "read") {
      if (refuseIds && args.at(-1) !== "fix login") throw new RemoteError(`no agent named "${args.at(-1)}" in nebula`);
      if (idReadFailure && args.at(-1) !== "fix login") throw new RemoteError(idReadFailure);
      return "screen of fix login\n";
    }
    if (args[0] === "agent" && args[1] === "show" && showReply) return showReply();
    if (args[0] === "agent" && args[1] === "show") {
      const row = listing.find((r) => r.id === args.at(-1) || r.name === args.at(-1));
      return JSON.stringify({ model: "gpt-6-luna", effort: "high", model_choices: ["default", "gpt-6-luna"], effort_choices: ["default", "high"], ...row });
    }
    if (args[0] === "agent" && args[1] === "new") return JSON.stringify({ id: "01FINDLNEW0000000000000000", name: "new" });
    throw new Error(`unexpected ${args.join(" ")}`);
  };
  app = createApp(new Store(openDb(":memory:")), storage, { hostSessions: new HostSessions(hosts, remote, 0), projects: async () => ["nebula"] });
});

const get = async (path: string) => {
  const res = await app.request(path);
  return { status: res.status, json: (await res.json()) as any };
};

describe("sessions on other hosts", () => {
  test("join the project's session list, tagged with their host, without native ids or archived rows", async () => {
    const { json } = await get("/api/sessions?project=nebula");
    expect(json.sessions.map((s: any) => [s.id, s.host ?? null, s.offline ?? false])).toEqual([
      [localRow.id, null, false],
      ["01FINDL0000000000000000000", "findl", false],
    ]);
    expect(JSON.stringify(json)).not.toContain("native-secret");
    expect(calls.some((c) => c.host === "apples-macbook-pro")).toBe(false);
  });

  test("an offline host keeps its last known sessions, marked offline", async () => {
    await get("/api/sessions?project=nebula");
    online.findl = false;
    const { json } = await get("/api/sessions?project=nebula");
    expect(json.sessions.find((s: any) => s.host === "findl")).toMatchObject({ id: "01FINDL0000000000000000000", status: "running", offline: true });
  });

  test("a remote session's terminal output is read on its host", async () => {
    await get("/api/sessions?project=nebula");
    const conv = await get("/api/conversation?project=nebula&id=01FINDL0000000000000000000");
    expect(conv.json.capabilities).toMatchObject({ structured: false, terminal: true });
    const out = await get("/api/output?project=nebula&id=01FINDL0000000000000000000&lines=250");
    expect(out.json.output).toBe("screen of fix login\n");
    expect(calls.at(-1)).toEqual({ host: "findl", args: ["agent", "read", "--project", "nebula", "--lines", "250", "--", "01FINDL0000000000000000000"] });
  });

  test("a host whose nebula refuses session ids is read by name instead", async () => {
    refuseIds = true;
    await get("/api/sessions?project=nebula");
    const out = await get("/api/output?project=nebula&id=01FINDL0000000000000000000&lines=250");
    expect(out.json.output).toBe("screen of fix login\n");
  });

  test("a host that refuses ids is not read by a name its archived sessions share", async () => {
    refuseIds = true;
    listing.push(findlRow({ id: "01FINDL0000000000000000003", archived: true }));
    await get("/api/sessions?project=nebula");
    const out = await get("/api/output?project=nebula&id=01FINDL0000000000000000000&lines=250");
    expect(out.status).toBe(502);
    expect(calls.filter((c) => c.args[1] === "read").map((c) => c.args.at(-1))).toEqual(["01FINDL0000000000000000000"]);
  });

  test("a host that accepts ids reports its read failure instead of reading a namesake", async () => {
    idReadFailure = `"fix login" holds no live PTY (status: terminated)`;
    await get("/api/sessions?project=nebula");
    const out = await get("/api/output?project=nebula&id=01FINDL0000000000000000000&lines=250");
    expect(out.status).toBe(502);
    expect(calls.filter((c) => c.args[1] === "read").map((c) => c.args.at(-1))).toEqual(["01FINDL0000000000000000000"]);
  });

  test("another host's relay copy of a session of this host neither duplicates it nor takes over its reads", async () => {
    listing.push(findlRow({ id: localRow.id, name: localRow.name }));
    const { json } = await get("/api/sessions?project=nebula");
    expect(json.sessions.map((s: any) => [s.id, s.host ?? null])).toEqual([
      [localRow.id, null],
      ["01FINDL0000000000000000000", "findl"],
    ]);
    for (const path of ["/api/output", "/api/conversation", "/api/conversation/updates"]) {
      expect((await get(`${path}?project=nebula&lines=250&id=${localRow.id}`)).json.legacy).toBe(path);
    }
    expect(calls.filter((c) => c.args[1] === "read")).toEqual([]);
  });

  test.each([["fails", "exit 1"], ["prints no listing", "echo starting"], ["is missing", null]])(
    "when this host's own session listing %s, a relay copy of its session answers for nothing", async (_, script) => {
      listing.push(findlRow({ id: localRow.id, name: localRow.name }));
      await get("/api/sessions?project=nebula");
      process.env.NEBULA_WEB_BINARY = script === null ? join(binDir, "missing") : fakeNebula(script);
      for (const path of ["/api/sessions", "/api/output", "/api/conversation", "/api/conversation/updates"]) {
        expect((await get(`${path}?project=nebula&lines=250&id=${localRow.id}`)).status).toBe(502);
      }
      expect(calls.filter((c) => c.args[1] === "read")).toEqual([]);
    });

  test("a remote session's model and effort are its own, read on its host without its native id, even beside an archived namesake", async () => {
    listing = [findlRow({ id: "01FINDL0000000000000000003", archived: true, model: "claude-fable-5-2" }), ...listing];
    await get("/api/sessions?project=nebula");
    const { status, json } = await get("/api/sessions/model?project=nebula&id=01FINDL0000000000000000000");
    expect(status).toBe(200);
    expect(json).toMatchObject({ model: "gpt-6-luna", effort: "high", model_choices: ["default", "gpt-6-luna"], effort_choices: ["default", "high"] });
    expect(JSON.stringify(json)).not.toContain("native-secret");
  });

  test("a remote session's model is not served for a project that is not enabled or not its own", async () => {
    await get("/api/sessions?project=nebula");
    for (const path of ["/api/sessions/model?project=logistica&id=01FINDL0000000000000000001", "/api/sessions/model?project=nebula&id=01FINDL0000000000000000001"]) {
      expect((await get(path)).json.model).toBeUndefined();
    }
    expect(calls.some((c) => c.args[1] === "show")).toBe(false);
  });

  test("an offline host's session answers with no model choices, so the chip hides, without asking the host", async () => {
    await get("/api/sessions?project=nebula");
    online.findl = false;
    await get("/api/sessions?project=nebula");
    const before = calls.length;
    const { status, json } = await get("/api/sessions/model?project=nebula&id=01FINDL0000000000000000000");
    expect(status).toBe(200);
    expect(json).toMatchObject({ model_choices: [], effort_choices: [] });
    expect(calls.length).toBe(before);
  });

  test.each([
    ["the host's build refuses the id", () => { showReply = () => { throw new RemoteError("no agent named 01FINDL0000000000000000000"); }; }],
    ["the host prints something other than JSON", () => { showReply = () => "warning: config moved\n{"; }],
    ["the host answers for another agent", () => { showReply = () => JSON.stringify({ id: "01FINDL0000000000000000009", model: "gpt-6-luna", model_choices: ["gpt-6-luna"] }); }],
    ["the host went offline after the last listing", () => { online.findl = false; }],
  ])("when %s, the model answers with no choices and a reason, so the chip hides", async (_case, breakHost) => {
    await get("/api/sessions?project=nebula");
    breakHost();
    const { status, json } = await get("/api/sessions/model?project=nebula&id=01FINDL0000000000000000000");
    expect(status).toBe(200);
    expect(json).toMatchObject({ model: null, model_choices: [], effort_choices: [] });
    expect(json.unavailable).toBeString();
  });

  test("changing a remote session's model is refused and restarts nothing", async () => {
    await get("/api/sessions?project=nebula");
    const res = await app.request("/api/sessions/model", { method: "POST", headers: { "content-type": "application/json" },
      body: JSON.stringify({ project: "nebula", id: "01FINDL0000000000000000000", model: "default" }) });
    expect(res.status).toBe(403);
    expect(((await res.json()) as any).error).toContain("findl");
    expect(calls.some((c) => c.args[1] === "restart")).toBe(false);
  });

  test("spawning on an offline host fails fast with a clear message and starts nothing", async () => {
    const res = await app.request("/api/v1/spawn", { method: "POST", headers: { "content-type": "application/json" },
      body: JSON.stringify({ project: "nebula", role: "worker", prompt: "hi", host: "apples-macbook-pro" }) });
    expect(res.status).toBe(503);
    expect(((await res.json()) as any).error).toContain("apples-macbook-pro");
    expect(calls).toEqual([]);
  });
});

describe("ssh", () => {
  test("every remote call shares one multiplexed connection per host, kept 10 minutes", () => {
    const args = sshArgs("findl", "nebula agent list", "/c");
    expect(args).toEqual(expect.arrayContaining(["ControlMaster=auto", "ControlPath=/c/%C", "ControlPersist=10m"]));
    expect(args.slice(-2)).toEqual(["findl", "nebula agent list"]);
  });
});
