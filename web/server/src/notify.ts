import { createPrivateKey } from "node:crypto";
import { mkdirSync, readFileSync, renameSync, writeFileSync } from "node:fs";
import { homedir } from "node:os";
import { dirname, join } from "node:path";
import webpush from "web-push";
import type { Bot, Notification, NotificationKind, NotifyMode, Run } from "@nebula/shared";
import type { Store } from "./db";

/** Failures always notify; otherwise the automation's mode decides, and "relevant" defers to the bot's own --notify flag. */
export function shouldNotify(mode: NotifyMode, run: Pick<Run, "status" | "notify">): boolean {
  if (run.status === "failed") return true;
  if (mode === "always") return true;
  if (mode === "relevant") return run.notify;
  return false;
}

export interface PushPayload { title: string; body: string; url: string; tag: string }
export type PushSender = (payload: PushPayload) => Promise<void>;

type PushSubscription = ReturnType<Store["pushSubscriptions"]>[number];

/** The legacy gateway's key file wins, so devices it already subscribed keep receiving both streams. */
export function vapidKeys(store: Store): { publicKey: string; privateKey: string } {
  const file = process.env.NEBULA_WEB_VAPID_PRIVATE_KEY;
  if (!file) return JSON.parse(store.setting("vapid_keys", () => JSON.stringify(webpush.generateVAPIDKeys())));
  const jwk = createPrivateKey(readFileSync(file)).export({ format: "jwk" }) as { x: string; y: string; d: string };
  const point = Buffer.concat([Buffer.from([4]), Buffer.from(jwk.x, "base64url"), Buffer.from(jwk.y, "base64url")]);
  return { publicKey: point.toString("base64url"), privateKey: jwk.d };
}

const legacyStorePath = () => process.env.NEBULA_WEB_PUSH_STORE
  ?? (process.env.NEBULA_WEB_VAPID_PRIVATE_KEY ? join(homedir(), ".local/share/nebula/web-push.json") : null);

function legacySubscriptions(path: string): PushSubscription[] {
  try {
    const value = JSON.parse(readFileSync(path, "utf8"));
    return Array.isArray(value) ? value : [];
  } catch {
    return [];
  }
}

/** Mirrors web/server.py PushService.subscribe: newest last, at most 8, atomic replace. */
export function saveSubscription(store: Store, sub: PushSubscription): void {
  store.savePushSubscription(sub);
  const path = legacyStorePath();
  if (!path) return;
  const next = [...legacySubscriptions(path).filter((s) => s?.endpoint !== sub.endpoint), sub].slice(-8);
  mkdirSync(dirname(path), { recursive: true, mode: 0o700 });
  const temporary = join(dirname(path), `.push-${process.pid}-${Date.now()}`);
  writeFileSync(temporary, JSON.stringify(next), { mode: 0o600 });
  renameSync(temporary, path);
}

function allSubscriptions(store: Store): PushSubscription[] {
  const path = legacyStorePath();
  const byEndpoint = new Map(store.pushSubscriptions().map((s) => [s.endpoint, s]));
  for (const s of path ? legacySubscriptions(path) : []) if (typeof s?.endpoint === "string" && !byEndpoint.has(s.endpoint)) byEndpoint.set(s.endpoint, s);
  return [...byEndpoint.values()];
}

export function webPushSender(store: Store): PushSender {
  const keys = vapidKeys(store);
  const subject = process.env.NH_VAPID_SUBJECT ?? process.env.NH_PUBLIC_URL ?? "https://code.possu.dev";
  return async (payload) => {
    await Promise.all(allSubscriptions(store).map(async (sub) => {
      try {
        await webpush.sendNotification(sub, JSON.stringify(payload), {
          TTL: 3600, vapidDetails: { subject, publicKey: keys.publicKey, privateKey: keys.privateKey },
        });
      } catch (err) {
        const status = (err as { statusCode?: number }).statusCode;
        if (status === 404 || status === 410) store.deletePushSubscription(sub.endpoint);
        else console.error("web-push", status ?? err);
      }
    }));
  };
}

export class Notifier {
  constructor(private store: Store, private push: PushSender) {}

  notify(input: { kind: NotificationKind; bot?: Bot | null; run_id?: string | null; title: string; body: string; link?: string | null }): Notification {
    const n = this.store.createNotification({ kind: input.kind, bot_id: input.bot?.id ?? null, run_id: input.run_id ?? null,
      title: input.title, body: input.body, link: input.link ?? (input.bot ? `/bots/${input.bot.id}` : null) });
    this.push({ title: n.title, body: n.body.slice(0, 300), url: n.link ?? "/notifications", tag: `nebula-${n.id}` })
      .catch((err) => console.error("push failed", err));
    return n;
  }
}
