import { ANSI, CHROME, CHROME_CASED, FRAME, TOOL_CALL, aboveComposer } from "../../shared/src/screen";
import { existsSync } from "node:fs";
import type { Actor, Node } from "@nebula/shared";
import type { HostInfo } from "./term";
import { HostOffline, type RemoteRun } from "./hosts";
import { NebulaError } from "./nebula";
import type { AuthoredNode } from "./db";

export type Dot = "needs" | "running" | "done" | "queued" | "off";
export type LocalRun = (args: string[], timeoutMs: number) => Promise<string>;

export interface AgentRow {
  id: string; name: string; kind: string; status: string; project: string; worktree: string; path?: string;
  archived: boolean; spawned_by?: string | null; status_changed_at?: number; host: string; dot: Dot;
  /** The host whose daemon listed this row when it mirrors a session another host owns. */
  relay?: string;
  [k: string]: unknown;
}
export interface WorktreeRow {
  id: string; branch: string; path: string; project: string; is_main: boolean; created_from: string | null; host: string;
  sessions: { name: string; kind: string; status: string; alive: boolean }[];
  [k: string]: unknown;
}
export interface HostState { name: string; label: string; local: boolean; online: boolean; reachable: boolean; error?: string }
export interface Snapshot { hosts: HostState[]; agents: AgentRow[]; worktrees: WorktreeRow[] }
export interface Filter { project?: string; host?: string; archived?: boolean }

export interface LineageNode {
  key: string; type: "worktree" | "agent"; id: string; host: string; project: string; label: string;
  status: string; dot: Dot; archived: boolean; branch?: string; from?: string | null; is_main?: boolean; path?: string;
  kind?: string; home?: { node_id: string; card_id: string }; links?: HomeLink[]; children: LineageNode[];
  /** The latest messages read from an orchestrator's screen, when lineage was asked for them. */
  chat?: string[];
}

export interface HomeLink {
  id: string; card_id: string; kind: "recap" | "ticket" | "decision" | "plan" | "artifact"; title: string; summary: string;
  status: string; artifact_url: string | null;
}
export interface Links { parent: Map<string, string>; home: Map<string, Node>; outputs?: Map<string, HomeLink[]> }

export const statusDot = (status: string): Dot =>
  status === "needs_feedback" || status === "needs" ? "needs"
    : status === "running" || status === "doing" ? "running"
      : status === "finished" || status === "done" ? "done"
        : status === "fresh" || status === "todo" ? "queued" : "off";

const RANK: Record<Dot, number> = { needs: 4, running: 3, queued: 2, done: 1, off: 0 };
const strongest = (dots: Dot[]): Dot => dots.reduce<Dot>((a, b) => (RANK[b] > RANK[a] ? b : a), "off");
const baseBranch = (from: string | null | undefined) => from?.replace(/^refs\/heads\//, "").replace(/^origin\//, "") ?? null;

export class AmbiguousAgent extends Error {}

const CHAT_READS = 4;
const CHAT_KEEP = 500;
const unknownAgent = (e: unknown) => /no agent named/.test((e as Error)?.message ?? "");

export interface FleetOptions {
  /** Whether a checkout path exists on this machine; a relay host also lists the checkouts it mirrors. */
  pathExists?: (path: string) => boolean;
  chatTtlMs?: number;
}

/** Every host's daemon read through one interface: this machine runs `nebula` directly, the others over ssh. */
export class Fleet {
  private cache = new Map<string, { at: number; value: Promise<HostListing> }>();
  /** `at` is when the last read finished, 0 before the first. */
  private chats = new Map<string, { at: number; lines?: string[]; reading?: boolean }>();
  private reading = 0;
  private pathExists: (path: string) => boolean;
  private chatTtlMs: number;

  constructor(private hosts: () => Promise<HostInfo[]>, private local: LocalRun, private remote: RemoteRun, private ttlMs = 4000, opts: FleetOptions = {}) {
    this.pathExists = opts.pathExists ?? existsSync;
    this.chatTtlMs = opts.chatTtlMs ?? 20_000;
  }

  async localName(): Promise<string> {
    return (await this.hosts()).find((h) => h.local)?.name ?? "local";
  }

  /** `local`, empty and this machine's own name all mean this machine. */
  async hostName(host?: string | null): Promise<string> {
    const all = await this.hosts();
    const self = all.find((h) => h.local)?.name ?? "local";
    if (!host || host === "local" || host === self) return self;
    return all.find((h) => h.name === host || h.ssh === host)?.name ?? host;
  }

  async knows(host: string): Promise<boolean> {
    return host === "local" || (await this.hosts()).some((h) => h.name === host || h.ssh === host);
  }

  /** A call that changes nothing (`mutates` false) keeps the host's cached listing. */
  async exec(host: string, args: string[], timeoutMs = 20_000, mutates = true): Promise<string> {
    const all = await this.hosts();
    const h = all.find((x) => x.name === host || x.ssh === host);
    if (!h || h.local) {
      if (h || host === "local") return this.local(args, timeoutMs);
      throw new HostOffline(`unknown host ${host}`);
    }
    if (!h.online) throw new HostOffline(`${h.name} is offline (asleep or off the tailnet); nothing was done there`);
    if (mutates) this.cache.delete(h.name);
    return this.remote(h.ssh ?? h.name, args, timeoutMs);
  }

  forget(host?: string) {
    if (host) this.cache.delete(host); else this.cache.clear();
  }

  /**
   * Every host is read even under a host filter, because a relay can list a session its owner is too far away to list.
   * One row per id: the owner's own report beats a mirror, and this machine's report beats a peer's. This machine's
   * report of a checkout path it lacks is a mirror.
   */
  async snapshot(f: Filter = {}): Promise<Snapshot> {
    const all = await this.hosts();
    const wanted = f.host ? await this.hostName(f.host) : null;
    const listings = await Promise.all(all.map((h) => this.listing(h)));
    const known = (host: string) => all.find((h) => h.name === host || h.ssh === host)?.name;
    const mirrored = (l: HostListing, path?: string) => l.host.local && !!path && !this.pathExists(path);
    const checkouts = new Map<string, string[]>();
    for (const l of listings) for (const w of l.worktrees) if (w.path && !mirrored(l, w.path)) checkouts.set(w.path, [...(checkouts.get(w.path) ?? []), l.host.name]);
    const best = new Map<string, { row: AgentRow; rank: number }>();
    for (const l of listings) {
      for (const raw of l.agents) {
        const owner = raw.relay ? known(raw.host) : raw.host;
        const row = owner && owner !== raw.relay ? { ...raw, host: owner } : { ...raw, host: raw.relay ?? raw.host, relay: undefined };
        if (!row.relay) delete row.relay;
        // An older CLI's mirror names no host; a reporter whose checkouts lack (or cannot list) the session's path, while another host's hold it, is only relaying.
        const holders = !row.relay && raw.path ? checkouts.get(raw.path) : undefined;
        if (holders?.length && !holders.includes(l.host.name)) Object.assign(row, { host: holders[0], relay: l.host.name });
        const rank = (row.relay || mirrored(l, raw.path) ? 2 : 0) + (l.host.local ? 0 : 1);
        const seen = best.get(row.id);
        if (!seen || rank < seen.rank) best.set(row.id, { row, rank });
      }
    }
    const local = listings.find((l) => l.host.local);
    const peerTrees = new Set(listings.filter((l) => !l.host.local).flatMap((l) => l.worktrees.map((w) => w.id)));
    const localTrees = new Set(local?.worktrees.filter((w) => !mirrored(local, w.path) || !peerTrees.has(w.id)).map((w) => w.id));
    const agents = [...best.values()].map((b) => b.row)
      .filter((a) => (f.archived || !a.archived) && (!f.project || a.project === f.project) && (!wanted || a.host === wanted));
    const worktrees = listings.flatMap((l) => l.worktrees.filter((w) => l.host.local === localTrees.has(w.id)))
      .filter((w) => (!f.project || w.project === f.project) && (!wanted || w.host === wanted));
    return { hosts: listings.map((l) => l.host).filter((h) => !wanted || h.name === wanted), agents, worktrees };
  }

  /** An id matches exactly; a name must be unique within the project/host filter. */
  async resolve(ref: string, f: Filter = {}): Promise<AgentRow | null> {
    const { agents } = await this.snapshot({ ...f, archived: true });
    const byId = agents.find((a) => a.id === ref);
    if (byId) return byId;
    const named = agents.filter((a) => a.name === ref);
    const live = named.filter((a) => !a.archived);
    const hits = live.length ? live : named;
    if (hits.length > 1) throw new AmbiguousAgent(`"${ref}" names ${hits.length} agents: ${hits.map((a) => `${a.id} (${a.project}@${a.host})`).join(", ")}; pass the id or --project/--host`);
    return hits[0] ?? null;
  }

  async show(a: AgentRow): Promise<Record<string, unknown>> {
    const row = JSON.parse(await this.exec(a.host, ["agent", "show", "--project", a.project, "--", a.id])) as Record<string, unknown>;
    return { ...row, host: a.host, dot: statusDot(String(row.status ?? a.status)) };
  }

  read(a: AgentRow, lines?: number): Promise<{ agent: AgentRow; output: string }> {
    return this.owned(a, (at) => this.readOn(at, lines));
  }

  /** Reads an exact id on the named host without listing any host first; null when that host no longer knows the id. */
  async readExact(id: string, host: string, project: string, lines?: number): Promise<{ id: string; host: string; project: string; output: string } | null> {
    const name = await this.hostName(host);
    if (!(await this.hosts()).some((h) => h.name === name)) return null;
    try {
      return { id, host: name, project, output: await this.readOn({ id, host: name, project } as AgentRow, lines) };
    } catch (e) {
      if (unknownAgent(e)) return null;
      throw e;
    }
  }

  private readOn(a: Pick<AgentRow, "id" | "host" | "project">, lines?: number): Promise<string> {
    return this.exec(a.host, ["agent", "read", "--project", a.project, ...(lines ? ["--lines", String(lines)] : []), "--", a.id], 20_000, false);
  }

  async send(a: AgentRow, text: string): Promise<{ agent: AgentRow; output: string }> {
    const paste = text.includes("\n") || Buffer.byteLength(text) > 1000 ? ["--paste"] : [];
    const sent = await this.owned(a, (at) => this.exec(at.host, ["agent", "send", "--project", at.project, ...paste, "--", at.id, text], 30_000, false));
    return { ...sent, output: sent.output.trim() };
  }

  /**
   * The latest chat lines on each session's screen, from a cache, so lineage never waits on a screen. Stale entries
   * start background reads, least recently read first, so every session gets its turn. A failed read keeps the last
   * good lines and leaves the host listings cached.
   */
  chatPreviews(rows: AgentRow[]): Map<string, string[]> {
    const now = Date.now();
    const last = (id: string) => this.chats.get(id)?.at ?? 0;
    const stale = [...new Map(rows.map((a) => [a.id, a])).values()].filter((a) => {
      const hit = this.chats.get(a.id);
      return !hit || (!hit.reading && now - hit.at > this.chatTtlMs);
    }).sort((x, y) => last(x.id) - last(y.id));
    for (const a of stale.slice(0, Math.max(0, CHAT_READS - this.reading))) this.refreshChat(a);
    return new Map(rows.flatMap((a) => {
      const lines = this.chats.get(a.id)?.lines;
      return lines?.length ? [[a.id, lines] as const] : [];
    }));
  }

  private refreshChat(a: AgentRow) {
    const keep = (at: number, reading: boolean, lines = this.chats.get(a.id)?.lines) => {
      this.chats.delete(a.id);
      this.chats.set(a.id, { at, lines, reading });
      if (this.chats.size > CHAT_KEEP) this.chats.delete(this.chats.keys().next().value!);
    };
    keep(this.chats.get(a.id)?.at ?? 0, true);
    this.reading++;
    this.readOn(a, 80)
      .then((out) => keep(Date.now(), false, chatLines(out)), () => keep(Date.now(), false))
      .finally(() => { this.reading--; });
  }

  /** A host that no longer knows the session (a stale or hostless mirror) hands the call to another host that lists its id. */
  private async owned(a: AgentRow, op: (at: AgentRow) => Promise<string>): Promise<{ agent: AgentRow; output: string }> {
    try {
      return { agent: a, output: await op(a) };
    } catch (e) {
      if (!unknownAgent(e)) throw e;
      this.forget();
      const all = await this.hosts();
      const owner = (await this.snapshot({ archived: true })).agents.find((r) => r.id === a.id);
      const listings = await Promise.all(all.map((h) => this.listing(h)));
      const rows = listings.flatMap((l) => l.agents.filter((r) => r.id === a.id));
      const tried = new Set([a.host]);
      for (const row of [...(owner ? [owner] : []), ...rows.filter((r) => !r.relay), ...rows.filter((r) => r.relay)]) {
        if (tried.has(row.host) || !all.some((x) => x.name === row.host && (x.local || x.online))) continue;
        tried.add(row.host);
        const moved: AgentRow = { ...row };
        delete moved.relay;
        try { return { agent: moved, output: await op(moved) }; } catch (again) { if (!unknownAgent(again)) throw again; }
      }
      throw e;
    }
  }

  async approve(a: AgentRow): Promise<string> {
    return (await this.exec(a.host, ["agent", "key", "--project", a.project, a.id, "Enter"])).trim();
  }

  async archive(a: AgentRow, unarchive = false): Promise<string> {
    return (await this.exec(a.host, ["agent", unarchive ? "unarchive" : "archive", "--project", a.project, "--", a.id])).trim();
  }

  async remove(a: AgentRow): Promise<string> {
    return (await this.exec(a.host, ["agent", "delete-id", "--project", a.project, a.id])).trim();
  }

  /** One `agent wait` per host and project; the rows come back in `agent list`'s shape. */
  async wait(agents: AgentRow[], opts: { timeoutS: number; any?: boolean }): Promise<AgentRow[]> {
    const groups = new Map<string, AgentRow[]>();
    for (const a of agents) groups.set(`${a.host}\0${a.project}`, [...(groups.get(`${a.host}\0${a.project}`) ?? []), a]);
    const settled = await Promise.all([...groups.values()].map(async (g) => {
      const out = await this.exec(g[0]!.host, ["agent", "wait", "--project", g[0]!.project, "--timeout", String(opts.timeoutS),
        ...(opts.any ? ["--any"] : []), "--", ...g.map((a) => a.id)], (opts.timeoutS + 15) * 1000);
      return (JSON.parse(out || "[]") as Record<string, unknown>[]).map((r) => agentRow(r, g[0]!.host));
    }));
    return settled.flat();
  }

  async newWorktree(input: { project: string; host: string; branch: string; from?: string }): Promise<WorktreeRow> {
    const args = ["worktree", "new", "--project", input.project, ...(input.from ? ["--from", input.from] : []), input.branch];
    const out = await this.exec(input.host, args, 60_000);
    let parsed: Record<string, unknown> = {};
    try { parsed = JSON.parse(out) as Record<string, unknown>; } catch { /* older daemons print plain text */ }
    this.forget(input.host);
    const { worktrees } = await this.snapshot({ project: input.project, host: input.host });
    const branch = String(parsed.branch ?? input.branch.trim().replace(/\s+/g, "-"));
    return worktrees.find((w) => (parsed.path && w.path === parsed.path) || w.branch === branch)
      ?? { id: String(parsed.id ?? ""), branch, path: String(parsed.path ?? ""), project: input.project, is_main: false,
        created_from: input.from ?? null, host: input.host, sessions: [] };
  }

  private listing(h: HostInfo): Promise<HostListing> {
    const hit = this.cache.get(h.name);
    if (hit && Date.now() - hit.at < this.ttlMs) return hit.value;
    const value = this.fetchHost(h);
    this.cache.set(h.name, { at: Date.now(), value });
    value.then((l) => { if (!l.host.reachable) this.cache.delete(h.name); });
    return value;
  }

  private async fetchHost(h: HostInfo): Promise<HostListing> {
    const state: HostState = { name: h.name, label: h.label, local: h.local, online: h.online, reachable: false };
    if (!h.local && (!h.online || !h.ssh)) return { host: { ...state, error: "offline" }, agents: [], worktrees: [] };
    const run = (args: string[]) => h.local ? this.local(args, 8000) : this.remote(h.ssh!, args, 8000);
    const parse = async (args: string[]) => JSON.parse(await run(args)) as Record<string, unknown>[];
    const [agents, trees] = await Promise.allSettled([parse(["agent", "list", "--all"]), parse(["worktree", "list", "--all"])]);
    if (agents.status === "rejected") return { host: { ...state, error: String(agents.reason?.message ?? agents.reason).slice(0, 300) }, agents: [], worktrees: [] };
    return {
      host: { ...state, reachable: true, ...(trees.status === "rejected" ? { error: `worktree list: ${String(trees.reason?.message ?? trees.reason).slice(0, 200)}` } : {}) },
      agents: agents.value.map((r) => agentRow(r, h.name, !h.local)),
      worktrees: trees.status === "fulfilled" ? trees.value.map((w) => ({ ...w, host: h.name }) as WorktreeRow) : [],
    };
  }
}

interface HostListing { host: HostState; agents: AgentRow[]; worktrees: WorktreeRow[] }

/**
 * A row that names another host as its own is a relay mirror: it keeps that owner and records the reporter as `relay`.
 * A native CLI session id stays on the host that owns it, as HostSessions does.
 */
function agentRow(r: Record<string, unknown>, reporter: string, remote = false): AgentRow {
  const { session_id, ...rest } = r;
  const owner = typeof r.host === "string" && r.host && r.host !== "local" && r.host !== reporter ? r.host : null;
  const row = { ...rest, archived: r.archived === true, host: owner ?? reporter, dot: statusDot(String(r.status ?? "")) } as AgentRow;
  if (owner) row.relay = reporter;
  if (!remote && !owner && session_id !== undefined) row.session_id = session_id;
  return row;
}

const EDGES = /^[\s│┃╭╮╰╯─━┌┐└┘├┤]+|[\s│┃╭╮╰╯─━┌┐└┘├┤]+$/g;
const BULLET = /^[●⏺•◆✻✶✳✢✽·*>❯›](?:\s+|$)/;
/** The marks a user or assistant turn starts with, as opposed to spinners and other glyphs. */
const TURN = /^[⏺•●❯›>]/;

/**
 * The last `max` messages on an agent's screen: bullet-led paragraphs with their wrapped lines joined, without
 * terminal chrome (frames, the input prompt, spinners, status bars, tips) or tool calls and their output. A turn its
 * bullet marks keeps even a one-word reply; an unmarked fragment needs a real word.
 */
export function chatLines(screen: string, max = 3): string[] {
  const blocks: { marked: boolean; lines: string[] }[] = [];
  let open: string[] | null = null;
  let skipping = false;
  for (const raw of aboveComposer(screen.replace(ANSI, "").split("\n"))) {
    if (FRAME.test(raw)) { open = null; skipping = false; continue; }
    let text = raw.replace(EDGES, "");
    const bullet = BULLET.test(text), turn = TURN.test(text);
    if (bullet) { text = text.replace(BULLET, ""); open = null; skipping = false; }
    if (CHROME.test(text) || CHROME_CASED.test(text) || TOOL_CALL.test(text)) { open = null; skipping = true; continue; }
    if (skipping || !text) continue;
    if (!open) blocks.push({ marked: turn, lines: open = [] });
    open.push(text);
  }
  return blocks.map((b) => ({ marked: b.marked, text: b.lines.join(" ").replace(/\s+/g, " ").trim() }))
    .filter((b) => (b.marked ? /[\p{L}\p{N}]/u : /\p{L}{3}/u).test(b.text))
    .map((b) => b.text)
    .slice(-max)
    .map((t) => (t.length > 200 ? t.slice(0, 199) + "…" : t));
}

export const nebulaLocal = (bin: () => string): LocalRun => async (args, timeoutMs) => {
  const proc = Bun.spawn([bin(), ...args], { stdout: "pipe", stderr: "pipe", timeout: timeoutMs });
  const [out, err, code] = await Promise.all([new Response(proc.stdout).text(), new Response(proc.stderr).text(), proc.exited]);
  if (code !== 0) throw new NebulaError((err || out).trim() || `nebula exited ${code}`, code);
  return out;
};

/** home.db's session nodes say which agent spawned which, across cards, projects and hosts. */
export function homeLinks(sessionNodes: Node[], getNode: (id: string) => Node | null): { parent: Map<string, string>; home: Map<string, Node> } {
  const home = new Map(sessionNodes.filter((n) => n.session_id).map((n) => [n.session_id!, n]));
  const parent = new Map<string, string>();
  for (const n of sessionNodes) {
    let up = n.parent_id ? getNode(n.parent_id) : null;
    for (let hops = 0; up && hops < 32; hops++) {
      if (up.kind === "session" && up.session_id) { parent.set(n.session_id!, up.session_id); break; }
      up = up.parent_id ? getNode(up.parent_id) : null;
    }
  }
  return { parent, home };
}

const LINKED = new Set(["recap", "ticket", "decision", "plan"]);

/**
 * The Home nodes each session wrote, keyed by agent id: `nh` stamps created_by.name with the writing agent's id, a node
 * may name its session, and a node the user added to an agent's card belongs to that agent. Other kinds count only
 * when they were published as an artifact.
 */
export function sessionOutputs(rows: { node: AuthoredNode; card_by: Actor }[]): Map<string, HomeLink[]> {
  const out = new Map<string, HomeLink[]>();
  for (const { node: n, card_by } of rows) {
    const kind = LINKED.has(n.kind) ? n.kind as HomeLink["kind"] : n.artifact_url ? "artifact" : null;
    const owner = n.created_by.kind === "agent" ? n.created_by.name : n.session_id ?? (card_by.kind === "agent" ? card_by.name : null);
    if (!kind || !owner) continue;
    const link: HomeLink = { id: n.id, card_id: n.card_id, kind, title: n.title, summary: n.summary.slice(0, 240), status: n.status, artifact_url: n.artifact_url };
    out.set(owner, [...(out.get(owner) ?? []), link]);
  }
  return out;
}

const agentNode = (a: AgentRow, home?: Node, links?: HomeLink[]): LineageNode => ({
  key: `agent:${a.host}:${a.id}`, type: "agent", id: a.id, host: a.host, project: a.project, label: a.name || home?.title || a.id, status: a.status,
  dot: a.dot, archived: a.archived, branch: a.worktree, kind: a.kind, children: [],
  ...(home ? { home: { node_id: home.id, card_id: home.card_id } } : {}),
  ...(links?.length ? { links } : {}),
});

const byAge = (a: LineageNode, b: LineageNode) => (a.id < b.id ? -1 : a.id > b.id ? 1 : 0);

/**
 * Worktrees nest under the worktree whose branch they were created from; agents nest under the agent that spawned them
 * when it lives in the same project and host, else under their own worktree. A worktree's dot is its busiest descendant.
 */
export function buildLineage(worktrees: WorktreeRow[], agents: AgentRow[], links: Links): LineageNode[] {
  const scope = (host: string, project: string) => `${host}\0${project}`;
  const trees = new Map<string, LineageNode>();
  const treeByBranch = new Map<string, LineageNode>();
  const treeByPath = new Map<string, LineageNode>();
  for (const w of worktrees) {
    const n: LineageNode = { key: `wt:${w.host}:${w.id || w.path}`, type: "worktree", id: w.id, host: w.host, project: w.project,
      label: w.branch, status: w.is_main ? "main" : "wt", dot: "off", archived: false, branch: w.branch, from: w.created_from,
      is_main: w.is_main, path: w.path, children: [] };
    trees.set(n.key, n);
    treeByBranch.set(`${scope(w.host, w.project)}\0${w.branch}`, n);
    if (w.path) treeByPath.set(`${w.host}\0${w.path}`, n);
  }
  const roots: LineageNode[] = [];
  const parentOfTree = new Map<LineageNode, LineageNode>();
  for (const w of worktrees) {
    const n = trees.get(`wt:${w.host}:${w.id || w.path}`)!;
    const base = baseBranch(w.created_from);
    const up = base && base !== w.branch ? treeByBranch.get(`${scope(w.host, w.project)}\0${base}`) : undefined;
    if (up && !descends(up, n, (x) => parentOfTree.get(x))) { up.children.push(n); parentOfTree.set(n, up); } else roots.push(n);
  }

  const nodes = new Map(agents.map((a) => [a.id, agentNode(a, links.home.get(a.id), links.outputs?.get(a.id))]));
  const parentOfAgent = new Map<LineageNode, LineageNode>();
  const orphans: LineageNode[] = [];
  for (const a of agents) {
    const n = nodes.get(a.id)!;
    const pid = links.parent.get(a.id) ?? a.spawned_by ?? null;
    const p = pid ? nodes.get(pid) : undefined;
    if (p && p !== n && p.host === n.host && p.project === n.project && !descends(p, n, (x) => parentOfAgent.get(x))) {
      p.children.push(n); parentOfAgent.set(n, p); continue;
    }
    const tree = (a.path ? treeByPath.get(`${a.host}\0${a.path}`) : undefined) ?? treeByBranch.get(`${scope(a.host, a.project)}\0${a.worktree}`);
    if (tree) tree.children.push(n); else orphans.push(n);
  }

  const settle = (n: LineageNode): Dot => {
    n.children.sort((a, b) => a.type === b.type ? (a.type === "worktree" ? a.label.localeCompare(b.label) : byAge(a, b)) : a.type === "agent" ? -1 : 1);
    const dots = n.children.map(settle);
    if (n.type === "worktree") n.dot = strongest(dots.map((d) => (d === "done" || d === "queued" ? "off" : d)));
    return n.type === "agent" ? strongest([n.dot, ...dots]) : n.dot;
  };
  roots.sort((a, b) => a.project.localeCompare(b.project) || a.host.localeCompare(b.host) || Number(b.is_main) - Number(a.is_main) || a.label.localeCompare(b.label));
  for (const r of [...roots, ...orphans]) settle(r);
  return [...roots, ...orphans.sort(byAge)];
}

/** True when `maybeChild` is `n` or one of its ancestors, so linking it under `n` would close a cycle. */
function descends(n: LineageNode, maybeChild: LineageNode, up: (x: LineageNode) => LineageNode | undefined): boolean {
  for (let x: LineageNode | undefined = n; x; x = up(x)) if (x === maybeChild) return true;
  return false;
}

/**
 * The agents a home node spawned, wherever they run: home.db children (across cards) first, then daemon `spawned_by`
 * children. A child the daemons no longer list keeps the node's own status.
 */
export function nodeLineage(root: Node, childNodes: (id: string) => Node[], agents: AgentRow[], archived: boolean): LineageNode[] {
  const byId = new Map(agents.map((a) => [a.id, a]));
  const seen = new Set<string>([root.id]);
  const spawnedBy = new Map<string, AgentRow[]>();
  for (const a of agents) if (a.spawned_by) spawnedBy.set(a.spawned_by, [...(spawnedBy.get(a.spawned_by) ?? []), a]);

  const fromAgent = (a: AgentRow, home?: Node): LineageNode => {
    seen.add(a.id);
    const n = agentNode(a, home);
    n.children = home ? collect(home) : [];
    n.children.push(...daemonKids(a.id));
    return n;
  };
  const daemonKids = (id: string): LineageNode[] =>
    (spawnedBy.get(id) ?? []).filter((a) => !seen.has(a.id)).map((a) => fromAgent(a));
  const collect = (n: Node): LineageNode[] => {
    const out: LineageNode[] = [];
    for (const c of childNodes(n.id)) {
      if (seen.has(c.id)) continue;
      seen.add(c.id);
      if (c.kind !== "session") { out.push(...collect(c)); continue; }
      const live = c.session_id ? byId.get(c.session_id) : undefined;
      if (live && seen.has(live.id)) continue;
      out.push(live ? fromAgent(live, c) : {
        key: `node:${c.id}`, type: "agent", id: c.session_id ?? c.id, host: c.session_host ?? "local",
        project: String((c.data_json as Record<string, unknown> | null)?.project ?? ""), label: c.title, status: c.status,
        dot: statusDot(c.status), archived: false, kind: undefined, home: { node_id: c.id, card_id: c.card_id }, children: collect(c),
      });
    }
    return out;
  };
  const rootLive = root.session_id ? byId.get(root.session_id) : undefined;
  if (rootLive) seen.add(rootLive.id);
  const kids = [...collect(root), ...(rootLive ? daemonKids(rootLive.id) : [])];
  const prune = (ns: LineageNode[]): LineageNode[] => ns.filter((n) => archived || !n.archived).map((n) => ({ ...n, children: prune(n.children) }));
  return prune(kids);
}
