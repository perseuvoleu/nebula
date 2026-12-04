import { useLayoutEffect, useRef, useState } from "react";
import { Circle, CircleAlert, CircleCheck, LoaderCircle } from "lucide-react";
import { visibleProjects, type MultiviewSession } from "@/lib/multiview";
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
}

function descendantCount(session: MultiviewSession): number {
  return session.children.reduce((sum, child) => sum + 1 + descendantCount(child), 0);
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
      </button>
      {children.length > 0 && <button className="mv-fold" aria-expanded={expanded}
        aria-label={(expanded ? "Collapse " : "Expand ") + node.label} onClick={() => controls.onFold(node.key)}>
        {expanded ? "−" : "+" + descendantCount(session)}
      </button>}
    </div>
    {expanded && children.length > 0 && <div className="mv-kids" data-grid={children.length > 2}>
      {children.map(child => <Branch key={child.node.key} session={child} controls={controls} />)}
    </div>}
  </div>;
}

function measureEdges(content: HTMLElement) {
  const base = content.getBoundingClientRect();
  const box = (el: Element) => {
    const rect = el.getBoundingClientRect();
    return { left: rect.left - base.left, right: rect.right - base.left,
      top: rect.top - base.top, bottom: rect.bottom - base.top };
  };
  const edges = [];
  for (const kids of Array.from(content.querySelectorAll<HTMLElement>(".mv-kids"))) {
    if (!kids.previousElementSibling) continue;
    const parent = box(kids.previousElementSibling);
    const x = (parent.left + parent.right) / 2, y = parent.bottom;
    const cards = Array.from(kids.querySelectorAll<HTMLElement>(":scope > .mv-node > .mv-card-wrap"));
    const spine = kids.dataset.grid === "true" ? (box(cards[0]).right + box(cards[1]).left) / 2 : null;
    for (const [index, card] of cards.entries()) {
      const b = box(card);
      let path;
      if (spine === null) {
        const end = (b.left + b.right) / 2, mid = (y + b.top) / 2;
        path = `M${x},${y} C${x},${mid} ${end},${mid} ${end},${b.top}`;
      } else {
        const left = index % 2 === 0, mid = (b.top + b.bottom) / 2;
        path = `M${x},${y} C${x},${y + 10} ${spine},${y + 6} ${spine},${y + 16} V${mid - 7} Q${spine},${mid} ${spine + (left ? -7 : 7)},${mid} H${left ? b.right : b.left}`;
      }
      edges.push({ path, status: card.dataset.status });
    }
  }
  // Shared grid spines paint active and waiting paths over quiet siblings.
  const priority = (status: string | undefined) => status === "needs" ? 2 : status === "running" ? 1 : 0;
  return edges.sort((a, b) => priority(a.status) - priority(b.status));
}

const projectStorageKey = "nebula.multiview.projects";

function readProjects(): Set<string> {
  try {
    const saved: unknown = JSON.parse(localStorage.getItem(projectStorageKey) ?? "[]");
    if (Array.isArray(saved) && saved.every(name => typeof name === "string")) return new Set(saved);
  } catch { /* Storage may be unavailable. */ }
  return new Set();
}

/** Displays the selected project trees and their connectors on a pannable canvas. */
export function MultiviewCanvas({ projects, selected, onOpen, message }: {
  projects: Map<string, MultiviewSession[]>; selected: string | undefined;
  onOpen: TreeControls["onOpen"]; message: string | null;
}) {
  const content = useRef<HTMLDivElement>(null);
  const drag = useRef<{ x: number; y: number; left: number; top: number } | null>(null);
  const [filter, setFilter] = useState(readProjects);
  const [folded, setFolded] = useState(new Set<string>());
  const [edges, setEdges] = useState<ReturnType<typeof measureEdges>>([]);
  function toggleProject(name: string | null) {
    const next = new Set(filter);
    if (name === null) next.clear();
    else if (!next.delete(name)) next.add(name);
    setFilter(next);
    try { localStorage.setItem(projectStorageKey, JSON.stringify([...next])); } catch { /* Keep this visit's selection. */ }
  }
  useLayoutEffect(() => {
    const tree = content.current;
    if (!tree) return;
    const layout = () => setEdges(measureEdges(tree));
    layout();
    const observer = new ResizeObserver(layout);
    observer.observe(tree);
    return () => observer.disconnect();
  }, [projects, filter, folded]);
  const controls = { selected, folded, onOpen, onFold(key: string) {
    setFolded(previous => {
      const next = new Set(previous);
      if (next.has(key)) next.delete(key);
      else next.add(key);
      return next;
    });
  } };
  return <div className="mv-canvas">
    <div className="mv-pills">
      {[null, ...projects.keys()].map(name => <button key={JSON.stringify(name)} aria-pressed={name === null ? !filter.size : filter.has(name)}
        onClick={() => toggleProject(name)}>{name ?? "All"}</button>)}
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
      {message && <p className="mv-message" role="status">{message}</p>}
      <div className="mv-content" ref={content}>
        <svg className="mv-edges" aria-hidden="true">{edges.map((edge, i) => <path key={i} data-status={edge.status} d={edge.path} />)}</svg>
        {visibleProjects(projects, filter).map(([name, roots]) => <div className="mv-project" key={name}>
          <div className="mv-root">{name}</div><div className="mv-kids">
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
