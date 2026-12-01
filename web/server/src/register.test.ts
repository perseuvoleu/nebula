import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { chmodSync, mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { openDb, Store } from "./db";
import { createApp } from "./index";
import type { Storage } from "./r2";

const storage: Storage = { remote: false, put: async () => {}, get: async () => null };

const fakeNebula = (known: string) => `#!/bin/sh
known="${known}"
if [ "$1" = add ]; then
  [ -d "$2/.git" ] || { echo "$2 is not a git repository" >&2; exit 1; }
  name=$(basename "$2")
  grep -qx "$name" "$known" 2>/dev/null && { echo "project already added to this workspace: $2" >&2; exit 1; }
  echo "$name" >> "$known"; exit 0
fi
if [ "$1 $2 $3" = "worktree list --project" ]; then
  grep -qx "$4" "$known" 2>/dev/null && { echo "[]"; exit 0; }
  echo "no project named \\"$4\\"" >&2; exit 1
fi
echo "unexpected $*" >&2; exit 2
`;

let dir: string;
let allowlisted: string[];
let app: ReturnType<typeof createApp>;

beforeEach(() => {
  dir = mkdtempSync(join(tmpdir(), "register-"));
  const bin = join(dir, "nebula");
  writeFileSync(bin, fakeNebula(join(dir, "known")));
  chmodSync(bin, 0o755);
  process.env.NEBULA_WEB_BINARY = bin;
  allowlisted = [];
  const allowlist = async (project: string) => { allowlisted.push(project); return ["nebula-web.env"]; };
  app = createApp(new Store(openDb(":memory:")), storage, { allowlist });
});
afterEach(() => rmSync(dir, { recursive: true, force: true }));

const repo = (name: string) => { const path = join(dir, name); mkdirSync(join(path, ".git"), { recursive: true }); return path; };

const register = async (body: Record<string, unknown>) => {
  const res = await app.request("/api/v1/projects/register", { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify(body) });
  return { status: res.status, json: (await res.json()) as any };
};

describe("registering a project on this host", () => {
  test("a git repo named like the project is added to nebula, then allowlisted", async () => {
    const res = await register({ name: "alpha", path: repo("alpha") });
    expect(res.status).toBe(201);
    expect(res.json.actions).toContain("nebula-add");
    expect(allowlisted).toEqual(["alpha"]);
  });

  test("a project nebula already knows is allowlisted even though add refuses it again", async () => {
    const path = repo("alpha");
    await register({ name: "alpha", path });
    const res = await register({ name: "alpha", path });
    expect(res.status).toBe(201);
    expect(allowlisted).toEqual(["alpha", "alpha"]);
  });

  test("a directory that is not a git repo is refused with add's reason and stays off the allowlist", async () => {
    const path = join(dir, "perseu-stack");
    mkdirSync(path);
    const res = await register({ name: "perseu-stack", path });
    expect(res.status).toBe(422);
    expect(res.json.error).toContain("not a git repository");
    expect(allowlisted).toEqual([]);
  });

  test("a missing path is refused and stays off the allowlist", async () => {
    const path = join(dir, "nowhere");
    const res = await register({ name: "nowhere", path });
    expect(res.status).toBe(422);
    expect(res.json.error).toContain(path);
    expect(allowlisted).toEqual([]);
  });

  test("a repo whose directory name differs from the project name is refused, since nebula names it after the directory", async () => {
    const res = await register({ name: "beta", path: repo("beta-checkout") });
    expect(res.status).toBe(422);
    expect(res.json.error).toContain("beta-checkout");
    expect(allowlisted).toEqual([]);
  });
});
