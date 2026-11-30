import { Database } from "bun:sqlite";
import { existsSync, unlinkSync } from "node:fs";
import { homedir, tmpdir } from "node:os";
import { join } from "node:path";
import { uploadHistory } from "./history";
import { createStorage } from "./r2";

const storage = createStorage();
if (!storage.remote) {
  console.error("R2 is not configured (missing R2_ENDPOINT / R2_BUCKET / R2_ACCESS_KEY_ID / R2_SECRET_ACCESS_KEY)");
  process.exit(1);
}

const dataDir = join(homedir(), ".local/share/nebula");
const day = new Date().toISOString().slice(0, 10);
const targets: [string, string][] = [
  ["home", process.env.NH_DB_PATH ?? join(dataDir, "home.db")],
  ["nebula", join(dataDir, "nebula.db")],
];

for (const [name, src] of targets) {
  if (!existsSync(src)) continue;
  const snap = join(tmpdir(), `nebula-backup-${name}-${process.pid}.db`);
  try {
    if (existsSync(snap)) unlinkSync(snap);
    const db = new Database(src, { readonly: true });
    try {
      db.exec(`VACUUM INTO '${snap.replace(/'/g, "''")}'`);
    } finally {
      db.close();
    }
    const raw = new Uint8Array(await Bun.file(snap).arrayBuffer());
    const gz = Bun.gzipSync(raw);
    const blob = new Blob([gz], { type: "application/gzip" });
    const key = `backups/${name}-${day}.db.gz`;
    await storage.put(key, blob);
    await storage.put(`backups/${name}-latest.db.gz`, blob);
    console.log(`backed up ${name}.db -> r2://${process.env.R2_BUCKET}/${key} (${raw.byteLength}B -> ${gz.byteLength}B gz)`);
  } finally {
    if (existsSync(snap)) unlinkSync(snap);
  }
}

const historyCount = await uploadHistory(storage, join(dataDir, "host-history"), join(dataDir, "host-history.uploaded.json"));
console.log(`history: uploaded ${historyCount} new or changed files -> r2://${process.env.R2_BUCKET}/history/`);
