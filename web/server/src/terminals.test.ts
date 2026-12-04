import { afterAll, describe, expect, test } from "bun:test";
import { mkdtempSync, realpathSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { openDb, Store } from "./db";
import { createApp } from "./index";
import { Fleet } from "./fleet";
import { HostOffline } from "./hosts";
import type { HostInfo } from "./term";
import type { Storage } from "./r2";
import { Terminals, tmuxArgv, tmuxRun } from "./terminals";

const storage: Storage = { remote: false, put: async () => {}, get: async () => null };
const HOSTS: HostInfo[] = [{ name: "leaseweb", label: "leaseweb (local)", ssh: null, online: true, local: true }];
const socket = `nebula-test-${process.pid}`;
const checkout = realpathSync(mkdtempSync(join(tmpdir(), "mv-term-")));
const tree = { id: "wt-main", branch: "main", path: checkout, project: "nebula", is_main: true, created_from: null, sessions: [] };
const fleet = new Fleet(async () => HOSTS, async ([verb]) => JSON.stringify(verb === "worktree" ? [tree] : []), async () => { throw new HostOffline("none"); }, 0);
const app = createApp(new Store(openDb(":memory:")), storage, { fleet, terminals: new Terminals(async () => HOSTS, tmuxRun(socket)) });
const call = async (method: string, path: string, body?: unknown) => {
  const res = await app.request(`/api/v1${path}`, { method, headers: { "content-type": "application/json" }, body: body === undefined ? undefined : JSON.stringify(body) });
  return { status: res.status, body: (await res.json()) as any };
};
const tmux = (...args: string[]) => {
  const p = Bun.spawnSync([...tmuxArgv(socket), ...args], { stdout: "pipe", stderr: "pipe" });
  return p.stdout.toString().trim();
};

afterAll(() => { tmux("kill-server"); });

describe("Multiview terminals", () => {
  test("a terminal is a live tmux session in the project's main checkout, listed until it is deleted", async () => {
    const created = await call("POST", "/terminals", { project: "nebula", host: "local", name: "dev server" });
    expect(created.status).toBe(201);
    expect(created.body).toMatchObject({ project: "nebula", host: "leaseweb", name: "dev server", cwd: checkout });
    expect(tmux("display-message", "-p", "-t", created.body.tmux + ":", "#{pane_current_path}")).toBe(checkout);

    const listed = await call("GET", "/terminals");
    expect(listed.body.items.map((t: any) => `${t.id} ${t.name} ${t.project}@${t.host}`)).toEqual([`${created.body.id} dev server nebula@leaseweb`]);

    expect((await call("DELETE", `/terminals/${created.body.id}?host=leaseweb`)).status).toBe(200);
    expect((await call("GET", "/terminals")).body.items).toEqual([]);
  });

  test("a project without a checkout on the host gets no terminal", async () => {
    const res = await call("POST", "/terminals", { project: "vela", host: "leaseweb" });
    expect(res.status).toBe(404);
    expect((await call("GET", "/terminals")).body.items).toEqual([]);
  });

  test("a tmux session outside Multiview is neither listed nor killed", async () => {
    tmux("new-session", "-d", "-s", "mine");
    expect((await call("GET", "/terminals")).body.items).toEqual([]);
    expect((await call("DELETE", "/terminals/mine?host=leaseweb")).status).toBe(400);
    expect(tmux("has-session", "-t", "=mine") + tmux("list-sessions", "-F", "#{session_name}")).toContain("mine");
  });
});
