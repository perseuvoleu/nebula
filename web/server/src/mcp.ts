import type { Hono } from "hono";
import { McpServer, WebStandardStreamableHTTPServerTransport, type CallToolResult } from "@modelcontextprotocol/server";
import { z } from "zod";
import { createHash, timingSafeEqual } from "node:crypto";
import type { SpawnRequest as SpawnSchema } from "@nebula/shared";
import type { AgentRow } from "./fleet";
import { GrokFiles, grokBucketFromEnv, type Bucket, type Fetch } from "./grok-files";
import { ROLES } from "./nebula";

type SpawnRequest = z.infer<typeof SpawnSchema>;

export interface AuditLine { tool: string; ref?: string; bytes?: number; ok: boolean; error?: string }

export interface McpConfig {
  token?: string;
  /** Projects spawn, agent_send, agent_approve and agent_archive may touch; "*" is all. */
  projects: string[] | "*";
  bucket: Bucket | null;
  fetch?: Fetch;
  ratePerMinute?: number;
  audit?: (line: AuditLine) => void;
}

/** What the nebula tools call: the same fleet, store and notifier functions the /api/v1 routes use. */
export interface NebulaOps {
  agents(f: { project?: string; host?: string }): Promise<AgentRow[]>;
  resolve(ref: string): Promise<AgentRow>;
  /** True for a fleet host's name or ssh alias, and for `local`. */
  knownHost(host: string): Promise<boolean>;
  read(a: AgentRow, lines?: number): Promise<string>;
  send(a: AgentRow, text: string): Promise<string>;
  approve(a: AgentRow): Promise<string>;
  archive(a: AgentRow, unarchive: boolean): Promise<string>;
  wait(agents: AgentRow[], timeoutS: number, any: boolean): Promise<AgentRow[]>;
  spawn(input: SpawnRequest): Promise<{ status: number; body: Record<string, unknown> }>;
  search(q: string, project?: string): unknown[];
  notify(title: string, body: string): void;
  home: {
    context(project?: string): unknown;
    cards(f: { project?: string; stage?: string }): unknown[];
    cardTree(cardId: string): unknown;
    /** The node, its children and actions, plus an absolute link for an artifact node (the same grant link the web app opens). */
    node(nodeId: string): unknown;
    memories(f: { project?: string; kind?: string; pinned?: boolean }): unknown[];
    notifications(unreadOnly: boolean): unknown;
  };
}

export function mcpConfigFromEnv(env: Record<string, string | undefined> = process.env): McpConfig {
  const projects = env.MCP_GROK_PROJECTS?.trim();
  const token = env.MCP_GROK_TOKEN?.trim() || undefined;
  return {
    token,
    projects: !projects || projects === "*" ? "*" : projects.split(",").map((p) => p.trim()).filter(Boolean),
    bucket: token ? grokBucketFromEnv(env) : null,
  };
}

const digest = (s: string) => createHash("sha256").update(s).digest();
const tokenMatches = (header: string | undefined, token: string) =>
  !!header?.startsWith("Bearer ") && timingSafeEqual(digest(header.slice(7)), digest(token));

class RateLimiter {
  private windows = new Map<string, { start: number; count: number }>();
  constructor(private perMinute: number) {}
  take(key: string, now = Date.now()): boolean {
    const w = this.windows.get(key);
    if (!w || now - w.start >= 60_000) {
      this.windows.set(key, { start: now, count: 1 });
      return true;
    }
    return ++w.count <= this.perMinute;
  }
}

const json = (value: unknown): CallToolResult => ({ content: [{ type: "text", text: JSON.stringify(value, null, 1) }] });
const bytes = (s: string) => Buffer.byteLength(s);
const agentView = ({ id, name, kind, status, dot, project, host, worktree, status_changed_at }: AgentRow) =>
  ({ id, name, kind, status, dot, project, host, worktree, status_changed_at });

function buildServer(cfg: McpConfig, ops: NebulaOps): McpServer {
  const server = new McpServer({ name: "nebula-home", version: "1.0.0" });
  const log = cfg.audit ?? ((line: AuditLine) => console.log(JSON.stringify({ at: new Date().toISOString(), event: "mcp.grok", ...line })));
  const tool = <Shape extends z.ZodRawShape>(name: string, description: string, shape: Shape,
    run: (args: z.infer<z.ZodObject<Shape>>, audit: Omit<AuditLine, "tool" | "ok">) => Promise<CallToolResult>) => {
    server.registerTool(name, { description, inputSchema: z.object(shape) }, async (args: z.infer<z.ZodObject<Shape>>) => {
      const audit: Omit<AuditLine, "tool" | "ok"> = {};
      try {
        const result = await run(args, audit);
        log({ tool: name, ...audit, ok: true });
        return result;
      } catch (err) {
        const error = (err as Error).message || String(err);
        log({ tool: name, ...audit, ok: false, error: error.slice(0, 300) });
        return { content: [{ type: "text", text: error }], isError: true };
      }
    });
  };
  const allowed = (project: string) => cfg.projects === "*" || cfg.projects.includes(project);
  const guard = (project: string) => {
    if (!allowed(project)) throw new Error(`project ${project} is not in MCP_GROK_PROJECTS`);
  };

  if (cfg.bucket) {
    const files = new GrokFiles(cfg.bucket, cfg.fetch);
    const path = z.string().describe("Bucket path like facturi/2026/12/x.pdf; folders take no trailing slash");
    const overwrite = z.boolean().default(false);
    tool("files_list", "List one folder level: subfolders and files with size and date. Paged by cursor.",
      { prefix: z.string().default("").describe("Folder to list; empty for the root"), cursor: z.string().optional() },
      async (a, audit) => { audit.ref = a.prefix; return json(await files.list(a.prefix, a.cursor)); });
    tool("files_read", "Read a file: text as text (first 200 KB), images as image content (up to 5 MB), anything else as a 1-hour link.",
      { path }, async (a, audit) => {
        audit.ref = a.path;
        const r = await files.read(a.path);
        if (r.kind === "image") {
          audit.bytes = Math.floor(r.data.length * 3 / 4);
          return { content: [{ type: "image", data: r.data, mimeType: r.type }] };
        }
        if (r.kind === "text") {
          audit.bytes = bytes(r.text);
          return { content: [{ type: "text", text: r.truncated ? `${r.text}\n\n[truncated at 200 KB; use files_share_link for the whole file]` : r.text }] };
        }
        return json(r);
      });
    tool("files_write", "Write a text file (md, txt, csv, json, xml...). Refuses to replace an existing file unless overwrite is true.",
      { path, text: z.string(), overwrite }, async (a, audit) => {
        audit.ref = a.path;
        audit.bytes = bytes(a.text);
        return json(await files.write(a.path, a.text, a.overwrite));
      });
    tool("files_upload", "Store a binary file from base64 or an https url (max 20 MB, 3 redirects). Allowed: png jpeg webp gif heic pdf txt md csv json xml.",
      { path, base64: z.string().optional(), url: z.string().optional(), content_type: z.string().optional(), overwrite },
      async (a, audit) => {
        audit.ref = a.path;
        const r = await files.upload(a.path, { base64: a.base64, url: a.url, content_type: a.content_type }, a.overwrite);
        audit.bytes = r.size;
        return json(r);
      });
    tool("files_mkdir", "Create a folder, nested ones included (e.g. facturi/2026/12).", { path },
      async (a, audit) => { audit.ref = a.path; return json(await files.mkdir(a.path)); });
    tool("files_move", "Move or rename a file or a whole folder.", { from: path, to: path, overwrite },
      async (a, audit) => { audit.ref = `${a.from} -> ${a.to}`; return json(await files.move(a.from, a.to, a.overwrite)); });
    tool("files_delete", "Delete a file or folder by moving it to .trash/<timestamp>/ (kept 30 days).", { path },
      async (a, audit) => { audit.ref = a.path; return json(await files.delete(a.path)); });
    tool("files_share_link", "A presigned GET link to a file, valid up to 1 hour.",
      { path, ttl_seconds: z.number().int().min(1).max(3600).default(3600) },
      async (a, audit) => { audit.ref = a.path; return json(await files.shareLink(a.path, a.ttl_seconds)); });
  }

  tool("agents_list", "List nebula agents with status, project and host.",
    { project: z.string().optional(), host: z.string().optional() },
    async (a, audit) => { audit.ref = a.project; return json((await ops.agents(a)).map(agentView)); });
  tool("agent_read", "Read an agent's screen (its latest lines).", { ref: z.string().min(1), lines: z.number().int().min(1).max(2000).optional() },
    async (a, audit) => {
      audit.ref = a.ref;
      const agent = await ops.resolve(a.ref);
      const output = await ops.read(agent, a.lines);
      audit.bytes = bytes(output);
      return json({ id: agent.id, project: agent.project, host: agent.host, output });
    });
  tool("agent_send", "Send a message to an agent, as if typed in its prompt.", { ref: z.string().min(1), text: z.string().min(1) },
    async (a, audit) => {
      audit.ref = a.ref;
      audit.bytes = bytes(a.text);
      const agent = await ops.resolve(a.ref);
      guard(agent.project);
      const output = await ops.send(agent, a.text);
      ops.notify(`Grok: send ${agent.name || agent.id}`, a.text.slice(0, 300));
      return json({ ok: true, id: agent.id, output });
    });
  tool("agent_approve", "Approve an agent's pending permission prompt.", { ref: z.string().min(1) },
    async (a, audit) => {
      audit.ref = a.ref;
      const agent = await ops.resolve(a.ref);
      guard(agent.project);
      const output = await ops.approve(agent);
      ops.notify(`Grok: approve ${agent.name || agent.id}`, `${agent.project}@${agent.host}`);
      return json({ ok: true, id: agent.id, output });
    });
  tool("agent_archive", "Archive an agent (hide it from lists), or bring it back with unarchive=true.",
    { ref: z.string().min(1), unarchive: z.boolean().default(false) },
    async (a, audit) => {
      audit.ref = a.ref;
      const agent = await ops.resolve(a.ref);
      guard(agent.project);
      const output = await ops.archive(agent, a.unarchive);
      ops.notify(`Grok: ${a.unarchive ? "unarchive" : "archive"} ${agent.name || agent.id}`, `${agent.project}@${agent.host}`);
      return json({ ok: true, id: agent.id, output });
    });
  tool("agent_wait", "Wait until the agents finish or need input (all of them, or any with any=true).",
    { refs: z.array(z.string().min(1)).min(1).max(20), timeout: z.number().int().min(1).max(300).default(300), any: z.boolean().default(false) },
    async (a, audit) => {
      audit.ref = a.refs.join(",");
      const rows = await Promise.all(a.refs.map((r) => ops.resolve(r)));
      return json((await ops.wait(rows, a.timeout, a.any)).map(agentView));
    });
  const positional = z.string().min(1).refine((s) => !s.startsWith("-"), "must not start with -");
  tool("spawn", "Start a nebula agent on a project with a prompt.", {
    project: positional.refine((s) => !s.includes("@"), "names no host; pass host instead"), prompt: z.string().min(1),
    host: z.string().optional(), role: z.enum(ROLES).default("worker"),
    kind: z.string().optional(), model: z.string().optional(), worktree: positional.optional(), new_worktree: positional.optional(),
  }, async (a, audit) => {
    audit.ref = a.project;
    audit.bytes = bytes(a.prompt);
    guard(a.project);
    if (a.host && !(await ops.knownHost(a.host))) throw new Error(`unknown host ${a.host}`);
    const r = await ops.spawn(a);
    if (r.status >= 400) throw new Error(String(r.body.error ?? `spawn failed (${r.status})`));
    ops.notify(`Grok: spawn ${a.project}`, a.prompt.slice(0, 300));
    return json(r.body.session);
  });
  tool("search", "Search Nebula Home cards, nodes and memories.", { query: z.string().min(1), project: z.string().optional() },
    async (a, audit) => { audit.ref = a.project; return json(ops.search(a.query, a.project)); });
  tool("home_context", "Nebula Home overview: pinned memories, active cards, recent nodes and projects.", { project: z.string().optional() },
    async (a, audit) => { audit.ref = a.project; return json(ops.home.context(a.project)); });
  tool("cards_list", "List Nebula Home cards (work items), optionally by project and stage (backlog, next, doing, review, done).",
    { project: z.string().optional(), stage: z.string().optional() },
    async (a, audit) => { audit.ref = a.project; return json(ops.home.cards(a)); });
  tool("card_tree", "A card with the outline of its nodes (plans, recaps, decisions, sessions...).", { card_id: z.string().min(1) },
    async (a, audit) => { audit.ref = a.card_id; return json(ops.home.cardTree(a.card_id)); });
  tool("node_get", "One node with its body, children and actions; artifact nodes carry a link to open on the phone.", { node_id: z.string().min(1) },
    async (a, audit) => { audit.ref = a.node_id; return json(ops.home.node(a.node_id)); });
  tool("memories_list", "List Nebula Home memories (facts, decisions, preferences, procedures, lessons).",
    { project: z.string().optional(), kind: z.string().optional(), pinned: z.boolean().optional() },
    async (a, audit) => { audit.ref = a.project; return json(ops.home.memories(a)); });
  tool("notifications_list", "List notifications and the unread count.", { unread_only: z.boolean().default(false) },
    async (a) => json(ops.home.notifications(a.unread_only)));
  tool("notify", "Send a push notification to the owner's phone.", { title: z.string().min(1).max(100), body: z.string().max(2000).default("") },
    async (a, audit) => { audit.bytes = bytes(a.body); ops.notify(a.title, a.body); return json({ ok: true }); });

  return server;
}

/** Grok Bot's endpoint: static bearer token, stateless Streamable HTTP, a fresh server per request. */
export function mountMcp(app: Hono, cfg: McpConfig, ops: NebulaOps) {
  const limiter = new RateLimiter(cfg.ratePerMinute ?? 120);
  app.all("/mcp", async (c) => {
    if (!cfg.token) return c.json({ error: "not found" }, 404);
    if (!tokenMatches(c.req.header("authorization"), cfg.token)) return c.json({ error: "unauthorized" }, 401);
    if (!limiter.take("grok")) return c.json({ error: "rate limited" }, 429, { "Retry-After": "60" });
    const server = buildServer(cfg, ops);
    const transport = new WebStandardStreamableHTTPServerTransport({ sessionIdGenerator: undefined, enableJsonResponse: true,
      maxRequestBodySize: 32 * 1024 * 1024 });
    await server.connect(transport);
    return transport.handleRequest(c.req.raw);
  });
}
