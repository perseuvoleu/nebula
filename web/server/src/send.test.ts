import { afterAll, beforeEach, describe, expect, test } from "bun:test";
import { chmodSync, mkdtempSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { openDb, Store } from "./db";
import { createApp } from "./index";
import { Bots, type BotRuntime } from "./bots";
import { HostSessions } from "./hosts";
import { Notifier } from "./notify";
import { NebulaError } from "./nebula";
import type { Storage } from "./r2";

const TIMING = { settleMs: 30, pollMs: 10, confirmMs: 200, timeoutMs: 500 };
const storage: Storage = { remote: false, put: async () => {}, get: async () => null };
const dir = mkdtempSync(join(tmpdir(), "nh-send-"));
const fakeBin = join(dir, "nebula");
writeFileSync(fakeBin, "#!/bin/sh\necho '[]'\n");
chmodSync(fakeBin, 0o755);
process.env.NEBULA_WEB_BINARY = fakeBin;

interface Row { status: string; alive: boolean; archived: boolean; changedAt: number }
const rows = new Map<string, Row>();
const sent: { project: string; id: string; text: string }[] = [];
const restarted: string[] = [];

const runtime: BotRuntime = {
  prepareWorkspace: async () => {},
  spawn: async () => null,
  sessions: async () => [],
  session: async (_project, id) => {
    const r = rows.get(id);
    return r ? { id, name: id, status: r.status, status_changed_at: r.changedAt, alive: r.alive, archived: r.archived } : null;
  },
  restart: async (_project, id) => { restarted.push(id); rows.get(id)!.alive = true; },
  read: async () => "> ",
  send: async (project, id, text) => {
    const r = rows.get(id)!;
    if (!r.alive) throw new NebulaError(`"${id}" holds no live PTY (status: ${r.status})`, 1);
    sent.push({ project, id, text });
    r.status = "running";
    r.changedAt = Date.now();
  },
};

/** Stands in for web/server.py, which runs `nebula agent send` and answers 502 when the PTY is gone. */
const legacy = Bun.serve({
  port: 0,
  async fetch(req) {
    const body = (await req.json()) as { project: string; id: string; text: string; attempt: string };
    const r = rows.get(body.id);
    if (!r) return Response.json({ error: "Session no longer available" }, { status: 404 });
    if (r.archived) return Response.json({ error: "Session is archived" }, { status: 410 });
    try {
      await runtime.send(body.project, body.id, body.text);
      return Response.json({ ok: true, attempt: body.attempt });
    } catch (err) {
      return Response.json({ error: (err as Error).message }, { status: 502 });
    }
  },
});
process.env.NH_LEGACY_UPSTREAM = `http://127.0.0.1:${legacy.port}`;
afterAll(() => legacy.stop(true));

let app: ReturnType<typeof createApp>;

const browserSend = async (id: string, text: string) => {
  const res = await app.request("/api/send", {
    method: "POST",
    headers: { "content-type": "application/json", origin: "https://code.possu.dev" },
    body: JSON.stringify({ project: "tester", id, text, attempt: "attempt-1" }),
  });
  return { status: res.status, json: (await res.json()) as { ok?: boolean; error?: string } };
};

beforeEach(() => {
  rows.clear();
  sent.length = 0;
  restarted.length = 0;
  const cache = join(dir, `hosts-${crypto.randomUUID()}.json`);
  writeFileSync(cache, JSON.stringify({ laptop: [{ id: "REMOTE1", name: "Away", kind: "claude", project: "tester", host: "laptop", offline: false }] }));
  const hosts = new HostSessions(async () => [{ name: "laptop", label: "laptop", ssh: "laptop", online: false, local: false }], undefined, 5000, cache);
  const store = new Store(openDb(":memory:"));
  const notifier = new Notifier(store, async () => {});
  const bots = new Bots(store, runtime, notifier, "http://test", undefined, TIMING);
  app = createApp(store, storage, { bots, notifier, hostSessions: hosts, projects: async () => ["tester"] });
});

describe("POST /api/send from the browser", () => {
  test("a session whose PTY is gone is revived and gets the message", async () => {
    rows.set("TESTER", { status: "finished", alive: false, archived: false, changedAt: 1 });
    const res = await browserSend("TESTER", "salut");
    expect(res.status).toBe(200);
    expect(res.json.ok).toBe(true);
    expect(sent).toEqual([{ project: "tester", id: "TESTER", text: "salut" }]);
  });

  test("an archived session is not revived", async () => {
    rows.set("OLD", { status: "finished", alive: false, archived: true, changedAt: 1 });
    const res = await browserSend("OLD", "salut");
    expect(res.status).toBe(410);
    expect(restarted).toEqual([]);
    expect(sent).toEqual([]);
  });

  test("a session on an offline host answers 503 naming the host", async () => {
    const res = await browserSend("REMOTE1", "salut");
    expect(res.status).toBe(503);
    expect(res.json.error).toContain("laptop");
  });
});
