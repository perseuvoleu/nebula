import type { LineageNode } from "./lineage.ts";

export interface MultiviewSession {
  node: LineageNode;
  worktree: string | null;
  breadcrumb: string[];
  children: MultiviewSession[];
}

export interface MultiviewFilter {
  projects: ReadonlySet<string>;
  hosts: ReadonlySet<string>;
}

/**
 * Groups root sessions by project and carries checkout context through worktree wrappers.
 * Sessions in `hidden` (just deleted, before the next poll drops them) are skipped and their workers move up a level.
 */
export function multiviewTree(items: LineageNode[], hidden: ReadonlySet<string> = new Set()): Map<string, MultiviewSession[]> {
  const projects = new Map<string, MultiviewSession[]>();
  function visit(node: LineageNode, parent: MultiviewSession | null, worktree: string | null) {
    if (node.archived) return;
    if (node.type === "worktree" || hidden.has(node.key)) {
      const checkout = node.type === "worktree" ? node.branch ?? node.label : worktree;
      for (const child of node.children) visit(child, parent, checkout);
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

/** Every host with a root session, sorted; a worker always shares its lead's host. */
export function fleetHosts(projects: Map<string, MultiviewSession[]>): string[] {
  return [...new Set([...projects.values()].flat().map(root => root.node.host))].sort();
}

/** The short name a card shows for its host: laptops lose their model suffix. */
export function hostTag(host: string): string {
  return host.replace(/\.local$/i, "").replace(/-macbook(-pro|-air)?$/i, "");
}

/** Lists the project trees the project and host pills include, in fleet order; an empty selection includes everything. */
export function visibleProjects(projects: Map<string, MultiviewSession[]>, filter: MultiviewFilter) {
  return Array.from(projects).flatMap(([name, roots]): [string, MultiviewSession[]][] => {
    if (filter.projects.size && !filter.projects.has(name)) return [];
    const shown = filter.hosts.size ? roots.filter(root => filter.hosts.has(root.node.host)) : roots;
    return shown.length ? [[name, shown]] : [];
  });
}
