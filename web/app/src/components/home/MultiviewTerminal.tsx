import { useEffect, useRef, useState } from "react";
import type { LineageNode } from "@/lib/lineage";
import { describeV2Error, v1 } from "@/lib/v2-api";

const READ_MS = 2500;

/** A session the gateway has no project for, read and answered through the fleet agents API on whichever host runs it. */
export function MultiviewTerminal({ node }: { node: LineageNode }) {
  const [screen, setScreen] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [text, setText] = useState("");
  const [busy, setBusy] = useState(false);
  const [tick, setTick] = useState(0);
  const screenRef = useRef<HTMLPreElement>(null);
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
  }, [screen]);
  const send = async () => {
    const message = text.trim();
    if (!message || busy) return;
    setBusy(true);
    try {
      await v1("POST", `${path}/send`, scope, { text: message });
      setText("");
      pinned.current = true;
      setTick(n => n + 1);
    } catch (e) {
      setError(describeV2Error(e));
    } finally {
      setBusy(false);
    }
  };
  return <>
    <pre ref={screenRef} className="mv-screen" aria-live="polite" aria-label="Session screen"
      onScroll={e => { const el = e.currentTarget; pinned.current = el.scrollHeight - el.scrollTop - el.clientHeight < 24; }}>
      {screen ?? (error ? "" : "Loading screen…")}
    </pre>
    {error && <p className="mv-error" role="alert">{error}</p>}
    <form className="mv-composer" onSubmit={e => { e.preventDefault(); void send(); }}>
      <textarea value={text} rows={2} aria-label="Message" placeholder={`Reply to ${node.label}… (Enter sends)`}
        onChange={e => setText(e.target.value)}
        onKeyDown={e => { if (e.key === "Enter" && !e.shiftKey) { e.preventDefault(); void send(); } }} />
      <button type="submit" disabled={busy || !text.trim()}>{busy ? "…" : "Send"}</button>
    </form>
  </>;
}
