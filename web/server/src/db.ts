import { Database } from "bun:sqlite";
import { mkdirSync } from "node:fs";
import { basename, dirname, join } from "node:path";
import { homedir } from "node:os";
import {
  ulid,
  type Actor, type Automation, type Bot, type Card, type CardWithCounts, type Memory, type Node, type NodeAction,
  type Notification, type NotificationKind, type NotifyMode, type Project, type Run, type SseEventType,
} from "@nebula/shared";

export const DB_PATH = process.env.NH_DB_PATH ?? join(homedir(), ".local/share/nebula/home.db");

const SCHEMA = `
CREATE TABLE IF NOT EXISTS projects (
  id TEXT PRIMARY KEY, name TEXT NOT NULL UNIQUE, repo_url TEXT, default_host TEXT,
  meta_json TEXT NOT NULL DEFAULT '{}', updated_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS cards (
  id TEXT PRIMARY KEY, number INTEGER NOT NULL UNIQUE, project TEXT, title TEXT NOT NULL,
  summary TEXT NOT NULL DEFAULT '', stage TEXT NOT NULL DEFAULT 'backlog', checkout_json TEXT,
  created_by_json TEXT NOT NULL, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL, archived_at INTEGER
);
CREATE INDEX IF NOT EXISTS cards_project ON cards(project, archived_at);
CREATE TABLE IF NOT EXISTS nodes (
  id TEXT PRIMARY KEY, card_id TEXT NOT NULL REFERENCES cards(id) ON DELETE CASCADE,
  parent_id TEXT REFERENCES nodes(id) ON DELETE SET NULL, seq INTEGER NOT NULL, kind TEXT NOT NULL,
  title TEXT NOT NULL, summary TEXT NOT NULL DEFAULT '', status TEXT NOT NULL DEFAULT 'todo', body_md TEXT,
  data_json TEXT NOT NULL DEFAULT '{}', r2_prefix TEXT, artifact_url TEXT, session_host TEXT, session_id TEXT,
  created_by_json TEXT NOT NULL, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS nodes_card ON nodes(card_id, seq);
CREATE INDEX IF NOT EXISTS nodes_parent ON nodes(parent_id);
CREATE TABLE IF NOT EXISTS node_actions (
  id TEXT PRIMARY KEY, node_id TEXT NOT NULL REFERENCES nodes(id) ON DELETE CASCADE,
  card_id TEXT NOT NULL REFERENCES cards(id) ON DELETE CASCADE, actor TEXT NOT NULL, type TEXT NOT NULL,
  payload_json TEXT NOT NULL DEFAULT '{}', created_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS actions_card ON node_actions(card_id, created_at);
CREATE TABLE IF NOT EXISTS memories (
  id TEXT PRIMARY KEY, kind TEXT NOT NULL, scope TEXT NOT NULL, project TEXT, title TEXT NOT NULL,
  body TEXT NOT NULL, pinned INTEGER NOT NULL DEFAULT 0, status TEXT NOT NULL DEFAULT 'active',
  superseded_by TEXT, source_node_id TEXT, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS events (
  seq INTEGER PRIMARY KEY AUTOINCREMENT, type TEXT NOT NULL, data_json TEXT NOT NULL, created_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS push_subscriptions (
  endpoint TEXT PRIMARY KEY, keys_json TEXT NOT NULL, created_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS skills (
  name TEXT PRIMARY KEY,
  description TEXT NOT NULL DEFAULT '',
  source TEXT NOT NULL DEFAULT 'claude',
  path TEXT,
  updated_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS bots (
  id TEXT PRIMARY KEY, slug TEXT NOT NULL UNIQUE, name TEXT NOT NULL, avatar_url TEXT, job TEXT NOT NULL DEFAULT '',
  instructions TEXT NOT NULL DEFAULT '', kind TEXT NOT NULL DEFAULT 'claude', model TEXT, effort TEXT,
  projects_json TEXT NOT NULL DEFAULT '[]', chat_session_id TEXT, workspace_path TEXT NOT NULL, archived_at INTEGER,
  created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS automations (
  id TEXT PRIMARY KEY, bot_id TEXT NOT NULL REFERENCES bots(id) ON DELETE CASCADE, title TEXT NOT NULL, prompt TEXT NOT NULL,
  schedule TEXT NOT NULL, notify TEXT NOT NULL DEFAULT 'relevant', enabled INTEGER NOT NULL DEFAULT 1, next_run_at INTEGER,
  last_run_at INTEGER, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS automations_due ON automations(enabled, next_run_at);
CREATE TABLE IF NOT EXISTS runs (
  id TEXT PRIMARY KEY, bot_id TEXT NOT NULL REFERENCES bots(id) ON DELETE CASCADE,
  automation_id TEXT REFERENCES automations(id) ON DELETE SET NULL, session_id TEXT, status TEXT NOT NULL DEFAULT 'running',
  summary TEXT NOT NULL DEFAULT '', notify INTEGER NOT NULL DEFAULT 0, started_at INTEGER NOT NULL, finished_at INTEGER
);
CREATE INDEX IF NOT EXISTS runs_bot ON runs(bot_id, started_at);
CREATE INDEX IF NOT EXISTS runs_status ON runs(status);
CREATE TABLE IF NOT EXISTS notifications (
  id TEXT PRIMARY KEY, kind TEXT NOT NULL, bot_id TEXT REFERENCES bots(id) ON DELETE SET NULL,
  run_id TEXT REFERENCES runs(id) ON DELETE SET NULL, title TEXT NOT NULL, body TEXT NOT NULL DEFAULT '', link TEXT,
  read_at INTEGER, created_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS notifications_unread ON notifications(read_at, created_at);
CREATE VIRTUAL TABLE IF NOT EXISTS chunks_fts USING fts5(
  owner_type UNINDEXED, owner_id UNINDEXED, card_id UNINDEXED, project UNINDEXED, kind UNINDEXED,
  created_at UNINDEXED, title, body, tokenize = 'unicode61 remove_diacritics 2'
);
`;

export function openDb(path = DB_PATH): Database {
  if (path !== ":memory:") mkdirSync(dirname(path), { recursive: true });
  const db = new Database(path, { create: true, strict: true });
  db.exec("PRAGMA journal_mode = WAL; PRAGMA foreign_keys = ON; PRAGMA busy_timeout = 10000;");
  db.exec(SCHEMA);
  const memCols = (db.query("PRAGMA table_info(memories)").all() as { name: string }[]).map((c) => c.name);
  if (!memCols.includes("bot")) db.exec("ALTER TABLE memories ADD COLUMN bot TEXT");
  db.exec("CREATE INDEX IF NOT EXISTS memories_bot ON memories(bot, status)");
  return db;
}

type Row = Record<string, unknown>;
const parse = <T>(s: unknown, fallback: T): T => (typeof s === "string" && s ? (JSON.parse(s) as T) : fallback);
const USER: Actor = { kind: "user", name: "user" };

const toProject = (r: Row): Project => ({
  id: r.id as string, name: r.name as string, repo_url: (r.repo_url as string) ?? null,
  default_host: (r.default_host as string) ?? null, meta_json: parse(r.meta_json, {}), updated_at: r.updated_at as number,
});
const toCard = (r: Row): Card => ({
  id: r.id as string, number: r.number as number, project: (r.project as string) ?? null, title: r.title as string,
  summary: r.summary as string, stage: r.stage as Card["stage"], checkout: parse(r.checkout_json, null),
  created_by: parse(r.created_by_json, USER), created_at: r.created_at as number, updated_at: r.updated_at as number,
  archived_at: (r.archived_at as number) ?? null,
});
const toNode = (r: Row): Node => ({
  id: r.id as string, card_id: r.card_id as string, parent_id: (r.parent_id as string) ?? null, seq: r.seq as number,
  kind: r.kind as Node["kind"], title: r.title as string, summary: r.summary as string, status: r.status as Node["status"],
  body_md: (r.body_md as string) ?? null, data_json: parse(r.data_json, {}), r2_prefix: (r.r2_prefix as string) ?? null,
  artifact_url: (r.artifact_url as string) ?? null, session_host: (r.session_host as string) ?? null,
  session_id: (r.session_id as string) ?? null, created_by: parse(r.created_by_json, USER),
  created_at: r.created_at as number, updated_at: r.updated_at as number,
});
const toAction = (r: Row): NodeAction => ({
  id: r.id as string, node_id: r.node_id as string, card_id: r.card_id as string, actor: r.actor as string,
  type: r.type as NodeAction["type"], payload: parse(r.payload_json, {}), created_at: r.created_at as number,
});
const toMemory = (r: Row): Memory => ({
  id: r.id as string, kind: r.kind as Memory["kind"], scope: r.scope as Memory["scope"], project: (r.project as string) ?? null,
  title: r.title as string, body: r.body as string, pinned: !!r.pinned, status: r.status as Memory["status"],
  superseded_by: (r.superseded_by as string) ?? null, source_node_id: (r.source_node_id as string) ?? null,
  bot: (r.bot as string) ?? null, created_at: r.created_at as number, updated_at: r.updated_at as number,
});
const toBot = (r: Row): Bot => ({
  id: r.id as string, slug: r.slug as string, name: r.name as string, avatar_url: (r.avatar_url as string) ?? null,
  job: r.job as string, instructions: r.instructions as string, kind: r.kind as Bot["kind"], model: (r.model as string) ?? null,
  effort: (r.effort as string) ?? null, projects: parse(r.projects_json, []), chat_session_id: (r.chat_session_id as string) ?? null,
  workspace_path: r.workspace_path as string, project: basename(r.workspace_path as string), archived_at: (r.archived_at as number) ?? null,
  created_at: r.created_at as number, updated_at: r.updated_at as number,
});
const toAutomation = (r: Row): Automation => ({
  id: r.id as string, bot_id: r.bot_id as string, title: r.title as string, prompt: r.prompt as string,
  schedule: r.schedule as string, notify: r.notify as NotifyMode, enabled: !!r.enabled,
  next_run_at: (r.next_run_at as number) ?? null, last_run_at: (r.last_run_at as number) ?? null,
  created_at: r.created_at as number, updated_at: r.updated_at as number,
});
const toRun = (r: Row): Run => ({
  id: r.id as string, bot_id: r.bot_id as string, automation_id: (r.automation_id as string) ?? null,
  session_id: (r.session_id as string) ?? null, status: r.status as Run["status"], summary: r.summary as string,
  notify: !!r.notify, started_at: r.started_at as number, finished_at: (r.finished_at as number) ?? null,
});
const toNotification = (r: Row): Notification => ({
  id: r.id as string, kind: r.kind as NotificationKind, bot_id: (r.bot_id as string) ?? null, run_id: (r.run_id as string) ?? null,
  title: r.title as string, body: r.body as string, link: (r.link as string) ?? null, read_at: (r.read_at as number) ?? null,
  created_at: r.created_at as number,
});

const sets = (p: Record<string, unknown>, keys: readonly string[]) => {
  const cols: string[] = [];
  const args: (string | number | null)[] = [];
  for (const k of keys) if (p[k] !== undefined) { cols.push(`${k} = ?`); args.push((p[k] as string | number | null) ?? null); }
  return { cols, args };
};

/** The columns a session's Home link needs from a node. */
export type AuthoredNode = Pick<Node, "id" | "card_id" | "kind" | "title" | "summary" | "status" | "artifact_url" | "session_id" | "created_by">;

export class Store {
  constructor(readonly db: Database) {}

  setting(key: string, make: () => string): string {
    const row = this.db.query("SELECT value FROM settings WHERE key = ?").get(key) as Row | null;
    if (row) return row.value as string;
    const value = make();
    this.db.query("INSERT INTO settings (key, value) VALUES (?, ?)").run(key, value);
    return value;
  }

  emit(type: SseEventType, data: unknown): void {
    this.db.query("INSERT INTO events (type, data_json, created_at) VALUES (?, ?, ?)").run(type, JSON.stringify(data), Date.now());
  }

  eventsSince(seq: number, limit = 200): { seq: number; type: string; data: unknown }[] {
    return (this.db.query("SELECT * FROM events WHERE seq > ? ORDER BY seq LIMIT ?").all(seq, limit) as Row[]).map((r) => ({
      seq: r.seq as number, type: r.type as string, data: JSON.parse(r.data_json as string),
    }));
  }

  lastEventSeq(): number {
    return ((this.db.query("SELECT MAX(seq) AS s FROM events").get() as Row).s as number) ?? 0;
  }

  private index(ownerType: "card" | "node" | "memory", ownerId: string, cardId: string | null, project: string | null,
    kind: string, createdAt: number, title: string, body: string): void {
    this.db.query("DELETE FROM chunks_fts WHERE owner_id = ?").run(ownerId);
    this.db.query(
      "INSERT INTO chunks_fts (owner_type, owner_id, card_id, project, kind, created_at, title, body) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
    ).run(ownerType, ownerId, cardId, project, kind, createdAt, title, body);
  }

  listProjects(): Project[] {
    return (this.db.query("SELECT * FROM projects ORDER BY name").all() as Row[]).map(toProject);
  }

  upsertProject(p: { name: string; repo_url?: string; default_host?: string; meta_json?: Record<string, unknown> }): Project {
    const now = Date.now();
    this.db.query(`INSERT INTO projects (id, name, repo_url, default_host, meta_json, updated_at) VALUES (?, ?, ?, ?, ?, ?)
      ON CONFLICT(name) DO UPDATE SET repo_url = COALESCE(excluded.repo_url, repo_url),
      default_host = COALESCE(excluded.default_host, default_host), meta_json = excluded.meta_json, updated_at = excluded.updated_at`)
      .run(ulid(), p.name, p.repo_url ?? null, p.default_host ?? null, JSON.stringify(p.meta_json ?? {}), now);
    return toProject(this.db.query("SELECT * FROM projects WHERE name = ?").get(p.name) as Row);
  }

  getCard(ref: string): Card | null {
    const m = /^#?(\d+)$/.exec(ref);
    const row = m
      ? this.db.query("SELECT * FROM cards WHERE number = ?").get(Number(m[1]))
      : this.db.query("SELECT * FROM cards WHERE id = ?").get(ref);
    return row ? toCard(row as Row) : null;
  }

  listCards(f: { project?: string; stage?: string; includeArchived?: boolean; hasDecisions?: boolean }): CardWithCounts[] {
    const where: string[] = [];
    const args: (string | number)[] = [];
    if (f.project) { where.push("c.project = ?"); args.push(f.project); }
    if (f.stage) { where.push("c.stage = ?"); args.push(f.stage); }
    if (!f.includeArchived) where.push("c.archived_at IS NULL");
    if (f.hasDecisions) where.push("EXISTS (SELECT 1 FROM nodes n WHERE n.card_id = c.id AND n.kind = 'decision')");
    const rows = this.db.query(`SELECT c.*,
        (SELECT COUNT(*) FROM nodes n WHERE n.card_id = c.id) AS node_count,
        (SELECT COUNT(*) FROM nodes n WHERE n.card_id = c.id AND n.status = 'needs') AS needs_count,
        (SELECT COUNT(*) FROM nodes n WHERE n.card_id = c.id AND n.status = 'running') AS running_count,
        (SELECT COUNT(*) FROM nodes n WHERE n.card_id = c.id AND n.kind = 'decision') AS decision_count
      FROM cards c ${where.length ? "WHERE " + where.join(" AND ") : ""} ORDER BY c.updated_at DESC`).all(...args) as Row[];
    return rows.map((r) => ({
      ...toCard(r), node_count: r.node_count as number, needs_count: r.needs_count as number, running_count: r.running_count as number,
      decision_count: r.decision_count as number,
    }));
  }

  private indexCard(c: Card): void {
    this.index("card", c.id, c.id, c.project, "card", c.created_at, c.title, c.summary);
  }

  createCard(input: { id?: string; project?: string; title: string; summary?: string; stage?: Card["stage"];
    checkout?: Card["checkout"]; created_by?: Actor }): Card {
    if (input.id) { const existing = this.getCard(input.id); if (existing) return existing; }
    const now = Date.now();
    const id = input.id ?? ulid();
    const number = (((this.db.query("SELECT MAX(number) AS n FROM cards").get() as Row).n as number) ?? 0) + 1;
    this.db.query(`INSERT INTO cards (id, number, project, title, summary, stage, checkout_json, created_by_json, created_at, updated_at)
      VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)`).run(id, number, input.project ?? null, input.title, input.summary ?? "",
      input.stage ?? "backlog", input.checkout ? JSON.stringify(input.checkout) : null, JSON.stringify(input.created_by ?? USER), now, now);
    return this.cardChanged(id);
  }

  ensureCard(input: { card_id?: string; project?: string; title: string; checkout?: Card["checkout"]; created_by?: Actor }) {
    const byId = input.card_id ? this.getCard(input.card_id) : null;
    if (byId) return { card: byId, created: false };
    const byTitle = this.db.query(
      "SELECT * FROM cards WHERE title = ? AND project IS ? AND archived_at IS NULL ORDER BY created_at DESC LIMIT 1",
    ).get(input.title, input.project ?? null) as Row | null;
    if (byTitle) return { card: toCard(byTitle), created: false };
    return { card: this.createCard({ ...input, id: input.card_id && !/^#?\d+$/.test(input.card_id) ? input.card_id : undefined }), created: true };
  }

  patchCard(id: string, p: { title?: string; summary?: string; stage?: string; project?: string | null; archived_at?: number | null }): Card {
    const sets: string[] = [];
    const args: (string | number | null)[] = [];
    for (const k of ["title", "summary", "stage", "project", "archived_at"] as const) {
      if (p[k] !== undefined) { sets.push(`${k} = ?`); args.push(p[k] ?? null); }
    }
    sets.push("updated_at = ?");
    args.push(Date.now(), id);
    this.db.query(`UPDATE cards SET ${sets.join(", ")} WHERE id = ?`).run(...args);
    return this.cardChanged(id);
  }

  private cardChanged(id: string): Card {
    const card = this.getCard(id)!;
    this.indexCard(card);
    this.emit("card.upsert", card);
    return card;
  }

  private touchCard(id: string): void {
    this.db.query("UPDATE cards SET updated_at = ? WHERE id = ?").run(Date.now(), id);
  }

  getNode(id: string): Node | null {
    const row = this.db.query("SELECT * FROM nodes WHERE id = ?").get(id) as Row | null;
    return row ? toNode(row) : null;
  }

  cardNodes(cardId: string): Node[] {
    return (this.db.query("SELECT * FROM nodes WHERE card_id = ? ORDER BY seq").all(cardId) as Row[]).map(toNode);
  }

  childNodes(id: string): Node[] {
    return (this.db.query("SELECT * FROM nodes WHERE parent_id = ? ORDER BY seq").all(id) as Row[]).map(toNode);
  }

  sessionNodes(): Node[] {
    return (this.db.query("SELECT * FROM nodes WHERE kind = 'session' AND session_id IS NOT NULL").all() as Row[]).map(toNode);
  }

  /**
   * Every node on a live card that can show as a session's Home link, with the actor that created its card, for
   * attributing work to sessions. Only the link columns are read: this runs on every lineage poll.
   */
  authoredNodes(): { node: AuthoredNode; card_by: Actor }[] {
    return (this.db.query(`SELECT n.id, n.card_id, n.kind, n.title, substr(n.summary, 1, 240) AS summary, n.status, n.artifact_url,
      n.session_id, n.created_by_json, c.created_by_json AS card_by_json FROM nodes n JOIN cards c ON c.id = n.card_id
      WHERE c.archived_at IS NULL AND (n.kind IN ('recap', 'ticket', 'decision', 'plan') OR n.artifact_url IS NOT NULL)
      ORDER BY n.card_id, n.seq`).all() as Row[])
      .map((r) => ({
        node: { id: r.id as string, card_id: r.card_id as string, kind: r.kind as Node["kind"], title: r.title as string,
          summary: (r.summary as string) ?? "", status: r.status as Node["status"], artifact_url: (r.artifact_url as string) ?? null,
          session_id: (r.session_id as string) ?? null, created_by: parse(r.created_by_json, USER) },
        card_by: parse(r.card_by_json, USER),
      }));
  }

  nodeBySession(sessionId: string): Node | null {
    const row = this.db.query("SELECT * FROM nodes WHERE kind = 'session' AND session_id = ? ORDER BY created_at DESC LIMIT 1").get(sessionId) as Row | null;
    return row ? toNode(row) : null;
  }

  recentNodes(project?: string, limit = 20): Node[] {
    const rows = project
      ? this.db.query("SELECT n.* FROM nodes n JOIN cards c ON c.id = n.card_id WHERE c.project = ? ORDER BY n.updated_at DESC LIMIT ?").all(project, limit)
      : this.db.query("SELECT * FROM nodes ORDER BY updated_at DESC LIMIT ?").all(limit);
    return (rows as Row[]).map(toNode);
  }

  createNode(cardId: string, input: { id?: string; parent_id?: string | null; kind: Node["kind"]; title: string; summary?: string;
    status?: Node["status"]; body_md?: string; data_json?: Record<string, unknown>; r2_prefix?: string; artifact_url?: string;
    session_host?: string; session_id?: string; created_by?: Actor }): Node {
    if (input.id) { const existing = this.getNode(input.id); if (existing) return existing; }
    const now = Date.now();
    const id = input.id ?? ulid();
    const seq = (((this.db.query("SELECT MAX(seq) AS s FROM nodes WHERE card_id = ?").get(cardId) as Row).s as number) ?? 0) + 1;
    this.db.query(`INSERT INTO nodes (id, card_id, parent_id, seq, kind, title, summary, status, body_md, data_json, r2_prefix,
      artifact_url, session_host, session_id, created_by_json, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)`)
      .run(id, cardId, input.parent_id ?? null, seq, input.kind, input.title, input.summary ?? "", input.status ?? "todo",
        input.body_md ?? null, JSON.stringify(input.data_json ?? {}), input.r2_prefix ?? null, input.artifact_url ?? null,
        input.session_host ?? null, input.session_id ?? null, JSON.stringify(input.created_by ?? USER), now, now);
    return this.nodeChanged(id);
  }

  patchNode(id: string, p: { title?: string; summary?: string; status?: string; body_md?: string | null;
    data_json?: Record<string, unknown>; r2_prefix?: string; artifact_url?: string; session_host?: string; session_id?: string }): Node {
    const sets: string[] = [];
    const args: (string | number | null)[] = [];
    for (const k of ["title", "summary", "status", "body_md", "r2_prefix", "artifact_url", "session_host", "session_id"] as const) {
      if (p[k] !== undefined) { sets.push(`${k} = ?`); args.push(p[k] ?? null); }
    }
    if (p.data_json !== undefined) { sets.push("data_json = ?"); args.push(JSON.stringify(p.data_json)); }
    sets.push("updated_at = ?");
    args.push(Date.now(), id);
    this.db.query(`UPDATE nodes SET ${sets.join(", ")} WHERE id = ?`).run(...args);
    return this.nodeChanged(id);
  }

  private nodeChanged(id: string): Node {
    const node = this.getNode(id)!;
    const card = this.getCard(node.card_id)!;
    this.touchCard(card.id);
    this.index("node", node.id, card.id, card.project, node.kind, node.created_at, node.title,
      [node.summary, node.body_md ?? ""].join("\n"));
    this.emit("node.upsert", node);
    return node;
  }

  cardActions(cardId: string): NodeAction[] {
    return (this.db.query("SELECT * FROM node_actions WHERE card_id = ? ORDER BY created_at").all(cardId) as Row[]).map(toAction);
  }

  nodeActions(nodeId: string): NodeAction[] {
    return (this.db.query("SELECT * FROM node_actions WHERE node_id = ? ORDER BY created_at").all(nodeId) as Row[]).map(toAction);
  }

  createAction(node: Node, input: { id?: string; actor?: string; type: NodeAction["type"]; payload: Record<string, unknown> }): NodeAction {
    const existing = input.id ? this.db.query("SELECT * FROM node_actions WHERE id = ?").get(input.id) as Row | null : null;
    if (existing) return toAction(existing);
    const action: NodeAction = {
      id: input.id ?? ulid(), node_id: node.id, card_id: node.card_id, actor: input.actor ?? "user",
      type: input.type, payload: input.payload, created_at: Date.now(),
    };
    this.db.query("INSERT INTO node_actions (id, node_id, card_id, actor, type, payload_json, created_at) VALUES (?, ?, ?, ?, ?, ?, ?)")
      .run(action.id, action.node_id, action.card_id, action.actor, action.type, JSON.stringify(action.payload), action.created_at);
    this.touchCard(node.card_id);
    this.emit("action.created", action);
    return action;
  }

  getMemory(id: string): Memory | null {
    const row = this.db.query("SELECT * FROM memories WHERE id = ?").get(id) as Row | null;
    return row ? toMemory(row) : null;
  }

  listMemories(f: { project?: string; kind?: string; pinned?: boolean; status?: string; bot?: string }): Memory[] {
    const where = ["status = ?"];
    const args: (string | number)[] = [f.status ?? "active"];
    if (f.bot) { where.push("scope = 'bot' AND bot = ?"); args.push(f.bot); }
    else where.push("scope != 'bot'");
    if (f.project) { where.push("(project = ? OR scope = 'global')"); args.push(f.project); }
    if (f.kind) { where.push("kind = ?"); args.push(f.kind); }
    if (f.pinned !== undefined) { where.push("pinned = ?"); args.push(f.pinned ? 1 : 0); }
    return (this.db.query(`SELECT * FROM memories WHERE ${where.join(" AND ")} ORDER BY pinned DESC, updated_at DESC`)
      .all(...args) as Row[]).map(toMemory);
  }

  createMemory(input: { id?: string; kind: Memory["kind"]; scope: Memory["scope"]; project?: string | null; title: string;
    body: string; pinned?: boolean; source_node_id?: string | null; bot?: string | null }): Memory {
    if (input.id) { const existing = this.getMemory(input.id); if (existing) return existing; }
    const now = Date.now();
    const id = input.id ?? ulid();
    this.db.query(`INSERT INTO memories (id, kind, scope, project, title, body, pinned, status, source_node_id, bot, created_at, updated_at)
      VALUES (?, ?, ?, ?, ?, ?, ?, 'active', ?, ?, ?, ?)`).run(id, input.kind, input.scope, input.project ?? null, input.title,
      input.body, input.pinned ? 1 : 0, input.source_node_id ?? null, input.bot ?? null, now, now);
    return this.memoryChanged(id);
  }

  supersedeMemory(id: string, input: { title: string; body: string; kind?: Memory["kind"] }): { old: Memory; next: Memory } | null {
    const old = this.getMemory(id);
    if (!old) return null;
    return this.db.transaction(() => {
      const next = this.createMemory({ kind: input.kind ?? old.kind, scope: old.scope, project: old.project, title: input.title,
        body: input.body, pinned: old.pinned, source_node_id: old.source_node_id, bot: old.bot });
      this.db.query("UPDATE memories SET status = 'superseded', superseded_by = ?, updated_at = ? WHERE id = ?").run(next.id, Date.now(), id);
      this.db.query("DELETE FROM chunks_fts WHERE owner_id = ?").run(id);
      const updated = this.getMemory(id)!;
      this.emit("memory.upsert", updated);
      return { old: updated, next };
    })();
  }

  private memoryChanged(id: string): Memory {
    const m = this.getMemory(id)!;
    const node = m.source_node_id ? this.getNode(m.source_node_id) : null;
    this.index("memory", m.id, node?.card_id ?? null, m.project, m.kind, m.created_at, m.title, m.body);
    this.emit("memory.upsert", m);
    return m;
  }

  archiveCard(id: string, archived: boolean): Card {
    const card = this.getCard(id)!;
    if (archived === (card.archived_at !== null)) return card;
    return this.patchCard(id, { archived_at: archived ? Date.now() : null });
  }

  deleteCard(id: string): boolean {
    const card = this.getCard(id);
    if (!card) return false;
    this.db.transaction(() => {
      this.db.query("DELETE FROM chunks_fts WHERE owner_id = ? OR (card_id = ? AND owner_type != 'memory')").run(card.id, card.id);
      this.db.query("DELETE FROM cards WHERE id = ?").run(card.id);
      this.emit("card.deleted", { id: card.id, number: card.number, project: card.project });
    })();
    return true;
  }

  deleteNode(id: string): string[] {
    const root = this.getNode(id);
    if (!root) return [];
    const ids = (this.db.query(`WITH RECURSIVE sub(id) AS (SELECT ? UNION SELECT n.id FROM nodes n JOIN sub ON n.parent_id = sub.id)
      SELECT id FROM sub`).all(root.id) as Row[]).map((r) => r.id as string);
    this.db.transaction(() => {
      for (const nid of ids) {
        this.db.query("DELETE FROM chunks_fts WHERE owner_id = ?").run(nid);
        this.db.query("DELETE FROM nodes WHERE id = ?").run(nid);
      }
      this.touchCard(root.card_id);
      this.emit("node.deleted", { id: root.id, card_id: root.card_id, ids });
    })();
    return ids;
  }

  deleteMemory(id: string): Memory | null {
    const m = this.getMemory(id);
    if (!m) return null;
    if (m.status === "deleted") return m;
    this.db.query("UPDATE memories SET status = 'deleted', updated_at = ? WHERE id = ?").run(Date.now(), id);
    this.db.query("DELETE FROM chunks_fts WHERE owner_id = ?").run(id);
    const updated = this.getMemory(id)!;
    this.emit("memory.deleted", updated);
    this.emit("memory.upsert", updated);
    return updated;
  }

  deleteProject(name: string): boolean {
    return this.db.query("DELETE FROM projects WHERE name = ?").run(name).changes > 0;
  }

  search(f: { q: string; project?: string; kind?: string; limit?: number }) {
    const terms = f.q.match(/[\p{L}\p{N}_]+/gu) ?? [];
    if (!terms.length) return [];
    const match = terms.map((t) => `"${t}"*`).join(" ");
    const where = ["chunks_fts MATCH ?"];
    const args: (string | number)[] = [match];
    if (f.project) { where.push("project = ?"); args.push(f.project); }
    if (f.kind) { where.push("(kind = ? OR owner_type = ?)"); args.push(f.kind, f.kind); }
    args.push(Math.min(f.limit ?? 20, 100));
    const rows = this.db.query(`SELECT owner_type, owner_id, card_id, project, title, created_at,
        snippet(chunks_fts, 7, '[', ']', '…', 16) AS snippet, -bm25(chunks_fts) AS score
      FROM chunks_fts WHERE ${where.join(" AND ")} ORDER BY bm25(chunks_fts) LIMIT ?`).all(...args) as Row[];
    return rows.map((r) => ({
      owner_type: r.owner_type as "card" | "node" | "memory", owner_id: r.owner_id as string, card_id: (r.card_id as string) ?? null,
      project: (r.project as string) ?? null, title: r.title as string, snippet: (r.snippet as string) || "",
      score: r.score as number, created_at: Number(r.created_at),
    }));
  }

  syncSkills(items: { name: string; description: string; source: string; path: string }[]): number {
    const now = Date.now();
    this.db.transaction(() => {
      const stmt = this.db.query(`INSERT INTO skills (name, description, source, path, updated_at)
        VALUES (?, ?, ?, ?, ?)
        ON CONFLICT(name) DO UPDATE SET description=excluded.description, source=excluded.source, path=excluded.path, updated_at=excluded.updated_at`);
      for (const s of items) stmt.run(s.name, s.description, s.source, s.path, now);
    })();
    return items.length;
  }

  listSkills(q?: string): { name: string; description: string; source: string; path: string | null; updated_at: number }[] {
    const query = q?.trim().toLowerCase();
    const rows = (query
      ? this.db.query("SELECT * FROM skills WHERE lower(name) LIKE ? OR lower(description) LIKE ? ORDER BY name ASC LIMIT 250").all(`%${query}%`, `%${query}%`)
      : this.db.query("SELECT * FROM skills ORDER BY name ASC").all()) as Row[];
    return rows.map((r) => ({
      name: r.name as string,
      description: r.description as string,
      source: r.source as string,
      path: (r.path as string) ?? null,
      updated_at: Number(r.updated_at),
    }));
  }

  getBot(ref: string): Bot | null {
    const row = this.db.query("SELECT * FROM bots WHERE id = ? OR slug = ?").get(ref, ref) as Row | null;
    return row ? toBot(row) : null;
  }

  listBots(f: { includeArchived?: boolean } = {}): Bot[] {
    const where = f.includeArchived ? "" : "WHERE archived_at IS NULL";
    return (this.db.query(`SELECT * FROM bots ${where} ORDER BY name`).all() as Row[]).map(toBot);
  }

  uniqueBotSlug(name: string): string {
    const base = name.normalize("NFKD").replace(/[\u0300-\u036f]/g, "").toLowerCase().replace(/[^a-z0-9]+/g, "-")
      .replace(/^-+|-+$/g, "").slice(0, 40) || "bot";
    let slug = base;
    const taken = (s: string) => this.db.query("SELECT 1 FROM bots WHERE slug = ? UNION SELECT 1 FROM projects WHERE name = ?").get(s, s);
    for (let i = 2; taken(slug); i++) slug = `${base}-${i}`;
    return slug;
  }

  createBot(input: { id?: string; slug: string; name: string; avatar_url?: string | null; job: string; instructions: string;
    kind: Bot["kind"]; model: string | null; effort: string | null; projects: string[]; workspace_path: string }): Bot {
    const now = Date.now();
    const id = input.id ?? ulid();
    this.db.query(`INSERT INTO bots (id, slug, name, avatar_url, job, instructions, kind, model, effort, projects_json, workspace_path,
      created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)`).run(id, input.slug, input.name, input.avatar_url ?? null,
      input.job, input.instructions, input.kind, input.model, input.effort, JSON.stringify(input.projects), input.workspace_path, now, now);
    return this.botChanged(id);
  }

  patchBot(id: string, p: { name?: string; avatar_url?: string | null; job?: string; instructions?: string; kind?: Bot["kind"];
    model?: string | null; effort?: string | null; projects?: string[]; chat_session_id?: string | null; archived_at?: number | null }): Bot {
    const { cols, args } = sets(p, ["name", "avatar_url", "job", "instructions", "kind", "model", "effort", "chat_session_id", "archived_at"]);
    if (p.projects !== undefined) { cols.push("projects_json = ?"); args.push(JSON.stringify(p.projects)); }
    cols.push("updated_at = ?");
    args.push(Date.now(), id);
    this.db.query(`UPDATE bots SET ${cols.join(", ")} WHERE id = ?`).run(...args);
    return this.botChanged(id);
  }

  deleteBot(id: string): boolean {
    const bot = this.getBot(id);
    if (!bot) return false;
    this.db.transaction(() => {
      this.db.query("DELETE FROM bots WHERE id = ?").run(bot.id);
      this.emit("bot.deleted", { id: bot.id, slug: bot.slug });
    })();
    return true;
  }

  private botChanged(id: string): Bot {
    const bot = this.getBot(id)!;
    this.emit("bot.upsert", bot);
    return bot;
  }

  getAutomation(id: string): Automation | null {
    const row = this.db.query("SELECT * FROM automations WHERE id = ?").get(id) as Row | null;
    return row ? toAutomation(row) : null;
  }

  listAutomations(botId: string): Automation[] {
    return (this.db.query("SELECT * FROM automations WHERE bot_id = ? ORDER BY created_at").all(botId) as Row[]).map(toAutomation);
  }

  /** Enabled automations of live bots whose next run is at or before `now`. */
  dueAutomations(now: number): Automation[] {
    return (this.db.query(`SELECT a.* FROM automations a JOIN bots b ON b.id = a.bot_id
      WHERE a.enabled = 1 AND b.archived_at IS NULL AND a.next_run_at IS NOT NULL AND a.next_run_at <= ? ORDER BY a.next_run_at`)
      .all(now) as Row[]).map(toAutomation);
  }

  createAutomation(botId: string, input: { title: string; prompt: string; schedule: string; notify?: NotifyMode; enabled?: boolean;
    next_run_at: number | null }): Automation {
    const now = Date.now();
    const id = ulid();
    this.db.query(`INSERT INTO automations (id, bot_id, title, prompt, schedule, notify, enabled, next_run_at, created_at, updated_at)
      VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)`).run(id, botId, input.title, input.prompt, input.schedule, input.notify ?? "relevant",
      input.enabled === false ? 0 : 1, input.next_run_at, now, now);
    return this.automationChanged(id);
  }

  patchAutomation(id: string, p: { title?: string; prompt?: string; schedule?: string; notify?: NotifyMode; enabled?: boolean;
    next_run_at?: number | null; last_run_at?: number | null }): Automation {
    const { cols, args } = sets({ ...p, enabled: p.enabled === undefined ? undefined : p.enabled ? 1 : 0 },
      ["title", "prompt", "schedule", "notify", "enabled", "next_run_at", "last_run_at"]);
    cols.push("updated_at = ?");
    args.push(Date.now(), id);
    this.db.query(`UPDATE automations SET ${cols.join(", ")} WHERE id = ?`).run(...args);
    return this.automationChanged(id);
  }

  deleteAutomation(id: string): boolean {
    const a = this.getAutomation(id);
    if (!a) return false;
    this.db.query("DELETE FROM automations WHERE id = ?").run(id);
    this.emit("automation.deleted", { id, bot_id: a.bot_id });
    return true;
  }

  private automationChanged(id: string): Automation {
    const a = this.getAutomation(id)!;
    this.emit("automation.upsert", a);
    return a;
  }

  getRun(id: string): Run | null {
    const row = this.db.query("SELECT * FROM runs WHERE id = ?").get(id) as Row | null;
    return row ? toRun(row) : null;
  }

  listRuns(botId: string, limit = 20): Run[] {
    return (this.db.query("SELECT * FROM runs WHERE bot_id = ? ORDER BY started_at DESC, id DESC LIMIT ?").all(botId, limit) as Row[]).map(toRun);
  }

  runningRuns(): Run[] {
    return (this.db.query("SELECT * FROM runs WHERE status = 'running' ORDER BY started_at").all() as Row[]).map(toRun);
  }

  createRun(input: { bot_id: string; automation_id: string | null; started_at?: number }): Run {
    const id = ulid();
    this.db.query("INSERT INTO runs (id, bot_id, automation_id, status, started_at) VALUES (?, ?, ?, 'running', ?)")
      .run(id, input.bot_id, input.automation_id, input.started_at ?? Date.now());
    return this.runChanged(id);
  }

  patchRun(id: string, p: { session_id?: string | null; status?: Run["status"]; summary?: string; notify?: boolean; finished_at?: number | null }): Run {
    const { cols, args } = sets({ ...p, notify: p.notify === undefined ? undefined : p.notify ? 1 : 0 },
      ["session_id", "status", "summary", "notify", "finished_at"]);
    if (!cols.length) return this.getRun(id)!;
    args.push(id);
    this.db.query(`UPDATE runs SET ${cols.join(", ")} WHERE id = ?`).run(...args);
    return this.runChanged(id);
  }

  private runChanged(id: string): Run {
    const run = this.getRun(id)!;
    this.emit("run.upsert", run);
    return run;
  }

  createNotification(input: { kind: NotificationKind; bot_id?: string | null; run_id?: string | null; title: string; body: string;
    link?: string | null }): Notification {
    const id = ulid();
    this.db.query(`INSERT INTO notifications (id, kind, bot_id, run_id, title, body, link, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?)`)
      .run(id, input.kind, input.bot_id ?? null, input.run_id ?? null, input.title, input.body, input.link ?? null, Date.now());
    const n = toNotification(this.db.query("SELECT * FROM notifications WHERE id = ?").get(id) as Row);
    this.emit("notification.created", { notification: n, unread: this.unreadCount() });
    return n;
  }

  listNotifications(f: { unread?: boolean; limit?: number } = {}): Notification[] {
    const where = f.unread ? "WHERE read_at IS NULL" : "";
    return (this.db.query(`SELECT * FROM notifications ${where} ORDER BY created_at DESC, id DESC LIMIT ?`).all(f.limit ?? 100) as Row[])
      .map(toNotification);
  }

  unreadCount(): number {
    return (this.db.query("SELECT COUNT(*) AS n FROM notifications WHERE read_at IS NULL").get() as Row).n as number;
  }

  /** Marks one notification, or every unread one when `id` is omitted; returns the ids it changed. */
  markRead(id?: string): string[] {
    const now = Date.now();
    const rows = (id
      ? this.db.query("UPDATE notifications SET read_at = ? WHERE id = ? AND read_at IS NULL RETURNING id").all(now, id)
      : this.db.query("UPDATE notifications SET read_at = ? WHERE read_at IS NULL RETURNING id").all(now)) as Row[];
    const ids = rows.map((r) => r.id as string);
    if (ids.length) this.emit("notification.read", { ids, unread: this.unreadCount() });
    return ids;
  }

  pushSubscriptions(): { endpoint: string; keys: { p256dh: string; auth: string } }[] {
    return (this.db.query("SELECT * FROM push_subscriptions").all() as Row[]).map((r) => ({
      endpoint: r.endpoint as string, keys: parse(r.keys_json, { p256dh: "", auth: "" }),
    }));
  }

  savePushSubscription(s: { endpoint: string; keys: { p256dh: string; auth: string } }): void {
    this.db.query(`INSERT INTO push_subscriptions (endpoint, keys_json, created_at) VALUES (?, ?, ?)
      ON CONFLICT(endpoint) DO UPDATE SET keys_json = excluded.keys_json`).run(s.endpoint, JSON.stringify(s.keys), Date.now());
  }

  deletePushSubscription(endpoint: string): void {
    this.db.query("DELETE FROM push_subscriptions WHERE endpoint = ?").run(endpoint);
  }
}
