import { describe, expect, test } from "bun:test";
import { FilesError, GrokFiles, grokBucketFromEnv, ipBlocked, normalizePath, type Fetch, type Resolve } from "./grok-files";
import { FakeBucket } from "./fake-bucket";

const publicDns: Resolve = async () => ["93.184.216.34"];
const setup = (fetchImpl?: Fetch, resolve: Resolve = publicDns) => {
  const bucket = new FakeBucket();
  return { bucket, files: new GrokFiles(bucket, fetchImpl, resolve) };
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

  test.each([
    "https://127.0.0.1/x.pdf", "https://10.1.2.3/x.pdf", "https://172.16.0.1/x.pdf", "https://172.31.255.255/x.pdf",
    "https://192.168.1.1/x.pdf", "https://169.254.169.254/x.pdf", "https://100.64.0.1/x.pdf", "https://0.0.0.0/x.pdf",
    "https://2130706433/x.pdf", "https://[::1]/x.pdf", "https://[::]/x.pdf", "https://[fd00::1]/x.pdf", "https://[fc12::1]/x.pdf",
    "https://[fe80::1]/x.pdf", "https://[::ffff:127.0.0.1]/x.pdf", "https://[::ffff:a00:1]/x.pdf", "https://[::127.0.0.1]/x.pdf",
    "https://[64:ff9b::7f00:1]/x.pdf", "https://[64:ff9b:1::1]/x.pdf", "https://[::ffff:0:7f00:1]/x.pdf", "https://[2002:7f00:1::1]/x.pdf",
    "https://[fec0::1]/x.pdf", "https://[ff02::1]/x.pdf", "https://224.0.0.1/x.pdf", "https://239.255.255.250/x.pdf",
    "https://240.0.0.1/x.pdf", "https://255.255.255.255/x.pdf", "https://198.18.0.1/x.pdf", "https://198.19.255.255/x.pdf",
  ])("upload by url refuses the local or private address %s without fetching it", async (url) => {
    let fetched = 0;
    const { files } = setup(async () => { fetched++; return new Response("x"); });
    await expect(files.upload("x.pdf", { url })).rejects.toThrow(FilesError);
    expect(fetched).toBe(0);
  });

  test("upload by url refuses a host name that resolves to a private address, and a redirect hop to one", async () => {
    let fetched = 0;
    const redirect: Fetch = async () => { fetched++; return new Response(null, { status: 302, headers: { location: "https://internal.example/x.pdf" } }); };
    const dns: Resolve = async (host) => (host === "internal.example" ? ["93.184.216.34", "10.0.0.5"] : ["93.184.216.34"]);
    const { files, bucket } = setup(redirect, dns);
    await expect(files.upload("x.pdf", { url: "https://internal.example/x.pdf" })).rejects.toThrow(FilesError);
    expect(fetched).toBe(0);
    await expect(files.upload("x.pdf", { url: "https://cdn.example/x.pdf" })).rejects.toThrow(FilesError);
    expect(fetched).toBe(1);
    expect(bucket.objects.size).toBe(0);
  });

  test("upload by url refuses a port other than 443 without fetching it", async () => {
    let fetched = 0;
    const { files } = setup(async () => { fetched++; return new Response(null, { status: 302, headers: { location: "https://cdn.example:8443/x.pdf" } }); });
    await expect(files.upload("x.pdf", { url: "https://cdn.example:8443/x.pdf" })).rejects.toThrow(FilesError);
    expect(fetched).toBe(0);
    await expect(files.upload("x.pdf", { url: "https://cdn.example/x.pdf" })).rejects.toThrow(FilesError);
    expect(fetched).toBe(1);
  });

  test("upload by url stores a file from a public host", async () => {
    const { files, bucket } = setup(async () => new Response("%PDF", { headers: { "content-type": "application/pdf" } }));
    await files.upload("ok.pdf", { url: "https://cdn.example/ok.pdf" });
    expect(bucket.objects.get("ok.pdf")).toMatchObject({ type: "application/pdf" });
    expect(ipBlocked("2606:4700::1111")).toBe(false);
    expect(ipBlocked("8.8.8.8")).toBe(false);
    expect(ipBlocked("198.20.0.1")).toBe(false);
    expect(ipBlocked("223.255.255.255")).toBe(false);
  });

  test("share_link presigns an existing file with a capped ttl", async () => {
    const { files } = setup();
    await files.write("a.md", "a");
    expect(await files.shareLink("a.md", 600)).toEqual({ url: "https://r2.test/a.md?ttl=600", expires_in: 600 });
    await expect(files.shareLink("missing.md", 60)).rejects.toThrow(FilesError);
  });
});

describe("grokBucketFromEnv", () => {
  const shared = { R2_BUCKET: "nebula-home", R2_ENDPOINT: "https://acct.r2.cloudflarestorage.com", R2_ACCESS_KEY_ID: "k", R2_SECRET_ACCESS_KEY: "s" };
  test.each(["https://acct.r2.cloudflarestorage.com/", "HTTPS://ACCT.r2.cloudflarestorage.com", "https://acct.r2.cloudflarestorage.com:443"])(
    "stays off when GROK_R2_ENDPOINT %s is the Nebula Home endpoint written differently", (endpoint) => {
      expect(grokBucketFromEnv({ ...shared, GROK_R2_BUCKET: "nebula-home", GROK_R2_ENDPOINT: endpoint })).toBeNull();
    });
  test("opens a different bucket on the same endpoint", () => {
    expect(grokBucketFromEnv({ ...shared, GROK_R2_BUCKET: "grok" })).not.toBeNull();
  });
});
