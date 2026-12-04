import { createContext, useCallback, useEffect, useRef, useState } from "react";
import type { Workspace } from "@/lib/board";
import { type LineageNode, codeProject } from "@/lib/lineage";
import { type Selection, selectionPath } from "@/lib/route";
import { describeV2Error, v1 } from "@/lib/v2-api";

/** The gateway's projects and host, so a tree row knows which CODE route opens it. */
export const WorkspaceContext = createContext<Workspace | null>(null);

export type LineageSource =
  | { kind: "fleet"; project?: string; host?: string; chat?: boolean }
  | { kind: "card"; cardId: string }
  | { kind: "node"; nodeId: string }
  | { kind: "agent"; id: string; host?: string };

const POLL_MS = 8000;

function sourcePath(source: LineageSource): [string, Record<string, string | undefined>] {
  if (source.kind === "card") return [`lineage/card/${encodeURIComponent(source.cardId)}`, {}];
  if (source.kind === "node") return [`lineage/node/${encodeURIComponent(source.nodeId)}`, {}];
  if (source.kind === "agent") return [`lineage/agent/${encodeURIComponent(source.id)}`, { host: source.host }];
  return ["lineage", { project: source.project, host: source.host, chat: source.chat ? "1" : undefined }];
}

export function useLineage(source: LineageSource | null, archived: boolean) {
  const [items, setItems] = useState<LineageNode[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const key = source ? JSON.stringify(source) : null;
  const reload = useRef<() => void>(() => {});
  useEffect(() => {
    if (!key) return;
    const [path, query] = sourcePath(JSON.parse(key) as LineageSource);
    const abort = new AbortController();
    let timer: ReturnType<typeof setTimeout>;
    const load = async () => {
      try {
        const data = await v1<{ items: LineageNode[] }>("GET", path, { ...query, archived: archived ? "1" : undefined }, undefined, abort.signal);
        if (!abort.signal.aborted) { setItems(data.items); setError(null); }
      } catch (e) {
        if (!abort.signal.aborted) setError(describeV2Error(e));
      }
      if (!abort.signal.aborted) timer = setTimeout(load, POLL_MS);
    };
    reload.current = () => { clearTimeout(timer); void load(); };
    setItems(null);
    void load();
    return () => { abort.abort(); clearTimeout(timer); reload.current = () => {}; };
  }, [key, archived]);
  /** Polls now instead of at the next tick, e.g. right after a spawn. */
  const refresh = useCallback(() => reload.current(), []);
  return { items, error, refresh };
}

/** Moves the app to another route the way useSelection's own navigate does, from anywhere in the tree. */
export function navigateTo(selection: Selection) {
  const path = selectionPath(selection);
  if (path !== window.location.pathname + window.location.search) window.history.pushState(null, "", path);
  window.dispatchEvent(new PopStateEvent("popstate"));
}

export function openLineageNode(node: LineageNode, workspace: Workspace | null) {
  const project = codeProject(node, workspace);
  if (project && node.type === "agent") return navigateTo({ project, session: node.id, all: false });
  if (project && node.type === "worktree") return navigateTo({ project, session: null, all: false, worktree: node.path ?? null });
  if (node.home) window.location.assign(`/v2?card=${encodeURIComponent(node.home.card_id)}`);
}

