import { ANSI, CHROME, CHROME_CASED, FRAME, TOOL_CALL, aboveComposer } from "../../../shared/src/screen.ts";
import { codeProject, type HomeLink, type LineageNode } from "./lineage.ts";

export interface MultiviewSession {
  node: LineageNode;
  worktree: string | null;
  breadcrumb: string[];
  children: MultiviewSession[];
}

export interface MultiviewFilter {
  projects: ReadonlySet<string>;
  hosts: ReadonlySet<string>;
  /** Only sessions waiting for input or running, with the ancestors that connect them. */
  needsMe?: boolean;
  /** False hides finished sessions that stand alone; a finished subtree stays as its summary node. */
  showFinished?: boolean;
  /** Session ids both filters keep with their ancestors: the open chat and sessions started or answered on this page. */
  keepIds?: ReadonlySet<string>;
}

export type SessionStatus = "needs" | "running" | "done" | "idle";

/** Visual status shared by the tree, its connectors and the conversation header. */
export function sessionStatus(node: LineageNode): SessionStatus {
  if (node.status === "waiting" || node.dot === "needs") return "needs";
  return node.dot === "queued" || node.dot === "off" ? "idle" : node.dot;
}

const URGENCY: SessionStatus[] = ["needs", "running", "done", "idle"];

/** The most urgent status anywhere in a project's trees, for its header. */
export function projectStatus(roots: MultiviewSession[]): SessionStatus {
  const seen = new Set<SessionStatus>();
  const walk = (sessions: MultiviewSession[]) => { for (const s of sessions) { seen.add(sessionStatus(s.node)); walk(s.children); } };
  walk(roots);
  return URGENCY.find(status => seen.has(status)) ?? "idle";
}

/** Running and finished counts over every worker below a session. */
export function rollup(session: MultiviewSession): { running: number; done: number; total: number } {
  return session.children.reduce((sum, child) => {
    const below = rollup(child), status = sessionStatus(child.node);
    return { running: sum.running + below.running + Number(status === "running"),
      done: sum.done + below.done + Number(status === "done"), total: sum.total + below.total + 1 };
  }, { running: 0, done: 0, total: 0 });
}

function needsMe(sessions: MultiviewSession[], keep: ReadonlySet<string>): MultiviewSession[] {
  return sessions.flatMap(session => {
    const children = needsMe(session.children, keep);
    const status = sessionStatus(session.node);
    return status === "needs" || status === "running" || keep.has(session.node.id) || children.length ? [{ ...session, children }] : [];
  });
}

function focus(roots: MultiviewSession[], filter: MultiviewFilter): MultiviewSession[] {
  const keep = filter.keepIds ?? new Set<string>();
  if (filter.needsMe) return needsMe(roots, keep);
  if (filter.showFinished === false)
    return roots.filter(root => root.children.length || sessionStatus(root.node) !== "done" || keep.has(root.node.id));
  return roots;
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

/** A persistent Multiview shell: a tmux session on `host` in the project's checkout, kept alive when its pane closes. */
export interface TermSession { id: string; tmux: string; name: string; project: string; host: string; cwd: string; created: number }

export const termKey = (term: Pick<TermSession, "host" | "id">) => term.host + ":" + term.id;

/** A session being written in the chat pane; nothing runs until its first message spawns it as `sessionId`. */
export interface Draft {
  id: string;
  project: string;
  host: string;
  parent: LineageNode | null;
  kind: string;
  sessionId?: string;
}

export function sessionById(projects: Map<string, MultiviewSession[]>, id: string): MultiviewSession | undefined {
  const find = (sessions: MultiviewSession[]): MultiviewSession | undefined => {
    for (const session of sessions) {
      if (session.node.id === id) return session;
      const below = find(session.children);
      if (below) return below;
    }
  };
  return find([...projects.values()].flat());
}

/**
 * The session the Multiview URL opens: its exact id, host and project, else the same id once a later poll moved it to
 * its real host, first within the URL's project and then across the fleet.
 */
export function findSelected(projects: Map<string, MultiviewSession[]>, selection: { session?: string | null; host?: string | null; project?: string | null }): MultiviewSession | undefined {
  if (!selection.session) return undefined;
  const all: MultiviewSession[] = [];
  const walk = (sessions: MultiviewSession[]) => { for (const s of sessions) { all.push(s); walk(s.children); } };
  walk([...projects.values()].flat());
  const same = all.filter(s => s.node.id === selection.session);
  return same.find(s => s.node.host === selection.host && s.node.project === selection.project)
    ?? same.find(s => s.node.project === selection.project) ?? same[0];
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
    const shown = focus(filter.hosts.size ? roots.filter(root => filter.hosts.has(root.node.host)) : roots, filter);
    return shown.length ? [[name, shown]] : [];
  });
}

const LINK_KINDS: HomeLink["kind"][] = ["recap", "ticket", "decision", "plan", "artifact"];

/** One chip per Home node kind a session wrote, in a fixed order; kinds it never wrote get none. */
export function linkChips(links: HomeLink[] | undefined): { kind: HomeLink["kind"]; count: number; done: number }[] {
  return LINK_KINDS.flatMap(kind => {
    const of = (links ?? []).filter(link => link.kind === kind);
    return of.length ? [{ kind, count: of.length, done: of.filter(link => link.status === "done").length }] : [];
  });
}

/** Recaps and tickets also hang under their session as dotted leaves when it is expanded. */
export const linkLeaves = (links: HomeLink[] | undefined) => (links ?? []).filter(link => link.kind === "recap" || link.kind === "ticket");

/** Equal cells for the shown projects: side by side up to three, then a near-square grid. */
export function gridShape(count: number): { cols: number; rows: number } {
  if (count <= 3) return { cols: Math.max(1, count), rows: 1 };
  const cols = Math.ceil(Math.sqrt(count));
  return { cols, rows: Math.ceil(count / cols) };
}

export interface Pos { x: number; y: number; w?: number }
/** Hand-placed positions per project, keyed by stable element id; each is relative to its parent element or its project's cell. */
export type Layout = Record<string, Record<string, Pos>>;

const isPos = (value: unknown): value is Pos => {
  const p = value as Pos | null;
  return typeof p === "object" && p !== null && Number.isFinite(p.x) && Number.isFinite(p.y) && (p.w === undefined || Number.isFinite(p.w));
};

/** Reads a stored layout, dropping anything malformed. */
export function readLayout(raw: string | null): Layout {
  let saved: unknown;
  try { saved = JSON.parse(raw ?? "{}"); } catch { return {}; }
  const layout: Layout = {};
  if (typeof saved !== "object" || saved === null) return layout;
  for (const [project, places] of Object.entries(saved)) {
    if (typeof places !== "object" || places === null) continue;
    const kept = Object.entries(places).filter(([, pos]) => isPos(pos));
    if (kept.length) layout[project] = Object.fromEntries(kept) as Record<string, Pos>;
  }
  return layout;
}

export const placeAt = (layout: Layout, project: string, id: string, pos: Pos): Layout =>
  ({ ...layout, [project]: { ...layout[project], [id]: pos } });

/** Forgets one project's hand placement, or every project's. */
export function resetLayout(layout: Layout, project?: string): Layout {
  if (project === undefined) return {};
  const { [project]: _, ...rest } = layout;
  return rest;
}

/** Where a selected session's chat comes from: the gateway's conversation API, or the fleet agents API's read and send. */
export type ChatTransport = { kind: "gateway"; project: string } | { kind: "fleet" };

/**
 * Only sessions on the gateway's own host have a conversation there; every other host goes through the fleet, which
 * routes to the owning daemon. A local session also falls back to the fleet once the gateway fails to load it or
 * refuses replies.
 */
export function chatTransport(node: Pick<LineageNode, "project" | "host">, workspace: { projects: string[]; host: string } | null,
  gateway?: { phase: string; capabilities: { send: boolean } | null } | null): ChatTransport {
  if (!workspace || (node.host !== workspace.host && node.host !== "local")) return { kind: "fleet" };
  const project = codeProject(node, workspace);
  if (!project || gateway?.phase === "unsupported" || gateway?.phase === "error" || gateway?.capabilities?.send === false) return { kind: "fleet" };
  return { kind: "gateway", project };
}

/** The short lines that rotate under an orchestrator: its latest chat messages, else which workers wait and which run. */
export function orchestratorInfo(root: MultiviewSession): string[] {
  if (root.node.chat?.length) return root.node.chat;
  const below: MultiviewSession[] = [];
  const walk = (s: MultiviewSession) => { for (const child of s.children) { below.push(child); walk(child); } };
  walk(root);
  const named = (prefix: string, sessions: MultiviewSession[]) =>
    sessions.length ? [prefix + sessions[0].node.label + (sessions.length > 1 ? " +" + (sessions.length - 1) : "")] : [];
  return [
    ...named("Needs input: ", below.filter(s => sessionStatus(s.node) === "needs")),
    ...named("Running: ", below.filter(s => sessionStatus(s.node) === "running")),
  ];
}

/** A new orchestrator starts on the host the filter shows, else where the shown orchestrators run, else on the gateway. */
export function draftHost(roots: MultiviewSession[], hosts: ReadonlySet<string>, fallback: string): string {
  if (hosts.size) return roots.find(root => hosts.has(root.node.host))?.node.host ?? [...hosts].sort()[0];
  return roots[0]?.node.host ?? fallback;
}

/** A session this page spawned, shown as a running card until the lineage poll lists it under the same key. */
export interface Spawned { node: LineageNode; parentKey: string | null; prompt: string }

export function spawnedSession(draft: Draft, session: { id: string; name?: unknown; host?: unknown }, prompt: string): Spawned {
  const host = typeof session.host === "string" && session.host ? session.host : draft.host;
  const label = typeof session.name === "string" && session.name ? session.name : prompt.split("\n")[0]!.slice(0, 80);
  return { prompt, parentKey: draft.parent?.key ?? null, node: { key: `agent:${host}:${session.id}`, type: "agent", id: session.id, host,
    project: draft.project, label, status: "running", dot: "running", archived: false, kind: draft.kind, children: [] } };
}

/** Adds each spawned session the lineage does not list yet: under its lead when the lead is listed, else as a root. */
export function mergeSpawned(items: LineageNode[], spawned: Spawned[]): LineageNode[] {
  const listed = new Set<string>();
  const walk = (nodes: LineageNode[]) => { for (const n of nodes) { listed.add(n.id); walk(n.children); } };
  walk(items);
  const missing = spawned.filter(s => !listed.has(s.node.id));
  if (!missing.length) return items;
  const roots: LineageNode[] = [];
  const graft = (nodes: LineageNode[]): LineageNode[] => nodes.map(n => {
    const kids = missing.filter(s => s.parentKey === n.key).map(s => s.node);
    return { ...n, children: [...graft(n.children), ...kids] };
  });
  const grafted = graft(items);
  const placed = new Set<string>();
  const seen = (nodes: LineageNode[]) => { for (const n of nodes) { placed.add(n.key); seen(n.children); } };
  seen(grafted);
  for (const s of missing) if (!placed.has(s.node.key)) roots.push(s.node);
  return [...grafted, ...roots];
}

/** A spawn reply belongs to the draft that sent it; a newer or dismissed draft ignores it. */
export function landDraft(current: Draft | null, draftId: string, sessionId: string): Draft | null {
  return current?.id === draftId ? { ...current, sessionId } : current;
}

export type ChatTurn = { role: "user" | "assistant"; text: string };
type ScreenTurn = ChatTurn;

/** Lines that follow a sent prompt but are the agent's status or tool output, never part of the prompt. */
const USER_STOP = /^(?:Ran|Read|Edited|Searching|Searched|Thinking|Working|Explored|Reading|Running|Made|Wrote|Updated|Listed)\b|^[✻✽✶✳✢·\u2800-\u28FF]/u;

/** Reads user prompts, assistant replies and Markdown continuations from a single retained provider screen. */
export function screenTurns(screen: string, kind: string | undefined): ScreenTurn[] {
  const turns: ScreenTurn[] = [];
  let active: ScreenTurn | undefined;
  let fence = "";
  let awaitingReply = false;
  let userGap = false;
  for (const raw of aboveComposer(screen.replace(ANSI, "").split("\n"))) {
    if (active && fence) {
      const content = raw.replace(/^ {1,2}/, "").trimEnd();
      active.text += "\n" + content;
      const closing = content.trim();
      if (closing.startsWith(fence) && [...closing].every(char => char === fence[0])) fence = "";
      continue;
    }
    const line = raw.replace(/^\s*[│┃] ?(.*?)[│┃]\s*$/, "$1").trimEnd();
    const text = line.trimStart();
    const marker = text.match(/^([>›❯⏺●•✦])(?:\s+(.*)|$)/u);
    const body = marker ? marker[2] ?? "" : text;
    const footer = !marker && /^(?:gpt-\S+.*·|Context \d+%|\? for shortcuts)|·.*(?:context (?:left|\d+%)|for shortcuts)/i.test(text);
    // Codex draws its editable suggestion with the same chevron as a submitted prompt.
    if (kind === "codex" && footer && (active?.role === "user" || userGap)) turns.pop();
    if (text) userGap = false;
    if (kind === "antigravity" && (/^○ Thought\b|\(ctrl\+o to expand\)$/i.test(text) || (!text && active?.role === "user"))) {
      awaitingReply = true;
      active = undefined;
      continue;
    }
    const providerChrome = kind === "codex" && /^(?:Explored$|Ran |└|─.*─$)/u.test(body)
      || kind === "antigravity" && body === "Yes, I trust this folder";
    if (footer || providerChrome || (text && FRAME.test(text)) || CHROME.test(body) || CHROME_CASED.test(body) ||
      TOOL_CALL.test(body) || /^[┃✻✶✳✢✽]/u.test(body)) {
      active = undefined;
      awaitingReply = false;
      continue;
    }
    if (active?.role === "user" && !marker && (!text || USER_STOP.test(text))) {
      userGap = !text;
      active = undefined;
      continue;
    }
    if (marker) {
      active = body ? { role: /[>›❯]/u.test(marker[1]) ? "user" : "assistant", text: body } : undefined;
      if (active) turns.push(active);
      awaitingReply = false;
    } else if (awaitingReply && text) {
      active = { role: "assistant", text };
      turns.push(active);
      awaitingReply = false;
    } else if (active) {
      active.text += "\n" + line.replace(/^ {1,2}/, "");
    }
    if (active) fence = body.match(/^(`{3,}|~{3,})/)?.[1] ?? "";
  }
  return turns.map(turn => ({ ...turn, text: turn.text.trimEnd() }));
}

const norm = (text: string) => text.replace(/\s+/g, " ").trim();

/** Same turn on two reads: equal text, or one a growing or reflowed prefix of the other. */
function sameTurn(seen: ChatTurn, next: ChatTurn): boolean {
  if (seen.role !== next.role) return false;
  const a = norm(seen.text), b = norm(next.text);
  return a === b || (!!a && !!b && (a.startsWith(b) || b.startsWith(a)));
}

/**
 * Folds a new screen's turns into the transcript recorded so far. The screen is a window that scrolls and redraws, so
 * turns above it stay, an empty read changes nothing, and a user message keeps its first clean text.
 */
export function mergeTurns(existing: ChatTurn[], incoming: ChatTurn[]): ChatTurn[] {
  if (!incoming.length) return existing;
  for (let at = 0; at < existing.length; at++) {
    const overlap = Math.min(existing.length - at, incoming.length);
    let fits = true;
    for (let j = 0; j < overlap && fits; j++) fits = sameTurn(existing[at + j]!, incoming[j]!);
    if (!fits) continue;
    const kept = incoming.slice(0, overlap).map((turn, j) => turn.role === "user" ? existing[at + j]! : turn);
    return [...existing.slice(0, at), ...kept, ...existing.slice(at + overlap), ...incoming.slice(overlap)];
  }
  return [...existing, ...incoming];
}

/**
 * Records a message sent from the chat. The screen cuts a prompt at its first blank line, so the last user turn that
 * starts it takes the full sent text; a message the transcript lacks is appended.
 */
export function keepSent(turns: ChatTurn[], text: string): ChatTurn[] {
  const key = norm(text);
  if (turns.some(turn => turn.role === "user" && norm(turn.text) === key)) return turns;
  const last = turns.findLastIndex(turn => turn.role === "user");
  const shown = last < 0 ? "" : norm(turns[last]!.text);
  if (shown && key.startsWith(shown)) return turns.map((turn, i) => i === last ? { role: "user", text } : turn);
  return [...turns, { role: "user", text }];
}

/** How long after a send, or after the screen last changed, the chat keeps polling fast. */
export const BURST_MS = 10_000;

/** The next chat read's delay, or null while the page is hidden. */
export function pollDelay(s: { hidden: boolean; now: number; burstUntil: number; status: SessionStatus }): number | null {
  if (s.hidden) return null;
  if (s.now < s.burstUntil) return 600;
  return s.status === "running" ? 1500 : 3500;
}

export type ChatPhase =
  | { kind: "offline" } | { kind: "error" } | { kind: "reconnecting" } | { kind: "updating" } | { kind: "starting" }
  | { kind: "thinking" } | { kind: "running"; activity: string } | { kind: "needs" } | { kind: "done" } | { kind: "idle" };

/** Read failures in a row before the chat reports an error rather than a reconnect. */
export const READ_FAILURES = 3;

/**
 * The one status line above the composer. A lost host or failing reads come first, then a load still in flight, then the
 * agent: a reply counts as awaited while a send is in flight, or for BURST_MS after it until an assistant turn follows it.
 */
export function chatPhase(s: {
  status: SessionStatus; activity: string | null; sending: boolean; sentAt: number; now: number; lastRole: "user" | "assistant" | undefined;
  starting: boolean; failures: number; offline: boolean; loaded: boolean;
}): ChatPhase {
  if (s.offline) return { kind: "offline" };
  if (s.failures >= READ_FAILURES) return { kind: "error" };
  if (s.failures > 0) return { kind: "reconnecting" };
  if (s.starting) return { kind: "starting" };
  if (!s.loaded) return { kind: "updating" };
  if (s.activity) return { kind: "running", activity: s.activity };
  const awaiting = s.sending || (s.sentAt > 0 && s.now - s.sentAt < BURST_MS && s.lastRole !== "assistant");
  if (awaiting || s.status === "running") return { kind: "thinking" };
  if (s.status === "needs") return { kind: "needs" };
  return { kind: s.status === "done" ? "done" : "idle" };
}

/** The last screens and merged transcripts per session, most recently used last, so reopening a chat paints before its first read. */
export class ScreenCache {
  private entries = new Map<string, { screen: string; turns: ChatTurn[]; at: number }>();
  private max: number;
  constructor(max = 30) { this.max = max; }
  get(key: string): { screen: string; turns: ChatTurn[]; at: number } | undefined {
    const hit = this.entries.get(key);
    if (hit) { this.entries.delete(key); this.entries.set(key, hit); }
    return hit;
  }
  set(key: string, screen: string, turns: ChatTurn[] = [], at = Date.now()) {
    this.entries.delete(key);
    this.entries.set(key, { screen, turns, at });
    if (this.entries.size > this.max) this.entries.delete(this.entries.keys().next().value!);
  }
}

/** "just now", "12s ago", "3m ago", "2h ago". */
export function ago(ms: number): string {
  const s = Math.max(0, Math.floor(ms / 1000));
  if (s < 5) return "just now";
  if (s < 60) return s + "s ago";
  if (s < 3600) return Math.floor(s / 60) + "m ago";
  return Math.floor(s / 3600) + "h ago";
}
