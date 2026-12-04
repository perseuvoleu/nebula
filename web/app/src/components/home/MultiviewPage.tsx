import { useMemo, useState } from "react";
import { ConversationView } from "@/components/ConversationView";
import type { Workspace } from "@/lib/board";
import { useConversation } from "@/lib/conversation";
import { codeProject } from "@/lib/lineage";
import { useLineage } from "@/lib/lineage-live";
import { v1 } from "@/lib/v2-api";
import { multiviewTree, type Draft, type MultiviewSession } from "@/lib/multiview";
import type { LineageNode } from "@/lib/lineage";
import type { Selection } from "@/lib/route";
import { DeleteSession, MultiviewCanvas, MultiviewStatus } from "./MultiviewCanvas";
import { MultiviewTerminal } from "./MultiviewTerminal";
import { DraftChat } from "./MultiviewDraft";
import "./multiview.css";

function findSession(roots: Iterable<MultiviewSession>, selection: Selection): MultiviewSession | undefined {
  for (const root of roots) {
    const { node } = root;
    if (node.id === selection.session && node.host === selection.host && node.project === selection.project) return root;
    const match = findSession(root.children, selection);
    if (match) return match;
  }
}

/** Displays fleet lineage alongside the conversation selected in the Multiview URL. */
export function MultiviewPage({ selection, navigate, workspace }: {
  selection: Selection; navigate: (next: Selection) => void; workspace: Workspace;
}) {
  const { items, error } = useLineage({ kind: "fleet" }, false);
  const [deleted, setDeleted] = useState(new Set<string>());
  const projects = useMemo(() => multiviewTree(items ?? [], deleted), [items, deleted]);
  const selected = selection.session ? findSession(Array.from(projects.values()).flat(), selection) : undefined;
  const project = selected ? codeProject(selected.node, workspace) : null;
  const { state, controller } = useConversation(project, selected?.node.id ?? null);
  const [width, setWidth] = useState(340);
  const resize = (width: number) => setWidth(Math.min(720, Math.max(300, width)));
  const [draft, setDraft] = useState<Draft | null>(null);
  const close = () => navigate({ view: "multiview", project: null, session: null, all: false });
  const open = ({ node }: MultiviewSession) => {
    setDraft(current => current?.sessionId ? current : null);
    navigate({ view: "multiview", project: node.project, session: node.id, host: node.host, all: false });
  };
  const startDraft = (project: string, parent: LineageNode | null) => {
    if (draft?.sessionId) return;
    const first = projects.get(project)?.[0]?.node;
    setDraft({ id: "draft:" + Date.now(), project, parent, host: parent?.host ?? first?.host ?? "local", kind: parent?.kind ?? first?.kind ?? "claude" });
    if (selection.session) close();
  };
  const remove = async ({ node }: MultiviewSession) => {
    await v1("DELETE", `agents/${encodeURIComponent(node.id)}`, { host: node.host, project: node.project });
    setDeleted(previous => new Set(previous).add(node.key));
    if (node.key === selected?.node.key) close();
  };
  const message = error ?? (!items ? "Loading sessions…" : !projects.size ? "No active sessions." : null);
  return <section className="mv" aria-label="Multiview">
    <MultiviewCanvas projects={projects} selected={draft ? undefined : selected?.node.key} onOpen={open} onDelete={remove} message={message}
      draft={draft} onDraft={startDraft} onOpenDraft={() => { if (selection.session) close(); }}
      onDraftLanded={session => { setDraft(null); open(session); }} />
    {(selection.session || draft) && <>
      <div role="separator" aria-label="Conversation width" aria-orientation="vertical" aria-valuenow={width}
        aria-valuemin={300} aria-valuemax={720} tabIndex={0} className="mv-divider"
        onKeyDown={e => {
          if (e.key !== "ArrowLeft" && e.key !== "ArrowRight") return;
          e.preventDefault();
          resize(width + (e.key === "ArrowLeft" ? 20 : -20));
        }}
        onPointerDown={e => { e.preventDefault(); e.currentTarget.setPointerCapture(e.pointerId); }}
        onPointerMove={e => {
          if (e.currentTarget.hasPointerCapture(e.pointerId)) {
            const right = e.currentTarget.parentElement?.getBoundingClientRect().right;
            if (right !== undefined) resize(right - e.clientX);
          }
        }} />
      <aside className="mv-chat" style={{ width }} aria-label="Session conversation">
        {draft && !selection.session ? <DraftChat key={draft.id} draft={draft} onDiscard={() => setDraft(null)}
          onKind={kind => setDraft({ ...draft, kind })} onStarted={sessionId => setDraft({ ...draft, sessionId })} /> : <>
        <header className="mv-header">
          <span className="mv-crumb" title={selected?.breadcrumb.join(" ▸ ")}>
            {selected ? selected.breadcrumb.slice(0, -1).join(" ▸ ") : selection.project} ▸ <b>{selected?.node.label ?? selection.session}</b>
          </span>
          {selected && <MultiviewStatus node={selected.node} />}
          {selected && <DeleteSession key={selected.node.key} className="mv-delete" text label={selected.node.label} onDelete={() => remove(selected)} />}
          <button className="mv-close" onClick={close} aria-label="Close conversation">×</button>
        </header>
        {selected && <p className="mv-sub">{[selected.worktree, selected.node.kind, selected.node.host].filter(Boolean).join(" · ")}</p>}
        {controller && state ? <ConversationView key={selected?.node.key} project={controller.project}
          row={null} state={state} controller={controller} chrome={null} /> :
          selected && !project ? <MultiviewTerminal key={selected.node.key} node={selected.node} /> :
          <p className="mv-message" role="status">{!items ? error ?? "Loading sessions…" : !selected ? "Session is no longer in the fleet." : "Loading conversation…"}</p>}
        </>}
      </aside>
    </>}
  </section>;
}
