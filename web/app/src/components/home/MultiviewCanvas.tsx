import { useEffect, useLayoutEffect, useRef, useState } from "react";
import { Circle, CircleAlert, CircleCheck, LoaderCircle, Trash2 } from "lucide-react";
import { fleetHosts, hostTag, visibleProjects, type MultiviewSession } from "@/lib/multiview";
import { describeV2Error } from "@/lib/v2-api";
import type { LineageNode } from "@/lib/lineage";

const statuses = {
  running: { label: "Running", Icon: LoaderCircle },
  needs: { label: "Needs input", Icon: CircleAlert },
  done: { label: "Done", Icon: CircleCheck },
  idle: { label: "Idle", Icon: Circle },
};

/** Visual status shared by the tree, its connectors and the conversation header. */
function multiviewStatus(node: LineageNode) {
  if (node.status === "waiting") return "needs";
  return node.dot === "queued" || node.dot === "off" ? "idle" : node.dot;
}

interface TreeControls {
  selected: string | undefined;
  folded: Set<string>;
  onFold: (key: string) => void;
  onOpen: (session: MultiviewSession) => void;
  onDelete: (session: MultiviewSession) => Promise<void>;
}

function descendantCount(session: MultiviewSession): number {
  return session.children.reduce((sum, child) => sum + 1 + descendantCount(child), 0);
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

function Branch({ session, controls }: { session: MultiviewSession; controls: TreeControls }) {
  const { node, children } = session;
  const root = session.breadcrumb.length === 2;
  const expanded = !controls.folded.has(node.key);
  const status = multiviewStatus(node);
  const { label, Icon } = statuses[status];
  return <div className="mv-node">
    <div className="mv-card-wrap" data-status={status}>
      <button className="mv-card" data-root={root} aria-pressed={controls.selected === node.key}
        title={node.label + " · " + label} onClick={() => controls.onOpen(session)}>
        <Icon size={13} aria-label={label} /><span className="mv-name">{node.label}</span>
        {root && children.length > 0 && <span className="mv-fraction">{children.filter(c => multiviewStatus(c.node) === "done").length}/{children.length}</span>}
        <span className="mv-host" title={node.host}>{hostTag(node.host)}</span>
      </button>
      <DeleteSession className="mv-card-delete" label={node.label} onDelete={() => controls.onDelete(session)} />
      {children.length > 0 && <button className="mv-fold" aria-expanded={expanded}
        aria-label={(expanded ? "Collapse " : "Expand ") + node.label} onClick={() => controls.onFold(node.key)}>
        {expanded ? "−" : "+" + descendantCount(session)}
      </button>}
    </div>
    {expanded && children.length > 0 && <div className="mv-kids">
      {children.map(child => <Branch key={child.node.key} session={child} controls={controls} />)}
    </div>}
  </div>;
}

/** Left-rail connectors: one vertical rail under each parent, with a rounded elbow into every child card. */
function measureEdges(content: HTMLElement) {
  const base = content.getBoundingClientRect();
  const box = (el: Element) => {
    const rect = el.getBoundingClientRect();
    return { left: rect.left - base.left, top: rect.top - base.top, bottom: rect.bottom - base.top };
  };
  const edges = [];
  for (const kids of Array.from(content.querySelectorAll<HTMLElement>(".mv-node > .mv-kids"))) {
    if (!kids.previousElementSibling) continue;
    const parent = box(kids.previousElementSibling);
    const x = parent.left + 9;
    for (const card of Array.from(kids.querySelectorAll<HTMLElement>(":scope > .mv-node > .mv-card-wrap"))) {
      const b = box(card), y = (b.top + b.bottom) / 2;
      edges.push({ path: `M${x},${parent.bottom} L${x},${y - 5} Q${x},${y} ${x + 5},${y} L${b.left},${y}`, status: card.dataset.status });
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

/** Displays the selected project trees and their connectors on a pannable canvas. */
export function MultiviewCanvas({ projects, selected, onOpen, onDelete, message }: {
  projects: Map<string, MultiviewSession[]>; selected: string | undefined;
  onOpen: TreeControls["onOpen"]; onDelete: TreeControls["onDelete"]; message: string | null;
}) {
  const content = useRef<HTMLDivElement>(null);
  const drag = useRef<{ x: number; y: number; left: number; top: number } | null>(null);
  const [projectFilter, toggleProject] = useStoredSet("nebula.multiview.projects");
  const [hostFilter, toggleHost] = useStoredSet("nebula.multiview.hosts");
  const [folded, setFolded] = useState(new Set<string>());
  const [edges, setEdges] = useState<ReturnType<typeof measureEdges>>([]);
  useLayoutEffect(() => {
    const tree = content.current;
    if (!tree) return;
    const layout = () => setEdges(measureEdges(tree));
    layout();
    const observer = new ResizeObserver(layout);
    observer.observe(tree);
    return () => observer.disconnect();
  }, [projects, projectFilter, hostFilter, folded]);
  const visible = visibleProjects(projects, { projects: projectFilter, hosts: hostFilter });
  const notice = message ?? (visible.length ? null : "No sessions match these filters.");
  const controls = { selected, folded, onOpen, onDelete, onFold(key: string) {
    setFolded(previous => {
      const next = new Set(previous);
      if (next.has(key)) next.delete(key);
      else next.add(key);
      return next;
    });
  } };
  return <div className="mv-canvas">
    <div className="mv-pills">
      {[null, ...projects.keys()].map(name => <button key={JSON.stringify(name)} aria-pressed={name === null ? !projectFilter.size : projectFilter.has(name)}
        onClick={() => toggleProject(name)}>{name ?? "All"}</button>)}
      <span className="mv-pills-gap" aria-hidden="true" />
      {[null, ...fleetHosts(projects)].map(host => <button key={JSON.stringify(host)} className="mv-host-pill" title={host ?? undefined}
        aria-pressed={host === null ? !hostFilter.size : hostFilter.has(host)} onClick={() => toggleHost(host)}>{host === null ? "All hosts" : "@" + hostTag(host)}</button>)}
    </div>
    <div className="mv-viewport"
      onPointerDown={e => {
        if (e.pointerType !== "mouse" || e.button !== 0 || !(e.target instanceof Element) || e.target.closest("button")) return;
        const viewport = e.currentTarget;
        e.preventDefault();
        drag.current = { x: e.clientX, y: e.clientY, left: viewport.scrollLeft, top: viewport.scrollTop };
        viewport.setPointerCapture(e.pointerId);
      }}
      onPointerMove={e => {
        const start = drag.current;
        if (!start || !e.currentTarget.hasPointerCapture(e.pointerId)) return;
        e.currentTarget.scrollTo(start.left + start.x - e.clientX, start.top + start.y - e.clientY);
      }}
      onLostPointerCapture={() => { drag.current = null; }}>
      {notice && <p className="mv-message" role="status">{notice}</p>}
      <div className="mv-content" ref={content}>
        <svg className="mv-edges" aria-hidden="true">{edges.map((edge, i) => <path key={i} data-status={edge.status} d={edge.path} />)}</svg>
        {visible.map(([name, roots]) => <div className="mv-project" key={name}>
          <div className="mv-root">{name}</div><div className="mv-roots">
            {roots.map(session => <Branch key={session.node.key} session={session} controls={controls} />)}
          </div></div>)}
      </div>
    </div>
  </div>;
}

/** Shows the selected session's status in the conversation header. */
export function MultiviewStatus({ node }: { node: LineageNode }) {
  const status = multiviewStatus(node);
  return <span className="mv-status" data-status={status}>{statuses[status].label}</span>;
}
