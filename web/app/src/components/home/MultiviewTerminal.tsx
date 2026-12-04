import { useEffect, useMemo, useRef, useState } from "react";
import { Markdown } from "@/components/Markdown";
import { attemptId } from "@/lib/api";
import { echoWatch } from "@/lib/echo";
import { livePreview } from "@/lib/live-preview";
import { ago, BURST_MS, chatPhase, keepSent, mergeTurns, pollDelay, screenTurns, ScreenCache, sessionStatus, type ChatPhase, type ChatTurn } from "@/lib/multiview";
import type { LineageNode } from "@/lib/lineage";
import { describeV2Error, v1, V2Error } from "@/lib/v2-api";
import { readEventStream, RETRY_MS } from "@/lib/v2-sse";

const screens = new ScreenCache(30);
const PREFETCH_DELAY_MS = 120;
const PREFETCH_FRESH_MS = 5000;

type Pending = { id: string; text: string; state: "sending" | "accepted" | "failed"; acceptedAt?: number };

const chatPath = (node: LineageNode) => `agents/${encodeURIComponent(node.id)}`;
const scopeOf = (node: LineageNode) => ({ host: node.host, project: node.project });

const LINES = 300;

/** Caches a screen with the transcript it extends, so turns that scroll off or vanish in a redraw stay. */
function record(node: LineageNode, screen: string): ChatTurn[] {
  const turns = mergeTurns(screens.get(node.key)?.turns ?? [], screenTurns(screen, node.kind));
  screens.set(node.key, screen, turns);
  return turns;
}

async function readScreen(node: LineageNode, signal?: AbortSignal): Promise<string> {
  const r = await v1<{ output: string }>("GET", `${chatPath(node)}/read`, { ...scopeOf(node), lines: LINES, exact: 1 }, undefined, signal);
  const screen = r.output.replace(/\s+$/, "");
  record(node, screen);
  return screen;
}

/** Warms the screen cache shortly after the pointer rests on a card; the returned function cancels it. */
export function prefetchChat(node: LineageNode): () => void {
  const abort = new AbortController();
  const timer = setTimeout(() => {
    const hit = screens.get(node.key);
    if (!hit || Date.now() - hit.at > PREFETCH_FRESH_MS) readScreen(node, abort.signal).catch(() => {});
  }, PREFETCH_DELAY_MS);
  return () => { clearTimeout(timer); abort.abort(); };
}

function phaseLabel(phase: ChatPhase, node: LineageNode, error: string | null, doneAgo: string | null): string {
  switch (phase.kind) {
    case "offline": return `@${node.host} is offline · showing last known state`;
    case "error": return error ?? "Cannot read the session";
    case "reconnecting": return "Reconnecting…";
    case "updating": return "Updating…";
    case "starting": return `Starting session on @${node.host}…`;
    case "thinking": return "Thinking…";
    case "running": return "Running · " + phase.activity;
    case "needs": return "Needs your input";
    case "done": return doneAgo ? "Done · " + doneAgo : "Done";
    case "idle": return "Idle";
  }
}

/** Shows readable chat for sessions served by the fleet screen and send endpoints. */
/** `initialPrompt` is the first message of a session spawned here, shown until the screen shows a prompt of its own. */
export function MultiviewTerminal({ node, context, initialPrompt, onSent }: { node: LineageNode; context: string; initialPrompt?: string; onSent?: () => void }) {
  const [screen, setScreen] = useState<string | null>(() => screens.get(node.key)?.screen ?? null);
  const [loaded, setLoaded] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [failures, setFailures] = useState(0);
  const [offline, setOffline] = useState(false);
  const [text, setText] = useState("");
  const [raw, setRaw] = useState(false);
  const [pending, setPending] = useState<Pending[]>([]);
  const [sentAt, setSentAt] = useState(0);
  const [now, setNow] = useState(Date.now);
  const [unseen, setUnseen] = useState(false);
  const [doneAt, setDoneAt] = useState<number | null>(null);
  const [echoed] = useState(echoWatch);
  const [turns, setTurns] = useState<ChatTurn[]>(() => screens.get(node.key)?.turns ?? []);
  const activity = useMemo(() => (screen ? livePreview(screen).activity : null), [screen]);
  useEffect(() => {
    const users = turns.filter(turn => turn.role === "user").map(turn => turn.text).join("\n");
    const firstParagraphs = pending.map(item => ({ ...item, text: item.text.split(/\n\s*\n/)[0]! }));
    const delivered = echoed(firstParagraphs, users);
    if (!delivered.length) return;
    const kept = pending.filter(item => delivered.includes(item.id)).reduce((all, item) => keepSent(all, item.text), turns);
    const cached = screens.get(node.key);
    if (cached) screens.set(node.key, cached.screen, kept);
    if (kept !== turns) setTurns(kept);
    setPending(items => items.filter(item => !delivered.includes(item.id)));
  }, [pending, turns, echoed, node.key]);
  const opening = initialPrompt && !turns.some(turn => turn.role === "user") ? initialPrompt : null;
  const starting = !!initialPrompt && !turns.some(turn => turn.role === "assistant");
  const screenRef = useRef<HTMLDivElement>(null);
  const pinned = useRef(true);
  const burstUntil = useRef(0);
  const poke = useRef<() => void>(() => {});
  const queue = useRef<Promise<void>>(Promise.resolve());
  const status = sessionStatus(node);
  const statusRef = useRef(status);
  statusRef.current = status;
  const path = chatPath(node);

  // The screen streams over SSE while the tab is visible; the adaptive /read poll runs only while the stream is down.
  useEffect(() => {
    const abort = new AbortController();
    let timer: ReturnType<typeof setTimeout> | undefined;
    let retry: ReturnType<typeof setTimeout> | undefined;
    let stream: AbortController | null = null;
    let live = false;
    let attempt = 0;
    let last = screens.get(node.key)?.screen ?? null;
    const apply = (next: string) => {
      if (next !== last) {
        if (last !== null) burstUntil.current = Date.now() + BURST_MS;
        if (last !== null && !pinned.current) setUnseen(true);
        last = next;
        setScreen(next);
        setTurns(screens.get(node.key)?.turns ?? []);
      }
      setLoaded(true); setError(null); setFailures(0); setOffline(false);
    };
    const fail = (message: string, status: number) => {
      setError(message);
      setFailures(n => n + 1);
      setOffline(status === 503);
    };
    const schedule = () => {
      clearTimeout(timer);
      if (live) return;
      const delay = pollDelay({ hidden: document.hidden, now: Date.now(), burstUntil: burstUntil.current, status: statusRef.current });
      if (delay !== null) timer = setTimeout(read, delay);
    };
    const read = async () => {
      clearTimeout(timer);
      if (live) return;
      try {
        const next = await readScreen(node, abort.signal);
        if (abort.signal.aborted || live) return;
        apply(next);
      } catch (e) {
        if (abort.signal.aborted || live) return;
        fail(describeV2Error(e), e instanceof V2Error ? e.status : 0);
      }
      schedule();
    };
    const query = new URLSearchParams({ host: node.host, project: node.project, lines: String(LINES) });
    const connect = async () => {
      clearTimeout(retry);
      if (stream || document.hidden || abort.signal.aborted) return;
      const mine = stream = new AbortController();
      try {
        await readEventStream(`/api/v1/${path}/stream?${query}`, {
          signal: AbortSignal.any([abort.signal, mine.signal]),
          onOpen: () => { live = true; attempt = 0; clearTimeout(timer); },
        }, event => {
          if (event.type === "screen") {
            const next = String((event.data as { output?: unknown }).output ?? "").replace(/\s+$/, "");
            record(node, next);
            apply(next);
          } else if (event.type === "error") {
            const data = event.data as { error?: string; code?: number };
            fail(data.error ?? "Cannot read the session", data.code ?? 502);
          }
        });
      } catch { /* Falls back to polling below. */ }
      if (stream === mine) stream = null;
      live = false;
      if (abort.signal.aborted || mine.signal.aborted || document.hidden) return;
      void read();
      retry = setTimeout(connect, RETRY_MS[Math.min(attempt++, RETRY_MS.length - 1)]);
    };
    const visible = () => {
      if (document.hidden) {
        stream?.abort();
        stream = null;
        live = false;
        clearTimeout(timer);
        clearTimeout(retry);
        return;
      }
      attempt = 0;
      void connect();
    };
    poke.current = () => { if (!live) void read(); };
    document.addEventListener("visibilitychange", visible);
    void connect();
    return () => {
      abort.abort(); clearTimeout(timer); clearTimeout(retry);
      document.removeEventListener("visibilitychange", visible); poke.current = () => {};
    };
  }, [path, node.host, node.project]);

  const ticking = pending.some(item => item.state === "accepted") || sentAt > 0 || status === "done";
  useEffect(() => {
    if (!ticking) return;
    const id = setInterval(() => setNow(Date.now()), 1000);
    return () => clearInterval(id);
  }, [ticking]);

  const phase = chatPhase({ status, activity, sending: pending.some(item => item.state === "sending" || (item.state === "accepted" && now - (item.acceptedAt ?? 0) < BURST_MS)), sentAt, now,
    lastRole: turns.at(-1)?.role, starting, failures, offline, loaded });
  const previous = useRef(phase.kind);
  useEffect(() => {
    if (phase.kind === "done" && (previous.current === "thinking" || previous.current === "running")) setDoneAt(Date.now());
    previous.current = phase.kind;
  }, [phase.kind]);

  useEffect(() => {
    const el = screenRef.current;
    if (el && pinned.current) el.scrollTop = el.scrollHeight;
  }, [turns, pending, raw]);

  const deliver = (id: string, message: string) => {
    queue.current = queue.current.then(async () => {
      try {
        await v1("POST", `${path}/send`, scopeOf(node), { text: message });
        const at = Date.now();
        setPending(items => items.map(item => item.id === id ? { ...item, state: "accepted", acceptedAt: at } : item));
        setSentAt(at);
        burstUntil.current = at + BURST_MS;
        poke.current();
        onSent?.();
      } catch {
        setPending(items => items.map(item => item.id === id ? { ...item, state: "failed" } : item));
      }
    });
  };
  const send = () => {
    const message = text.trim();
    if (!message || offline) return;
    const id = attemptId();
    setText("");
    pinned.current = true;
    setUnseen(false);
    setSentAt(Date.now());
    setPending(items => [...items, { id, text: message, state: "sending" }]);
    deliver(id, message);
  };
  const retry = (item: Pending) => {
    setPending(items => items.map(p => p.id === item.id ? { ...p, state: "sending" } : p));
    setSentAt(Date.now());
    deliver(item.id, item.text);
  };
  const approve = async () => {
    try {
      await v1("POST", `${path}/approve`, scopeOf(node));
      burstUntil.current = Date.now() + BURST_MS;
      poke.current();
      onSent?.();
    } catch (e) {
      setError(describeV2Error(e));
    }
  };
  const jump = () => {
    const el = screenRef.current;
    pinned.current = true;
    setUnseen(false);
    el?.scrollTo({ top: el.scrollHeight, behavior: "smooth" });
  };

  const rendered = useMemo(() => [...(opening ? [{ role: "user" as const, text: opening }] : []), ...turns].map((turn, i) => (
    <article key={`turn-${i}-${turn.role}`} data-role={turn.role} aria-label={turn.role === "user" ? "Your message" : "Agent reply"}>
      {turn.role === "assistant" ? <Markdown text={turn.text} /> : turn.text}
    </article>
  )), [opening, turns]);
  const preview = screen === null && node.chat?.length ? node.chat : null;
  const live = phase.kind === "thinking" || phase.kind === "running" || phase.kind === "starting";
  return <>
    <div className="mv-sub flex items-center justify-between gap-2">
      <span>{context}</span>
      <button type="button" aria-pressed={raw} onClick={() => setRaw(value => !value)}
        className="cursor-pointer rounded px-2 py-1 hover:bg-muted aria-pressed:bg-muted">Raw</button>
    </div>
    <div className="mv-pane">
      <div ref={screenRef} className={raw ? "mv-screen" : "mv-turns"} data-offline={offline} aria-live="polite"
        onScroll={e => {
          const el = e.currentTarget;
          pinned.current = el.scrollHeight - el.scrollTop - el.clientHeight < 24;
          if (pinned.current) setUnseen(false);
        }}>
        {raw ? <pre aria-label="Session screen" className="whitespace-pre-wrap">{screen}</pre> : <>
          {screen === null && !preview && !opening && pending.length === 0 && <div className="mv-skeleton" aria-label="Loading conversation" aria-busy="true">
            <span data-role="user" /><span /><span />
          </div>}
          {preview && <div className="mv-preview" aria-label="Last known messages">{preview.map((line, i) => <p key={i}>{line}</p>)}</div>}
          {screen !== null && turns.length === 0 && pending.length === 0 && !opening && <p className="mv-message">No messages yet — send a prompt below.</p>}
          {rendered}
          {pending.map(item => <div key={item.id} className="mv-pending" data-state={item.state}>
            <article data-role="user" aria-label="Your message">{item.text}</article>
            {item.state === "failed" && <button type="button" className="mv-retry" onClick={() => retry(item)}>Retry</button>}
          </div>)}
        </>}
      </div>
      {unseen && <button type="button" className="mv-new-output" onClick={jump}>↓ New output</button>}
    </div>
    <div className="mv-phase" data-phase={phase.kind} data-live={live} role="status">
      <span className="mv-dot" aria-hidden />
      <span className="mv-phase-text">{phaseLabel(phase, node, error, doneAt ? ago(now - doneAt) : null)}</span>
      {phase.kind === "needs" && <button type="button" onClick={() => void approve()}>Approve</button>}
    </div>
    <form className="mv-composer" data-needs={phase.kind === "needs"} onSubmit={e => { e.preventDefault(); send(); }}>
      <textarea disabled={offline} value={text} rows={2} aria-label="Message"
        placeholder={offline ? `@${node.host} is offline · showing last known state` : `Reply to ${node.label}… (Enter sends)`}
        onChange={e => setText(e.target.value)}
        onKeyDown={e => { if (e.key === "Enter" && !e.shiftKey && !e.nativeEvent.isComposing) { e.preventDefault(); send(); } }} />
      <button type="submit" disabled={offline || !text.trim()}>Send</button>
    </form>
  </>;
}
