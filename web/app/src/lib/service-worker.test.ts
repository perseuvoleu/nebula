import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { runInNewContext } from "node:vm";

function worker() {
  const handlers: Record<string, (event: any) => void> = {};
  const shown: any[] = [];
  const opened: string[] = [];
  const badges: number[] = [];
  runInNewContext(readFileSync(new URL("../../public/sw.js", import.meta.url), "utf8"), {
    URL,
    Request: class { url: string; constructor(url: string) { this.url = url; } },
    fetch: async () => new Response("shell"),
    caches: { open: async () => ({ put() {}, match: async () => undefined }) },
    self: {
      location: { origin: "https://example.com" },
      addEventListener: (name: string, handler: (event: any) => void) => { handlers[name] = handler; },
      registration: { showNotification: async (...args: any[]) => { shown.push(args); } },
      navigator: { setAppBadge: async (count: number) => { badges.push(count); }, clearAppBadge: async () => { throw new Error("Badging unavailable"); } },
      clients: { matchAll: async () => [], openWindow: async (url: string) => { opened.push(url); } },
    },
  });
  return { handlers, shown, opened, badges };
}

test("notification clicks stay in the app even when badging fails", async () => {
  for (const url of ["//evil.example/x", "https://evil.example/x", "/p/project/s/one"]) {
    const { handlers, opened } = worker();
    let pending: Promise<unknown> | undefined;
    handlers.notificationclick({ notification: { close() {}, data: { url } }, waitUntil: (p: Promise<unknown>) => { pending = p; } });
    await pending;
    assert.deepEqual(opened, [url === "/p/project/s/one" ? url : "/"]);
  }
});

test("a digest replaces the last alert, alerts again and puts the number of waiting agents on the icon", async () => {
  const { handlers, shown, badges } = worker();
  const push = (data: object) => handlers.push({ data: { json: () => data }, waitUntil() {} });
  push({ title: "Nebula", body: "3 te așteaptă", url: "/inbox", tag: "nebula-inbox", badge: 3 });
  push({ title: "Bot", body: "raport", url: "/", tag: "n1" });
  const { tag, renotify, data } = shown[0][1];
  assert.deepEqual([tag, renotify, data.url], ["nebula-inbox", true, "/inbox"]);
  assert.deepEqual(badges, [3, 1]);
});

test("artifact navigations reach the gateway instead of the app shell", () => {
  const { handlers } = worker();
  const answered = (path: string) => {
    let responded = false;
    handlers.fetch({ request: { method: "GET", mode: "navigate", url: "https://example.com" + path }, respondWith: () => { responded = true; } });
    return responded;
  };
  assert.equal(answered("/a/1764003600.mac/01JG0000000000000000000001/index.html"), false);
  assert.equal(answered("/board"), true);
});
