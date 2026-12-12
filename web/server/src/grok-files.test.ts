import { describe, expect, test } from "bun:test";
import { FilesError, GrokFiles, normalizePath, type Bucket, type Fetch, type ListPage } from "./grok-files";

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

const setup = (fetchImpl?: Fetch) => {
  const bucket = new FakeBucket();
  return { bucket, files: new GrokFiles(bucket, fetchImpl) };
};
const keys = (b: FakeBucket) => [...b.objects.keys()].sort();

describe("normalizePath", () => {
  test("strips a leading slash and keeps nested folders", () => {
    expect(normalizePath("/facturi/2026/12")).toBe("facturi/2026/12");
  });
  test.each(["../etc/passwd", "a/../../b", "a//b", "a/./b", "a\\b", "a/\u0000b", "x/", "", "a".repeat(901)])("rejects %p", (p) => {
    expect(() => normalizePath(p)).toThrow(FilesError);
  });
});

describe("files tools", () => {
  test("mkdir makes a nested folder that list shows one level at a time, without .keep markers", async () => {
    const { files } = setup();
    await files.mkdir("facturi/2026/12");
    expect(await files.list()).toMatchObject({ folders: ["facturi"], files: [] });
    expect(await files.list("facturi")).toMatchObject({ folders: ["facturi/2026"], files: [] });
    expect(await files.list("facturi/2026/12")).toMatchObject({ folders: [], files: [] });
  });

  test("list shows folders and files with size, and hides .trash at the root", async () => {
    const { files } = setup();
    await files.write("notes/a.md", "hello");
    await files.write("top.txt", "x");
    await files.delete("top.txt");
    const root = await files.list();
    expect(root.folders).toEqual(["notes"]);
    expect(root.files).toEqual([]);
    expect((await files.list("notes")).files).toMatchObject([{ path: "notes/a.md", size: 5 }]);
    expect((await files.list(".trash")).folders).toHaveLength(1);
  });

  test("write refuses to overwrite unless asked", async () => {
    const { files, bucket } = setup();
    await files.write("a.md", "one");
    await expect(files.write("a.md", "two")).rejects.toThrow(FilesError);
    await files.write("a.md", "two", true);
    expect(new TextDecoder().decode(bucket.objects.get("a.md")!.data)).toBe("two");
  });

  test("move on a folder moves every key under it", async () => {
    const { files, bucket } = setup();
    await files.write("in/a.md", "a");
    await files.write("in/sub/b.json", "{}");
    await files.mkdir("in/empty");
    expect(await files.move("in", "out/2026")).toEqual({ moved: 3 });
    expect(keys(bucket)).toEqual(["out/2026/a.md", "out/2026/empty/.keep", "out/2026/sub/b.json"]);
  });

  test("move refuses an existing target without overwrite", async () => {
    const { files } = setup();
    await files.write("a.md", "a");
    await files.write("b.md", "b");
    await expect(files.move("a.md", "b.md")).rejects.toThrow(FilesError);
  });

  test("delete moves a file and a folder under .trash/<timestamp>/", async () => {
    const { files, bucket } = setup();
    await files.write("x/one.txt", "1");
    await files.write("two.txt", "2");
    await files.delete("x");
    await files.delete("two.txt");
    const left = keys(bucket);
    expect(left).toHaveLength(2);
    expect(left.every((k) => /^\.trash\/\d{4}-\d\d-\d\dT[^/]+Z\/(x\/one|two)\.txt$/.test(k))).toBe(true);
  });

  test("read returns text, image content, or a link for a pdf", async () => {
    const { files, bucket } = setup();
    await files.write("a.md", "# hi");
    await bucket.write("p.png", new Uint8Array([137, 80, 78, 71]), "image/png");
    await bucket.write("doc.pdf", new Uint8Array([37, 80]), "application/pdf");
    expect(await files.read("a.md")).toEqual({ kind: "text", text: "# hi", truncated: false });
    expect(await files.read("p.png")).toEqual({ kind: "image", data: "iVBORw==", type: "image/png" });
    expect(await files.read("doc.pdf")).toMatchObject({ kind: "link", url: expect.stringContaining("doc.pdf") });
  });

  test("upload stores an allowlisted base64 file", async () => {
    const { files, bucket } = setup();
    await files.upload("scan.png", { base64: "iVBORw==" });
    expect(bucket.objects.get("scan.png")).toMatchObject({ type: "image/png" });
  });

  test("upload rejects a type outside the allowlist", async () => {
    const { files, bucket } = setup();
    await expect(files.upload("page.html", { base64: "PGgxPg==" })).rejects.toThrow(FilesError);
    await expect(files.upload("blob", { base64: "PGgxPg==", content_type: "text/html" })).rejects.toThrow(FilesError);
    expect(bucket.objects.size).toBe(0);
  });

  test("upload rejects a file over 20 MB, by base64 or by url", async () => {
    const big = new Uint8Array(20 * 1024 * 1024 + 1);
    const { files, bucket } = setup(async () => new Response(new Blob([big]).stream(), { headers: { "content-type": "application/pdf" } }));
    await expect(files.upload("big.pdf", { base64: Buffer.from(big).toString("base64") })).rejects.toThrow(FilesError);
    await expect(files.upload("big.pdf", { url: "https://example.com/big.pdf" })).rejects.toThrow(FilesError);
    expect(bucket.objects.size).toBe(0);
  });

  test("upload by url refuses plain http, also after a redirect", async () => {
    const { files } = setup(async () => new Response(null, { status: 302, headers: { location: "http://example.com/x.pdf" } }));
    await expect(files.upload("x.pdf", { url: "http://example.com/x.pdf" })).rejects.toThrow(FilesError);
    await expect(files.upload("x.pdf", { url: "https://example.com/x.pdf" })).rejects.toThrow(FilesError);
  });

  test("share_link presigns an existing file with a capped ttl", async () => {
    const { files } = setup();
    await files.write("a.md", "a");
    expect(await files.shareLink("a.md", 600)).toEqual({ url: "https://r2.test/a.md?ttl=600", expires_in: 600 });
    await expect(files.shareLink("missing.md", 60)).rejects.toThrow(FilesError);
  });
});
