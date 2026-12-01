import { afterAll, beforeEach, describe, expect, spyOn, test } from "bun:test";
import { generateKeyPairSync } from "node:crypto";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import webpush from "web-push";
import { openDb, Store } from "./db";
import { createApp } from "./index";
import type { Storage } from "./r2";

const storage: Storage = { remote: false, put: async () => {}, get: async () => null };
const dir = mkdtempSync(join(tmpdir(), "nh-push-"));
const { privateKey, publicKey } = generateKeyPairSync("ec", { namedCurve: "prime256v1" });
const legacyPublicKey = publicKey.export({ type: "spki", format: "der" }).subarray(-65).toString("base64url");
const keyFile = join(dir, "private_key.pem");
const legacyStore = join(dir, "web-push.json");
writeFileSync(keyFile, privateKey.export({ type: "pkcs8", format: "pem" }));
const env = { NEBULA_WEB_VAPID_PRIVATE_KEY: process.env.NEBULA_WEB_VAPID_PRIVATE_KEY, NEBULA_WEB_PUSH_STORE: process.env.NEBULA_WEB_PUSH_STORE };
process.env.NEBULA_WEB_VAPID_PRIVATE_KEY = keyFile;
process.env.NEBULA_WEB_PUSH_STORE = legacyStore;
afterAll(() => {
  for (const [k, v] of Object.entries(env)) v === undefined ? delete process.env[k] : (process.env[k] = v);
  rmSync(dir, { recursive: true, force: true });
});

const legacyDevice = { endpoint: "https://web.push.apple.com/legacy-device", keys: { p256dh: "p".repeat(87), auth: "a".repeat(22) } };
const sent = spyOn(webpush, "sendNotification");
let app: ReturnType<typeof createApp>;

beforeEach(() => {
  writeFileSync(legacyStore, JSON.stringify([legacyDevice]));
  sent.mockReset();
  sent.mockResolvedValue({ statusCode: 201, body: "", headers: {} });
  app = createApp(new Store(openDb(":memory:")), storage);
});

describe("one VAPID key pair and one subscription for both push streams", () => {
  test("v2 serves the public key of the legacy VAPID key file", async () => {
    const res = await app.request("/api/v1/push/vapid");
    expect(((await res.json()) as { publicKey: string }).publicKey).toBe(legacyPublicKey);
  });

  test("a device subscribed through the legacy gateway receives v2 notifications, signed with the legacy key", async () => {
    await app.request("/api/v1/notifications", { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify({ title: "t", body: "b" }) });
    await Bun.sleep(0);
    expect(sent.mock.calls.map(([sub, , opts]) => [sub.endpoint, opts?.vapidDetails?.publicKey])).toEqual([[legacyDevice.endpoint, legacyPublicKey]]);
  });

  test("a device subscribed through v2 joins the legacy store, so agent-finished pushes reach it", async () => {
    const device = { endpoint: "https://web.push.apple.com/v2-device", keys: { p256dh: "q".repeat(87), auth: "b".repeat(22) } };
    await app.request("/api/v1/push/subscribe", { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify(device) });
    expect(JSON.parse(readFileSync(legacyStore, "utf8"))).toEqual([legacyDevice, device]);
  });
});
