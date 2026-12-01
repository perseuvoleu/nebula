import { beforeEach, describe, expect, test } from "bun:test";
import type { Automation, Bot } from "@nebula/shared";
import { openDb, Store } from "./db";
import { createApp } from "./index";
import { Bots, botProject, RUN_TIMEOUT_MS, type BotRuntime } from "./bots";
import { legacyAllowlist } from "./allowlist";
import { mkdtempSync, readFileSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { Notifier, shouldNotify, type PushPayload } from "./notify";
import { nextRunAt, Scheduler, scheduleError } from "./scheduler";
import type { Storage } from "./r2";
import { NebulaError } from "./nebula";

const TIMING = { settleMs: 30, pollMs: 10, confirmMs: 200, timeoutMs: 500 };
const storage: Storage = { remote: false, put: async () => {}, get: async () => null };

function fakeRuntime() {
  const spawned: { name: string; prompt?: string; env?: Record<string, string> }[] = [];
  const sent: { session: string; text: string }[] = [];
  const dropped: string[] = [];
  const status = new Map<string, string>();
  const changedAt = new Map<string, number>();
  const alive = new Map<string, boolean>();
  const booting = new Map<string, number>();
  const boot = { reads: 0 };
  const row = (id: string) => ({ id, name: id, status: status.get(id)!, status_changed_at: changedAt.get(id) ?? 0, alive: alive.get(id) });
  const runtime: BotRuntime = {
    prepareWorkspace: async () => {},
    spawn: async (_bot, a) => { spawned.push(a); const id = `S${spawned.length}`; status.set(id, "running"); alive.set(id, true); return id; },
    sessions: async () => [...status.keys()].map(row),
    session: async (_bot, id) => (status.has(id) ? row(id) : null),
    restart: async (_bot, id) => { alive.set(id, true); booting.set(id, boot.reads); },
    read: async (_bot, id) => {
      const left = booting.get(id) ?? 0;
      booting.set(id, left - 1);
      return left > 0 ? "Starting agent…" : "> ";
    },
    send: async (_bot, session, text) => {
      if (!alive.get(session)) throw new NebulaError(`"${session}" holds no live PTY`, 1);
      if ((booting.get(session) ?? 0) > 0) { dropped.push(text); return; }
      sent.push({ session, text });
      status.set(session, "running");
      changedAt.set(session, Date.now());
    },
  };
  return { runtime, spawned, sent, dropped, status, alive, boot };
}

let store: Store;
let pushes: PushPayload[];
let rt: ReturnType<typeof fakeRuntime>;
let bots: Bots;
let app: ReturnType<typeof createApp>;

const call = async (method: string, path: string, body?: unknown) => {
  const res = await app.request("/api/v1" + path, {
    method, headers: { "content-type": "application/json" }, body: body === undefined ? undefined : JSON.stringify(body),
  });
  return { status: res.status, json: (await res.json()) as any };
};

beforeEach(() => {
  store = new Store(openDb(":memory:"));
  pushes = [];
  rt = fakeRuntime();
  const notifier = new Notifier(store, async (p) => { pushes.push(p); });
  bots = new Bots(store, rt.runtime, notifier, "http://test", undefined, TIMING);
  app = createApp(store, storage, { bots, notifier });
});

async function makeBot(name = "Scout"): Promise<Bot> {
  return (await call("POST", "/bots", { name, job: "watch prices", instructions: "be brief" })).json.bot;
}
async function makeAutomation(botId: string, notify?: string, schedule = "0 9 * * *"): Promise<Automation> {
  return (await call("POST", `/bots/${botId}/automations`, { title: "Daily check", prompt: "check prices", schedule, notify })).json.automation;
}

describe("bots", () => {
  test("creating a bot applies defaults and starts its chat session", async () => {
    const bot = await makeBot("Ștefan Bot");
    expect(bot.slug).toBe("stefan-bot");
    expect(bot).toMatchObject({ kind: "claude", model: "claude-sonnet-5-5", effort: "medium", chat_session_id: "S1" });
    expect(bot.avatar_url).toContain("stefan-bot");
    expect((await makeBot("Ștefan Bot")).slug).toBe("stefan-bot-2");
  });

  test("creating a bot adds its project to the legacy gateway allowlist and restarts it once", async () => {
    const envPath = join(mkdtempSync(join(tmpdir(), "nh-env-")), "nebula-web.env");
    writeFileSync(envPath, "NEBULA_WEB_TOKEN=t\nNEBULA_WEB_PROJECTS=nebula,vela\n");
    let restarts = 0;
    const allowlist = legacyAllowlist(envPath, async () => { restarts++; return true; });
    app = createApp(store, storage, { bots: new Bots(store, rt.runtime, new Notifier(store, async () => {}), "http://test", allowlist) });
    const bot = await makeBot("Tester");
    expect(readFileSync(envPath, "utf8")).toBe(`NEBULA_WEB_TOKEN=t\nNEBULA_WEB_PROJECTS=nebula,vela,${botProject(bot)}\n`);
    expect(restarts).toBe(1);
    expect(await allowlist(botProject(bot))).toEqual([]);
    expect(restarts).toBe(1);
  });

  test("the bot payload names the nebula project its sessions live in: its workspace directory", async () => {
    const prev = process.env.NH_BOTS_DIR;
    process.env.NH_BOTS_DIR = "/x/bots";
    try {
      await makeBot("Tester");
      const [bot] = (await call("GET", "/bots")).json.items;
      expect(bot.workspace_path).toBe("/x/bots/tester");
      expect(bot.project).toBe("tester");
    } finally {
      if (prev === undefined) delete process.env.NH_BOTS_DIR; else process.env.NH_BOTS_DIR = prev;
    }
  });

  test("chat goes to the live session, and restarts it with the text when it is gone", async () => {
    const bot = await makeBot();
    expect((await call("POST", `/bots/${bot.id}/chat`, { text: "hi" })).json).toMatchObject({ restarted: false, session_id: "S1" });
    expect(rt.sent).toEqual([{ session: "S1", text: "hi" }]);
    rt.status.set("S1", "terminated");
    expect((await call("POST", `/bots/${bot.id}/chat`, { text: "again" })).json).toMatchObject({ restarted: true, session_id: "S2" });
    expect(rt.spawned.at(-1)?.prompt).toBe("again");
  });

  test("chat to a session whose PTY is gone (never started, or reaped) brings it back and delivers the text there", async () => {
    const bot = await makeBot();
    rt.status.set("S1", "fresh");
    rt.alive.set("S1", false);
    const res = await call("POST", `/bots/${bot.id}/chat`, { text: "hi" });
    expect(res.status).toBe(200);
    expect(res.json).toMatchObject({ restarted: false, session_id: "S1" });
    expect(rt.sent).toEqual([{ session: "S1", text: "hi" }]);
    expect(rt.spawned).toHaveLength(1);
  });

  test("a revived session whose CLI is still on its startup screen fails the send instead of reporting it delivered", async () => {
    const bot = await makeBot();
    rt.status.set("S1", "fresh");
    rt.alive.set("S1", false);
    rt.boot.reads = Infinity;
    const res = await call("POST", `/bots/${bot.id}/chat`, { text: "hi" });
    expect(res.status).toBe(502);
    expect(rt.sent).toEqual([]);
  });

  test("a revive slower than the chat budget fails in time and sends nothing after the answer", async () => {
    const bot = await makeBot();
    rt.status.set("S1", "finished");
    rt.alive.set("S1", false);
    const restart = rt.runtime.restart;
    rt.runtime.restart = async (b, id) => { await Bun.sleep(TIMING.timeoutMs * 2); await restart(b, id); };
    const started = Date.now();
    const res = await call("POST", `/bots/${bot.id}/chat`, { text: "hi" });
    expect(res.status).toBe(502);
    expect(Date.now() - started).toBeLessThan(TIMING.timeoutMs + 200);
    await Bun.sleep(TIMING.timeoutMs * 3);
    expect(rt.sent).toEqual([]);
  });

  test("chat to a session the daemon restart left disconnected brings it back and keeps its conversation", async () => {
    const bot = await makeBot();
    rt.status.set("S1", "disconnected");
    rt.alive.set("S1", false);
    const res = await call("POST", `/bots/${bot.id}/chat`, { text: "hi" });
    expect(res.json).toMatchObject({ restarted: false, session_id: "S1" });
    expect(rt.sent).toEqual([{ session: "S1", text: "hi" }]);
    expect(rt.spawned).toHaveLength(1);
  });

  test("a session lookup that fails without saying the session is gone fails the send and keeps the bot's conversation", async () => {
    const bot = await makeBot();
    rt.runtime.session = async () => { throw new NebulaError("daemon did not answer", 1); };
    const res = await call("POST", `/bots/${bot.id}/chat`, { text: "hi" });
    expect(res.status).toBe(502);
    expect(rt.spawned).toHaveLength(1);
    expect((await call("GET", `/bots/${bot.id}`)).json.bot.chat_session_id).toBe("S1");
  });

  test("bot memories are listed only under their bot", async () => {
    const bot = await makeBot();
    await call("POST", "/memories", { kind: "fact", scope: "bot", bot: bot.slug, title: "likes", body: "cheap flights" });
    await call("POST", "/memories", { kind: "fact", scope: "global", title: "g", body: "global" });
    expect((await call("GET", `/bots/${bot.slug}`)).json.memories.map((m: any) => m.title)).toEqual(["likes"]);
    expect((await call("GET", "/memories")).json.items.map((m: any) => m.title)).toEqual(["g"]);
  });
});

describe("schedule", () => {
  test("next run is computed in Europe/Bucharest", () => {
    const from = Date.parse("2026-11-30T10:00:00Z");
    expect(nextRunAt("0 9 * * *", from)).toBe(Date.parse("2026-12-01T07:00:00Z"));
    expect(nextRunAt("0 9 * * *", Date.parse("2026-07-01T10:00:00Z"))).toBe(Date.parse("2026-07-02T06:00:00Z"));
  });

  test("only 5-field crons are accepted", async () => {
    expect(scheduleError("0 0 9 * * *")).not.toBeNull();
    expect(scheduleError("0 9 * * 1-5")).toBeNull();
    const bot = await makeBot();
    expect((await call("POST", `/bots/${bot.id}/automations`, { title: "x", prompt: "y", schedule: "nope" })).status).toBe(400);
  });

  test("a tick starts each due automation once and moves its next run forward", async () => {
    const bot = await makeBot();
    const a = await makeAutomation(bot.id);
    const due = a.next_run_at!;
    const sched = new Scheduler(store, bots);
    await sched.tick(due - 1000);
    expect(store.listRuns(bot.id)).toHaveLength(0);
    await sched.tick(due + 1000);
    await sched.tick(due + 2000);
    const runs = store.listRuns(bot.id);
    expect(runs).toHaveLength(1);
    expect(runs[0]).toMatchObject({ status: "running", automation_id: a.id, session_id: "S2" });
    expect(rt.spawned.at(-1)?.prompt).toContain(`nh run done ${runs[0]!.id}`);
    expect(store.getAutomation(a.id)).toMatchObject({ last_run_at: due + 1000, next_run_at: due + 24 * 3600_000 });
  });

  test("disabled automations and archived bots do not run", async () => {
    const bot = await makeBot();
    const a = await makeAutomation(bot.id);
    const other = await makeBot("Other");
    const b = await makeAutomation(other.id);
    await call("PATCH", `/automations/${a.id}`, { enabled: false });
    await call("POST", `/bots/${other.id}/archive`);
    await new Scheduler(store, bots).tick(b.next_run_at! + 1000);
    expect(store.listRuns(bot.id)).toHaveLength(0);
    expect(store.listRuns(other.id)).toHaveLength(0);
  });
});

describe("run done and notifications", () => {
  test.each([
    ["always", false, true], ["relevant", true, true], ["relevant", false, false], ["never", true, false],
  ] as const)("notify %s with --notify %s pushes: %s", (mode, flag, pushed) => {
    expect(shouldNotify(mode, { status: "ok", notify: flag })).toBe(pushed);
    expect(shouldNotify(mode, { status: "failed", notify: false })).toBe(true);
  });

  test("done on a relevant run notifies, raises the unread count and pushes once", async () => {
    const bot = await makeBot();
    const a = await makeAutomation(bot.id);
    const { run } = (await call("POST", `/automations/${a.id}/run`)).json;
    expect(run.status).toBe("running");
    const done = await call("POST", `/runs/${run.id}/done`, { summary: "Price dropped to 120", notify: true });
    expect(done.json.run).toMatchObject({ status: "ok", summary: "Price dropped to 120", notify: true });
    await call("POST", `/runs/${run.id}/done`, { summary: "again", notify: true });
    const list = (await call("GET", "/notifications?unread=1")).json;
    expect(list.unread).toBe(1);
    expect(list.items[0]).toMatchObject({ kind: "run.ok", bot_id: bot.id, run_id: run.id, body: "Price dropped to 120" });
    expect(pushes).toHaveLength(1);
    expect((await call("POST", "/notifications/read-all")).json.unread).toBe(0);
  });

  test("never keeps the run but sends nothing; a failure always notifies with the browser link", async () => {
    const bot = await makeBot();
    const a = await makeAutomation(bot.id, "never");
    const r1 = (await call("POST", `/automations/${a.id}/run`)).json.run;
    await call("POST", `/runs/${r1.id}/done`, { summary: "fine", notify: true });
    expect((await call("GET", "/notifications/unread-count")).json.unread).toBe(0);
    const r2 = (await call("POST", `/automations/${a.id}/run`)).json.run;
    await call("POST", `/runs/${r2.id}/done`, { summary: "login wall", notify: false, ok: false });
    const items = (await call("GET", "/notifications")).json.items;
    expect(items).toHaveLength(1);
    expect(items[0]).toMatchObject({ kind: "run.failed", link: `/bots/${bot.id}/browser` });
    expect((await call("GET", `/bots/${bot.id}/runs`)).json.items.map((r: any) => r.status).sort()).toEqual(["failed", "ok"]);
  });

  test("a run whose session settled without done, or that timed out, fails", async () => {
    const bot = await makeBot();
    const a = await makeAutomation(bot.id, "never");
    const settled = await bots.startRun(a, 1_000);
    const slow = await bots.startRun(a, 2_000);
    rt.status.set(settled.session_id!, "finished");
    await bots.sweepRuns(3_000);
    expect(store.getRun(settled.id)?.status).toBe("failed");
    expect(store.getRun(slow.id)?.status).toBe("running");
    await bots.sweepRuns(2_000 + RUN_TIMEOUT_MS + 1);
    expect(store.getRun(slow.id)?.status).toBe("failed");
    expect(store.unreadCount()).toBe(2);
  });
});
