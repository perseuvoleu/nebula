import { beforeEach, expect, test } from "bun:test";
import { appendFileSync, mkdirSync, mkdtempSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { uploadHistory } from "./history";
import type { Storage } from "./r2";

let root: string;
let manifest: string;
let puts: Map<string, string>;
const storage: Storage = {
  remote: true,
  put: async (key, data) => { puts.set(key, new TextDecoder().decode(Bun.gunzipSync(new Uint8Array(await data.arrayBuffer())))); },
  get: async () => null,
};

beforeEach(() => {
  const dir = mkdtempSync(join(tmpdir(), "history-"));
  root = join(dir, "host-history");
  manifest = join(dir, "uploaded.json");
  puts = new Map();
  mkdirSync(join(root, "findl/claude/projects/p"), { recursive: true });
  writeFileSync(join(root, "findl/claude/projects/p/a.jsonl"), "a1\n");
  writeFileSync(join(root, "findl/nebula.db"), "db");
});

test("uploads every history file once, then only files that changed since", async () => {
  await uploadHistory(storage, root, manifest);
  expect(Object.fromEntries(puts)).toEqual({
    "history/findl/claude/projects/p/a.jsonl.gz": "a1\n",
    "history/findl/nebula.db.gz": "db",
  });

  puts.clear();
  await uploadHistory(storage, root, manifest);
  expect([...puts.keys()]).toEqual([]);

  appendFileSync(join(root, "findl/claude/projects/p/a.jsonl"), "a2\n");
  writeFileSync(join(root, "findl/claude/projects/p/b.jsonl"), "b1\n");
  await uploadHistory(storage, root, manifest);
  expect(Object.fromEntries(puts)).toEqual({
    "history/findl/claude/projects/p/a.jsonl.gz": "a1\na2\n",
    "history/findl/claude/projects/p/b.jsonl.gz": "b1\n",
  });
});

test("skips rsync's in-flight temp files", async () => {
  writeFileSync(join(root, "findl/claude/projects/p/.a.jsonl.Xy12"), "partial");
  await uploadHistory(storage, root, manifest);
  expect([...puts.keys()].some((k) => k.includes(".a.jsonl."))).toBe(false);
});
