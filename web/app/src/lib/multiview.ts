import type { LineageNode } from "./lineage.ts";

export interface MultiviewSession {
  node: LineageNode;
  worktree: string | null;
  breadcrumb: string[];
  children: MultiviewSession[];
}

/** Groups root sessions by project and carries checkout context through worktree wrappers. */
export function multiviewTree(items: LineageNode[]): Map<string, MultiviewSession[]> {
  const projects = new Map<string, MultiviewSession[]>();
  function visit(node: LineageNode, parent: MultiviewSession | null, worktree: string | null) {
    if (node.archived) return;
    if (node.type === "worktree") {
      for (const child of node.children) visit(child, parent, node.branch ?? node.label);
      return;
    }
    const session: MultiviewSession = { node, worktree: node.branch || worktree, children: [],
      breadcrumb: [...(parent?.breadcrumb ?? [node.project]), node.label] };
    if (parent) parent.children.push(session);
    else {
      const roots = projects.get(node.project);
      if (roots) roots.push(session);
      else projects.set(node.project, [session]);
    }
    for (const child of node.children) visit(child, session, session.worktree);
  }
  for (const item of items) visit(item, null, null);
  return projects;
}

/** Lists the project trees included by the project pills, in fleet order. */
export function visibleProjects(projects: Map<string, MultiviewSession[]>, selected: ReadonlySet<string>) {
  return Array.from(projects).filter(([name]) => !selected.size || selected.has(name));
}
