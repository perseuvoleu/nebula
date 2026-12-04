import { useState } from "react";
import type { Draft } from "@/lib/multiview";
import { describeV2Error, spawnAgent } from "@/lib/v2-api";

const KINDS = ["claude", "codex", "antigravity"];

/** An empty chat for a session that does not exist yet: the first message spawns it where the header says. */
export function DraftChat({ draft, onKind, onStarted, onDiscard }: {
  draft: Draft; onKind: (kind: string) => void; onStarted: (sessionId: string) => void; onDiscard: () => void;
}) {
  const [text, setText] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const role = draft.parent ? "worker" : "orchestrator";
  const starting = busy || !!draft.sessionId;
  const send = async () => {
    const prompt = text.trim();
    if (!prompt || starting) return;
    setBusy(true);
    setError(null);
    try {
      const { session } = await spawnAgent({ project: draft.project, host: draft.host, role, kind: draft.kind, prompt,
        ...(draft.parent ? { parent_session_id: draft.parent.id } : {}) });
      const id = (session as { id?: unknown } | null)?.id;
      if (typeof id !== "string") throw new Error("The spawn returned no session id.");
      onStarted(id);
    } catch (e) {
      setError(describeV2Error(e));
      setBusy(false);
    }
  };
  return <>
    <header className="mv-header">
      <span className="mv-crumb">{[draft.project, draft.parent?.label].filter(Boolean).join(" ▸ ")} ▸ <b>new {role}</b></span>
      <button className="mv-close" onClick={onDiscard} disabled={starting} aria-label="Discard draft">×</button>
    </header>
    <p className="mv-message" role="status">{starting ? "Starting the session…" : "Nothing runs until you send the first message."}</p>
    <dl className="mv-draft-where">
      <dt>project</dt><dd>{draft.project}</dd>
      <dt>host</dt><dd>{draft.host}</dd>
      <dt>parent</dt><dd>{draft.parent?.label ?? "none (orchestrator)"}</dd>
      <dt>kind</dt><dd><select value={draft.kind} disabled={starting} aria-label="Kind" onChange={e => onKind(e.target.value)}>
        {[...new Set([draft.kind, ...KINDS])].map(kind => <option key={kind} value={kind}>{kind}</option>)}
      </select></dd>
    </dl>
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
