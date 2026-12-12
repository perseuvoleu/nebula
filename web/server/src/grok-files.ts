import { S3Client } from "bun";
import { lookup } from "node:dns/promises";
import { isIP } from "node:net";

export class FilesError extends Error {}

export type Fetch = (url: URL, init: RequestInit) => Promise<Response>;
export type Resolve = (host: string) => Promise<string[]>;

const resolveAll: Resolve = async (host) => (await lookup(host, { all: true, verbatim: true })).map((a) => a.address);

const v4Blocked = (ip: string) => {
  const [a = 0, b = 0] = ip.split(".").map(Number);
  return a === 0 || a === 10 || a === 127 || (a === 100 && b >= 64 && b <= 127) || (a === 169 && b === 254)
    || (a === 172 && b >= 16 && b <= 31) || (a === 192 && b === 168) || (a === 198 && (b === 18 || b === 19)) || a >= 224;
};

const hextets = (ip: string): number[] => {
  let s = ip.toLowerCase().split("%")[0]!;
  const v4 = s.match(/(\d+\.\d+\.\d+\.\d+)$/);
  if (v4) {
    const [a, b, c, d] = v4[1]!.split(".").map(Number) as [number, number, number, number];
    s = s.slice(0, -v4[1]!.length) + ((a << 8) | b).toString(16) + ":" + ((c << 8) | d).toString(16);
  }
  const [head, tail] = s.split("::") as [string, string | undefined];
  const left = head ? head.split(":") : [];
  const right = tail ? tail.split(":") : [];
  const fill = tail === undefined ? [] : Array(8 - left.length - right.length).fill("0");
  return [...left, ...fill, ...right].map((h) => parseInt(h, 16));
};

const v6Blocked = (ip: string) => {
  const h = hextets(ip);
  const zeroTo = (n: number) => h.slice(0, n).every((x) => x === 0);
  if (zeroTo(6) && (h[6] !== 0 || h[7]! > 1)) return v4Blocked(`${h[6]! >> 8}.${h[6]! & 255}.${h[7]! >> 8}.${h[7]! & 255}`);
  if (zeroTo(5) && h[5] === 0xffff) return v4Blocked(`${h[6]! >> 8}.${h[6]! & 255}.${h[7]! >> 8}.${h[7]! & 255}`);
  const nat64 = h[0] === 0x64 && h[1] === 0xff9b && (h[2] === 1 || h.slice(2, 6).every((x) => x === 0));
  const translated = zeroTo(4) && h[4] === 0xffff && h[5] === 0;
  return zeroTo(7) || nat64 || translated || h[0] === 0x2002 || (h[0]! & 0xfe00) === 0xfc00 || (h[0]! & 0xffc0) === 0xfe80
    || (h[0]! & 0xffc0) === 0xfec0 || (h[0]! & 0xff00) === 0xff00;
};

/** True for loopback, private, link-local, CGNAT, ULA, site-local, benchmark, multicast, reserved and unspecified addresses,
 * and for the IPv6 forms that can carry an IPv4 one (mapped, translated, NAT64, 6to4). */
export const ipBlocked = (ip: string) => (isIP(ip) === 4 ? v4Blocked(ip) : isIP(ip) === 6 ? v6Blocked(ip) : true);

export interface ListPage { folders: string[]; files: { key: string; size: number; modified: string }[]; cursor?: string }

export interface Bucket {
  list(prefix: string, opts?: { cursor?: string; recursive?: boolean; limit?: number }): Promise<ListPage>;
  stat(key: string): Promise<{ size: number; type: string } | null>;
  read(key: string, limit?: number): Promise<Uint8Array | null>;
  write(key: string, data: Uint8Array | string, type: string): Promise<void>;
  delete(key: string): Promise<void>;
  presign(key: string, ttlSeconds: number): string;
}

const MB = 1024 * 1024;
const TEXT_CAP = 200 * 1024;
const IMAGE_CAP = 5 * MB;
const UPLOAD_CAP = 20 * MB;
const MAX_REDIRECTS = 3;
const TRASH = ".trash";
const KEEP = ".keep";

const TYPES: Record<string, string> = {
  png: "image/png", jpg: "image/jpeg", jpeg: "image/jpeg", webp: "image/webp", gif: "image/gif", heic: "image/heic",
  pdf: "application/pdf", txt: "text/plain", md: "text/markdown", csv: "text/csv", json: "application/json", xml: "application/xml",
};
const ALLOWED = new Set(Object.values(TYPES));
const ALIASES: Record<string, string> = { "text/xml": "application/xml", "image/jpg": "image/jpeg" };

const extOf = (key: string) => {
  const name = key.slice(key.lastIndexOf("/") + 1);
  const dot = name.lastIndexOf(".");
  return dot > 0 ? name.slice(dot + 1).toLowerCase() : "";
};
const bareType = (t: string | null | undefined) => {
  const base = (t ?? "").split(";")[0]!.trim().toLowerCase();
  return ALIASES[base] ?? base;
};
const isText = (t: string) => t.startsWith("text/") || /^application\/(json|xml|[\w.+-]+\+(json|xml))$/.test(t);
const typeOf = (key: string, stored?: string) => TYPES[extOf(key)] ?? (bareType(stored) || "application/octet-stream");

/** The one path rule every tool goes through: a bucket key, or "" for the root when allowed. */
export function normalizePath(input: string, opts: { root?: boolean } = {}): string {
  const p = input.replace(/^\/+/, "");
  if (!p) {
    if (opts.root) return "";
    throw new FilesError("path is empty");
  }
  if (/[\x00-\x1f\x7f\\]/.test(p)) throw new FilesError("path holds a control character or a backslash");
  if (p.split("/").some((s) => s === "" || s === "." || s === "..")) throw new FilesError("path holds an empty, '.' or '..' segment (folders take no trailing slash)");
  if (Buffer.byteLength(p) > 900) throw new FilesError("path is longer than 900 bytes");
  return p;
}

export class GrokFiles {
  constructor(private bucket: Bucket, private fetchImpl: Fetch = fetch, private resolve: Resolve = resolveAll) {}

  async list(prefix = "", cursor?: string) {
    const dir = normalizePath(prefix, { root: true });
    const inTrash = dir === TRASH || dir.startsWith(`${TRASH}/`);
    const page = await this.bucket.list(dir ? `${dir}/` : "", { cursor, limit: 200 });
    return {
      prefix: dir,
      folders: page.folders.map((f) => f.replace(/\/$/, "")).filter((f) => inTrash || f !== TRASH),
      files: page.files.filter((f) => inTrash || !(f.key === KEEP || f.key.endsWith(`/${KEEP}`)))
        .map((f) => ({ path: f.key, size: f.size, modified: f.modified })),
      cursor: page.cursor,
    };
  }

  async read(path: string) {
    const key = normalizePath(path);
    const st = await this.mustStat(key);
    const type = typeOf(key, st.type);
    if (isText(type)) {
      const data = (await this.bucket.read(key, TEXT_CAP))!;
      return { kind: "text" as const, text: new TextDecoder().decode(data), truncated: st.size > TEXT_CAP };
    }
    if (type.startsWith("image/") && type !== "image/heic" && st.size <= IMAGE_CAP) {
      return { kind: "image" as const, data: Buffer.from((await this.bucket.read(key))!).toString("base64"), type };
    }
    return { kind: "link" as const, url: this.bucket.presign(key, 3600), type, size: st.size, expires_in: 3600 };
  }

  async write(path: string, text: string, overwrite = false) {
    const key = normalizePath(path);
    await this.refuseExisting(key, overwrite);
    const type = typeOf(key);
    await this.bucket.write(key, text, isText(type) ? type : "text/plain");
    return { path: key, size: Buffer.byteLength(text) };
  }

  async upload(path: string, src: { base64?: string; url?: string; content_type?: string }, overwrite = false) {
    const key = normalizePath(path);
    if (!src.base64 === !src.url) throw new FilesError("pass exactly one of base64 or url");
    const ext = extOf(key);
    if (ext && !TYPES[ext]) throw new FilesError(`.${ext} files are not allowed; allowed: ${Object.keys(TYPES).join(", ")}`);
    await this.refuseExisting(key, overwrite);
    let data: Uint8Array;
    let fetched: string | null = null;
    if (src.base64) {
      if (src.base64.length > Math.ceil(UPLOAD_CAP / 3) * 4 + 4) throw new FilesError("file is over 20 MB");
      data = new Uint8Array(Buffer.from(src.base64, "base64"));
    } else ({ data, type: fetched } = await this.download(src.url!));
    if (data.length > UPLOAD_CAP) throw new FilesError("file is over 20 MB");
    const type = bareType(src.content_type) || TYPES[ext] || bareType(fetched);
    if (!ALLOWED.has(type)) throw new FilesError(`content type ${type || "unknown"} is not allowed`);
    await this.bucket.write(key, data, type);
    return { path: key, size: data.length, type };
  }

  async mkdir(path: string) {
    const key = normalizePath(path);
    await this.bucket.write(`${key}/${KEEP}`, "", "text/plain");
    return { path: key };
  }

  async move(from: string, to: string, overwrite = false) {
    const src = normalizePath(from);
    const dst = normalizePath(to);
    if (dst === src || dst.startsWith(`${src}/`)) throw new FilesError("cannot move a path into itself");
    const file = await this.bucket.stat(src);
    const pairs = file ? [[src, dst]] : (await this.allKeys(`${src}/`)).map((k) => [k, dst + k.slice(src.length)]);
    if (!pairs.length) throw new FilesError(`${src} not found`);
    if (!overwrite) {
      const taken = file ? ((await this.bucket.stat(dst)) ? [dst] : []) : await this.allKeys(`${dst}/`);
      const clash = pairs.find(([, d]) => taken.includes(d!));
      if (clash) throw new FilesError(`${clash[1]} already exists; pass overwrite to replace it`);
    }
    for (const [s, d] of pairs) {
      const st = (await this.bucket.stat(s!))!;
      await this.bucket.write(d!, (await this.bucket.read(s!))!, st.type);
      await this.bucket.delete(s!);
    }
    return { moved: pairs.length };
  }

  async delete(path: string) {
    const key = normalizePath(path);
    const trashed = `${TRASH}/${new Date().toISOString()}/${key}`;
    return { ...(await this.move(key, trashed, true)), trashed };
  }

  async shareLink(path: string, ttlSeconds = 3600) {
    const key = normalizePath(path);
    await this.mustStat(key);
    const ttl = Math.max(1, Math.min(3600, Math.floor(ttlSeconds)));
    return { url: this.bucket.presign(key, ttl), expires_in: ttl };
  }

  private async mustStat(key: string) {
    const st = await this.bucket.stat(key);
    if (!st) throw new FilesError(`${key} not found`);
    return st;
  }

  private async refuseExisting(key: string, overwrite: boolean) {
    if (!overwrite && (await this.bucket.stat(key))) throw new FilesError(`${key} already exists; pass overwrite to replace it`);
  }

  private async refusePrivate(host: string) {
    const addrs = isIP(host) ? [host] : await this.resolve(host).catch(() => []);
    if (!addrs.length) throw new FilesError(`cannot resolve ${host}`);
    if (addrs.some(ipBlocked)) throw new FilesError(`${host} is a private or local address`);
  }

  private async allKeys(prefix: string): Promise<string[]> {
    const keys: string[] = [];
    let cursor: string | undefined;
    do {
      const page = await this.bucket.list(prefix, { cursor, recursive: true, limit: 1000 });
      keys.push(...page.files.map((f) => f.key));
      cursor = page.cursor;
    } while (cursor);
    return keys;
  }

  private async download(url: string): Promise<{ data: Uint8Array; type: string | null }> {
    let current = url;
    for (let hop = 0; hop <= MAX_REDIRECTS; hop++) {
      const u = URL.canParse(current) ? new URL(current) : null;
      if (u?.protocol !== "https:") throw new FilesError("url must be https");
      if (u.port) throw new FilesError("url must use port 443");
      await this.refusePrivate(u.hostname.replace(/^\[|\]$/g, ""));
      const res = await this.fetchImpl(u, { redirect: "manual", signal: AbortSignal.timeout(60_000) });
      const location = res.headers.get("location");
      if (res.status >= 300 && res.status < 400 && location) {
        current = new URL(location, u).href;
        continue;
      }
      if (!res.ok || !res.body) throw new FilesError(`url answered ${res.status}`);
      if (Number(res.headers.get("content-length")) > UPLOAD_CAP) throw new FilesError("file is over 20 MB");
      const chunks: Uint8Array[] = [];
      let size = 0;
      const reader = res.body.getReader();
      for (let r = await reader.read(); !r.done; r = await reader.read()) {
        const chunk = r.value;
        size += chunk.length;
        if (size > UPLOAD_CAP) {
          await reader.cancel();
          throw new FilesError("file is over 20 MB");
        }
        chunks.push(chunk);
      }
      return { data: Buffer.concat(chunks), type: res.headers.get("content-type") };
    }
    throw new FilesError(`more than ${MAX_REDIRECTS} redirects`);
  }
}

class S3Bucket implements Bucket {
  constructor(private client: S3Client) {}
  async list(prefix: string, opts: { cursor?: string; recursive?: boolean; limit?: number } = {}): Promise<ListPage> {
    const res = await this.client.list({ prefix, delimiter: opts.recursive ? undefined : "/", continuationToken: opts.cursor, maxKeys: opts.limit });
    return {
      folders: (res.commonPrefixes ?? []).map((p) => p.prefix),
      files: (res.contents ?? []).map((o) => ({ key: o.key, size: o.size ?? 0, modified: o.lastModified ?? "" })),
      cursor: res.isTruncated ? res.nextContinuationToken : undefined,
    };
  }
  async stat(key: string) {
    if (!(await this.client.exists(key))) return null;
    const st = await this.client.stat(key);
    return { size: st.size, type: st.type };
  }
  async read(key: string, limit?: number) {
    const f = this.client.file(key);
    if (!(await f.exists())) return null;
    return new Uint8Array(await (limit ? f.slice(0, limit) : f).arrayBuffer());
  }
  async write(key: string, data: Uint8Array | string, type: string) {
    await this.client.write(key, data, { type });
  }
  async delete(key: string) {
    await this.client.delete(key);
  }
  presign(key: string, ttlSeconds: number) {
    return this.client.presign(key, { expiresIn: ttlSeconds, method: "GET" });
  }
}

/** Grok's own bucket; GROK_R2_* override the shared R2 credentials. Null when unset or when it names the Nebula Home bucket. */
export function grokBucketFromEnv(env: Record<string, string | undefined> = process.env): Bucket | null {
  const bucket = env.GROK_R2_BUCKET;
  const endpoint = env.GROK_R2_ENDPOINT ?? env.R2_ENDPOINT;
  const accessKeyId = env.GROK_R2_ACCESS_KEY_ID ?? env.R2_ACCESS_KEY_ID;
  const secretAccessKey = env.GROK_R2_SECRET_ACCESS_KEY ?? env.R2_SECRET_ACCESS_KEY;
  if (!bucket || !endpoint || !accessKeyId || !secretAccessKey) return null;
  const origin = (e?: string) => (e && URL.canParse(e) ? new URL(e).origin : e?.replace(/\/+$/, ""));
  if (bucket === env.R2_BUCKET && origin(endpoint) === origin(env.R2_ENDPOINT)) {
    console.error("GROK_R2_BUCKET names the Nebula Home bucket; Grok files tools stay off");
    return null;
  }
  return new S3Bucket(new S3Client({ endpoint, bucket, accessKeyId, secretAccessKey, region: "auto" }));
}
