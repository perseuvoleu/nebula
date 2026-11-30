import { useCallback, useEffect, useState } from "react";
import { CheckCheckIcon, CheckIcon } from "lucide-react";
import { Button } from "@/components/ui/button";
import { StatusDot } from "@/components/ui/status-dot";
import { when } from "@/components/v2/bits";
import { type AppNotification, listNotifications, readAllNotifications, readNotification } from "@/lib/bots";
import { NOTIFICATION_EVENTS } from "@/lib/notifications";
import type { Dot } from "@/lib/status";
import { cn } from "@/lib/utils";
import { describeV2Error } from "@/lib/v2-api";
import { type V2Event, useV2Events } from "@/lib/v2-sse";
import { PushOptIn } from "./PushOptIn";

const KIND_DOT: Record<AppNotification["kind"], Dot> = { "run.ok": "done", "run.failed": "needs", bot: "running" };

export function NotificationsTab({ onOpenLink }: { onOpenLink: (link: string) => void }) {
  const [items, setItems] = useState<AppNotification[]>([]);
  const [unread, setUnread] = useState(0);
  const [onlyUnread, setOnlyUnread] = useState(false);
  const [loaded, setLoaded] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const refresh = useCallback(() => {
    listNotifications(onlyUnread).then((r) => { setItems(r.items); setUnread(r.unread); setError(null); setLoaded(true); })
      .catch((e) => { setError(describeV2Error(e)); setLoaded(true); });
  }, [onlyUnread]);
  useEffect(() => { refresh(); }, [refresh]);
  useV2Events(useCallback((event: V2Event) => { if (NOTIFICATION_EVENTS.has(event.type)) refresh(); }, [refresh]));

  const markRead = async (n: AppNotification) => {
    if (n.read_at) return;
    setItems((cur) => cur.map((x) => x.id === n.id ? { ...x, read_at: Date.now() } : x));
    setUnread((u) => Math.max(0, u - 1));
    try { await readNotification(n.id); } catch (e) { setError(describeV2Error(e)); refresh(); }
  };
  const readAll = async () => {
    try { await readAllNotifications(); refresh(); } catch (e) { setError(describeV2Error(e)); }
  };
  const open = (n: AppNotification) => {
    void markRead(n);
    if (n.link) onOpenLink(n.link);
  };

  return (
    <div className="flex min-h-0 flex-1 flex-col font-mono text-[11.5px] leading-[1.35]">
      <div className="flex shrink-0 flex-wrap items-center gap-2 border-b bg-bg1 px-2 py-1">
        <span className="text-[10px] font-semibold tracking-[0.06em] text-dim uppercase">Notificări</span>
        <span className="text-[10px] font-semibold text-muted-foreground tabular-nums">{unread} necitite</span>
        <label className="inline-flex items-center gap-1 text-[10.5px] text-dim">
          <input type="checkbox" checked={onlyUnread} onChange={(e) => setOnlyUnread(e.target.checked)} />doar necitite
        </label>
        <Button type="button" size="xs" variant="ghost" onClick={() => void readAll()} disabled={unread === 0}><CheckCheckIcon />Citește tot</Button>
        <span className="flex-1" />
        <PushOptIn />
      </div>
      {error && <p role="alert" className="border-b border-line-err bg-tint-need px-2 py-1 text-[10.5px] text-err">{error}</p>}
      <ul className="min-h-0 flex-1 overflow-y-auto">
        {items.map((n) => (
          <li key={n.id} className={cn("group flex items-start gap-2 border-b border-l-2 px-2 py-1.5", n.read_at ? "border-l-transparent" : "border-l-primary bg-bg1")}>
            <button type="button" onClick={() => open(n)} className="flex min-w-0 flex-1 cursor-pointer items-start gap-2 text-left outline-none focus-visible:ring-2 focus-visible:ring-ring">
              <StatusDot dot={KIND_DOT[n.kind]} label={null} className="mt-1 size-1.5" />
              <span className="flex min-w-0 flex-1 flex-col">
                <span className={cn("truncate text-foreground", !n.read_at && "font-semibold")}>{n.title}</span>
                {n.body && <span className="line-clamp-2 text-muted-foreground">{n.body}</span>}
              </span>
              <span className="shrink-0 text-[10px] text-dim">{when(n.created_at)}</span>
            </button>
            {!n.read_at && (
              <Button type="button" size="icon-xs" variant="ghost" aria-label={`Marchează citită «${n.title}»`} title="Marchează citită" onClick={() => void markRead(n)}>
                <CheckIcon />
              </Button>
            )}
          </li>
        ))}
      </ul>
      {loaded && items.length === 0 && !error && <p className="p-4 text-dim">{onlyUnread ? "Nimic necitit." : "Nicio notificare încă. Rulările boților apar aici."}</p>}
    </div>
  );
}
