import { S3Client } from "bun";
import { createHmac, randomBytes, timingSafeEqual } from "node:crypto";
import { mkdir } from "node:fs/promises";
import { dirname, join, normalize } from "node:path";
import { homedir } from "node:os";

export interface Storage {
  readonly remote: boolean;
  put(key: string, data: Blob): Promise<void>;
  get(key: string): Promise<Blob | null>;
}

export const mimeFor = (key: string): string => Bun.file(key).type || "application/octet-stream";

class R2Storage implements Storage {
  readonly remote = true;
  constructor(private client: S3Client) {}
  async put(key: string, data: Blob) {
    await this.client.write(key, data, { type: mimeFor(key) });
  }
  async get(key: string) {
    const f = this.client.file(key);
    return (await f.exists()) ? new Blob([await f.arrayBuffer()], { type: mimeFor(key) }) : null;
  }
}

class DiskStorage implements Storage {
  readonly remote = false;
  constructor(private root: string) {}
  async put(key: string, data: Blob) {
    const path = join(this.root, key);
    await mkdir(dirname(path), { recursive: true });
    await Bun.write(path, data);
  }
  async get(key: string) {
    const f = Bun.file(join(this.root, key));
    return (await f.exists()) ? f : null;
  }
}

export function createStorage(env = process.env): Storage {
  const { R2_ENDPOINT, R2_BUCKET, R2_ACCESS_KEY_ID, R2_SECRET_ACCESS_KEY } = env;
  if (R2_ENDPOINT && R2_BUCKET && R2_ACCESS_KEY_ID && R2_SECRET_ACCESS_KEY) {
    return new R2Storage(new S3Client({
      endpoint: R2_ENDPOINT, bucket: R2_BUCKET, accessKeyId: R2_ACCESS_KEY_ID, secretAccessKey: R2_SECRET_ACCESS_KEY, region: "auto",
    }));
  }
  return new DiskStorage(env.NH_ARTIFACTS_DIR ?? join(homedir(), ".local/share/nebula/home-artifacts"));
}

/** A relative artifact path, or null when it would escape the node's prefix. */
export function safeRelPath(p: string): string | null {
  const clean = normalize(p.replace(/\\/g, "/")).replace(/^(\.\/|\/)+/, "");
  if (!clean || clean === "." || clean.split("/").includes("..")) return null;
  return clean;
}

export const newGrantSecret = () => randomBytes(32).toString("hex");

export function mintGrant(secret: string, nodeId: string): string {
  return createHmac("sha256", secret).update(nodeId).digest("base64url").slice(0, 32);
}

export function verifyGrant(secret: string, grant: string, nodeId: string): boolean {
  const want = Buffer.from(mintGrant(secret, nodeId));
  const got = Buffer.from(grant);
  return want.length === got.length && timingSafeEqual(want, got);
}
