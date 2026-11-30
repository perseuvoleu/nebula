import { useMemo, useState } from "react";
import { ChevronDownIcon, ChevronRightIcon } from "lucide-react";
import { cn } from "@/lib/utils";
import type { Node } from "@/lib/v2-api";
import { KindBadge, NodeStatusDot } from "./bits";

export function childrenByParent(nodes: Node[]): Map<string | null, Node[]> {
  const ids = new Set(nodes.map((n) => n.id));
  const map = new Map<string | null, Node[]>();
  for (const node of nodes) {
    const parent = node.parent_id && ids.has(node.parent_id) ? node.parent_id : null;
    map.set(parent, [...(map.get(parent) ?? []), node]);
  }
  for (const list of map.values()) list.sort((a, b) => a.seq - b.seq || a.created_at - b.created_at);
  return map;
}

export function TreeNavigator({ nodes, selected, onSelect }: { nodes: Node[]; selected: string | null; onSelect: (id: string) => void }) {
  const tree = useMemo(() => childrenByParent(nodes), [nodes]);
  const [collapsed, setCollapsed] = useState<Set<string>>(() => new Set());
  const toggle = (id: string) => setCollapsed((old) => {
    const next = new Set(old);
    if (!next.delete(id)) next.add(id);
    return next;
  });
  const branch = (parent: string | null, depth: number): React.ReactNode => (tree.get(parent) ?? []).map((node) => {
    const kids = tree.get(node.id)?.length ?? 0;
    const open = !collapsed.has(node.id);
    return (
      <li key={node.id} role="treeitem" aria-selected={selected === node.id} aria-expanded={kids ? open : undefined}>
        <div className={cn("flex min-h-8 items-center gap-1.5 rounded-sm pr-2 text-ui", selected === node.id ? "bg-sel2" : "hover:bg-bg2")}
          style={{ paddingLeft: 4 + depth * 14 }}>
          {kids ? (
            <button type="button" aria-label={open ? "Restrânge" : "Extinde"} onClick={() => toggle(node.id)} className="grid size-5 place-items-center text-muted-foreground hover:text-foreground">
              {open ? <ChevronDownIcon className="size-3.5" /> : <ChevronRightIcon className="size-3.5" />}
            </button>
          ) : <span className="size-5" />}
          <button type="button" onClick={() => onSelect(node.id)} className="flex min-w-0 flex-1 items-center gap-1.5 py-1 text-left">
            <NodeStatusDot status={node.status} />
            <KindBadge kind={node.kind} />
            <span className="min-w-0 truncate">{node.title}</span>
          </button>
        </div>
        {kids > 0 && open && <ul role="group">{branch(node.id, depth + 1)}</ul>}
      </li>
    );
  });
  if (!nodes.length) return <p className="p-3 text-ui text-muted-foreground">Niciun nod încă. Adaugă unul cu „+ Nod” sau pornește un agent.</p>;
  return <ul role="tree" aria-label="Arborele cardului" className="flex flex-col gap-px p-1.5">{branch(null, 0)}</ul>;
}
