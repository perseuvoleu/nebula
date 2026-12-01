import { afterAll, beforeAll, expect, test } from "bun:test";
import { chmodSync, mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

const NH = join(import.meta.dir, "nh.ts");
const root = mkdtempSync(join(tmpdir(), "nh-ssh-"));
const fakeBin = join(root, "bin");
const remoteHome = join(root, "remote-home");
const localHome = join(root, "local-home");
const work = join(root, "work");
const png = new Uint8Array([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0, 255, 1, 254]);

type Seen = { path: string; fields: Record<string, string>; files: Record<string, Uint8Array>; json?: any };
const seen: Seen[] = [];
let server: ReturnType<typeof Bun.serve>;

beforeAll(() => {
  for (const d of [fakeBin, join(remoteHome, ".local/bin"), localHome, join(work, "site")]) mkdirSync(d, { recursive: true });
  writeFileSync(join(fakeBin, "ssh"), '#!/bin/sh\nfor a; do last="$a"; done\ncd "$HOME_REMOTE" && HOME="$HOME_REMOTE" exec sh -c "$last"\n');
  writeFileSync(join(remoteHome, ".local/bin/nh"), `#!/bin/sh\nexec bun ${NH} "$@"\n`);
  chmodSync(join(fakeBin, "ssh"), 0o755);
  chmodSync(join(remoteHome, ".local/bin/nh"), 0o755);
  writeFileSync(join(work, "site/index.html"), "<h1>hi</h1><img src=img.png>");
  writeFileSync(join(work, "site/img.png"), png);
  writeFileSync(join(work, "notes.md"), "# local notes\n");
  server = Bun.serve({
    port: 0,
    async fetch(req) {
      const url = new URL(req.url);
      const s: Seen = { path: req.method + " " + url.pathname, fields: {}, files: {} };
      if (req.headers.get("content-type")?.startsWith("multipart/")) {
        const form = await req.formData();
        for (const [k, v] of form.entries()) {
          if (typeof v === "string") { if (k !== "paths[]") s.fields[k] = v; }
          else { const file = v as unknown as File; s.files[file.name] = new Uint8Array(await file.arrayBuffer()); }
        }
      } else if (req.method !== "GET") s.json = await req.json();
      seen.push(s);
      return Response.json({ node: { id: "n1" } });
    },
  });
});

afterAll(() => {
  server.stop(true);
  rmSync(root, { recursive: true, force: true });
});

async function nhOverSsh(...args: string[]) {
  const p = Bun.spawn(["bun", NH, ...args], {
    cwd: work,
    env: {
      PATH: fakeBin + ":" + process.env.PATH, HOME: localHome, HOME_REMOTE: remoteHome,
      NH_SSH_HOST: "fake-remote", NH_API_URL: "http://127.0.0.1:" + server.port,
    },
    stdout: "pipe", stderr: "pipe",
  });
  const [out, err, code] = await Promise.all([new Response(p.stdout).text(), new Response(p.stderr).text(), p.exited]);
  return { out, err, code };
}

test("artifact publish over ssh uploads a local directory byte for byte", async () => {
  seen.length = 0;
  const r = await nhOverSsh("artifact", "publish", "site", "--kind", "recap", "--title", "T", "--card", "c1");
  expect(r.err).toBe("");
  expect(r.code).toBe(0);
  const up = seen.find((s) => s.path === "POST /api/v1/artifacts/upload")!;
  expect(up.fields).toMatchObject({ card_id: "c1", kind: "recap", title: "T", entry: "index.html" });
  expect(Object.keys(up.files).sort()).toEqual(["img.png", "index.html"]);
  expect(up.files["img.png"]).toEqual(png);
});

test("a file flag over ssh reads the local file", async () => {
  seen.length = 0;
  const r = await nhOverSsh("node", "add", "--kind", "note", "--title", "N", "--card", "c1", "--body-file", "notes.md");
  expect(r.code).toBe(0);
  expect(seen[0]!.json.body_md).toBe("# local notes\n");
});
