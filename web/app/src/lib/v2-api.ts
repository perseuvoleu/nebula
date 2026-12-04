// Typed client for the agent-first /api/v1 contract (.scratch/web-v2/contract.md).
import { getToken } from "@/lib/api";

export type Stage = "backlog" | "next" | "doing" | "review" | "done";
export const STAGES: Stage[] = ["backlog", "next", "doing", "review", "done"];
export type NodeKind = "session" | "plan" | "ticket" | "decision" | "recap" | "diagram" | "e2e" | "note" | "link" | "prototype";
export const NODE_KINDS: NodeKind[] = ["plan", "ticket", "decision", "session", "recap", "diagram", "prototype", "e2e", "note", "link"];
export type NodeStatus = "todo" | "doing" | "running" | "needs" | "review" | "done" | "failed";
export type ActionType = "approve" | "reject" | "comment" | "decision" | "ticket" | "select";
export const ACTION_TYPES: ActionType[] = ["approve", "reject", "comment", "decision", "ticket", "select"];
export type MemoryKind = "fact" | "decision" | "preference" | "procedure" | "lesson";

export interface Actor { kind: "user" | "agent"; name: string }

export interface Project { id: string; name: string; repo_url: string | null; default_host: string | null; meta_json: unknown; updated_at: number }

export interface Card {
  id: string;
  number: number;
  project: string | null;
  title: string;
  summary: string | null;
  stage: Stage;
  checkout: { host?: string; branch?: string; path?: string } | null;
  created_by: Actor | null;
  created_at: number;
  updated_at: number;
  archived_at: number | null;
}

export interface CardRow extends Card { node_count: number; needs_count: number; running_count: number; decision_count: number }

export interface Node {
  id: string;
  card_id: string;
  parent_id: string | null;
  seq: number;
  kind: NodeKind;
  title: string;
  summary: string | null;
  status: NodeStatus;
  body_md: string | null;
  data_json: Record<string, unknown> | null;
  r2_prefix: string | null;
  artifact_url: string | null;
  session_host: string | null;
  session_id: string | null;
  created_by: Actor | null;
  created_at: number;
  updated_at: number;
}

export interface NodeAction { id: string; node_id: string; card_id: string; actor: string; type: ActionType; payload: Record<string, unknown>; created_at: number }

export interface Memory {
  id: string;
  kind: MemoryKind;
  scope: "global" | "project" | "bot";
  project: string | null;
  /** The bot's slug for scope "bot". */
  bot?: string | null;
  title: string;
  body: string;
  pinned: boolean;
  status: "active" | "superseded" | "deleted";
  superseded_by: string | null;
  source_node_id: string | null;
  created_at: number;
  updated_at: number;
}

export interface SearchHit { owner_type: string; owner_id: string; card_id?: string | null; project: string | null; title: string; snippet: string; score: number; created_at: number }
export interface CardDetail { card: Card; nodes: Node[]; actions: NodeAction[] }
export interface Context { pinned_memories: Memory[]; active_cards: Card[]; recent_nodes: Node[]; projects: Project[] }

export class V2Error extends Error {
  status: number;
  constructor(message: string, status: number) { super(message); this.status = status; }
}

export function authHeaders(): Record<string, string> {
  const token = getToken();
  return token ? { Authorization: `Bearer ${token}` } : {};
}

type Query = Record<string, string | number | boolean | null | undefined>;

export async function v1<T>(method: string, path: string, query: Query = {}, body?: unknown, signal?: AbortSignal): Promise<T> {
  const params = new URLSearchParams();
  for (const [key, value] of Object.entries(query)) if (value !== undefined && value !== null && value !== "") params.set(key, String(value));
  const url = `/api/v1/${path}${params.size ? `?${params}` : ""}`;
  const timeout = AbortSignal.timeout(30000);
  let response: Response;
  try {
    response = await fetch(url, {
      method, cache: "no-store", redirect: "manual", signal: signal ? AbortSignal.any([signal, timeout]) : timeout,
      headers: { ...authHeaders(), ...(body === undefined ? {} : { "Content-Type": "application/json" }) },
      ...(body === undefined ? {} : { body: JSON.stringify(body) }),
    });
  } catch {
    throw new V2Error(timeout.aborted ? "Serverul nu a răspuns la timp" : "Fără conexiune la server", 0);
  }
  if (response.type === "opaqueredirect" || (response.status >= 300 && response.status < 400)) {
    if (typeof window !== "undefined") {
      try {
        const last = Number(sessionStorage.getItem("nebula_cf_reauth_at") || "0");
        if (Date.now() - last > 10_000) {
          sessionStorage.setItem("nebula_cf_reauth_at", String(Date.now()));
          window.location.reload();
        }
      } catch { /* ignore storage errors */ }
    }
    throw new V2Error("Sesiunea de autentificare a expirat. Reîncarcă pagina.", 401);
  }
  const data = await response.json().catch(() => null) as (T & { error?: string }) | null;
  if (!response.ok) throw new V2Error(typeof data?.error === "string" ? data.error : `Cererea a eșuat (${response.status})`, response.status);
  if (data === null) throw new V2Error("Răspuns invalid de la server", response.status);
  return data;
}

export const describeV2Error = (error: unknown): string => error instanceof Error ? error.message : "Eroare neașteptată";

export const getHealth = (signal?: AbortSignal) => v1<{ ok: boolean; version: number }>("GET", "health", {}, undefined, signal);
export const getContext = (project?: string | null) => v1<Context>("GET", "context", { project });
export const listProjects = () => v1<{ items: Project[] }>("GET", "projects");
export const listCards = (query: { project?: string | null; stage?: Stage; include_archived?: boolean; has_decisions?: boolean } = {}) => v1<{ items: CardRow[] }>("GET", "cards", query);
export const getCard = (id: string) => v1<CardDetail>("GET", `cards/${encodeURIComponent(id)}`);
export const getCardTree = (id: string) => v1<{ card: Card; outline: unknown[] }>("GET", `cards/${encodeURIComponent(id)}/tree`);
export const createCard = (body: { project?: string | null; title: string; summary?: string; stage?: Stage }) => v1<Card>("POST", "cards", {}, body);
export const patchCard = (id: string, body: Partial<Pick<Card, "title" | "summary" | "stage" | "project" | "archived_at">>) => v1<Card>("PATCH", `cards/${encodeURIComponent(id)}`, {}, body);
export const createNode = (cardId: string, body: { parent_id?: string | null; kind: NodeKind; title: string; summary?: string; status?: NodeStatus; body_md?: string; data_json?: Record<string, unknown> }) =>
  v1<Node>("POST", `cards/${encodeURIComponent(cardId)}/nodes`, {}, body);
export const getNode = (id: string) => v1<{ node: Node; children: Node[]; actions: NodeAction[] }>("GET", `nodes/${encodeURIComponent(id)}`);
export const patchNode = (id: string, body: Partial<Pick<Node, "title" | "summary" | "status" | "body_md" | "data_json">>) => v1<Node>("PATCH", `nodes/${encodeURIComponent(id)}`, {}, body);
export const postNodeAction = (id: string, body: { type: ActionType; payload: Record<string, unknown>; actor?: string }) =>
  v1<{ action: NodeAction; created_node?: Node; created_memory?: Memory }>("POST", `nodes/${encodeURIComponent(id)}/actions`, {}, { actor: "user", ...body });
export const listMemories = (query: { project?: string | null; kind?: MemoryKind; pinned?: boolean } = {}) => v1<{ items: Memory[] }>("GET", "memories", query);
export const createMemory = (body: { kind: MemoryKind; scope: "global" | "project"; project?: string | null; title: string; body: string; pinned?: boolean; source_node_id?: string }) =>
  v1<Memory>("POST", "memories", {}, body);
export const archiveCard = (id: string, unarchive = false) => v1<Card>("POST", `cards/${encodeURIComponent(id)}/archive`, {}, unarchive ? { unarchive: true } : {});
export const deleteCard = (id: string) => v1<{ ok: boolean; deleted: boolean }>("DELETE", `cards/${encodeURIComponent(id)}`);
export const deleteNode = (id: string) => v1<{ ok: boolean; deleted: string[] }>("DELETE", `nodes/${encodeURIComponent(id)}`);
export const deleteMemory = (id: string) => v1<{ ok: boolean; memory: Memory }>("DELETE", `memories/${encodeURIComponent(id)}`);
export const searchAll = (query: { q: string; project?: string | null; kind?: string; limit?: number }) => v1<{ items: SearchHit[] }>("GET", "search", query);

export interface SkillItem { name: string; description: string; source: string; path: string | null; updated_at: number }
export interface HostItem { name: string; label: string; ssh: string | null; online: boolean; local: boolean }

export const listSkills = (q?: string) => v1<{ items: SkillItem[] }>("GET", "skills", q ? { q } : {});
export const syncSkills = () => v1<{ ok: boolean; count: number }>("POST", "skills/sync");
export const listHosts = () => v1<{ items: HostItem[] }>("GET", "hosts");

export interface SpawnRequest { card_id?: string; parent_node_id?: string; project?: string | null; role: string; kind?: string; model?: string; effort?: string; host?: string; worktree?: boolean | string; prompt: string; title?: string; parent_session_id?: string }
export const spawnAgent = (body: SpawnRequest) => v1<{ card: Card; node: Node; session: unknown }>("POST", "spawn", {}, {
  ...body,
  worktree: body.worktree === true ? "new" : typeof body.worktree === "string" ? body.worktree : undefined,
});
export const sendToSession = (id: string, body: { text: string; project?: string | null }) => v1<unknown>("POST", `sessions/${encodeURIComponent(id)}/send`, {}, body);
export const approveSession = (id: string, project?: string | null) => v1<unknown>("POST", `sessions/${encodeURIComponent(id)}/approve`, {}, { project });
