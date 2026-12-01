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
  children: LineageNode[];
}

export interface LineageRow {
  node: LineageNode;
  /** The golden connector drawn before the row: `│  ` per open ancestor, then `├─ ` or `└─ `. */
  prefix: string;
  /** The connector under the row, for its `from <base>` sub-line. */
  inner: string;
  depth: number;
}

/** Rows in display order with TUI connectors; archived agents (and whatever hangs only under them) drop unless shown. */
export function lineageRows(roots: LineageNode[], showArchived = false): LineageRow[] {
  const rows: LineageRow[] = [];
  const visible = (ns: LineageNode[]) => ns.filter((n) => showArchived || !n.archived);
  const walk = (ns: LineageNode[], lead: string, depth: number) => {
    const shown = visible(ns);
    shown.forEach((node, i) => {
      const last = i === shown.length - 1;
      const top = depth === 0;
      rows.push({ node, prefix: top ? "" : lead + (last ? "└─ " : "├─ "), inner: top ? "" : lead + (last ? "   " : "│  "), depth });
      walk(node.children, top ? "" : lead + (last ? "   " : "│  "), depth + 1);
    });
  };
  walk(roots, "", 0);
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
