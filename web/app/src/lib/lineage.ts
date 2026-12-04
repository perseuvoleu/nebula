import type { Dot } from "./status.ts";

export interface LineageNode {
  key: string;
  type: "worktree" | "agent";
  id: string;
  host: string;
  project: string;
  label: string;
  status: string;
  dot: Dot;
  archived: boolean;
  branch?: string;
  from?: string | null;
  is_main?: boolean;
  path?: string;
  kind?: string;
  home?: { node_id: string; card_id: string };
  /** Home nodes this session wrote: recaps, tickets, decisions, plans and published artifacts. */
  links?: HomeLink[];
  /** The latest messages on an orchestrator's screen, when the fleet lineage was asked for them. */
  chat?: string[];
  children: LineageNode[];
}

export interface HomeLink {
  id: string;
  card_id: string;
  kind: "recap" | "ticket" | "decision" | "plan" | "artifact";
  title: string;
  summary: string;
  status: string;
  artifact_url: string | null;
}

export interface LineageRow {
  node: LineageNode;
  /** The golden connector drawn before the row: `│  ` per open ancestor, then `├─ ` or `└─ `. */
  prefix: string;
  /** The connector under the row, for its `from <base>` sub-line. */
  inner: string;
  depth: number;
}

export type LineageFilter = "active" | "live" | "all";

const isLiveAgent = (n: LineageNode) => n.type === "agent" && (n.dot === "running" || n.dot === "needs");
const isActiveAgent = (n: LineageNode) => n.type === "agent" && n.dot !== "off";

/** Prunes a lineage forest by archive flag and activity filter, keeping ancestors of any kept descendant. */
export function filterLineage(roots: LineageNode[], filter: LineageFilter = "all", showArchived = false): LineageNode[] {
  const keep = (ns: LineageNode[]): LineageNode[] => {
    const out: LineageNode[] = [];
    for (const n of ns) {
      if (!showArchived && n.archived) continue;
      const children = keep(n.children);
      const selfMatches =
        filter === "all" ? true :
        filter === "live" ? isLiveAgent(n) :
        isActiveAgent(n) || (showArchived && n.archived && n.type === "agent");
      if (selfMatches || children.length > 0) out.push({ ...n, children });
    }
    return out;
  };
  return keep(roots);
}

/** Rows in display order with TUI connectors; archived agents and filtered-out empty branches drop. */
export function lineageRows(roots: LineageNode[], showArchived = false, filter: LineageFilter = "all"): LineageRow[] {
  const rows: LineageRow[] = [];
  const pruned = filterLineage(roots, filter, showArchived);
  const walk = (ns: LineageNode[], lead: string, depth: number) => {
    ns.forEach((node, i) => {
      const last = i === ns.length - 1;
      const top = depth === 0;
      rows.push({ node, prefix: top ? "" : lead + (last ? "└─ " : "├─ "), inner: top ? "" : lead + (last ? "   " : "│  "), depth });
      walk(node.children, top ? "" : lead + (last ? "   " : "│  "), depth + 1);
    });
  };
  walk(pruned, "", 0);
  return rows;
}

/**
 * CODE's project key: a bare name on the gateway's own host, `name@host` elsewhere. A peer's session also opens under the
 * bare name, which lists every host's sessions of that project; null when the gateway serves neither.
 */
export function codeProject(node: Pick<LineageNode, "project" | "host">, workspace: { projects: string[]; host: string } | null): string | null {
  if (!workspace) return null;
  const local = node.host === workspace.host || node.host === "local";
  const key = local ? node.project : `${node.project}@${node.host}`;
  if (workspace.projects.includes(key)) return key;
  return workspace.projects.includes(node.project) ? node.project : null;
}

/** Splits CODE's `name@host` key back into the daemon's project and host. */
export function splitProject(key: string): { project: string; host?: string } {
  const at = key.lastIndexOf("@");
  return at > 0 ? { project: key.slice(0, at), host: key.slice(at + 1) } : { project: key };
}

export function countArchived(roots: LineageNode[]): number {
  return roots.reduce((n, r) => n + (r.archived ? 1 : 0) + countArchived(r.children), 0);
}
