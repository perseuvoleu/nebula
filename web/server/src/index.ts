import { Hono, type Context } from "hono";
import { cors } from "hono/cors";
import { streamSSE } from "hono/streaming";
import { HTTPException } from "hono/http-exception";
import { dirname, join, resolve } from "node:path";
import { existsSync, mkdirSync } from "node:fs";
import type { z } from "zod";
import type { Server, ServerWebSocket } from "bun";
import * as S from "@nebula/shared";
import { ulid, type Node } from "@nebula/shared";
import { DB_PATH, openDb, Store } from "./db";
import { createStorage, mimeFor, mintGrant, newGrantSecret, safeRelPath, verifyGrant, type Storage } from "./r2";
import * as nebula from "./nebula";
import { scanLocalSkills } from "./skills";
import { listHosts, termWebsocket, type TermWsData } from "./term";
import { HostOffline, HostSessions, LocalListError, RemoteError, sshNebula, type RemoteSession } from "./hosts";
import { AmbiguousAgent, buildLineage, Fleet, homeLinks, nebulaLocal, nodeLineage, sessionOutputs, statusDot, type AgentRow, type LineageNode } from "./fleet";
import { Bots, nebulaRuntime } from "./bots";
import { legacyAllowlist, legacyProjects, type Allowlist } from "./allowlist";
import { Notifier, pushSender, vapidKeys } from "./notify";
import { nextRunAt, Scheduler, scheduleError } from "./scheduler";
import { browserWebsocket, mountBrowserRoutes, upgradeBrowserWs, type BrowserWsData } from "./browser";
import { ScreenHub, type ScreenFrame } from "./screen-hub";
import { BadTerminal, TERMINAL_NAME, Terminals } from "./terminals";
import { mcpConfigFromEnv, mountMcp, type McpConfig } from "./mcp";

async function body<T extends z.ZodType>(c: Context, schema: T): Promise<z.infer<T>> {
  const raw = await c.req.json().catch(() => ({}));
  const parsed = schema.safeParse(raw);
  if (!parsed.success) throw new HTTPException(400, { res: Response.json({ error: "invalid body", issues: parsed.error.issues }, { status: 400 }) });
  return parsed.data;
}

const notFound = (what: string) => new HTTPException(404, { res: Response.json({ error: `${what} not found` }, { status: 404 }) });

const apiUrl = () => process.env.NH_PUBLIC_URL ?? `http://127.0.0.1:${process.env.NH_PORT ?? 4310}`;

export function createApp(store: Store, storage: Storage, opts: { token?: string; staticDir?: string; bots?: Bots; notifier?: Notifier; hostSessions?: HostSessions; allowlist?: Allowlist; projects?: () => Promise<string[]>; fleet?: Fleet; terminals?: Terminals; mcp?: McpConfig } = {}) {
  const app = new Hono();
  const notifier = opts.notifier ?? new Notifier(store, pushSender(store));
  const allowlist = opts.allowlist ?? legacyAllowlist();
  const enabledProjects = opts.projects ?? legacyProjects();
  const bots = opts.bots ?? new Bots(store, nebulaRuntime, notifier, apiUrl(), allowlist);
  const hostSessions = opts.hostSessions ?? new HostSessions(listHosts);
  const fleet = opts.fleet ?? new Fleet(listHosts, nebulaLocal(() => process.env.NEBULA_WEB_BINARY || process.env.NH_NEBULA_BIN || "nebula"), sshNebula);
  const terminals = opts.terminals ?? new Terminals(listHosts);
  const screenHub = new ScreenHub({ code: (e) => e instanceof HostOffline ? 503 : e instanceof AmbiguousAgent ? 409 : e instanceof HTTPException ? e.status : 502 });
  const bot = (ref: string) => store.getBot(ref) ?? (() => { throw notFound("bot"); })();
  const automation = (id: string) => store.getAutomation(id) ?? (() => { throw notFound("automation"); })();
  const badSchedule = (schedule: string) => {
    const error = scheduleError(schedule);
    if (error) throw new HTTPException(400, { res: Response.json({ error }, { status: 400 }) });
  };
  const grantSecret = process.env.NH_GRANT_SECRET ?? store.setting("grant_secret", newGrantSecret);
  const artifactUrl = (nodeId: string, entry: string) => `/a/${mintGrant(grantSecret, nodeId)}/${nodeId}/${entry}`;

  const card = (ref: string) => store.getCard(ref) ?? (() => { throw notFound("card"); })();
  const node = (id: string) => store.getNode(id) ?? (() => { throw notFound("node"); })();

  app.onError((err, c) => {
    if (err instanceof HTTPException) return err.getResponse();
    if (err instanceof nebula.NebulaError) return c.json({ error: err.message, exit_code: err.exitCode }, 502);
    if (err instanceof HostOffline) return c.json({ error: err.message }, 503);
    if (err instanceof BadTerminal) return c.json({ error: err.message }, 400);
    if (err instanceof AmbiguousAgent) return c.json({ error: err.message }, 409);
    if (err instanceof RemoteError || err instanceof LocalListError) return c.json({ error: err.message }, 502);
    console.error(err);
    return c.json({ error: String(err) }, 500);
  });

  app.use("/api/*", cors({ origin: (o) => o, credentials: true, allowHeaders: ["Authorization", "Content-Type", "Last-Event-ID"] }));
  app.use("/api/*", async (c, next) => {
    if (!opts.token || c.req.method === "OPTIONS" || c.req.path === "/api/v1/health") return next();
    const header = c.req.header("authorization");
    const given = header?.startsWith("Bearer ") ? header.slice(7) : c.req.query("token");
    if (given !== opts.token) return c.json({ error: "unauthorized" }, 401);
    return next();
  });

  const api = new Hono();
  mountBrowserRoutes(api, (id) => { const b = store.getBot(id); return b ? { slug: b.slug, workspace_path: b.workspace_path } : null; });

  api.get("/health", (c) => c.json({ ok: true, db: "home.db", r2: storage.remote, version: 1 }));
  api.get("/skills", (c) => c.json({ items: store.listSkills(c.req.query("q") || undefined) }));
  api.post("/skills/sync", (c) => {
    const items = scanLocalSkills();
    const count = store.syncSkills(items);
    return c.json({ ok: true, count });
  });
  const live = (c: Context) => ["1", "true"].includes(c.req.query("live") ?? "");
  const fleetFilter = (c: Context) => ({ project: c.req.query("project") || undefined, host: c.req.query("host") || undefined,
    archived: ["1", "true"].includes(c.req.query("archived") ?? "") });
  const countAgents = (agents: AgentRow[]) => ({ total: agents.length, running: agents.filter((a) => a.dot === "running").length,
    needs: agents.filter((a) => a.dot === "needs").length });
  const liveProjects = async () => {
    const { agents, worktrees } = await fleet.snapshot();
    const names = new Set([...store.listProjects().map((p) => p.name), ...worktrees.map((w) => w.project)]);
    return [...names].sort().map((name) => {
      const hosts = [...new Set(worktrees.filter((w) => w.project === name).map((w) => w.host))].map((host) => {
        const trees = worktrees.filter((w) => w.project === name && w.host === host);
        return { host, path: trees.find((w) => w.is_main)?.path ?? null, worktrees: trees.length,
          agents: countAgents(agents.filter((a) => a.project === name && a.host === host)) };
      });
      return { name, home: store.listProjects().find((p) => p.name === name) ?? null, hosts };
    });
  };
  api.get("/hosts", async (c) => {
    if (!live(c)) return c.json({ items: await listHosts() });
    const { hosts, agents, worktrees } = await fleet.snapshot();
    return c.json({ items: hosts.map((h) => ({ ...h, projects: [...new Set(worktrees.filter((w) => w.host === h.name).map((w) => w.project))].sort(),
      agents: countAgents(agents.filter((a) => a.host === h.name)) })) });
  });

  api.get("/status", async (c) => {
    const { hosts, agents } = await fleet.snapshot();
    const usage = await Promise.race([readUsage().catch(() => null), Bun.sleep(3000).then(() => null)]);
    const rank = { needs: 0, running: 1, queued: 2, done: 3, off: 4 } as const;
    const active = agents.filter((a) => a.dot === "needs" || a.dot === "running")
      .sort((a, b) => rank[a.dot] - rank[b.dot] || (b.status_changed_at ?? 0) - (a.status_changed_at ?? 0));
    return c.json({
      hosts: hosts.map((h) => ({ ...h, agents: countAgents(agents.filter((a) => a.host === h.name)) })),
      projects: (await liveProjects()).map((p) => ({ name: p.name, hosts: p.hosts.map((h) => h.host),
        agents: countAgents(agents.filter((a) => a.project === p.name)) })).filter((p) => p.hosts.length || p.agents.total),
      agents: countAgents(agents),
      active: active.slice(0, 40).map(({ id, name, kind, status, dot, project, host, worktree, status_changed_at }) =>
        ({ id, name, kind, status, dot, project, host, worktree, status_changed_at })),
      cards: store.listCards({}).filter((k) => k.stage === "doing" || k.stage === "review").length,
      usage,
    });
  });

  api.get("/projects", async (c) => c.json({ items: live(c) ? await liveProjects() : store.listProjects() }));
  api.post("/projects", async (c) => c.json(store.upsertProject(await body(c, S.ProjectCreate))));
  api.delete("/projects/:name", (c) => c.json({ ok: true, deleted: store.deleteProject(c.req.param("name")) }));
  api.post("/projects/register", async (c) => {
    const raw = await c.req.json().catch(() => null) as Record<string, unknown> | null;
    if (!raw || typeof raw.name !== "string" || !raw.name.trim()) return c.json({ error: "name required" }, 400);
    const name = raw.name.trim();
    if (!/^[A-Za-z0-9._-]{1,80}$/.test(name)) return c.json({ error: "invalid project name" }, 400);
    const repoUrl = typeof raw.repo_url === "string" && raw.repo_url.trim() ? raw.repo_url.trim() : undefined;
    const host = typeof raw.default_host === "string" && raw.default_host.trim() ? raw.default_host.trim() : "leaseweb";
    const init = raw.init === true;
    const defaultPath = `${process.env.HOME ?? ""}/Projects/${name}`;
    const path = typeof raw.path === "string" && raw.path.trim() ? raw.path.trim() : (init ? defaultPath : undefined);
    const project = store.upsertProject({ name, repo_url: repoUrl, default_host: host, meta_json: path ? { path } : {} });
    const actions: string[] = ["home.db"];
    if (path && host === "leaseweb") {
      const bin = process.env.NEBULA_WEB_BINARY || process.env.NH_NEBULA_BIN || "nebula";
      if (!existsSync(path) && repoUrl) {
        const clone = Bun.spawn(["git", "clone", repoUrl, path], { stdout: "pipe", stderr: "pipe" });
        if ((await clone.exited) === 0) actions.push("git-clone");
      } else if (!existsSync(path) && init) {
        mkdirSync(path, { recursive: true });
        await Bun.write(`${path}/README.md`, `# ${name}\n`);
        const runGit = async (args: string[]) => (await Bun.spawn(["git", "-C", path, ...args], { stdout: "pipe", stderr: "pipe" }).exited) === 0;
        if (await runGit(["init", "-b", "main"])) {
          await runGit(["add", "README.md"]);
          await runGit(["commit", "-m", "Initial commit"]);
          actions.push("git-init");
        }
      }
      const runCli = async (args: string[]) => {
        const p = Bun.spawn([bin, ...args], { stdout: "pipe", stderr: "pipe" });
        const [out, err, code] = await Promise.all([new Response(p.stdout).text(), new Response(p.stderr).text(), p.exited]);
        return { ok: code === 0, why: (err || out).trim() || `nebula exited ${code}` };
      };
      let refused = `nebula add ${path} succeeded, but nebula names a project after its repo directory, not ${name}`;
      if (!existsSync(path)) refused = `${path} does not exist`;
      else {
        const add = await runCli(["add", path]);
        if (add.ok) actions.push("nebula-add");
        else refused = `nebula add ${path} failed: ${add.why}`;
      }
      if (!(await runCli(["worktree", "list", "--project", name])).ok) return c.json({ error: refused, project, actions }, 422);
      actions.push(...await allowlist(name));
    }
    return c.json({ project, actions }, 201);
  });

  const homeContext = (project?: string) => ({
    pinned_memories: store.listMemories({ project, pinned: true }),
    active_cards: store.listCards({ project }).filter((k) => k.stage !== "done"),
    recent_nodes: store.recentNodes(project),
    projects: store.listProjects(),
  });
  api.get("/context", (c) => c.json(homeContext(c.req.query("project") || undefined)));

  api.get("/search", (c) => c.json({
    items: store.search({
      q: c.req.query("q") ?? "", project: c.req.query("project") || undefined, kind: c.req.query("kind") || undefined,
      limit: Number(c.req.query("limit") ?? 20) || 20,
    }),
  }));

  api.get("/cards", (c) => c.json({
    items: store.listCards({
      project: c.req.query("project") || undefined, stage: c.req.query("stage") || undefined,
      includeArchived: c.req.query("include_archived") === "true",
      hasDecisions: c.req.query("has_decisions") === "true",
    }),
  }));
  api.post("/cards", async (c) => c.json(store.createCard(await body(c, S.CardCreate))));
  api.post("/cards/ensure", async (c) => c.json(store.ensureCard(await body(c, S.CardEnsure))));
  api.get("/cards/:id", (c) => {
    const k = card(c.req.param("id"));
    return c.json({ card: k, nodes: store.cardNodes(k.id), actions: store.cardActions(k.id) });
  });
  const cardTree = (k: ReturnType<typeof card>) => ({ card: k, outline: store.cardNodes(k.id).map((n) => ({
    id: n.id, parent_id: n.parent_id, seq: n.seq, kind: n.kind, status: n.status, title: n.title, summary: n.summary,
    artifact_url: n.artifact_url, session_host: n.session_host, session_id: n.session_id,
  })) });
  api.get("/cards/:id/tree", (c) => c.json(cardTree(card(c.req.param("id")))));
  api.patch("/cards/:id", async (c) => {
    const k = card(c.req.param("id"));
    return c.json(store.patchCard(k.id, await body(c, S.CardPatch)));
  });

  api.post("/cards/:id/archive", async (c) => {
    const k = card(c.req.param("id"));
    const raw = await c.req.json().catch(() => ({})) as { unarchive?: unknown };
    return c.json(store.archiveCard(k.id, raw.unarchive !== true));
  });
  api.delete("/cards/:id", (c) => {
    const k = store.getCard(c.req.param("id"));
    return c.json({ ok: true, deleted: k ? store.deleteCard(k.id) : false });
  });

  api.post("/cards/:cardId/nodes", async (c) => {
    const k = card(c.req.param("cardId"));
    return c.json(store.createNode(k.id, await body(c, S.NodeCreate)));
  });
  const nodeView = (n: Node) => ({ node: n, children: store.childNodes(n.id), actions: store.nodeActions(n.id) });
  api.get("/nodes/:id", (c) => c.json(nodeView(node(c.req.param("id")))));
  api.patch("/nodes/:id", async (c) => {
    const n = node(c.req.param("id"));
    return c.json(store.patchNode(n.id, await body(c, S.NodePatch)));
  });

  api.delete("/nodes/:id", (c) => {
    const ids = store.deleteNode(c.req.param("id"));
    return c.json({ ok: true, deleted: ids });
  });

  api.post("/nodes/:id/actions", async (c) => {
    const n = node(c.req.param("id"));
    const input = await body(c, S.ActionCreate);
    const p = input.payload;
    const str = (v: unknown) => (typeof v === "string" && v.trim() ? v : undefined);
    const by = { kind: "user" as const, name: input.actor ?? "user" };
    return c.json(store.db.transaction(() => {
      const action = store.createAction(n, input);
      if (input.type === "decision") {
        const title = str(p.title) ?? str(p.label) ?? str(p.choice) ?? `Decision on ${n.title}`;
        const why = str(p.why) ?? str(p.body) ?? str(p.comment) ?? JSON.stringify(p);
        const created_node = store.createNode(n.card_id, { parent_id: n.id, kind: "decision", title, summary: why, status: "done",
          body_md: why, data_json: { action_id: action.id, ...p }, created_by: by });
        const project = store.getCard(n.card_id)?.project ?? null;
        const created_memory = store.createMemory({ kind: "decision", scope: project ? "project" : "global", project, title,
          body: why, pinned: p.pinned === true, source_node_id: created_node.id });
        return { action, created_node, created_memory };
      }
      if (input.type === "ticket") {
        const title = str(p.title) ?? str(p.label) ?? `Ticket from ${n.title}`;
        const created_node = store.createNode(n.card_id, { parent_id: n.id, kind: "ticket", title, summary: str(p.summary) ?? "",
          status: "todo", body_md: str(p.body_md) ?? str(p.body), data_json: { action_id: action.id, ...p }, created_by: by });
        return { action, created_node };
      }
      return { action };
    })());
  });

  api.post("/cards/:cardId/plans", async (c) => {
    const k = card(c.req.param("cardId"));
    const input = await body(c, S.PlanCreate);
    const n = store.createNode(k.id, { id: input.id, parent_id: input.parent_id, kind: "plan", title: input.title,
      summary: input.summary, status: "review", body_md: input.body_md, data_json: input.data_json });
    if (!input.html_r2_prefix) return c.json(n);
    return c.json(store.patchNode(n.id, { r2_prefix: input.html_r2_prefix, artifact_url: artifactUrl(n.id, input.entry ?? "index.html") }));
  });

  api.post("/cards/:cardId/decisions", async (c) => {
    const k = card(c.req.param("cardId"));
    const input = await body(c, S.DecisionCreate);
    const project = input.project ?? k.project;
    return c.json(store.db.transaction(() => {
      const n = store.createNode(k.id, { id: input.id, parent_id: input.parent_id, kind: "decision", title: input.title,
        summary: input.why, status: "done", body_md: input.why });
      const memory = store.createMemory({ kind: "decision", scope: project ? "project" : "global", project, title: input.title,
        body: input.why, pinned: input.pinned, source_node_id: n.id });
      return { node: n, memory };
    })());
  });

  api.post("/artifacts/upload", async (c) => {
    const form = await c.req.formData();
    const field = (k: string) => { const v = form.get(k); return typeof v === "string" && v ? v : undefined; };
    const files = [...form.getAll("files"), ...form.getAll("files[]")].filter((f): f is File => f instanceof File);
    const paths = [...form.getAll("paths"), ...form.getAll("paths[]")].map(String);
    if (!files.length) return c.json({ error: "no files" }, 400);
    const rels = files.map((f, i) => safeRelPath(paths[i] || f.name));
    if (rels.some((r) => !r)) return c.json({ error: "invalid file path" }, 400);

    const k = card(field("card_id") ?? "");
    const existing = field("node_id") ? store.getNode(field("node_id")!) : null;
    const nodeId = existing?.id ?? field("node_id") ?? ulid();
    const prefix = `artifacts/${nodeId}/`;
    await Promise.all(files.map((f, i) => storage.put(prefix + rels[i], f)));

    const names = rels as string[];
    const entry = safeRelPath(field("entry") ?? "") ?? (names.includes("index.html") ? "index.html" : names[0]);
    const url = artifactUrl(nodeId, entry);
    const kind = S.NodeKind.safeParse(field("kind")).data ?? "recap";
    const n: Node = existing
      ? store.patchNode(existing.id, { r2_prefix: prefix, artifact_url: url, ...(field("title") ? { title: field("title") } : {}),
        ...(field("summary") ? { summary: field("summary") } : {}) })
      : store.createNode(k.id, { id: nodeId, parent_id: field("parent_id"), kind, title: field("title") ?? entry,
        summary: field("summary"), status: "review", r2_prefix: prefix, artifact_url: url });
    return c.json({ node: n, url, files: names });
  });

  api.get("/memories", (c) => {
    const pinned = c.req.query("pinned");
    return c.json({ items: store.listMemories({ project: c.req.query("project") || undefined, kind: c.req.query("kind") || undefined,
      pinned: pinned === undefined ? undefined : pinned === "true", bot: c.req.query("bot") || undefined }) });
  });
  api.post("/memories", async (c) => c.json(store.createMemory(await body(c, S.MemoryCreate))));
  api.delete("/memories/:id", (c) => {
    const m = store.deleteMemory(c.req.param("id"));
    if (!m) throw notFound("memory");
    return c.json({ ok: true, memory: m });
  });
  api.post("/memories/:id/supersede", async (c) => {
    const res = store.supersedeMemory(c.req.param("id"), await body(c, S.MemorySupersede));
    if (!res) throw notFound("memory");
    return c.json(res);
  });

  api.get("/bots", (c) => c.json({ items: store.listBots({ includeArchived: c.req.query("include_archived") === "true" }) }));
  api.post("/bots", async (c) => {
    const res = await bots.create(await body(c, S.BotCreate));
    return c.json(res, 201);
  });
  api.get("/bots/:id", (c) => {
    const b = bot(c.req.param("id"));
    return c.json({ bot: b, automations: store.listAutomations(b.id), runs: store.listRuns(b.id, 20), memories: store.listMemories({ bot: b.slug }) });
  });
  api.patch("/bots/:id", async (c) => {
    const b = bot(c.req.param("id"));
    return c.json({ bot: await bots.update(b, await body(c, S.BotPatch)) });
  });
  api.post("/bots/:id/archive", async (c) => {
    const b = bot(c.req.param("id"));
    const raw = await c.req.json().catch(() => ({})) as { unarchive?: unknown };
    return c.json({ bot: store.patchBot(b.id, { archived_at: raw.unarchive === true ? null : (b.archived_at ?? Date.now()) }) });
  });
  api.delete("/bots/:id", (c) => {
    const b = store.getBot(c.req.param("id"));
    return c.json({ ok: true, deleted: b ? store.deleteBot(b.id) : false });
  });
  api.post("/bots/:id/chat", async (c) => {
    const b = bot(c.req.param("id"));
    return c.json({ ok: true, ...(await bots.chat(b, (await body(c, S.BotChat)).text)) });
  });
  api.get("/bots/:id/automations", (c) => c.json({ items: store.listAutomations(bot(c.req.param("id")).id) }));
  api.post("/bots/:id/automations", async (c) => {
    const b = bot(c.req.param("id"));
    const input = await body(c, S.AutomationCreate);
    badSchedule(input.schedule);
    const next = input.enabled === false ? null : nextRunAt(input.schedule, Date.now());
    return c.json({ automation: store.createAutomation(b.id, { ...input, next_run_at: next }) }, 201);
  });
  api.patch("/automations/:id", async (c) => {
    const a = automation(c.req.param("id"));
    const input = await body(c, S.AutomationPatch);
    if (input.schedule) badSchedule(input.schedule);
    const schedule = input.schedule ?? a.schedule;
    const enabled = input.enabled ?? a.enabled;
    const reschedule = input.schedule !== undefined || input.enabled !== undefined;
    return c.json({ automation: store.patchAutomation(a.id, {
      ...input, ...(reschedule ? { next_run_at: enabled ? nextRunAt(schedule, Date.now()) : null } : {}),
    }) });
  });
  api.delete("/automations/:id", (c) => c.json({ ok: true, deleted: store.deleteAutomation(c.req.param("id")) }));
  api.post("/automations/:id/run", async (c) => c.json({ run: await bots.startRun(automation(c.req.param("id"))) }));
  api.get("/bots/:id/runs", (c) => c.json({ items: store.listRuns(bot(c.req.param("id")).id, Number(c.req.query("limit") ?? 50) || 50) }));
  api.post("/runs/:id/done", async (c) => {
    const input = await body(c, S.RunDone);
    if (!store.getRun(c.req.param("id"))) throw notFound("run");
    return c.json({ run: bots.finishRun(c.req.param("id"), input) });
  });

  const notificationsView = (unread: boolean) => ({ items: store.listNotifications({ unread }), unread: store.unreadCount() });
  api.get("/notifications", (c) => c.json(notificationsView(c.req.query("unread") === "1" || c.req.query("unread") === "true")));
  api.get("/notifications/unread-count", (c) => c.json({ unread: store.unreadCount() }));
  api.post("/notifications", async (c) => {
    const input = await body(c, S.NotificationCreate);
    const b = input.bot ? bot(input.bot) : null;
    return c.json({ notification: notifier.notify({ kind: "bot", bot: b, title: input.title, body: input.body, link: input.link }) }, 201);
  });
  api.post("/notifications/read-all", (c) => c.json({ ok: true, ids: store.markRead(), unread: store.unreadCount() }));
  api.post("/notifications/:id/read", (c) => c.json({ ok: true, ids: store.markRead(c.req.param("id")), unread: store.unreadCount() }));

  api.get("/push/vapid", async (c) => {
    if (!legacyUpstream) return c.json({ publicKey: vapidKeys(store).publicKey });
    const res = await proxyLegacy(c, "/api/push");
    if (!res.ok) return res;
    const { publicKey } = (await res.json()) as { publicKey?: string | null };
    return publicKey ? c.json({ publicKey }) : c.json({ error: "Push notifications are not configured" }, 503);
  });
  api.post("/push/subscribe", async (c) => {
    if (legacyUpstream) return proxyLegacy(c, "/api/push/subscribe", JSON.stringify({ subscription: await c.req.json() }));
    store.savePushSubscription(await body(c, S.PushSubscribe));
    return c.json({ ok: true });
  });

  api.get("/events", (c) => {
    const from = c.req.header("last-event-id") ?? c.req.query("since");
    let seq = from !== undefined && from !== "" ? Number(from) || 0 : store.lastEventSeq();
    return streamSSE(c, async (stream) => {
      let alive = true;
      stream.onAbort(() => { alive = false; });
      let lastPing = Date.now();
      while (alive) {
        for (const e of store.eventsSince(seq)) {
          await stream.writeSSE({ id: String(e.seq), event: e.type, data: JSON.stringify(e.data) });
          seq = e.seq;
        }
        if (Date.now() - lastPing > 15000) {
          await stream.writeSSE({ event: "ping", data: JSON.stringify({ t: Date.now() }) });
          lastPing = Date.now();
        }
        await stream.sleep(400);
      }
    });
  });

  api.get("/sessions", async (c) => c.json({ items: await nebula.listSessions(c.req.query("project") || undefined) }));
  const links = () => ({ ...homeLinks(store.sessionNodes(), (id) => store.getNode(id)), outputs: sessionOutputs(store.authoredNodes()) });
  const lineage = async (c: Context) => {
    const f = fleetFilter(c);
    const { hosts, agents, worktrees } = await fleet.snapshot(f);
    const items = buildLineage(worktrees, agents, links());
    if (["1", "true"].includes(c.req.query("chat") ?? "")) {
      const rows = new Map(agents.map((a) => [a.id, a]));
      const leads: LineageNode[] = [];
      const collect = (nodes: LineageNode[], underAgent: boolean) => {
        for (const n of nodes) {
          if (n.type === "agent" && !underAgent && !n.archived && rows.has(n.id)) leads.push(n);
          collect(n.children, n.type === "agent");
        }
      };
      collect(items, false);
      const chats = fleet.chatPreviews(leads.map((n) => rows.get(n.id)!));
      for (const n of leads) { const chat = chats.get(n.id); if (chat) n.chat = chat; }
    }
    return c.json({ items, hosts });
  };
  api.get("/worktrees", async (c) => {
    if (["1", "true"].includes(c.req.query("tree") ?? "")) return lineage(c);
    const { hosts, worktrees } = await fleet.snapshot(fleetFilter(c));
    return c.json({ items: worktrees, hosts });
  });
  api.post("/worktrees", async (c) => {
    const input = await body(c, S.WorktreeCreate);
    const host = await fleet.hostName(input.host);
    if (host !== await fleet.localName()) await hostSessions.assertOnline(host);
    return c.json({ worktree: await fleet.newWorktree({ ...input, host }) }, 201);
  });
  api.get("/lineage", lineage);
  api.get("/terminals", async (c) => c.json({ items: await terminals.list() }));
  api.post("/terminals", async (c) => {
    const input = await body(c, S.TerminalCreate);
    const host = await fleet.hostName(input.host);
    const { worktrees } = await fleet.snapshot({ project: input.project });
    const trees = worktrees.filter((w) => w.project === input.project && w.host === host && w.path);
    const cwd = (trees.find((w) => w.is_main) ?? trees[0])?.path;
    if (!cwd) throw notFound(`a checkout of ${input.project} on ${host}`);
    return c.json(await terminals.create({ project: input.project, host, cwd, name: input.name }), 201);
  });
  api.delete("/terminals/:id", async (c) => {
    await terminals.kill(await fleet.hostName(c.req.query("host")), c.req.param("id"));
    return c.json({ ok: true });
  });
  api.get("/lineage/node/:id", async (c) => {
    const n = node(c.req.param("id"));
    const { agents } = await fleet.snapshot({ archived: true });
    return c.json({ node_id: n.id, items: nodeLineage(n, (id) => store.childNodes(id), agents, fleetFilter(c).archived) });
  });
  api.get("/lineage/agent/:ref", async (c) => {
    const f = fleetFilter(c);
    const { agents } = await fleet.snapshot({ archived: true });
    const a = await fleet.resolve(c.req.param("ref"), { project: f.project, host: f.host });
    if (!a) return c.json({ agent: null, items: [] });
    const root = store.nodeBySession(a.id) ?? ({ id: `agent:${a.id}`, session_id: a.id } as Node);
    return c.json({ agent: a, items: nodeLineage(root, (id) => store.childNodes(id), agents, f.archived) });
  });
  api.get("/lineage/card/:id", async (c) => {
    const k = card(c.req.param("id"));
    const { agents } = await fleet.snapshot({ archived: true });
    const archived = fleetFilter(c).archived;
    const nodes = store.cardNodes(k.id);
    const byId = new Map(nodes.map((n) => [n.id, n]));
    const underSession = (n: typeof nodes[number]) => {
      for (let up = n.parent_id ? byId.get(n.parent_id) : undefined; up; up = up.parent_id ? byId.get(up.parent_id) : undefined) if (up.kind === "session") return true;
      return false;
    };
    const live = new Map(agents.map((a) => [a.id, a]));
    const items: LineageNode[] = nodes.filter((n) => n.kind === "session" && !underSession(n)).map((n) => {
      const a = n.session_id ? live.get(n.session_id) : undefined;
      return { key: `node:${n.id}`, type: "agent" as const, id: n.session_id ?? n.id, host: a?.host ?? n.session_host ?? "local",
        project: a?.project ?? String((n.data_json as Record<string, unknown> | null)?.project ?? k.project ?? ""), label: n.title,
        status: a?.status ?? n.status, dot: a?.dot ?? statusDot(n.status),
        archived: a?.archived ?? false, branch: a?.worktree, kind: a?.kind, home: { node_id: n.id, card_id: n.card_id },
        children: nodeLineage(n, (id) => store.childNodes(id), agents, archived) };
    }).filter((n) => archived || !n.archived);
    return c.json({ card_id: k.id, items });
  });

  const agentRef = async (c: Context, opts: { fallbackById?: boolean } = {}) => {
    const f = fleetFilter(c);
    const ref = c.req.param("ref") ?? "";
    const a = await fleet.resolve(ref, { project: f.project, host: f.host });
    if (a) return a;
    // A page polled before the session's host was known names a stale host; for reading and replying, an exact id still finds the session.
    const moved = opts.fallbackById && f.host ? (await fleet.snapshot({ project: f.project, archived: true })).agents.find((x) => x.id === ref) : undefined;
    if (!moved) throw notFound("agent");
    return moved;
  };
  api.get("/agents", async (c) => {
    if (["1", "true"].includes(c.req.query("tree") ?? "")) return lineage(c);
    const { hosts, agents } = await fleet.snapshot(fleetFilter(c));
    return c.json({ items: agents, hosts });
  });
  api.post("/agents/wait", async (c) => {
    const input = await body(c, S.AgentWait);
    const rows = await Promise.all(input.agents.map(async (ref) => {
      const a = await fleet.resolve(ref, { project: input.project, host: input.host });
      if (!a) throw notFound(`agent ${ref}`);
      return a;
    }));
    const settled = await fleet.wait(rows, { timeoutS: input.timeout ?? 600, any: input.any });
    return c.json({ ok: true, settled });
  });
  api.get("/agents/:ref", async (c) => {
    const a = await agentRef(c);
    const home = store.nodeBySession(a.id);
    return c.json({ agent: await fleet.show(a), home: home ? { node_id: home.id, card_id: home.card_id, parent_id: home.parent_id } : null });
  });
  api.get("/agents/:ref/read", async (c) => {
    const lines = c.req.query("lines");
    if (lines && !/^\d{1,5}$/.test(lines)) return c.json({ error: "lines must be a number" }, 400);
    const f = fleetFilter(c);
    // A poll that names the exact id, host and project skips the fleet listing; a moved session falls back to it.
    const direct = ["1", "true"].includes(c.req.query("exact") ?? "") && f.host && f.project
      ? await fleet.readExact(c.req.param("ref"), f.host, f.project, lines ? Number(lines) : undefined) : null;
    if (direct) return c.json(direct);
    const { agent: a, output } = await fleet.read(await agentRef(c, { fallbackById: true }), lines ? Number(lines) : undefined);
    return c.json({ id: a.id, host: a.host, project: a.project, output });
  });
  api.get("/agents/:ref/stream", (c) => {
    const lines = c.req.query("lines") ?? "120";
    if (!/^\d{1,5}$/.test(lines)) return c.json({ error: "lines must be a number" }, 400);
    const f = fleetFilter(c);
    const id = c.req.param("ref");
    const read = async () => {
      const direct = f.host && f.project ? await fleet.readExact(id, f.host, f.project, Number(lines)) : null;
      if (direct) return direct;
      const found = await fleet.resolve(id, { project: f.project, host: f.host })
        ?? (f.host ? (await fleet.snapshot({ project: f.project, archived: true })).agents.find((x) => x.id === id) : undefined);
      if (!found) throw notFound("agent");
      const { agent: a, output } = await fleet.read(found, Number(lines));
      return { output, host: a.host };
    };
    return streamSSE(c, async (stream) => {
      let writes = Promise.resolve();
      const send = (frame: ScreenFrame | { event: "ping"; data: { t: number } }) => {
        writes = writes.then(() => stream.writeSSE({ event: frame.event, data: JSON.stringify(frame.data) })).catch(() => {});
      };
      const closed = new Promise<void>((done) => stream.onAbort(done));
      const leave = screenHub.subscribe({ id, host: f.host ?? "", project: f.project ?? "", lines: Number(lines) }, read, send);
      const ping = setInterval(() => send({ event: "ping", data: { t: Date.now() } }), 15_000);
      await closed;
      clearInterval(ping);
      leave();
    });
  });
  api.post("/agents/:ref/send", async (c) => {
    const input = await body(c, S.SessionSend);
    const { agent: a, output } = await fleet.send(await agentRef(c, { fallbackById: true }), input.text);
    screenHub.poke(a.id);
    return c.json({ ok: true, id: a.id, host: a.host, output });
  });
  api.post("/agents/:ref/approve", async (c) => {
    const a = await agentRef(c);
    const output = await fleet.approve(a);
    screenHub.poke(a.id);
    return c.json({ ok: true, id: a.id, host: a.host, output });
  });
  api.post("/agents/:ref/archive", async (c) => {
    const raw = await c.req.json().catch(() => ({})) as { unarchive?: unknown };
    const a = await agentRef(c);
    return c.json({ ok: true, id: a.id, host: a.host, output: await fleet.archive(a, raw.unarchive === true) });
  });
  api.delete("/agents/:ref", async (c) => {
    const a = await agentRef(c);
    if (["1", "true"].includes(c.req.query("exact") ?? "") && a.id !== c.req.param("ref")) throw notFound("agent");
    return c.json({ ok: true, id: a.id, host: a.host, output: await fleet.remove(a) });
  });

  const spawnAgent = async (input: z.infer<typeof S.SpawnRequest>): Promise<{ status: 200 | 502 | 503; body: Record<string, unknown> }> => {
    const target = await fleet.hostName(input.host);
    const remote = target !== await fleet.localName() ? target : undefined;
    if (remote) await hostSessions.assertOnline(remote);
    const isHome = input.role === "home" || !input.project;
    const parent = (input.parent_node_id ? store.getNode(input.parent_node_id) : null)
      ?? (input.parent_session_id ? store.nodeBySession(input.parent_session_id) : null);
    const prompt = input.prompt?.trim() ? input.prompt : undefined;
    const title = input.title ?? prompt?.split("\n")[0]!.slice(0, 80) ?? `${input.role} · ${input.project ?? "home"}${input.new_worktree ? ` · ${input.new_worktree}` : ""}`;
    const cardRef = input.card_id ?? parent?.card_id;
    const k = cardRef ? card(cardRef) : store.createCard({ project: isHome ? undefined : (input.project ?? undefined), title, stage: "doing" });
    const n = store.createNode(k.id, { parent_id: parent?.id, kind: "session", title,
      summary: isHome ? `Home Agent universal · ${input.kind ?? "claude"}` : `${input.role} · ${input.kind ?? "claude"}`,
      status: "running", body_md: prompt ?? "", session_host: remote,
      data_json: { role: input.role, project: isHome ? null : input.project, model: input.model, effort: input.effort,
        worktree: input.new_worktree ?? input.worktree, new_worktree: input.new_worktree, from: input.from } });
    if (prompt) store.createAction(n, { actor: "user", type: "comment", payload: { text: prompt } });
    try {
      const session = await nebula.spawnSession({ ...input, prompt, host: remote, newWorktree: input.new_worktree, title: input.title, cardId: k.id, nodeId: n.id,
        parentSessionId: input.parent_session_id });
      const sessionId = (session.id ?? session.name) as string | undefined;
      const updated = store.patchNode(n.id, { session_id: sessionId, session_host: remote ?? "local",
        data_json: { ...n.data_json, session } });
      fleet.forget();
      return { status: 200, body: { card: store.getCard(k.id), node: updated, session: { project: input.project ?? null, ...session, host: target } } };
    } catch (err) {
      const failed = store.patchNode(n.id, { status: "failed", summary: String((err as Error).message).slice(0, 300) });
      return { status: err instanceof HostOffline ? 503 : 502, body: { card: k, node: failed, session: null, error: (err as Error).message } };
    }
  };
  api.post("/spawn", async (c) => {
    const r = await spawnAgent(await body(c, S.SpawnRequest));
    return c.json(r.body, r.status);
  });

  api.post("/sessions/:id/send", async (c) => {
    const input = await body(c, S.SessionSend);
    return c.json({ ok: true, output: await nebula.sendToSession(c.req.param("id"), input.text, input.project) });
  });
  api.post("/sessions/:id/approve", async (c) => {
    const input = await body(c, S.SessionApprove);
    return c.json({ ok: true, output: await nebula.approveSession(c.req.param("id"), input.project) });
  });

  app.route("/api/v1", api);

  const resolveAgent = async (ref: string) => {
    const a = await fleet.resolve(ref);
    if (!a) throw new Error(`agent ${ref} not found`);
    return a;
  };
  mountMcp(app, opts.mcp ?? mcpConfigFromEnv(), {
    agents: async (f) => (await fleet.snapshot(f)).agents,
    resolve: resolveAgent,
    knownHost: (host) => fleet.knows(host),
    read: async (a, lines) => (await fleet.read(a, lines)).output,
    send: async (a, text) => {
      const { agent, output } = await fleet.send(a, text);
      screenHub.poke(agent.id);
      return output;
    },
    approve: async (a) => {
      const output = await fleet.approve(a);
      screenHub.poke(a.id);
      return output;
    },
    archive: (a, unarchive) => fleet.archive(a, unarchive),
    wait: (rows, timeoutS, any) => fleet.wait(rows, { timeoutS, any }),
    spawn: spawnAgent,
    search: (q, project) => store.search({ q, project, limit: 20 }),
    notify: (title, text) => { notifier.notify({ kind: "bot", title, body: text }); },
    home: {
      context: homeContext,
      cards: (f) => store.listCards(f),
      cardTree: (id) => cardTree(store.getCard(id) ?? (() => { throw new Error(`card ${id} not found`); })()),
      node: (id) => {
        const n = store.getNode(id);
        if (!n) throw new Error(`node ${id} not found`);
        return { ...nodeView(n), link: n.artifact_url ? new URL(n.artifact_url, process.env.NH_PUBLIC_URL ?? "https://code.possu.dev").href : null };
      },
      memories: (f) => store.listMemories(f),
      notifications: notificationsView,
    },
  });

  let usageCache: { data: unknown; at: number } | null = null;
  let usageInFlight: Promise<unknown> | null = null;
  const readUsage = async () => {
    if (usageCache && Date.now() - usageCache.at < 300_000) return usageCache.data;
    if (!usageInFlight) {
      usageInFlight = (async () => {
        const webDir = resolve(import.meta.dir, "../..");
        const proc = Bun.spawn(["python3", "-c", "import json,sys; sys.path.insert(0, sys.argv[1]); import usage; print(json.dumps(usage.from_environment().get()))", webDir], { stdout: "pipe", stderr: "pipe" });
        const out = await new Response(proc.stdout).text();
        const code = await proc.exited;
        if (code === 0 && out.trim()) {
          const data = JSON.parse(out.trim());
          usageCache = { data, at: Date.now() };
          return data;
        }
        return {
          codex: { remainingPercent: null, resetAt: null, updatedAt: null, status: "unavailable", reason: "provider_error" },
          claude: { remainingPercent: null, resetAt: null, updatedAt: null, status: "unavailable", reason: "provider_error" },
        };
      })().finally(() => { usageInFlight = null; });
    }
    return usageInFlight;
  };
  const legacyUpstream = process.env.NH_LEGACY_UPSTREAM?.replace(/\/$/, "");
  const legacyHost = (() => { try { return process.env.NEBULA_WEB_ORIGIN ? new URL(process.env.NEBULA_WEB_ORIGIN).host : null; } catch { return null; } })();
  const proxyLegacy = async (c: Context, path?: string, replacement?: string) => {
    if (!legacyUpstream) return c.json({ error: "not found" }, 404);
    const url = new URL(c.req.url);
    const target = `${legacyUpstream}${path ?? url.pathname + url.search}`;
    const headers = new Headers(c.req.raw.headers);
    for (const h of ["connection", "keep-alive", "transfer-encoding", "content-length", "accept-encoding", "upgrade"]) headers.delete(h);
    headers.set("connection", "close");
    const incomingHost = c.req.header("host");
    if (incomingHost && !incomingHost.startsWith("127.0.0.1") && !incomingHost.startsWith("localhost")) {
      headers.set("host", incomingHost);
    } else if (legacyHost) {
      headers.set("host", legacyHost);
    } else {
      headers.delete("host");
    }
    const bodyBuf = replacement ?? (c.req.method !== "GET" && c.req.method !== "HEAD" ? await c.req.arrayBuffer() : undefined);
    try {
      const res = await fetch(target, { method: c.req.method, headers, ...(bodyBuf ? { body: bodyBuf } : {}) });
      const resHeaders = new Headers(res.headers);
      resHeaders.delete("transfer-encoding");
      resHeaders.delete("connection");
      return new Response(res.body, { status: res.status, headers: resHeaders });
    } catch (err) {
      return c.json({ error: `Legacy upstream error: ${(err as Error).message}` }, 502);
    }
  };

  app.post("/api/sessions/archive", async (c) => {
    const raw = await c.req.json().catch(() => null) as Record<string, unknown> | null;
    if (!raw || typeof raw.id !== "string") return c.json({ error: "id required" }, 400);
    const bin = process.env.NEBULA_WEB_BINARY || process.env.NH_NEBULA_BIN || "nebula";
    const args = ["agent", "archive"];
    if (typeof raw.project === "string" && raw.project) args.push("--project", raw.project);
    args.push("--", raw.id);
    const p = Bun.spawn([bin, ...args], { stdout: "pipe", stderr: "pipe" });
    const [out, err, code] = await Promise.all([new Response(p.stdout).text(), new Response(p.stderr).text(), p.exited]);
    if (code !== 0) return c.json({ error: (err || out).trim() || `nebula exited ${code}` }, 502);
    return c.json({ ok: true, id: raw.id });
  });

  app.post("/api/new", async (c) => {
    const raw = await c.req.json().catch(() => null) as Record<string, unknown> | null;
    if (!raw || typeof raw.project !== "string" || typeof raw.worktree !== "string" || typeof raw.text !== "string") {
      return legacyUpstream ? proxyLegacy(c) : c.json({ error: "invalid payload" }, 400);
    }
    const kind = typeof raw.kind === "string" ? raw.kind : "claude";
    const model = typeof raw.model === "string" && raw.model && raw.model !== "default" ? raw.model : undefined;
    const effort = typeof raw.effort === "string" && raw.effort && raw.effort !== "default" ? raw.effort : undefined;
    const host = typeof raw.host === "string" && (await hostSessions.remoteHost(raw.host)) ? raw.host : null;
    if (!host && !model && !effort && kind !== "antigravity" && legacyUpstream) return proxyLegacy(c);
    const bin = process.env.NEBULA_WEB_BINARY || process.env.NH_NEBULA_BIN || "nebula";
    const runCli = async (args: string[]) => {
      if (host) return hostSessions.run(host, args, 40_000);
      const p = Bun.spawn([bin, ...args], { stdout: "pipe", stderr: "pipe" });
      const [out, err, code] = await Promise.all([new Response(p.stdout).text(), new Response(p.stderr).text(), p.exited]);
      if (code !== 0) throw new Error((err || out).trim() || `nebula exited ${code}`);
      return out;
    };
    try {
      const trees = JSON.parse(await runCli(["worktree", "list", "--project", raw.project])) as Array<{ path: string; branch: string; is_main?: boolean }>;
      const sel = trees.find((w) => w.path === raw.worktree);
      if (!sel) return c.json({ error: "Choose an existing checkout" }, 400);
      const selector = sel.is_main ? "primary" : sel.branch;
      const name = `Mobile ${crypto.randomUUID().replace(/-/g, "").slice(0, 12)}`;
      const args = ["agent", "new", "--project", raw.project, `--worktree=${selector}`, `--kind=${kind}`, `--name=${name}`, `--prompt=${raw.text}`];
      if (model) args.push(`--model=${model}`);
      if (effort) args.push(`--effort=${effort}`);
      if (typeof raw.card === "string" && raw.card) args.push(`--card=${raw.card}`);
      const out = await runCli(args);
      let id: string | undefined;
      try { id = (JSON.parse(out) as { id?: string }).id; } catch { /* plain output */ }
      return c.json({ ok: true, name, id });
    } catch (e) {
      return c.json({ error: (e as Error).message }, e instanceof HostOffline ? 503 : 502);
    }
  });

  /** Every composer send lands here; legacy sends only to a live PTY, so a session of this host that lost its PTY is revived first. */
  app.post("/api/send", async (c) => {
    const raw = (await c.req.raw.clone().json().catch(() => null)) as Record<string, unknown> | null;
    const { project, id, text, attempt } = raw ?? {};
    if (typeof project !== "string" || typeof id !== "string" || typeof text !== "string"
      || typeof attempt !== "string" || !/^[A-Za-z0-9_-]{4,64}$/.test(attempt)) return proxyLegacy(c);
    const remote = await hostSessions.find(id);
    if (remote?.row.offline) return c.json({ error: `${remote.host} is offline (asleep or off the tailnet); nothing was sent` }, 503);
    if (remote || !text.trim() || text.length > 16000 || text.includes("\0") || !(await enabledProjects()).includes(project)) return proxyLegacy(c);
    if (!(await bots.revive(project, id, text))) return proxyLegacy(c);
    return c.json({ ok: true, attempt, acceptedAt: new Date().toISOString() });
  });

  app.get("/api/sessions", async (c) => {
    const res = await proxyLegacy(c);
    const project = c.req.query("project");
    if (!res.ok || !project) return res;
    const local = (await res.json()) as { sessions: unknown[] };
    return c.json({ sessions: [...local.sessions, ...await hostSessions.rows(project)] });
  });
  const remoteConversation = (s: RemoteSession) => ({ session: s.row, capabilities: {
    structured: false, reason: `Sesiune pe ${s.host}${s.row.offline ? " (offline, ultima stare cunoscută)" : ""}: se vede terminalul`,
    liveText: false, liveTextReason: "", tools: false, send: false, terminal: true, kind: s.row.kind } });
  for (const path of ["/api/conversation", "/api/conversation/updates"]) {
    app.get(path, async (c) => {
      const s = await hostSessions.find(c.req.query("id") ?? "");
      return s ? c.json(remoteConversation(s)) : proxyLegacy(c);
    });
  }
  app.get("/api/output", async (c) => {
    const s = await hostSessions.find(c.req.query("id") ?? "");
    if (!s) return proxyLegacy(c);
    const lines = c.req.query("lines") ?? "250";
    if (!/^\d+$/.test(lines) || Number(lines) < 250 || Number(lines) > 10000) return c.json({ error: "Output limit must be between 250 and 10000 lines" }, 400);
    const output = await hostSessions.read(s, lines);
    return c.json({ output, hasMore: output.split("\n").length >= Number(lines) && Number(lines) < 10000 });
  });
  app.get("/api/sessions/model", async (c) => {
    const s = await hostSessions.find(c.req.query("id") ?? "");
    const project = c.req.query("project");
    if (!s || s.row.project !== project || !(await enabledProjects()).includes(project)) return proxyLegacy(c);
    const noModel = (unavailable: string) => c.json({ model: null, effort: null, model_choices: [], effort_choices: [], unavailable });
    if (s.row.offline) return noModel(`${s.host} is offline`);
    try {
      return c.json(await hostSessions.show(s));
    } catch (err) {
      if (err instanceof HostOffline || err instanceof RemoteError || err instanceof SyntaxError) return noModel(err.message);
      throw err;
    }
  });
  app.post("/api/sessions/model", async (c) => {
    const body = (await c.req.raw.clone().json().catch(() => ({}))) as { id?: unknown };
    const s = typeof body.id === "string" ? await hostSessions.find(body.id) : undefined;
    return s ? c.json({ error: `Sesiunile de pe ${s.host} se văd doar aici; modelul se schimbă pe ${s.host}` }, 403) : proxyLegacy(c);
  });
  app.get("/api/worktrees", async (c) => {
    const host = c.req.query("host");
    const project = c.req.query("project");
    if (!host || !project || !(await hostSessions.remoteHost(host))) return proxyLegacy(c);
    return c.json({ worktrees: JSON.parse(await hostSessions.run(host, ["worktree", "list", "--project", project])) });
  });

  app.get("/api/usage", async (c) => (legacyUpstream ? proxyLegacy(c) : c.json(await readUsage())));
  app.get("/api/v1/usage", async (c) => (legacyUpstream ? proxyLegacy(c) : c.json(await readUsage())));
  app.all("/api/*", async (c) => proxyLegacy(c));

  app.get("/a/:grant/:nodeId/*", async (c) => {
    const { grant, nodeId } = c.req.param();
    if (!verifyGrant(grantSecret, grant, nodeId)) {
      if (legacyUpstream) return proxyLegacy(c);
      return c.text("forbidden", 403);
    }
    const rest = decodeURIComponent(c.req.path.slice(`/a/${grant}/${nodeId}/`.length));
    const rel = safeRelPath(rest || "index.html");
    if (!rel) return c.text("bad path", 400);
    const n = store.getNode(nodeId);
    const blob = await storage.get((n?.r2_prefix ?? `artifacts/${nodeId}/`) + rel);
    if (!blob) {
      if (legacyUpstream) return proxyLegacy(c);
      return c.text("not found", 404);
    }
    return new Response(blob, { headers: {
      "Content-Type": mimeFor(rel),
      "Content-Security-Policy": "sandbox allow-scripts",
      "X-Content-Type-Options": "nosniff",
      "Cache-Control": "private, max-age=60",
    } });
  });

  const staticDir = opts.staticDir;
  if (staticDir && existsSync(join(staticDir, "index.html"))) {
    app.get("*", async (c) => {
      const rel = safeRelPath(decodeURIComponent(c.req.path));
      const f = rel ? Bun.file(join(staticDir, rel)) : null;
      if (f && (await f.exists())) return new Response(f);
      return new Response(Bun.file(join(staticDir, "index.html")), { headers: { "Content-Type": "text/html; charset=utf-8" } });
    });
  }

  return app;
}

if (import.meta.main) {
  const store = new Store(openDb());
  try { store.syncSkills(scanLocalSkills()); } catch { /* ignore scan errors on boot */ }
  const storage = createStorage();
  const token = process.env.NH_API_TOKEN || process.env.NEBULA_WEB_TOKEN || undefined;
  const staticDir = process.env.NH_STATIC_DIR ?? [resolve(import.meta.dir, "../../static"), resolve(import.meta.dir, "../../app/dist")].find((d) => existsSync(join(d, "index.html")));
  const notifier = new Notifier(store, pushSender(store));
  const allowlist = legacyAllowlist();
  const bots = new Bots(store, nebulaRuntime, notifier, apiUrl(), allowlist);
  const hostSessions = new HostSessions(listHosts, undefined, 5000, join(dirname(DB_PATH), "host-sessions.json"));
  const app = createApp(store, storage, { token, staticDir, bots, notifier, hostSessions, allowlist });
  if (process.env.NH_SCHEDULER !== "0") new Scheduler(store, bots).start();
  const port = Number(process.env.NH_PORT ?? 4310);
  type WsData = TermWsData | BrowserWsData;
  const isBrowser = (ws: ServerWebSocket<WsData>): ws is ServerWebSocket<BrowserWsData> => "botId" in ws.data;
  Bun.serve<WsData>({
    port,
    hostname: process.env.NH_HOST ?? "127.0.0.1",
    idleTimeout: 0,
    fetch(req, server) {
      const url = new URL(req.url);
      const isTerm = url.pathname === "/api/v1/term";
      const isBrowserWs = !isTerm && url.pathname.startsWith("/api/v1/bots/") && url.pathname.endsWith("/browser")
        && req.headers.get("upgrade")?.toLowerCase() === "websocket";
      if ((isTerm || isBrowserWs) && token) {
        const auth = req.headers.get("authorization");
        const given = auth?.startsWith("Bearer ") ? auth.slice(7) : url.searchParams.get("token");
        if (given !== token) return new Response("unauthorized", { status: 401 });
      }
      if (isBrowserWs) {
        const res = upgradeBrowserWs(req, url, server as unknown as Server<BrowserWsData>);
        if (res !== null) return res;
      }
      if (isTerm) {
        const host = url.searchParams.get("host") || "leaseweb";
        const cols = Math.max(20, Math.min(400, Number(url.searchParams.get("cols")) || 120));
        const rows = Math.max(5, Math.min(200, Number(url.searchParams.get("rows")) || 36));
        const tmux = url.searchParams.get("tmux") || undefined;
        if (tmux && !TERMINAL_NAME.test(tmux)) return new Response("invalid terminal", { status: 400 });
        if (server.upgrade(req, { data: { host, cols, rows, tmux } })) return undefined;
        return new Response("upgrade failed", { status: 400 });
      }
      return app.fetch(req);
    },
    websocket: {
      open: (ws) => (isBrowser(ws) ? browserWebsocket.open(ws) : termWebsocket.open(ws as ServerWebSocket<TermWsData>)),
      message: (ws, msg) => (isBrowser(ws) ? browserWebsocket.message(ws, msg) : termWebsocket.message(ws as ServerWebSocket<TermWsData>, msg)),
      close: (ws) => (isBrowser(ws) ? browserWebsocket.close(ws) : termWebsocket.close(ws as ServerWebSocket<TermWsData>)),
    },
  });
  console.log(`nebula home on :${port} db=${DB_PATH} storage=${storage.remote ? "r2" : "disk"} skills=${store.listSkills().length}`);
}
