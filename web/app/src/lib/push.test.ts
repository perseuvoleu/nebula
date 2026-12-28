import test from "node:test";
import assert from "node:assert/strict";
import { applicationServerKey, unsubscribePush } from "./push.ts";

test("VAPID application server keys decode from unpadded base64url", () => {
  assert.deepEqual([...applicationServerKey("_-4")], [255, 238]);
});

/** A browser with push support whose service worker registration is `registration`. */
function browser(registration?: unknown) {
  const serviceWorker = { getRegistration: async () => registration, ready: registration ? Promise.resolve(registration) : new Promise(() => {}) };
  Object.defineProperty(globalThis, "navigator", { configurable: true, value: { serviceWorker } });
  Object.assign(globalThis, { window: { isSecureContext: true, PushManager: class {}, Notification: class {} } });
}

test("unsubscribing settles when no service worker was ever registered", { timeout: 1000 }, async () => {
  browser();
  await unsubscribePush();
});

test("unsubscribing ends the browser's subscription even when the gateway cannot be told", async () => {
  const told: string[] = [];
  let ended = false;
  globalThis.fetch = async (url, init) => { told.push(`${String(url)} ${String(init?.body)}`); throw new TypeError("offline"); };
  browser({ pushManager: { getSubscription: async () => ({ endpoint: "https://push.example/1", unsubscribe: async () => { ended = true; } }) } });
  await assert.rejects(unsubscribePush());
  assert.deepEqual(told, ['/api/push/unsubscribe {"endpoint":"https://push.example/1"}']);
  assert.equal(ended, true);
});
