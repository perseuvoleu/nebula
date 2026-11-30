import { existsSync, readdirSync, renameSync, statSync, writeFileSync } from "node:fs";
import { basename, join } from "node:path";
import type { Storage } from "./r2";

type Manifest = Record<string, [size: number, mtimeMs: number]>;

/** Uploads each file under root that is new or changed (size or mtime) since the last run, gzipped, as history/<relpath>.gz. */
export async function uploadHistory(storage: Storage, root: string, manifestPath: string): Promise<number> {
  if (!existsSync(root)) return 0;
  const done: Manifest = existsSync(manifestPath) ? await Bun.file(manifestPath).json() : {};
  const save = () => {
    writeFileSync(manifestPath + ".tmp", JSON.stringify(done));
    renameSync(manifestPath + ".tmp", manifestPath);
  };
  let uploaded = 0;
  try {
    for (const rel of readdirSync(root, { recursive: true, encoding: "utf8" }).sort()) {
      if (basename(rel).startsWith(".")) continue;
      const path = join(root, rel);
      const st = statSync(path);
      if (!st.isFile()) continue;
      const prev = done[rel];
      if (prev && prev[0] === st.size && prev[1] === st.mtimeMs) continue;
      const gz = Bun.gzipSync(new Uint8Array(await Bun.file(path).arrayBuffer()));
      await storage.put(`history/${rel}.gz`, new Blob([gz], { type: "application/gzip" }));
      done[rel] = [st.size, st.mtimeMs];
      if (++uploaded % 100 === 0) save();
    }
  } finally {
    save();
  }
  return uploaded;
}
