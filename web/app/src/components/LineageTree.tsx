import { useContext, useState } from "react";
import { cn } from "@/lib/utils";
import { type LineageFilter, type LineageNode, lineageRows } from "@/lib/lineage";
import { type LineageSource, WorkspaceContext, openLineageNode, useLineage } from "@/lib/lineage-live";
import { DOT_LABEL, statusLabel } from "@/lib/status";
import { StatusDot } from "@/components/ui/status-dot";

/**
 * The Nebula TUI's tree: golden `│ ├─ └─` connectors, `(wt)` rows with their `from <base>` line, `@host` and `@project`
 * badges for whatever runs elsewhere, a status dot per row. Archived agents stay hidden until the toggle shows them.
 */
const FILTERS: { id: LineageFilter; label: string; title: string }[] = [
  { id: "active", label: "Active", title: "Doar worktree-uri/branch-uri cu sesiuni active sau recente" },
  { id: "live", label: "Live", title: "Doar sesiuni care lucrează sau așteaptă răspuns acum" },
  { id: "all", label: "All", title: "Toate worktree-urile și sesiunile" },
];

export function LineageTree({ source, contextProject, onOpen, selected, title, empty = "Nimic de arătat încă.", className, hideWhenEmpty = false, grouped = false, defaultFilter }: {
  source: LineageSource;
  /** Rows of another project get an `@project` badge; null (a universal chat) badges every row, undefined none. */
  contextProject?: string | null;
  onOpen?: (node: LineageNode) => void;
  selected?: string | null;
  title?: string;
  empty?: string;
  className?: string;
  hideWhenEmpty?: boolean;
  /** Heads each run of roots with its `project@host`, for a tree spanning several projects. */
  grouped?: boolean;
  defaultFilter?: LineageFilter;
}) {
  const workspace = useContext(WorkspaceContext);
  const [archived, setArchived] = useState(false);
  const [filter, setFilter] = useState<LineageFilter>(defaultFilter ?? (hideWhenEmpty ? "all" : "active"));
  const { items, error } = useLineage(source, archived);
  const allCount = items ? lineageRows(items, archived, "all").length : 0;
  const rows = items ? lineageRows(items, archived, filter) : [];
  const open = onOpen ?? ((n: LineageNode) => openLineageNode(n, workspace));
  if (hideWhenEmpty && !archived && !rows.length) return null;
  return (
    <section aria-label={title ?? "Arbore"} className={cn("flex min-h-0 flex-col font-mono text-[11px] leading-[1.35]", className)}>
      <div className="flex shrink-0 flex-wrap items-center gap-1.5 px-1.5 pt-1 pb-0.5 text-[9.5px] tracking-[0.06em] text-dim uppercase select-none">
        {title && <span className="font-semibold">{title}</span>}
        <span className="flex-1" />
        <label className="inline-flex cursor-pointer items-center gap-1 tracking-normal normal-case">
          <input type="checkbox" checked={archived} onChange={(e) => setArchived(e.target.checked)} className="size-3 accent-[var(--warn)]" />
          arhivate
        </label>
      </div>
      {!hideWhenEmpty && (
        <div role="group" aria-label="Filtru arbore" className="flex shrink-0 items-center gap-1 px-1.5 pb-1 text-[10px] select-none">
          {FILTERS.map((f) => (
            <button key={f.id} type="button" title={f.title} aria-pressed={filter === f.id}
              onClick={() => setFilter(f.id)}
              className={cn("cursor-pointer rounded-xs border px-1.5 py-0.5 transition-colors",
                filter === f.id
                  ? "border-warn/60 bg-warn/15 text-foreground"
                  : "border-edge bg-transparent text-dim hover:border-edge-hover hover:text-muted-foreground")}>
              {f.label}
            </button>
          ))}
        </div>
      )}
      {error && <p role="alert" className="px-1.5 py-0.5 text-[10.5px] text-err">{error}</p>}
      {!items && !error && <p aria-busy className="px-1.5 py-0.5 text-dim">Se încarcă…</p>}
      {items && !rows.length && (
        <div className="flex items-center gap-2 px-1.5 py-1 text-dim">
          <span>{filter !== "all" && allCount > 0 ? "Nimic activ pe filtrul curent." : empty}</span>
          {filter !== "all" && allCount > 0 && (
            <button type="button" onClick={() => setFilter("all")} className="cursor-pointer text-primary underline hover:opacity-80">
              All ({allCount})
            </button>
          )}
        </div>
      )}
      {rows.length > 0 && (
        <ul role="tree" className="min-h-0 overflow-y-auto pb-1">
          {rows.map(({ node, prefix, inner, depth }, i) => {
            const remote = workspace ? node.host !== workspace.host && node.host !== "local" : node.host !== "local";
            const foreign = contextProject !== undefined && !!node.project && node.project !== contextProject;
            const status = node.type === "agent" ? statusLabel(node.status) : DOT_LABEL[node.dot];
            const group = `${node.project}@${node.host}`;
            const prevRoot = rows.slice(0, i).reverse().find((r) => r.depth === 0)?.node;
            const head = grouped && depth === 0 && (!prevRoot || `${prevRoot.project}@${prevRoot.host}` !== group);
            return (
              <li key={node.key} role="treeitem" aria-level={depth + 1} aria-selected={selected === node.id || undefined}>
                {head && <h3 className="px-1.5 pt-1.5 pb-0.5 text-[9.5px] tracking-[0.06em] text-muted-foreground uppercase">{node.project}<span className="text-remote normal-case">{remote ? ` @${node.host}` : ""}</span></h3>}
                <button type="button" onClick={() => open(node)} title={node.path ?? `${node.project}@${node.host} · ${node.id}`}
                  className={cn("flex h-[21px] w-full min-w-0 items-center gap-[5px] px-1.5 text-left whitespace-nowrap outline-none hover:bg-bg1 focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-inset max-md:h-9",
                    selected === node.id && "bg-sel2", node.archived && "opacity-60")}>
                  {prefix && <span aria-hidden className="shrink-0 whitespace-pre text-warn/70">{prefix}</span>}
                  <StatusDot dot={node.dot} label={status} className="size-1.5" />
                  {node.type === "worktree" && !node.is_main && <span className="shrink-0 text-dim">(wt)</span>}
                  <span className={cn("min-w-0 truncate", node.type === "worktree" ? "text-info" : "text-foreground")}>{node.label}</span>
                  {node.type === "worktree" && node.is_main && <span className="shrink-0 text-[9.5px] text-dim">principal</span>}
                  {node.type === "agent" && node.kind && <span className="shrink-0 text-[9.5px] text-dim">{node.kind}</span>}
                  {foreign && <span className="shrink-0 truncate text-[9.5px] text-primary">@{node.project}</span>}
                  {node.type === "agent" && node.branch && (foreign || depth === 0) && <span className="shrink-0 text-[9.5px] text-info">(wt) {node.branch}</span>}
                  {remote && <span className="shrink-0 text-[9.5px] text-remote">@{node.host}</span>}
                  {node.archived && <span className="shrink-0 text-[9.5px] text-dim">arhivat</span>}
                </button>
                {node.type === "worktree" && node.from && (
                  <div className="flex h-[17px] items-center px-1.5 text-[10px] whitespace-nowrap text-dim">
                    <span aria-hidden className="whitespace-pre text-warn/70">{inner}</span>
                    <span className="pl-[11px]">from {node.from}</span>
                  </div>
                )}
              </li>
            );
          })}
        </ul>
      )}
    </section>
  );
}
