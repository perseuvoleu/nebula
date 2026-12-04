import { useLayoutEffect, useRef, useState } from "react";
import { Circle, CircleAlert, CircleCheck, LoaderCircle } from "lucide-react";
import type { MultiviewSession } from "@/lib/multiview";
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

function measureEdges(content: HTMLElement, scale: number) {
  const base = content.getBoundingClientRect();
  const box = (el: Element) => {
    const rect = el.getBoundingClientRect();
    return { left: (rect.left - base.left) / scale, right: (rect.right - base.left) / scale,
      top: (rect.top - base.top) / scale, bottom: (rect.bottom - base.top) / scale };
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

/** Fits the fleet panorama and measures edges in the tree's unscaled coordinate system. */
export function MultiviewCanvas({ projects, selected, onOpen, message }: {
  projects: Map<string, MultiviewSession[]>; selected: string | undefined;
  onOpen: TreeControls["onOpen"]; message: string | null;
}) {
  const canvas = useRef<HTMLDivElement>(null), content = useRef<HTMLDivElement>(null);
  const stage = useRef<HTMLDivElement>(null), pills = useRef<HTMLDivElement>(null);
  const [filter, setFilter] = useState<string | null>(null);
  const [folded, setFolded] = useState(new Set<string>());
  const [edges, setEdges] = useState<ReturnType<typeof measureEdges>>([]);
  const active = filter && projects.has(filter) ? filter : null;
  useLayoutEffect(() => {
    const area = canvas.current, tree = content.current, frame = stage.current, bar = pills.current;
    if (!area || !tree || !frame || !bar) return;
    const layout = () => {
      const w = tree.offsetWidth, h = tree.offsetHeight;
      const scale = Math.max(.62, Math.min(1, (area.clientWidth - 8) / w, (area.clientHeight - bar.offsetHeight - 4) / h));
      tree.style.transform = `scale(${scale})`;
      frame.style.width = w * scale + "px";
      frame.style.height = h * scale + "px";
      setEdges(measureEdges(tree, scale));
    };
    layout();
    const observer = new ResizeObserver(layout);
    for (const el of [area, tree, bar]) observer.observe(el);
    return () => observer.disconnect();
  }, [projects, active, folded]);
  const controls = { selected, folded, onOpen, onFold(key: string) {
    setFolded(previous => {
      const next = new Set(previous);
      if (next.has(key)) next.delete(key);
      else next.add(key);
      return next;
    });
  } };
  return <div className="mv-canvas" ref={canvas}>
    <div className="mv-pills" ref={pills}>
      {[null, ...projects.keys()].map(name => <button key={JSON.stringify(name)} aria-pressed={active === name}
        onClick={() => setFilter(name)}>{name ?? "All"}</button>)}
    </div>
    {message && <p className="mv-message" role="status">{message}</p>}
    <div className="mv-stage" ref={stage}><div className="mv-content" ref={content}>
      <svg className="mv-edges" aria-hidden="true">{edges.map((edge, i) => <path key={i} data-status={edge.status} d={edge.path} />)}</svg>
      {Array.from(projects, ([name, roots]) => (!active || active === name) && <div className="mv-project" key={name}>
        <div className="mv-root">{name}</div><div className="mv-kids">
          {roots.map(session => <Branch key={session.node.key} session={session} controls={controls} />)}
        </div></div>)}
    </div></div>
  </div>;
}

/** Shows the selected session's status in the conversation header. */
export function MultiviewStatus({ node }: { node: LineageNode }) {
  const status = multiviewStatus(node);
  return <span className="mv-status" data-status={status}>{statuses[status].label}</span>;
}
