import { useEffect, useLayoutEffect, useRef, useState, type CSSProperties } from "react";
import { flushSync } from "react-dom";
import { Circle, CircleAlert, CircleCheck, LoaderCircle, Plus, Trash2 } from "lucide-react";
import {
  draftHost, fleetHosts, gridShape, hostTag, linkChips, linkLeaves, orchestratorInfo, placeAt, projectStatus, readLayout, resetLayout, rollup, sessionById,
  sessionStatus, termKey, visibleProjects, type Draft, type Layout, type MultiviewSession, type Pos, type TermSession,
} from "@/lib/multiview";
import { describeV2Error } from "@/lib/v2-api";
import type { HomeLink, LineageNode } from "@/lib/lineage";
import { prefetchChat } from "./MultiviewTerminal";

/** Cancels the prefetch of the card the pointer last rested on. */
let hoverCancel: (() => void) | null = null;

const statuses = {
  running: { label: "Running", Icon: LoaderCircle },
  needs: { label: "Needs input", Icon: CircleAlert },
  done: { label: "Done", Icon: CircleCheck },
  idle: { label: "Idle", Icon: Circle },
};

const chipLooks: Record<HomeLink["kind"], { icon: string; one: string; many: string }> = {
  recap: { icon: "📄", one: "recap", many: "recaps" },
  ticket: { icon: "🎫", one: "ticket", many: "tickets" },
  decision: { icon: "◆", one: "decision", many: "decisions" },
  plan: { icon: "▤", one: "plan", many: "plans" },
  artifact: { icon: "↗", one: "artifact", many: "artifacts" },
};

/** Pointer travel below this many pixels is a click, so a card still opens its chat. */
const DRAG_PX = 5;
const TICK_MS = 4000;
const LAYOUT_KEY = "nebula.multiview.layout";

interface TreeControls {
  project: string;
  selected: string | undefined;
  draftOpen: boolean;
  /** The host pills' selection and the gateway's host, which decide where a project label's new orchestrator runs. */
  hosts: ReadonlySet<string>;
  home: string;
  expanded: ReadonlySet<string>;
  needsMe: boolean;
  draft: Draft | null;
  chip: { key: string; kind: HomeLink["kind"] } | null;
  place: (id: string) => Pos | undefined;
  onChip: (key: string, kind: HomeLink["kind"] | null) => void;
  onFold: (key: string) => void;
  onOpen: (session: MultiviewSession) => void;
  onDelete: (session: MultiviewSession) => Promise<void>;
  onDraft: (project: string, parent: LineageNode | null, host?: string) => void;
  onOpenDraft: () => void;
  /** This project's terminals on the hosts the pills show. */
  terminals: TermSession[];
  selectedTerm: string | undefined;
  onTerminal: (project: string, host: string) => Promise<void>;
  onOpenTerm: (term: TermSession) => void;
  onDeleteTerm: (term: TermSession) => Promise<void>;
}

/** One muted line under an orchestrator that cycles through its live info, holding still under the pointer. */
function InfoTicker({ items }: { items: string[] }) {
  const [index, setIndex] = useState(0);
  const [paused, setPaused] = useState(false);
  const rotates = items.length > 1;
  useEffect(() => {
    if (!rotates || paused) return;
    const timer = setInterval(() => setIndex(i => i + 1), TICK_MS);
    return () => clearInterval(timer);
  }, [rotates, paused]);
  if (!items.length) return null;
  const line = items[index % items.length];
  return <p className="mv-ticker" title={items.join("\n")} onMouseEnter={() => setPaused(true)} onMouseLeave={() => setPaused(false)}>
    <span key={line}>{line}</span>
  </p>;
}

/** Deletes on the second click, so a stray click only arms it; it disarms itself after a few seconds. */
export function DeleteSession({ label, onDelete, className, text }: {
  label: string; onDelete: () => Promise<void>; className: string; text?: boolean;
}) {
  const [phase, setPhase] = useState<"idle" | "armed" | "busy" | "failed">("idle");
  const [error, setError] = useState<string>();
  useEffect(() => {
    if (phase !== "armed" && phase !== "failed") return;
    const timer = setTimeout(() => setPhase("idle"), 3000);
    return () => clearTimeout(timer);
  }, [phase]);
  return <button type="button" className={className} data-phase={phase} disabled={phase === "busy"}
    aria-label={(phase === "armed" ? "Confirm delete " : "Delete ") + label} title={phase === "failed" ? error : "Delete session"}
    onClick={async e => {
      e.stopPropagation();
      if (phase !== "armed") return setPhase("armed");
      setPhase("busy");
      try { await onDelete(); setPhase("idle"); } catch (err) { setError(describeV2Error(err)); setPhase("failed"); }
    }}>
    {phase === "armed" ? "Confirm?" : phase === "busy" ? "…" : phase === "failed" ? "Failed" : <><Trash2 size={12} aria-hidden />{text && "Delete"}</>}
  </button>;
}

/** A hand-placed element leaves the flow and sits where it was dropped, relative to its parent element or its cell. */
function placed(pos: Pos | undefined): CSSProperties | undefined {
  return pos && { position: "absolute", left: pos.x, top: pos.y, width: pos.w, zIndex: 1 };
}

function foldLabel(session: MultiviewSession, open: boolean, leaves: number) {
  const arrow = open ? "▾" : "▸";
  if (!session.children.length) return arrow + " " + leaves + " linked";
  const { running, done, total } = rollup(session);
  return arrow + " " + (running ? running + " running · " : "") + done + "/" + total + " ✓";
}

function LinkList({ links, kind }: { links: HomeLink[]; kind: HomeLink["kind"] }) {
  return <div className="mv-popover" role="dialog" aria-label={chipLooks[kind].many}>
    <ul>{links.filter(link => link.kind === kind).map(link => <li key={link.id}>
      <div className="mv-popover-row">
        {link.artifact_url ? <a href={link.artifact_url} target="_blank" rel="noreferrer">{link.title}</a> : <span>{link.title}</span>}
        <span className="mv-link-status" data-done={link.status === "done"}>{link.status}</span>
      </div>
      {link.summary && <p>{link.summary}</p>}
    </li>)}</ul>
  </div>;
}

function LinkLeaf({ link, controls }: { link: HomeLink; controls: TreeControls }) {
  const id = "link:" + link.id;
  const body = <><span aria-hidden="true">{chipLooks[link.kind].icon}</span><span className="mv-name">{link.title}</span>
    <span className="mv-link-status" data-done={link.status === "done"}>{link.status}</span></>;
  return <div className="mv-node mv-leaf" data-drag-id={id} style={placed(controls.place(id))}>
    <div className="mv-card-wrap" data-status={link.status === "done" ? "done" : "idle"} data-link="">
      {link.artifact_url
        ? <a className="mv-card" data-drag-handle="" draggable={false} href={link.artifact_url} target="_blank" rel="noreferrer" title={link.summary || link.title}>{body}</a>
        : <div className="mv-card" data-drag-handle="" title={link.summary || link.title}>{body}</div>}
    </div>
  </div>;
}

function DraftNode({ draft, controls }: { draft: Draft; controls: TreeControls }) {
  return <div className="mv-node" data-drag-id={draft.id} style={placed(controls.place(draft.id))}>
    <div className="mv-card-wrap" data-status="draft">
      <button className="mv-card mv-draft" data-drag-handle="" aria-pressed={controls.draftOpen} onClick={controls.onOpenDraft}>
        <Plus size={13} aria-hidden /><span className="mv-name">{draft.parent ? "new worker" : "new orchestrator"}</span>
        {draft.sessionId && <span className="mv-fraction">starting…</span>}
      </button>
    </div>
  </div>;
}

function TermNode({ term, controls }: { term: TermSession; controls: TreeControls }) {
  const id = "term:" + termKey(term);
  return <div className="mv-node" data-drag-id={id} style={placed(controls.place(id))}>
    <div className="mv-card-wrap" data-status="term">
      <button className="mv-card" data-drag-handle="" aria-pressed={controls.selectedTerm === termKey(term)}
        title={term.name + " · " + term.cwd} onClick={() => controls.onOpenTerm(term)}>
        <span className="mv-term-icon" aria-hidden>&gt;_</span><span className="mv-name">{term.name}</span>
        <span className="mv-host" title={term.host}>{hostTag(term.host)}</span>
      </button>
      <span className="mv-card-tools">
        <DeleteSession className="mv-card-delete" label={term.name} onDelete={() => controls.onDeleteTerm(term)} />
      </span>
    </div>
  </div>;
}

/** Starts a persistent terminal in the project; a failure stays on the button with its reason. */
function NewTerminal({ project, host, onTerminal }: { project: string; host: string; onTerminal: TreeControls["onTerminal"] }) {
  const [phase, setPhase] = useState<"idle" | "busy" | "failed">("idle");
  const [error, setError] = useState<string>();
  return <button type="button" className="mv-new-term" data-phase={phase} disabled={phase === "busy"}
    aria-label={"New terminal in " + project + " on " + host} title={phase === "failed" ? error : "New terminal on @" + hostTag(host)}
    onClick={async () => {
      setPhase("busy");
      try { await onTerminal(project, host); setPhase("idle"); } catch (err) { setError(describeV2Error(err)); setPhase("failed"); }
    }}>&gt;_</button>;
}

function Branch({ session, controls }: { session: MultiviewSession; controls: TreeControls }) {
  const { node, children } = session;
  const root = session.breadcrumb.length === 2;
  const leaves = linkLeaves(node.links);
  const chips = linkChips(node.links);
  const draftHere = controls.draft?.parent?.key === node.key;
  const open = controls.expanded.has(node.key);
  const showKids = children.length > 0 && (open || controls.needsMe || draftHere);
  const showLeaves = open && !controls.needsMe && leaves.length > 0;
  const foldable = children.length > 0 || leaves.length > 0;
  const status = sessionStatus(node);
  const { label, Icon } = statuses[status];
  const chip = controls.chip?.key === node.key ? controls.chip.kind : null;
  return <div className="mv-node" data-drag-id={node.key} style={placed(controls.place(node.key))}>
    <div className="mv-card-wrap" data-status={status}>
      <button className="mv-card" data-root={root} data-drag-handle="" aria-pressed={controls.selected === node.key}
        title={node.label + " · " + label} onClick={() => controls.onOpen(session)}
        onPointerEnter={() => { hoverCancel?.(); hoverCancel = prefetchChat(node); }} onPointerLeave={() => { hoverCancel?.(); hoverCancel = null; }}>
        <Icon size={13} aria-label={label} /><span className="mv-name">{node.label}</span>
        <span className="mv-host" title={node.host}>{hostTag(node.host)}</span>
      </button>
      <span className="mv-card-tools">
        <button type="button" className="mv-card-add" aria-label={"New worker under " + node.label} title="New worker"
          onClick={e => { e.stopPropagation(); controls.onDraft(controls.project, node); }}><Plus size={12} aria-hidden /></button>
        <DeleteSession className="mv-card-delete" label={node.label} onDelete={() => controls.onDelete(session)} />
      </span>
      {foldable && <button className="mv-fold" aria-expanded={showKids || showLeaves}
        aria-label={(open ? "Collapse " : "Expand ") + node.label} onClick={() => controls.onFold(node.key)}>
        {foldLabel(session, showKids || showLeaves, leaves.length)}
      </button>}
      {chips.map(c => <button key={c.kind} className="mv-chip" aria-expanded={chip === c.kind}
        title={c.count + " " + (c.count === 1 ? chipLooks[c.kind].one : chipLooks[c.kind].many)}
        onClick={() => controls.onChip(node.key, chip === c.kind ? null : c.kind)}>
        {chipLooks[c.kind].icon}{c.count}{c.kind === "ticket" && c.done ? " (" + c.done + " done)" : ""}
      </button>)}
      {chip && <LinkList links={node.links ?? []} kind={chip} />}
    </div>
    {root && <InfoTicker items={orchestratorInfo(session)} />}
    {(showKids || showLeaves || draftHere) && <div className="mv-kids">
      {showKids && children.map(child => <Branch key={child.node.key} session={child} controls={controls} />)}
      {draftHere && <DraftNode draft={controls.draft!} controls={controls} />}
      {showLeaves && leaves.map(link => <LinkLeaf key={link.id} link={link} controls={controls} />)}
    </div>}
  </div>;
}

type Edge = { path: string; status: string | undefined; link: boolean };

/** File-tree connectors: one rail down from each parent, and a short arm into every child, ├── and └── alike. */
function measureEdges(content: HTMLElement): Edge[] {
  const base = content.getBoundingClientRect();
  const box = (el: Element) => {
    const rect = el.getBoundingClientRect();
    return { left: rect.left - base.left, top: rect.top - base.top, bottom: rect.bottom - base.top, height: rect.height };
  };
  const edges: Edge[] = [];
  for (const kids of Array.from(content.querySelectorAll<HTMLElement>(".mv-node > .mv-kids, .mv-project > .mv-roots"))) {
    const head = kids.previousElementSibling;
    if (!head) continue;
    const parent = box(head.matches(".mv-card-wrap") ? head.querySelector(".mv-card") ?? head : head);
    const x = parent.left + 9;
    for (const card of Array.from(kids.querySelectorAll<HTMLElement>(":scope > .mv-node > .mv-card-wrap"))) {
      const b = box(card.querySelector(".mv-card") ?? card), y = b.top + b.height / 2;
      const path = y > parent.bottom + 5 && b.left > x + 5
        ? "M" + x + "," + parent.bottom + " L" + x + "," + (y - 5) + " Q" + x + "," + y + " " + (x + 5) + "," + y + " L" + b.left + "," + y
        : "M" + x + "," + parent.bottom + " C" + x + "," + (parent.bottom + 40) + " " + (b.left - 40) + "," + y + " " + b.left + "," + y;
      edges.push({ path, status: card.dataset.status, link: card.dataset.link !== undefined });
    }
  }
  // Rails overlap, so active and waiting paths paint over quiet siblings.
  const priority = (status: string | undefined) => status === "needs" ? 2 : status === "running" ? 1 : 0;
  return edges.sort((a, b) => priority(a.status) - priority(b.status));
}

/** A pill selection remembered across visits; an empty set means everything. */
function useStoredSet(storageKey: string) {
  const [selected, setSelected] = useState(() => {
    try {
      const saved: unknown = JSON.parse(localStorage.getItem(storageKey) ?? "[]");
      if (Array.isArray(saved) && saved.every(name => typeof name === "string")) return new Set(saved);
    } catch { /* Storage may be unavailable. */ }
    return new Set<string>();
  });
  function toggle(name: string | null) {
    const next = new Set(selected);
    if (name === null) next.clear();
    else if (!next.delete(name)) next.add(name);
    setSelected(next);
    try { localStorage.setItem(storageKey, JSON.stringify([...next])); } catch { /* Keep this visit's selection. */ }
  }
  return [selected, toggle] as const;
}

/** Runs a change that reflows the grid inside a view transition, so cells glide to their new places. */
function animated(change: () => void) {
  const doc = document as Document & { startViewTransition?: (update: () => void) => unknown };
  if (!doc.startViewTransition || matchMedia("(prefers-reduced-motion: reduce)").matches) return change();
  doc.startViewTransition(() => flushSync(change));
}

/** One project's tree, centered in its own scrolling cell, with its own connectors. */
function ProjectCell({ name, index, roots, controls, onReset }: {
  name: string; index: number; roots: MultiviewSession[]; controls: TreeControls; onReset?: () => void;
}) {
  const content = useRef<HTMLDivElement>(null);
  const [edges, setEdges] = useState<Edge[]>([]);
  const signature = useRef("");
  const measure = () => {
    const tree = content.current;
    if (!tree) return;
    const next = measureEdges(tree);
    const key = JSON.stringify(next);
    if (key !== signature.current) { signature.current = key; setEdges(next); }
  };
  useLayoutEffect(measure);
  useLayoutEffect(() => {
    const tree = content.current;
    if (!tree) return;
    const observer = new ResizeObserver(measure);
    observer.observe(tree);
    return () => observer.disconnect();
  }, []);
  const projectDraft = controls.draft && !controls.draft.parent && controls.draft.project === name ? controls.draft : null;
  return <div className="mv-cell" style={{ viewTransitionName: "mv-cell-" + index }}>
    <div className="mv-cell-scroll">
      <div className="mv-cell-content" ref={content}>
        <svg className="mv-edges" aria-hidden="true">{edges.map((edge, i) =>
          <path key={i} data-status={edge.status} data-link={edge.link || undefined} d={edge.path} />)}</svg>
        <div className="mv-project" data-drag-id={"@" + name} style={placed(controls.place("@" + name))}>
          <div className="mv-root-row">
            <button className="mv-root" data-drag-handle="" data-status={projectStatus(roots)} title={"New orchestrator in " + name}
              onClick={() => controls.onDraft(name, null, draftHost(roots, controls.hosts, controls.home))}>{name}</button>
            <NewTerminal project={name} host={draftHost(roots, controls.hosts, controls.home)} onTerminal={controls.onTerminal} />
            {onReset && <button className="mv-reset" onClick={onReset} title={"Reset " + name + " layout"} aria-label={"Reset " + name + " layout"}>↺</button>}
          </div>
          <div className="mv-roots">
            {roots.map(session => <Branch key={session.node.key} session={session} controls={controls} />)}
            {projectDraft && <DraftNode draft={projectDraft} controls={controls} />}
            {controls.terminals.map(term => <TermNode key={termKey(term)} term={term} controls={controls} />)}
          </div>
        </div>
      </div>
    </div>
  </div>;
}

type Gesture =
  | { kind: "pan"; pointerId: number; scroller: HTMLElement; x: number; y: number; left: number; top: number }
  | { kind: "move"; pointerId: number; item: HTMLElement; project: string; id: string; x: number; y: number; ox: number; oy: number; left: number; top: number;
      dx: number; dy: number; cx: number; cy: number; w: number | undefined; moved: boolean };

/** Displays the selected projects in a grid of cells, one tree per cell, with focus filters and hand placement. */
export function MultiviewCanvas({ projects, selected, keepIds, onOpen, onDelete, message, draft, onDraft, onOpenDraft, onDraftLanded, home,
  terminals, selectedTerm, onTerminal, onOpenTerm, onDeleteTerm }: {
  projects: Map<string, MultiviewSession[]>; selected: string | undefined; home: string; keepIds: ReadonlySet<string>;
  onOpen: TreeControls["onOpen"]; onDelete: TreeControls["onDelete"]; message: string | null;
  draft: Draft | null; onDraft: TreeControls["onDraft"]; onOpenDraft: () => void; onDraftLanded: (session: MultiviewSession) => void;
  terminals: TermSession[]; selectedTerm: string | undefined; onTerminal: TreeControls["onTerminal"];
  onOpenTerm: TreeControls["onOpenTerm"]; onDeleteTerm: TreeControls["onDeleteTerm"];
}) {
  const [projectFilter, toggleProject] = useStoredSet("nebula.multiview.projects");
  const [hostFilter, toggleHost] = useStoredSet("nebula.multiview.hosts");
  const [view, toggleView] = useStoredSet("nebula.multiview.view");
  const [expanded, toggleExpanded] = useStoredSet("nebula.multiview.expanded");
  const [layout, setLayout] = useState<Layout>(() => { try { return readLayout(localStorage.getItem(LAYOUT_KEY)); } catch { return {}; } });
  const [chip, setChip] = useState<TreeControls["chip"]>(null);
  const gesture = useRef<Gesture | null>(null);
  const swallowClick = useRef(false);
  const [dropped, setDropped] = useState(0);
  const needsMe = view.has("needs-me");
  const showFinished = view.has("finished");

  const saveLayout = setLayout;
  // Storage is written when a drag ends, not on every pointer move.
  useEffect(() => {
    if (gesture.current?.kind === "move") return;
    try { localStorage.setItem(LAYOUT_KEY, JSON.stringify(layout)); } catch { /* Keep this visit's placement. */ }
  }, [layout, dropped]);

  useEffect(() => {
    if (!draft?.sessionId) return;
    const landed = sessionById(projects, draft.sessionId);
    if (!landed) return;
    const pos = layout[draft.project]?.[draft.id];
    if (pos) saveLayout(placeAt(layout, draft.project, landed.node.key, pos));
    onDraftLanded(landed);
  }, [draft, projects]);

  // Taking an element out of the flow can re-center its project, so the drop point is checked against the pointer and corrected.
  useLayoutEffect(() => {
    const g = gesture.current;
    if (g?.kind !== "move" || !g.moved) return;
    const rect = g.item.getBoundingClientRect();
    const fx = g.left + g.dx - rect.left, fy = g.top + g.dy - rect.top;
    const pos = layout[g.project]?.[g.id];
    if (!pos || Math.hypot(fx, fy) <= 0.5) return;
    g.cx += fx; g.cy += fy;
    setLayout(placeAt(layout, g.project, g.id, { ...pos, x: pos.x + fx, y: pos.y + fy }));
  }, [layout]);

  useEffect(() => {
    if (!chip) return;
    const close = (e: Event) => {
      if (e instanceof KeyboardEvent ? e.key === "Escape" : !(e.target instanceof Element && e.target.closest(".mv-popover, .mv-chip"))) setChip(null);
    };
    window.addEventListener("keydown", close);
    window.addEventListener("pointerdown", close);
    return () => { window.removeEventListener("keydown", close); window.removeEventListener("pointerdown", close); };
  }, [chip]);

  /** A cancelled or lost pointer ends its own gesture only, keeping a drag's last position and never swallowing the next click. */
  const abandon = (pointerId: number) => {
    const g = gesture.current;
    if (!g || g.pointerId !== pointerId) return;
    gesture.current = null;
    swallowClick.current = false;
    if (g.kind === "move" && g.moved) setDropped(n => n + 1);
  };

  const visible = visibleProjects(projects, { projects: projectFilter, hosts: hostFilter, needsMe, showFinished, keepIds });
  if (draft && !visible.some(([name]) => name === draft.project) && projects.has(draft.project)) visible.push([draft.project, []]);
  const shownTerms = terminals.filter(term => (!projectFilter.size || projectFilter.has(term.project)) && (!hostFilter.size || hostFilter.has(term.host)));
  for (const term of shownTerms) if (!visible.some(([name]) => name === term.project)) visible.push([term.project, []]);
  const order = [...projects.keys()];
  const { cols, rows } = gridShape(visible.length);
  const notice = message ?? (visible.length ? null : "No sessions match these filters.");
  const controlsFor = (project: string): TreeControls => ({
    project, selected, draftOpen: !!draft, hosts: hostFilter, home, expanded, needsMe, draft, chip,
    place: id => layout[project]?.[id], onChip: (key, kind) => setChip(kind ? { key, kind } : null),
    onFold: key => toggleExpanded(key), onOpen, onDelete, onDraft, onOpenDraft,
    terminals: shownTerms.filter(term => term.project === project), selectedTerm, onTerminal, onOpenTerm, onDeleteTerm,
  });

  return <div className="mv-canvas">
    <div className="mv-pills">
      {[null, ...projects.keys()].map(name => <button key={JSON.stringify(name)} aria-pressed={name === null ? !projectFilter.size : projectFilter.has(name)}
        onClick={() => animated(() => toggleProject(name))}>{name ?? "All"}</button>)}
      <span className="mv-pills-gap" aria-hidden="true" />
      {[null, ...fleetHosts(projects)].map(host => <button key={JSON.stringify(host)} className="mv-host-pill" title={host ?? undefined}
        aria-pressed={host === null ? !hostFilter.size : hostFilter.has(host)} onClick={() => animated(() => toggleHost(host))}>{host === null ? "All hosts" : "@" + hostTag(host)}</button>)}
      <span className="mv-pills-gap" aria-hidden="true" />
      <button className="mv-needs-pill" aria-pressed={needsMe} title="Only sessions waiting for you or running"
        onClick={() => animated(() => toggleView("needs-me"))}>Needs me</button>
      <button aria-pressed={showFinished} onClick={() => animated(() => toggleView("finished"))}>Show finished</button>
      <button disabled={!Object.keys(layout).length} onClick={() => saveLayout(resetLayout(layout))}>Reset layout</button>
    </div>
    {notice && <p className="mv-message" role="status">{notice}</p>}
    <div className="mv-grid" style={{ gridTemplateColumns: "repeat(" + cols + ", minmax(0, 1fr))", gridTemplateRows: "repeat(" + rows + ", minmax(0, 1fr))" }}
      onPointerDown={e => {
        if (e.pointerType !== "mouse" || e.button !== 0 || !(e.target instanceof Element)) return;
        swallowClick.current = false;
        const handle = e.target.closest("[data-drag-handle]");
        const item = handle?.closest<HTMLElement>("[data-drag-id]");
        const cell = e.target.closest(".mv-cell");
        if (item && cell) {
          const project = item.closest<HTMLElement>(".mv-project")?.dataset.dragId?.slice(1);
          if (!project) return;
          e.preventDefault();
          const rect = item.getBoundingClientRect();
          gesture.current = { kind: "move", pointerId: e.pointerId, item, project, id: item.dataset.dragId!, x: e.clientX, y: e.clientY, ox: item.offsetLeft, oy: item.offsetTop,
            left: rect.left, top: rect.top, dx: 0, dy: 0, cx: 0, cy: 0, w: item.matches(".mv-project") ? undefined : item.offsetWidth, moved: false };
          return;
        }
        const scroller = e.target.closest<HTMLElement>(".mv-cell-scroll");
        if (!scroller || e.target.closest("button, a, .mv-popover")) return;
        e.preventDefault();
        gesture.current = { kind: "pan", pointerId: e.pointerId, scroller, x: e.clientX, y: e.clientY, left: scroller.scrollLeft, top: scroller.scrollTop };
        e.currentTarget.setPointerCapture(e.pointerId);
      }}
      onPointerMove={e => {
        const g = gesture.current;
        if (!g || g.pointerId !== e.pointerId) return;
        const dx = e.clientX - g.x, dy = e.clientY - g.y;
        if (g.kind === "pan") {
          if (e.currentTarget.hasPointerCapture(e.pointerId)) g.scroller.scrollTo(g.left - dx, g.top - dy);
          return;
        }
        if (!g.moved && Math.hypot(dx, dy) < DRAG_PX) return;
        if (!g.moved) { g.moved = true; e.currentTarget.setPointerCapture(e.pointerId); }
        g.dx = dx; g.dy = dy;
        setLayout(current => placeAt(current, g.project, g.id, { x: g.ox + g.cx + dx, y: g.oy + g.cy + dy, ...(g.w ? { w: g.w } : {}) }));
      }}
      onPointerUp={e => {
        const g = gesture.current;
        if (!g || g.pointerId !== e.pointerId) return;
        gesture.current = null;
        if (g?.kind !== "move" || !g.moved) return;
        swallowClick.current = true;
        setDropped(n => n + 1);
      }}
      onPointerCancel={e => abandon(e.pointerId)}
      onLostPointerCapture={e => abandon(e.pointerId)}
      onClickCapture={e => { if (swallowClick.current) { swallowClick.current = false; e.preventDefault(); e.stopPropagation(); } }}>
      {visible.map(([name, roots]) => <ProjectCell key={name} name={name} index={order.indexOf(name)} roots={roots} controls={controlsFor(name)}
        onReset={layout[name] ? () => saveLayout(resetLayout(layout, name)) : undefined} />)}
    </div>
  </div>;
}

/** Shows the selected session's status in the conversation header. */
export function MultiviewStatus({ node }: { node: LineageNode }) {
  const status = sessionStatus(node);
  return <span className="mv-status" data-status={status}>{statuses[status].label}</span>;
}
