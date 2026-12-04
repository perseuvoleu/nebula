import { useEffect, useMemo, useRef, useState } from "react";
import { Markdown } from "@/components/Markdown";
import { attemptId } from "@/lib/api";
import type { Attempt } from "@/lib/conversation";
import { echoWatch } from "@/lib/echo";
import { screenTurns } from "@/lib/multiview";
import type { LineageNode } from "@/lib/lineage";
import { describeV2Error, v1 } from "@/lib/v2-api";

const READ_MS = 2500;

/** Shows readable chat for sessions served by the fleet screen and send endpoints. */
/** `initialPrompt` is the first message of a session spawned here, shown until the screen shows a prompt of its own. */
export function MultiviewTerminal({ node, context, initialPrompt, onSent }: { node: LineageNode; context: string; initialPrompt?: string; onSent?: () => void }) {
  const [screen, setScreen] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [text, setText] = useState("");
  const [busy, setBusy] = useState(false);
  const [tick, setTick] = useState(0);
  const [raw, setRaw] = useState(false);
  const [pending, setPending] = useState<Pick<Attempt, "id" | "text" | "state">[]>([]);
  const [sendError, setSendError] = useState<string | null>(null);
  const [echoed] = useState(echoWatch);
  const turns = useMemo(() => screenTurns(screen ?? "", node.kind), [screen, node.kind]);
  useEffect(() => {
    const users = turns.filter(turn => turn.role === "user").map(turn => turn.text).join("\n");
    const delivered = echoed(pending, users);
    if (delivered.length) setPending(items => items.filter(item => !delivered.includes(item.id)));
  }, [pending, turns, echoed]);
  const opening = initialPrompt && !turns.some(turn => turn.role === "user") ? initialPrompt : null;
  const starting = !!initialPrompt && !turns.some(turn => turn.role === "assistant");
  const screenRef = useRef<HTMLDivElement>(null);
  const pinned = useRef(true);
  const path = `agents/${encodeURIComponent(node.id)}`;
  const scope = { host: node.host, project: node.project };
  useEffect(() => {
    const abort = new AbortController();
    let timer: ReturnType<typeof setTimeout>;
    const read = async () => {
      try {
        const r = await v1<{ output: string }>("GET", `${path}/read`, { host: node.host, project: node.project, lines: 120 }, undefined, abort.signal);
        if (!abort.signal.aborted) { setScreen(r.output.replace(/\s+$/, "")); setError(null); }
      } catch (e) {
        if (!abort.signal.aborted) setError(describeV2Error(e));
      }
      if (!abort.signal.aborted) timer = setTimeout(read, READ_MS);
    };
    void read();
    return () => { abort.abort(); clearTimeout(timer); };
  }, [path, node.host, node.project, tick]);
  useEffect(() => {
    const el = screenRef.current;
    if (el && pinned.current) el.scrollTop = el.scrollHeight;
  }, [screen, pending, raw]);
  const send = async () => {
    const message = text.trim();
    if (!message || busy) return;
    const id = attemptId();
    setBusy(true);
    setSendError(null);
    setText("");
    pinned.current = true;
    setPending(items => [...items, { id, text: message, state: "sending" }]);
    try {
      await v1("POST", `${path}/send`, scope, { text: message });
      setPending(items => items.map(item => item.id === id ? { ...item, state: "accepted" } : item));
      onSent?.();
      setTick(n => n + 1);
    } catch (e) {
      setPending(items => items.filter(item => item.id !== id));
      setText(message);
      setSendError(describeV2Error(e));
    } finally {
      setBusy(false);
    }
  };
  return <>
    <div className="mv-sub flex items-center justify-between gap-2">
      <span>{context}</span>
      <button type="button" aria-pressed={raw} onClick={() => setRaw(value => !value)}
        className="cursor-pointer rounded px-2 py-1 hover:bg-muted aria-pressed:bg-muted">Raw</button>
    </div>
    <div ref={screenRef} className={raw ? "mv-screen" : "mv-turns"} aria-live="polite"
      onScroll={e => { const el = e.currentTarget; pinned.current = el.scrollHeight - el.scrollTop - el.clientHeight < 24; }}>
      {raw ? <pre aria-label="Session screen" className="whitespace-pre-wrap">{screen}</pre> : <>
        {turns.length === 0 && pending.length === 0 && !opening && !error && <p className="mv-message" role="status">
          {screen === null ? "Loading conversation…" : "No messages yet — send a prompt below."}
        </p>}
        {[...(opening ? [{ role: "user" as const, text: opening }] : []), ...turns, ...pending.map(item => ({ role: "user" as const, text: item.text }))].map((turn, i) => (
          <article key={i} data-role={turn.role} aria-label={turn.role === "user" ? "Your message" : "Agent reply"}>
            {turn.role === "assistant" ? <Markdown text={turn.text} /> : turn.text}
          </article>
        ))}
        {starting && <p className="mv-starting" role="status">Connecting &amp; starting session…</p>}
      </>}
    </div>
    {(sendError || error) && <p className="mv-error" role="alert">{sendError || error}</p>}
    <form className="mv-composer" onSubmit={e => { e.preventDefault(); void send(); }}>
      <textarea readOnly={busy} value={text} rows={2} aria-label="Message" placeholder={`Reply to ${node.label}… (Enter sends)`}
        onChange={e => setText(e.target.value)}
        onKeyDown={e => { if (e.key === "Enter" && !e.shiftKey) { e.preventDefault(); void send(); } }} />
      <button type="submit" disabled={busy || !text.trim()}>{busy ? "…" : "Send"}</button>
    </form>
  </>;
}
