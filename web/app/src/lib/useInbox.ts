import { useCallback, useEffect, useRef, useState } from "react";
import { api, ApiError } from "@/lib/api";
import type { Inbox } from "@/lib/inbox";

const INBOX_POLL_MS = 5000;

/**
 * Polls the decision inbox while the tab is visible. `stale` is true from a failed read until the next one succeeds;
 * `readAt` is when the current list arrived.
 */
export function useInbox(): { inbox: Inbox | null; stale: boolean; readAt: number; refresh: () => void } {
  const [state, setState] = useState<{ inbox: Inbox | null; stale: boolean; readAt: number }>({ inbox: null, stale: false, readAt: 0 });
  const wake = useRef(() => {});
  useEffect(() => {
    let timer: ReturnType<typeof setTimeout> | undefined;
    let abort = new AbortController();
    let ended = false;
    const poll = async () => {
      clearTimeout(timer);
      abort.abort();
      const own = abort = new AbortController();
      if (!document.hidden) {
        try {
          const inbox = await api<Inbox>("inbox", {}, undefined, { signal: own.signal });
          if (!own.signal.aborted) setState({ inbox, stale: false, readAt: Date.now() });
        } catch (failure) {
          if (!own.signal.aborted && !(failure instanceof ApiError && failure.status === 401)) setState((old) => ({ ...old, stale: true }));
        }
      }
      if (!ended && own === abort) timer = setTimeout(poll, INBOX_POLL_MS);
    };
    wake.current = () => void poll();
    const onVisible = () => { if (!document.hidden) void poll(); };
    void poll();
    document.addEventListener("visibilitychange", onVisible);
    return () => { ended = true; abort.abort(); clearTimeout(timer); document.removeEventListener("visibilitychange", onVisible); };
  }, []);
  return { ...state, refresh: useCallback(() => wake.current(), []) };
}
