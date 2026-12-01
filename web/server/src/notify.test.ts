import { afterAll, beforeEach, describe, expect, spyOn, test } from "bun:test";
import webpush from "web-push";
import { openDb, Store } from "./db";
import { createApp } from "./index";
import type { Storage } from "./r2";

const storage: Storage = { remote: false, put: async () => {}, get: async () => null };
const legacyKey = "B".repeat(87);
const notifyToken = "notify-test-token";
const device = { endpoint: "https://web.push.apple.com/device", keys: { p256dh: "p".repeat(87), auth: "a".repeat(22) } };

let notifyStatus = 200;
let received: { path: string; authorization: string | null; body: unknown }[] = [];
const legacy = Bun.serve({
  port: 0,
  async fetch(req) {
    const path = new URL(req.url).pathname;
    const body = req.method === "POST" ? await req.json() : null;
    received.push({ path, authorization: req.headers.get("authorization"), body });
    if (path === "/api/push") return Response.json({ available: true, publicKey: legacyKey });
    if (path === "/api/push/subscribe") {
      const endpoint = (body as { subscription?: { endpoint?: string } }).subscription?.endpoint ?? "";
      return endpoint.startsWith("https://web.push.apple.com/") ? Response.json({ ok: true }) : Response.json({ error: "Invalid push subscription" }, { status: 400 });
    }
    if (path === "/api/notify") return Response.json(notifyStatus === 200 ? { sent: 1 } : { error: "Push notifications are not configured" }, { status: notifyStatus });
    return Response.json({ error: "not found" }, { status: 404 });
  },
});

const env = Object.fromEntries(["NH_LEGACY_UPSTREAM", "NEBULA_WEB_NOTIFY_TOKEN", "NEBULA_WEB_VAPID_PRIVATE_KEY"].map((k) => [k, process.env[k]]));
process.env.NH_LEGACY_UPSTREAM = `http://127.0.0.1:${legacy.port}`;
process.env.NEBULA_WEB_NOTIFY_TOKEN = notifyToken;
process.env.NEBULA_WEB_VAPID_PRIVATE_KEY = "/nonexistent/private_key.pem";

const ownSend = spyOn(webpush, "sendNotification").mockResolvedValue({ statusCode: 201, body: "", headers: {} });
const logged = spyOn(console, "error").mockImplementation(() => {});
afterAll(() => {
  ownSend.mockRestore();
  logged.mockRestore();
  legacy.stop(true);
  for (const [k, v] of Object.entries(env)) v === undefined ? delete process.env[k] : (process.env[k] = v);
});

let store: Store;
let app: ReturnType<typeof createApp>;
beforeEach(() => {
  notifyStatus = 200;
  received = [];
  ownSend.mockClear();
  logged.mockClear();
  store = new Store(openDb(":memory:"));
  app = createApp(store, storage);
});

const post = (path: string, body: unknown) => app.request(path, { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify(body) });
const until = async (done: () => boolean) => { for (let i = 0; i < 200 && !done(); i++) await Bun.sleep(5); };
const notifyCalls = () => received.filter((r) => r.path === "/api/notify");

describe("the legacy gateway owns push when v2 runs in front of it", () => {
  test("v2 advertises the legacy gateway's public key", async () => {
    const res = await app.request("/api/v1/push/vapid");
    expect(await res.json()).toEqual({ publicKey: legacyKey });
  });

  test("a v2 subscription is registered with the legacy gateway, whose validation decides, and v2 stores none", async () => {
    expect((await post("/api/v1/push/subscribe", device)).status).toBe(200);
    expect((await post("/api/v1/push/subscribe", { ...device, endpoint: "https://wns.example.com/device" })).status).toBe(400);
    expect(received.filter((r) => r.path === "/api/push/subscribe").map((r) => r.body)).toEqual([
      { subscription: device },
      { subscription: { ...device, endpoint: "https://wns.example.com/device" } },
    ]);
    expect(store.pushSubscriptions()).toEqual([]);
  });

  test("a v2 notification is pushed by the legacy gateway with the notify token and opens its link", async () => {
    const res = await post("/api/v1/notifications", { title: "Raport gata", body: "3 rânduri noi", link: "/bots/raport" });
    const { notification } = (await res.json()) as { notification: { id: string } };
    await until(() => notifyCalls().length > 0);
    expect(notifyCalls()).toEqual([{ path: "/api/notify", authorization: `Bearer ${notifyToken}`,
      body: { title: "Raport gata", body: "3 rânduri noi", tag: `nebula-${notification.id}`, url: "/bots/raport" } }]);
    expect(ownSend).not.toHaveBeenCalled();
  });

  test("a notification whose link legacy cannot open is still pushed, opening the notifications page, and keeps its link", async () => {
    const links = ["https://example.com/raport", `/${"r".repeat(512)}`, "/bots/raport x"];
    for (const link of links) expect((await post("/api/v1/notifications", { title: "Raport gata", body: "gata", link })).status).toBe(201);
    await until(() => notifyCalls().length === links.length);
    expect(notifyCalls().map((r) => (r.body as { url: string }).url)).toEqual(links.map(() => "/notifications"));
    expect(store.listNotifications({ unread: false }).map((n) => n.link).sort()).toEqual([...links].sort());
  });
});

describe("push failures never take v2 down", () => {
  test("with a missing key file and the legacy gateway refusing push, the notification is still stored and the failure logged", async () => {
    notifyStatus = 503;
    expect((await post("/api/v1/notifications", { title: "Eșec", body: "run failed" })).status).toBe(201);
    await until(() => logged.mock.calls.length > 0);
    expect(logged).toHaveBeenCalled();
    const list = (await (await app.request("/api/v1/notifications")).json()) as { items: { title: string }[] };
    expect(list.items.map((n) => n.title)).toEqual(["Eșec"]);
  });

  test("with the legacy gateway unreachable, the notification is still stored and the failure logged", async () => {
    const down = Bun.serve({ port: 0, fetch: () => new Response() });
    const upstream = process.env.NH_LEGACY_UPSTREAM;
    process.env.NH_LEGACY_UPSTREAM = `http://127.0.0.1:${down.port}`;
    down.stop(true);
    try {
      const offline = createApp(store, storage);
      expect((await offline.request("/api/v1/notifications", { method: "POST", headers: { "content-type": "application/json" },
        body: JSON.stringify({ title: "Eșec", body: "run failed" }) })).status).toBe(201);
      await until(() => logged.mock.calls.length > 0);
      expect(logged).toHaveBeenCalled();
      expect(store.listNotifications({ unread: false }).map((n) => n.title)).toEqual(["Eșec"]);
    } finally {
      process.env.NH_LEGACY_UPSTREAM = upstream;
    }
  });
});
