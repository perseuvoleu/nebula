// Live /api/v1/events. A fetch stream instead of EventSource, so the bearer token travels in a header, never in the URL.
import { useEffect, useRef, useState } from "react";
import { authHeaders } from "@/lib/v2-api";

export type V2EventType = "card.upsert" | "card.deleted" | "node.upsert" | "node.deleted" | "action.created" | "memory.upsert" | "memory.deleted" | "ping";
export interface V2Event { id: string | null; type: V2EventType | string; data: unknown }
export type Connection = "connecting" | "live" | "down";

export const RETRY_MS = [1000, 2000, 5000, 10000];

/** Parses complete SSE frames out of buffer; returns the events and the unparsed rest. */
export function parseFrames(buffer: string): { events: V2Event[]; rest: string } {
  const frames = buffer.replace(/\r\n/g, "\n").split("\n\n");
  const rest = frames.pop() ?? "";
  const events: V2Event[] = [];
  for (const frame of frames) {
    let id: string | null = null, type = "message";
    const data: string[] = [];
    for (const line of frame.split("\n")) {
      if (!line || line.startsWith(":")) continue;
      const at = line.indexOf(":");
      const field = at < 0 ? line : line.slice(0, at);
      const value = at < 0 ? "" : line.slice(at + 1).replace(/^ /, "");
      if (field === "id") id = value;
      else if (field === "event") type = value;
      else if (field === "data") data.push(value);
    }
    if (!data.length && type === "message") continue;
    const raw = data.join("\n");
    let parsed: unknown = raw;
    try { parsed = JSON.parse(raw); } catch { /* Non-JSON data stays a string. */ }
    events.push({ id, type, data: parsed });
  }
  return { events, rest };
}

/** Reads an authenticated SSE stream until it ends or `signal` aborts; throws when it cannot open. */
export async function readEventStream(url: string, opts: { signal: AbortSignal; headers?: Record<string, string>; onOpen?: () => void }, onEvent: (event: V2Event) => void): Promise<void> {
  const response = await fetch(url, {
    headers: { Accept: "text/event-stream", ...authHeaders(), ...opts.headers },
    cache: "no-store", signal: opts.signal,
  });
  if (!response.ok || !response.body) throw new Error(`stream ${response.status}`);
  opts.onOpen?.();
  const reader = response.body.pipeThrough(new TextDecoderStream()).getReader();
  let buffer = "";
  for (;;) {
    const { value, done } = await reader.read();
    if (done) return;
    const parsed = parseFrames(buffer + value);
    buffer = parsed.rest;
    for (const event of parsed.events) onEvent(event);
  }
}

/** Subscribes to live events with automatic reconnect, resuming from the last seen id. */
export function useV2Events(onEvent: (event: V2Event) => void, enabled = true): Connection {
  const handler = useRef(onEvent);
  useEffect(() => { handler.current = onEvent; });
  const [connection, setConnection] = useState<Connection>("connecting");
  useEffect(() => {
    if (!enabled) return;
    const abort = new AbortController();
    let since: string | null = null;
    let attempt = 0;
    let timer: ReturnType<typeof setTimeout> | undefined;
    const connect = async () => {
      setConnection("connecting");
      try {
        await readEventStream(`/api/v1/events${since ? `?since=${encodeURIComponent(since)}` : ""}`, {
          signal: abort.signal, headers: since ? { "Last-Event-ID": since } : {},
          onOpen: () => { setConnection("live"); attempt = 0; },
        }, (event) => {
          if (event.id) since = event.id;
          handler.current(event);
        });
      } catch { /* Reconnect below. */ }
      if (abort.signal.aborted) return;
      setConnection("down");
      timer = setTimeout(connect, RETRY_MS[Math.min(attempt++, RETRY_MS.length - 1)]);
    };
    void connect();
    return () => { abort.abort(); clearTimeout(timer); };
  }, [enabled]);
  return enabled ? connection : "down";
}
