import type { Bucket, ListPage } from "./grok-files";

/** An in-memory Bucket for tests. */
export class FakeBucket implements Bucket {
  objects = new Map<string, { data: Uint8Array; type: string }>();

  async list(prefix: string, opts: { cursor?: string; recursive?: boolean; limit?: number } = {}): Promise<ListPage> {
    const keys = [...this.objects.keys()].filter((k) => k.startsWith(prefix)).sort();
    const folders = new Set<string>();
    const files: ListPage["files"] = [];
    for (const key of keys) {
      const rest = key.slice(prefix.length);
      const slash = rest.indexOf("/");
      if (!opts.recursive && slash >= 0) folders.add(prefix + rest.slice(0, slash + 1));
      else files.push({ key, size: this.objects.get(key)!.data.length, modified: "2026-12-12T00:00:00.000Z" });
    }
    return { folders: [...folders], files };
  }
  async stat(key: string) {
    const o = this.objects.get(key);
    return o ? { size: o.data.length, type: o.type } : null;
  }
  async read(key: string, limit?: number) {
    const o = this.objects.get(key);
    return o ? o.data.slice(0, limit ?? o.data.length) : null;
  }
  async write(key: string, data: Uint8Array | string, type: string) {
    this.objects.set(key, { data: typeof data === "string" ? new TextEncoder().encode(data) : data, type });
  }
  async delete(key: string) {
    this.objects.delete(key);
  }
  presign(key: string, ttl: number) {
    return `https://r2.test/${key}?ttl=${ttl}`;
  }
}
