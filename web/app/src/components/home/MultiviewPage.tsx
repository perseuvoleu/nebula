import { useEffect, useMemo, useState } from "react";
import { ConversationView } from "@/components/ConversationView";
import type { Workspace } from "@/lib/board";
import { useConversation } from "@/lib/conversation";
import { useLineage } from "@/lib/lineage-live";
import { v1 } from "@/lib/v2-api";
import { chatTransport, findSelected, fleetHosts, landDraft, mergeSpawned, multiviewTree, spawnedSession, type ChatTransport, type Draft, type MultiviewSession,
  type Spawned } from "@/lib/multiview";
import type { LineageNode } from "@/lib/lineage";
import type { Selection } from "@/lib/route";
import { DeleteSession, MultiviewCanvas, MultiviewStatus } from "./MultiviewCanvas";
import { MultiviewTerminal } from "./MultiviewTerminal";
import { DraftChat } from "./MultiviewDraft";
import "./multiview.css";

/** Displays fleet lineage alongside the conversation selected in the Multiview URL. */
export function MultiviewPage({ selection, navigate, workspace }: {
  selection: Selection; navigate: (next: Selection, replace?: boolean) => void; workspace: Workspace;
}) {
  const { items, error, refresh } = useLineage({ kind: "fleet", chat: true }, false);
  const [deleted, setDeleted] = useState(new Set<string>());
  const [spawned, setSpawned] = useState<Spawned[]>([]);
  // Sessions started or answered on this page stay in the tree after their turn finishes, whatever the focus filters hide.
  const [pinned, setPinned] = useState(new Set<string>());
  const pin = (id: string) => setPinned(previous => previous.has(id) ? previous : new Set(previous).add(id));
  const keepIds = useMemo(() => selection.session ? new Set(pinned).add(selection.session) : pinned, [pinned, selection.session]);
  const projects = useMemo(() => multiviewTree(mergeSpawned(items ?? [], spawned), deleted), [items, spawned, deleted]);
  const selected = findSelected(projects, selection);
  // A session found by id under another host or project moved there; the URL follows so a reload opens it too.
  useEffect(() => {
    if (selected && (selected.node.host !== selection.host || selected.node.project !== selection.project))
      navigate({ ...selection, host: selected.node.host, project: selected.node.project }, true);
  }, [selected?.node.key, selection.host, selection.project]);
  const [gatewayLost, setGatewayLost] = useState(new Set<string>());
  const fleet: ChatTransport = { kind: "fleet" };
  const fresh = selected && spawned.find(s => s.node.id === selected.node.id);
  // A session spawned here stays on the fleet chat, which shows the first message before the agent has a transcript.
  const first = selected && !fresh && !gatewayLost.has(selected.node.key) ? chatTransport(selected.node, workspace) : fleet;
  const { state, controller } = useConversation(first.kind === "gateway" ? first.project : null, selected?.node.id ?? null);
  const transport = selected && first.kind === "gateway" ? chatTransport(selected.node, workspace, state) : first;
  // Once the gateway loses a session, the fleet keeps it, so the pane never flips back and forth while the gateway retries.
  useEffect(() => {
    if (selected && first.kind === "gateway" && transport.kind === "fleet") setGatewayLost(lost => new Set(lost).add(selected.node.key));
  }, [selected?.node.key, first.kind, transport.kind]);
  const [width, setWidth] = useState(340);
  const resize = (width: number) => setWidth(Math.min(720, Math.max(300, width)));
  const [draft, setDraft] = useState<Draft | null>(null);
  const close = () => navigate({ view: "multiview", project: null, session: null, all: false });
  const open = ({ node }: MultiviewSession) => {
    setDraft(current => current?.sessionId ? current : null);
    navigate({ view: "multiview", project: node.project, session: node.id, host: node.host, all: false });
  };
  const draftHosts = [...new Set([workspace.host, ...fleetHosts(projects)])].filter(host => host && host !== "local");
  const startDraft = (project: string, parent: LineageNode | null, host?: string) => {
    if (draft?.sessionId) return;
    const lead = projects.get(project)?.[0]?.node;
    setDraft({ id: "draft:" + crypto.randomUUID(), project, parent, host: parent?.host ?? host ?? workspace.host,
      kind: parent?.kind ?? lead?.kind ?? "claude" });
    if (selection.session) close();
  };
  const remove = async ({ node }: MultiviewSession) => {
    await v1("DELETE", `agents/${encodeURIComponent(node.id)}`, { host: node.host, project: node.project, exact: 1 });
    setDeleted(previous => new Set(previous).add(node.key));
    setPinned(previous => { const next = new Set(previous); next.delete(node.id); return next; });
    if (node.key === selected?.node.key) close();
  };
  const context = selected ? [selected.worktree, selected.node.kind, selected.node.host].filter(Boolean).join(" · ") : "";
  const message = error ?? (!items ? "Loading sessions…" : !projects.size ? "No active sessions." : null);
  return <section className="mv" aria-label="Multiview">
    <MultiviewCanvas projects={projects} selected={draft ? undefined : selected?.node.key} keepIds={keepIds} onOpen={open} onDelete={remove} message={message}
      draft={draft} onDraft={startDraft} home={workspace.host} onOpenDraft={() => { if (selection.session) close(); }}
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
        {draft && !selection.session ? <DraftChat key={draft.id} draft={draft} hosts={draftHosts} onDiscard={() => setDraft(null)}
          onChange={change => setDraft(current => current && current.id === draft.id && !current.sessionId ? { ...current, ...change } : current)}
          onStarted={(draftId, session, prompt) => {
            pin(session.id);
            setSpawned(list => [...list.filter(s => s.node.id !== session.id), spawnedSession(draft, session, prompt)]);
            setDraft(current => landDraft(current, draftId, session.id));
            refresh();
          }} /> : <>
        <header className="mv-header">
          <span className="mv-crumb" title={selected?.breadcrumb.join(" ▸ ")}>
            {selected ? selected.breadcrumb.slice(0, -1).join(" ▸ ") : selection.project} ▸ <b>{selected?.node.label ?? selection.session}</b>
          </span>
          {selected && <MultiviewStatus node={selected.node} />}
          {selected && <DeleteSession key={selected.node.key} className="mv-delete" text label={selected.node.label} onDelete={() => remove(selected)} />}
          <button className="mv-close" onClick={close} aria-label="Close conversation">×</button>
        </header>
        {selected && transport.kind === "gateway" && <p className="mv-sub">{context}</p>}
        {selected && transport.kind === "fleet" ? <MultiviewTerminal key={selected.node.key} node={selected.node} context={context} initialPrompt={fresh ? fresh.prompt : undefined}
          onSent={() => { pin(selected.node.id); refresh(); }} /> :
          controller && state ? <ConversationView key={selected?.node.key} project={controller.project}
            row={null} state={state} controller={controller} chrome={null} structuredOnly
            onSent={() => { if (selected) pin(selected.node.id); }} /> :
          <p className="mv-message" role="status">{!items ? error ?? "Loading sessions…" : !selected ? "Session is no longer in the fleet." : "Loading conversation…"}</p>}
        </>}
      </aside>
    </>}
  </section>;
}
