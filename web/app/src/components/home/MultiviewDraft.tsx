import { useEffect, useState } from "react";
import type { Draft } from "@/lib/multiview";
import { describeV2Error, spawnAgent } from "@/lib/v2-api";

const KINDS = ["claude", "codex", "antigravity"];

/** An empty chat for a session that does not exist yet: the first message spawns it where the header says. */
export function DraftChat({ draft, hosts, onChange, onStarted, onDiscard }: {
  draft: Draft; hosts: string[]; onChange: (change: Pick<Partial<Draft>, "kind" | "host">) => void;
  onStarted: (draftId: string, session: { id: string; name?: unknown; host?: unknown }, prompt: string) => void; onDiscard: () => void;
}) {
  const [text, setText] = useState("");
  const [sent, setSent] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const role = draft.parent ? "worker" : "orchestrator";
  const starting = busy || !!draft.sessionId;
  const send = async () => {
    const prompt = text.trim();
    if (!prompt || starting) return;
    const draftId = draft.id;
    setBusy(true);
    setError(null);
    setSent(prompt);
    setText("");
    try {
      const { session } = await spawnAgent({ project: draft.project, host: draft.host, role, kind: draft.kind, prompt,
        ...(draft.parent ? { parent_session_id: draft.parent.id } : {}) });
      const reply = session as { id?: unknown; name?: unknown; host?: unknown } | null;
      if (typeof reply?.id !== "string") throw new Error("The spawn returned no session id.");
      onStarted(draftId, { ...reply, id: reply.id }, prompt);
    } catch (e) {
      setError(describeV2Error(e));
      setText(prompt);
      setSent(null);
      setBusy(false);
    }
  };
  // The textarea is disabled while the spawn runs, so Esc is heard on the window to dismiss a draft whose reply is late.
  useEffect(() => {
    if (!starting) return;
    const dismiss = (e: KeyboardEvent) => { if (e.key === "Escape") onDiscard(); };
    window.addEventListener("keydown", dismiss);
    return () => window.removeEventListener("keydown", dismiss);
  }, [starting, onDiscard]);
  const hostChoices = [...new Set([draft.host, ...hosts])];
  return <>
    <header className="mv-header">
      <span className="mv-crumb">{[draft.project, draft.parent?.label].filter(Boolean).join(" ▸ ")} ▸ <b>new {role}</b></span>
      {!draft.parent && hostChoices.length > 1 && <select className="mv-draft-host" value={draft.host} disabled={starting} aria-label="Host"
        onChange={e => onChange({ host: e.target.value })}>
        {hostChoices.map(host => <option key={host} value={host}>@{host}</option>)}
      </select>}
      <button className="mv-close" onClick={onDiscard} aria-label="Discard draft">×</button>
    </header>
    {sent ? <div className="mv-turns" aria-live="polite">
      <article data-role="user" aria-label="Your message">{sent}</article>
      <p className="mv-starting" role="status">Connecting &amp; starting session…</p>
    </div> : <>
    <p className="mv-message" role="status">Nothing runs until you send the first message.</p>
    <dl className="mv-draft-where">
      <dt>project</dt><dd>{draft.project}</dd>
      <dt>host</dt><dd>{draft.host}</dd>
      <dt>parent</dt><dd>{draft.parent?.label ?? "none (orchestrator)"}</dd>
      <dt>kind</dt><dd><select value={draft.kind} disabled={starting} aria-label="Kind" onChange={e => onChange({ kind: e.target.value })}>
        {[...new Set([draft.kind, ...KINDS])].map(kind => <option key={kind} value={kind}>{kind}</option>)}
      </select></dd>
    </dl>
    </>}
    {error && <p className="mv-error" role="alert">{error}</p>}
    <form className="mv-composer" onSubmit={e => { e.preventDefault(); void send(); }}>
      <textarea value={text} rows={3} autoFocus aria-label="First message" disabled={starting}
        placeholder={"First message for the new " + role + "… (Enter sends, Esc discards)"}
        onChange={e => setText(e.target.value)}
        onKeyDown={e => {
          if (e.key === "Escape" && !text.trim()) { e.preventDefault(); onDiscard(); }
          if (e.key === "Enter" && !e.shiftKey) { e.preventDefault(); void send(); }
        }} />
      <button type="submit" disabled={starting || !text.trim()}>{starting ? "…" : "Start"}</button>
    </form>
  </>;
}
