import { useCallback, useEffect, useState } from "react";
import { unreadCount } from "@/lib/bots";
import { type V2Event, useV2Events } from "@/lib/v2-sse";

export const NOTIFICATION_EVENTS = new Set(["notification.created", "notification.read"]);

/** Unread notification count, refetched on every notification SSE event; null until the server answers. */
export function useUnreadCount(): number | null {
  const [unread, setUnread] = useState<number | null>(null);
  const refresh = useCallback(() => { unreadCount().then((r) => setUnread(r.unread)).catch(() => undefined); }, []);
  useEffect(() => { refresh(); }, [refresh]);
  useV2Events(useCallback((event: V2Event) => { if (NOTIFICATION_EVENTS.has(event.type)) refresh(); }, [refresh]));
  return unread;
}
