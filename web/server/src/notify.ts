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

export function vapidKeys(store: Store): { publicKey: string; privateKey: string } {
  return JSON.parse(store.setting("vapid_keys", () => JSON.stringify(webpush.generateVAPIDKeys())));
}

export function webPushSender(store: Store): PushSender {
  const keys = vapidKeys(store);
  const subject = process.env.NH_VAPID_SUBJECT ?? process.env.NH_PUBLIC_URL ?? "https://code.possu.dev";
  return async (payload) => {
    await Promise.all(store.pushSubscriptions().map(async (sub) => {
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

const legacyClickPath = /^\/(?![/\\])[^\x00-\x20\x7f\\]{0,511}$/;

function legacyPushSender(upstream: string): PushSender {
  const headers: Record<string, string> = { "content-type": "application/json", authorization: `Bearer ${process.env.NEBULA_WEB_NOTIFY_TOKEN ?? ""}` };
  const origin = process.env.NEBULA_WEB_ORIGIN;
  if (origin && URL.canParse(origin)) headers.host = new URL(origin).host;
  return async (payload) => {
    const res = await fetch(`${upstream}/api/notify`, { method: "POST", headers,
      body: JSON.stringify({ title: payload.title.slice(0, 100), body: payload.body || payload.title.slice(0, 300), tag: payload.tag, url: legacyClickPath.test(payload.url) ? payload.url : "/notifications" }) });
    if (!res.ok) throw new Error(`legacy /api/notify answered ${res.status}`);
  };
}

/** Behind the legacy gateway, it owns the VAPID key and the subscriptions, so v2 pushes through it. */
export function pushSender(store: Store): PushSender {
  const upstream = process.env.NH_LEGACY_UPSTREAM?.replace(/\/$/, "");
  return upstream ? legacyPushSender(upstream) : webPushSender(store);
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
