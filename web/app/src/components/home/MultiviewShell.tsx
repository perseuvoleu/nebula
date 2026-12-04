import { useRef, useState } from "react";
import { hostTag, type TermSession } from "@/lib/multiview";
import { DeleteSession } from "./MultiviewCanvas";
import { useXterm } from "./useXterm";

const STATUS = { connecting: "Attaching…", open: "Attached", closed: "Detached" };

/** A live xterm.js attached to a Multiview terminal's tmux session; closing it detaches and leaves the shell running. */
export function MultiviewShell({ term, onClose, onDelete }: { term: TermSession; onClose: () => void; onDelete: () => Promise<void> }) {
  const container = useRef<HTMLDivElement>(null);
  const [nonce, setNonce] = useState(0);
  const status = useXterm(container, { host: term.host, tmux: term.tmux }, nonce, "[detached · the shell keeps running]");
  return <>
    <header className="mv-header">
      <span className="mv-term-icon" aria-hidden>&gt;_</span>
      <span className="mv-crumb" title={term.cwd}>{term.project} ▸ <b>{term.name}</b></span>
      <span className="mv-host" title={term.host}>{hostTag(term.host)}</span>
      <DeleteSession className="mv-delete" text label={term.name} onDelete={onDelete} />
      <button className="mv-close" onClick={onClose} aria-label="Close terminal" title="Close (the shell keeps running)">×</button>
    </header>
    <div className="mv-shell" ref={container} />
    <div className="mv-phase" data-phase={status === "open" ? "done" : status === "closed" ? "error" : "reconnecting"} role="status">
      <span className="mv-dot" aria-hidden />
      <span className="mv-phase-text">{STATUS[status]} · {term.cwd}</span>
      {status === "closed" && <button type="button" onClick={() => setNonce(n => n + 1)}>Reconnect</button>}
    </div>
  </>;
}
