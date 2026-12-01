#!/usr/bin/env bun
import { homedir, hostname, tmpdir } from "node:os";
import { basename, dirname, join, relative, resolve } from "node:path";
import { readdirSync, statSync, existsSync, readFileSync, mkdirSync, mkdtempSync, rmSync, symlinkSync } from "node:fs";

const HELP = `nh — deterministic client for the Nebula Home API (/api/v1)

Usage: nh <command> [args] [--json | --pretty] [--field a.b,c]

  health
  context [--project P]
  search "<query>" [--project P] [--kind K] [--limit N]
  card ensure [--project P] [--title T]
  card list [--project P] [--stage S]
  card move <card> <backlog|next|doing|review|done>
  card archive <card> [--unarchive]
  card delete <card>
  tree [card]
  node add --kind K --title T [--parent ID] [--card ID] [--summary S] [--body-file F] [--status ST]
  node get <node_id>
  node finish <node_id> --summary "..." [--status done]
  node delete <node_id>
  plan save --title T [--md FILE] [--json FILE] [--html FILE] [--card ID] [--parent ID] [--summary S]
  ticket add --title T [--parent ID] [--card ID] [--body "..."]
  ticket list [--card ID]
  ticket set <node_id> --status todo|doing|review|done
  decision add "<title>" --why "<why>" [--card ID] [--project P] [--parent ID] [--pin]
  mem add --kind fact|decision|preference|procedure|lesson --title T --body B [--project P] [--global] [--bot SLUG] [--pin]
  mem list [--project P] [--kind K] [--pinned] [--bot SLUG]
  mem supersede <id> --title T --body B [--kind K]
  mem delete <memory_id>
  artifact publish <file-or-dir> --kind recap|diagram|e2e|prototype --title T [--card ID] [--parent ID] [--entry index.html] [--summary S]
  bot new --name N [--job J] [--instructions I] [--kind claude|codex|antigravity] [--model M] [--effort E] [--projects a,b] [--avatar URL]
  bot list
  bot show <id|slug>
  auto add --bot SLUG --title T --prompt P --schedule "<5-field cron>" [--notify always|relevant|never]
  auto list --bot SLUG
  auto run <automation_id>
  run done [run_id] --summary S --notify true|false [--failed]   (run_id defaults to NH_RUN_ID)
  notify --title T --body B [--bot SLUG] [--link /path]
  spawn --project P --role orchestrator|worker|review|fix|verify [--prompt "..."] [--card ID] [--parent ID] [--host H]
        [--worktree W | --new-worktree B [--from BASE]] [--kind claude|codex|antigravity|pi] [--model M] [--effort E] [--title T]

Cross-host (every host's daemon, through the Home server):
  status                                   hosts, projects, agent counts, active agents, usage
  hosts
  projects
  worktrees [--project P] [--host H] [--tree] [--archived]
  worktree new <branch> --project P [--host H] [--from BASE]
  agents [--project P] [--host H] [--tree] [--archived]
  agent show|read|approve|archive|delete <id|name> [--project P] [--host H]   (read: [--lines N]; archive: [--unarchive])
  agent send <id|name> "<text>" [--project P] [--host H]
  agent wait <id|name>... [--project P] [--host H] [--timeout S] [--any]

Config: NH_API_URL (default http://127.0.0.1:4310), NH_API_TOKEN, NH_TIMEOUT_MS; also read from ~/.config/nebula-home.env.
Ambient: NEBULA_CARD_ID, NEBULA_NODE_ID, NEBULA_AGENT_ID; the git repo and branch give the default project and checkout.
Output: JSON; pretty JSON when stdout is a TTY or with --pretty; --json forces compact JSON (except in plan save, where --json FILE is the plan's data).
`;

class UsageError extends Error {}

const BOOL_FLAGS = new Set(["json", "pretty", "pin", "pinned", "global", "help", "init", "unarchive", "failed", "tree", "archived", "any"]);

function parseArgs(argv: string[]) {
  const jsonTakesFile = argv[0] === "plan" && argv[1] === "save";
  const pos: string[] = [];
  const flags: Record<string, string | boolean> = {};
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i]!;
    if (a === "-h") { flags.help = true; continue; }
    if (!a.startsWith("--")) { pos.push(a); continue; }
    const eq = a.indexOf("=");
    const key = eq > 0 ? a.slice(2, eq) : a.slice(2);
    if (eq > 0) flags[key] = a.slice(eq + 1);
    else if (BOOL_FLAGS.has(key) && !(key === "json" && jsonTakesFile)) flags[key] = true;
    else {
      const v = argv[++i];
      if (v === undefined) throw new UsageError("--" + key + " needs a value");
      flags[key] = v;
    }
  }
  return { pos, flags };
}

function loadEnvFile(): Record<string, string> {
  const path = join(homedir(), ".config", "nebula-home.env");
  if (!existsSync(path)) return {};
  const out: Record<string, string> = {};
  for (const line of readFileSync(path, "utf8").split("\n")) {
    const m = line.match(/^\s*(?:export\s+)?([A-Z_][A-Z0-9_]*)\s*=\s*(.*?)\s*$/);
    if (m) out[m[1]!] = m[2]!.replace(/^(['"])(.*)\1$/, "$2");
  }
  return out;
}

const fileEnv = loadEnvFile();
const env = (k: string) => process.env[k] || fileEnv[k] || undefined;
const API = (env("NH_API_URL") ?? "http://127.0.0.1:4310").replace(/\/+$/, "");
const TOKEN = env("NH_API_TOKEN");
const TIMEOUT = Number(env("NH_TIMEOUT_MS") ?? 15000);

function git(...args: string[]): string | undefined {
  try {
    const r = Bun.spawnSync(["git", ...args], { stdout: "pipe", stderr: "ignore" });
    return r.exitCode === 0 ? r.stdout.toString().trim() || undefined : undefined;
  } catch { return undefined; }
}

function gitContext() {
  const common = git("rev-parse", "--path-format=absolute", "--git-common-dir");
  const top = git("rev-parse", "--show-toplevel");
  const remote = git("remote", "get-url", "origin");
  let project: string | undefined;
  if (common) project = basename(common) === ".git" ? basename(dirname(common)) : basename(common).replace(/\.git$/, "");
  if (!project && remote) project = basename(remote).replace(/\.git$/, "");
  const branch = git("rev-parse", "--abbrev-ref", "HEAD");
  return { project, branch: branch === "HEAD" ? undefined : branch, path: top };
}

let gitCache: ReturnType<typeof gitContext> | undefined;
const gitCtx = () => (gitCache ??= gitContext());

function str(f: Record<string, string | boolean>, k: string): string | undefined {
  const v = f[k];
  return typeof v === "string" ? v : undefined;
}
function need(f: Record<string, string | boolean>, k: string): string {
  const v = str(f, k);
  if (!v) throw new UsageError("--" + k + " is required");
  return v;
}
function needPos(pos: string[], i: number, name: string): string {
  const v = pos[i];
  if (!v) throw new UsageError("missing <" + name + ">");
  return v;
}

const project = (f: Record<string, string | boolean>) => str(f, "project") ?? gitCtx().project;
const cardId = (f: Record<string, string | boolean>, explicit?: string) => {
  const c = explicit ?? str(f, "card") ?? env("NEBULA_CARD_ID");
  if (!c) throw new UsageError("no card: pass --card or set NEBULA_CARD_ID (nh card ensure creates one)");
  return c.replace(/^#/, "");
};
const parentId = (f: Record<string, string | boolean>) => str(f, "parent") ?? env("NEBULA_NODE_ID");
const createdBy = () => ({ kind: "agent", name: env("NEBULA_AGENT_ID") ?? "claude" });

function qs(params: Record<string, string | undefined>) {
  const p = new URLSearchParams();
  for (const [k, v] of Object.entries(params)) if (v !== undefined && v !== "") p.set(k, v);
  const s = p.toString();
  return s ? "?" + s : "";
}

class ApiError extends Error {
  constructor(public status: number, public body: unknown, public path: string) {
    super("HTTP " + status + " " + path);
  }
}

async function api(method: string, path: string, body?: unknown, timeoutMs = TIMEOUT): Promise<any> {
  const headers: Record<string, string> = { accept: "application/json" };
  if (TOKEN) headers.authorization = "Bearer " + TOKEN;
  let payload: BodyInit | undefined;
  if (body instanceof FormData) payload = body;
  else if (body !== undefined) {
    headers["content-type"] = "application/json";
    payload = JSON.stringify(stripUndefined(body));
  }
  const res = await fetch(API + path, { method, headers, body: payload, signal: AbortSignal.timeout(timeoutMs) });
  const text = await res.text();
  let data: unknown = text;
  try { data = text ? JSON.parse(text) : null; } catch {}
  if (!res.ok) throw new ApiError(res.status, data, method + " " + path);
  return data;
}

function stripUndefined(v: unknown): unknown {
  if (Array.isArray(v)) return v.map(stripUndefined);
  if (v && typeof v === "object" && v.constructor === Object) {
    return Object.fromEntries(Object.entries(v).filter(([, x]) => x !== undefined).map(([k, x]) => [k, stripUndefined(x)]));
  }
  return v;
}

async function readText(path: string) {
  const f = Bun.file(path);
  if (!(await f.exists())) throw new UsageError("file not found: " + path);
  return f.text();
}

function walk(root: string): string[] {
  const st = statSync(root);
  if (st.isFile()) return [root];
  const out: string[] = [];
  for (const name of readdirSync(root).sort()) {
    if (name === ".DS_Store" || name === "node_modules" || name === ".git") continue;
    const p = join(root, name);
    if (statSync(p).isDirectory()) out.push(...walk(p));
    else out.push(p);
  }
  return out;
}

async function upload(target: string, fields: Record<string, string | undefined>) {
  const abs = resolve(target);
  if (!existsSync(abs)) throw new UsageError("not found: " + target);
  const isDir = statSync(abs).isDirectory();
  const files = walk(abs);
  if (!files.length) throw new UsageError("nothing to upload in " + target);
  const form = new FormData();
  for (const [k, v] of Object.entries(fields)) if (v !== undefined) form.append(k, v);
  for (const f of files) {
    const rel = isDir ? relative(abs, f).split("\\").join("/") : basename(f);
    form.append("files[]", Bun.file(f), rel);
    form.append("paths[]", rel);
  }
  return api("POST", "/api/v1/artifacts/upload", form);
}

const LOCAL_FILE_ARGS: Record<string, { pos?: number; flags: string[] }> = {
  "artifact publish": { pos: 0, flags: [] },
  "plan save": { flags: ["html", "md", "json"] },
  "grill publish": { flags: ["html", "md"] },
  "node add": { flags: ["body-file"] },
};

// In ssh mode the remote nh cannot see local paths: link each one into a staging dir that is
// sent as a tar on stdin, and rewrite the argument to its relative path inside that tar.
function stageLocalFiles(argv: string[]): { argv: string[]; dir?: string } {
  const verb = LOCAL_FILE_ARGS[argv[0] + " " + argv[1]];
  if (!verb) return { argv };
  const out = [...argv];
  let dir: string | undefined;
  const stage = (i: number, path: string | undefined, prefix = "") => {
    if (path === undefined) return;
    const abs = resolve(path);
    if (!existsSync(abs)) throw new UsageError("not found: " + path);
    dir ??= mkdtempSync(join(tmpdir(), "nh-send-"));
    mkdirSync(join(dir, String(i)));
    symlinkSync(abs, join(dir, String(i), basename(abs)));
    out[i] = prefix + i + "/" + basename(abs);
  };
  let posIdx = -1;
  for (let i = 2; i < argv.length; i++) {
    const a = argv[i]!;
    if (a === "-h") continue;
    if (!a.startsWith("--")) {
      if (++posIdx === verb.pos) stage(i, a);
      continue;
    }
    const eq = a.indexOf("=");
    const key = eq > 0 ? a.slice(2, eq) : a.slice(2);
    if (eq > 0) { if (verb.flags.includes(key)) stage(i, a.slice(eq + 1), a.slice(0, eq + 1)); continue; }
    if (BOOL_FLAGS.has(key) && !(key === "json" && verb.flags.includes("json"))) continue;
    if (verb.flags.includes(key)) stage(i + 1, argv[i + 1]);
    i++;
  }
  return { argv: out, dir };
}

type Handler = (pos: string[], f: Record<string, string | boolean>) => Promise<unknown>;

const commands: Record<string, Handler> = {
  "health": () => api("GET", "/api/v1/health"),

  "project list": () => api("GET", "/api/v1/projects"),

  "project add": (p, f) => api("POST", "/api/v1/projects/register", {
    name: p[0] ?? str(f, "name") ?? gitCtx().project,
    path: str(f, "path"),
    repo_url: str(f, "repo") ?? str(f, "repo-url"),
    default_host: str(f, "host") ?? "leaseweb",
    init: f.init === true,
  }),

  "project create": (p, f) => api("POST", "/api/v1/projects/register", {
    name: needPos(p, 0, "name"),
    path: str(f, "path"),
    repo_url: str(f, "repo") ?? str(f, "repo-url"),
    default_host: str(f, "host") ?? "leaseweb",
    init: true,
  }),

  "context": (_p, f) => api("GET", "/api/v1/context" + qs({ project: project(f) })),

  "search": (p, f) => api("GET", "/api/v1/search" + qs({
    q: needPos(p, 0, "query"), project: str(f, "project"), kind: str(f, "kind"), limit: str(f, "limit"),
  })),

  "card ensure": (_p, f) => {
    const g = gitCtx();
    return api("POST", "/api/v1/cards/ensure", {
      card_id: env("NEBULA_CARD_ID"),
      project: project(f),
      title: str(f, "title") ?? g.branch ?? project(f) ?? "untitled",
      checkout: g.branch || g.path ? { host: str(f, "host") ?? hostname().replace(/\.local$/, ""), branch: g.branch, path: g.path } : undefined,
      created_by: createdBy(),
    });
  },

  "card list": (_p, f) => api("GET", "/api/v1/cards" + qs({ project: str(f, "project"), stage: str(f, "stage") })),

  "card move": (p) => api("PATCH", "/api/v1/cards/" + encodeURIComponent(cardId({}, needPos(p, 0, "card"))), { stage: needPos(p, 1, "stage") }),

  "card archive": (p, f) => api("POST", "/api/v1/cards/" + encodeURIComponent(cardId({}, needPos(p, 0, "card"))) + "/archive", {
    unarchive: f.unarchive === true,
  }),

  "card delete": (p) => api("DELETE", "/api/v1/cards/" + encodeURIComponent(cardId({}, needPos(p, 0, "card")))),

  "card update": (p, f) => api("PATCH", "/api/v1/cards/" + encodeURIComponent(cardId(f, p[0])), {
    title: str(f, "title"),
    summary: str(f, "summary"),
    stage: str(f, "stage"),
    project: str(f, "project"),
  }),

  "grill publish": async (_p, f) => {
    const title = need(f, "title");
    const summary = need(f, "summary");
    const proj = str(f, "project") ?? (f.global ? undefined : gitCtx().project);
    const existingCard = str(f, "card") ?? env("NEBULA_CARD_ID");
    const ensured = existingCard
      ? { card: await api("PATCH", "/api/v1/cards/" + encodeURIComponent(existingCard.replace(/^#/, "")), { title, summary, stage: str(f, "stage") ?? "next" }), created: false }
      : await api("POST", "/api/v1/cards/ensure", { project: proj, title, created_by: createdBy() });
    const cId = ensured.card.id;
    if (!existingCard) {
      await api("PATCH", "/api/v1/cards/" + encodeURIComponent(cId), { summary, stage: str(f, "stage") ?? "next" });
    }
    const mdFile = str(f, "md");
    const htmlFile = str(f, "html");
    const body_md = mdFile ? await readText(mdFile) : summary;
    let grillNode: any;
    if (htmlFile) {
      const up = await upload(htmlFile, {
        card_id: cId, kind: "recap", title: `Grill · ${title}`, summary,
        entry: statSync(resolve(htmlFile)).isDirectory() ? (str(f, "entry") ?? "index.html") : basename(htmlFile),
      });
      grillNode = await api("PATCH", "/api/v1/nodes/" + encodeURIComponent(up.node.id), { body_md, status: "done" });
    } else {
      grillNode = await api("POST", "/api/v1/cards/" + encodeURIComponent(cId) + "/nodes", {
        kind: "plan", title: `Grill · ${title}`, summary, status: "done", body_md, created_by: createdBy(),
      });
    }
    const baseUrl = (env("NH_PUBLIC_URL") ?? "https://code.possu.dev").replace(/\/$/, "");
    return { card: ensured.card, node: grillNode, url: `${baseUrl}/features?card=${encodeURIComponent(cId)}` };
  },

  "tree": (p, f) => api("GET", "/api/v1/cards/" + encodeURIComponent(cardId(f, p[0])) + "/tree"),

  "node add": async (_p, f) => {
    const bodyFile = str(f, "body-file");
    return api("POST", "/api/v1/cards/" + encodeURIComponent(cardId(f)) + "/nodes", {
      parent_id: parentId(f), kind: need(f, "kind"), title: need(f, "title"),
      summary: str(f, "summary"), status: str(f, "status"),
      body_md: bodyFile ? await readText(bodyFile) : str(f, "body"),
      created_by: createdBy(),
    });
  },

  "node get": (p) => api("GET", "/api/v1/nodes/" + encodeURIComponent(needPos(p, 0, "node_id"))),

  "node finish": (p, f) => api("PATCH", "/api/v1/nodes/" + encodeURIComponent(needPos(p, 0, "node_id")), {
    summary: need(f, "summary"), status: str(f, "status") ?? "done",
  }),

  "node delete": (p) => api("DELETE", "/api/v1/nodes/" + encodeURIComponent(needPos(p, 0, "node_id"))),

  "plan save": async (_p, f) => {
    const card = cardId(f);
    const title = need(f, "title");
    const md = str(f, "md");
    const json = str(f, "json");
    if (f.json === true) throw new UsageError("plan save: --json needs a FILE");
    const html = str(f, "html");
    const body_md = md ? await readText(md) : undefined;
    const data_json = json ? JSON.parse(await readText(json)) : undefined;
    if (!html) {
      return api("POST", "/api/v1/cards/" + encodeURIComponent(card) + "/plans", {
        parent_id: parentId(f), title, summary: str(f, "summary"), body_md, data_json,
      });
    }
    const up = await upload(html, {
      card_id: card, parent_id: parentId(f), kind: "plan", title,
      summary: str(f, "summary"), entry: statSync(resolve(html)).isDirectory() ? (str(f, "entry") ?? "index.html") : basename(html),
    });
    if (body_md === undefined && data_json === undefined) return up;
    const node = await api("PATCH", "/api/v1/nodes/" + encodeURIComponent(up.node.id), { body_md, data_json });
    return { ...up, node };
  },

  "ticket add": (_p, f) => api("POST", "/api/v1/cards/" + encodeURIComponent(cardId(f)) + "/nodes", {
    parent_id: parentId(f), kind: "ticket", title: need(f, "title"),
    body_md: str(f, "body"), summary: str(f, "summary"), status: str(f, "status") ?? "todo",
    created_by: createdBy(),
  }),

  "ticket list": async (_p, f) => {
    const r = await api("GET", "/api/v1/cards/" + encodeURIComponent(cardId(f)));
    return { items: (r.nodes ?? []).filter((n: { kind: string }) => n.kind === "ticket") };
  },

  "ticket set": (p, f) => api("PATCH", "/api/v1/nodes/" + encodeURIComponent(needPos(p, 0, "node_id")), { status: need(f, "status") }),

  "decision add": (p, f) => api("POST", "/api/v1/cards/" + encodeURIComponent(cardId(f)) + "/decisions", {
    parent_id: parentId(f), title: needPos(p, 0, "title"), why: need(f, "why"),
    project: project(f), pinned: f.pin === true,
  }),

  "mem add": (_p, f) => {
    const bot = str(f, "bot");
    const proj = f.global === true || bot ? undefined : project(f);
    return api("POST", "/api/v1/memories", {
      kind: need(f, "kind"), scope: bot ? "bot" : proj ? "project" : "global", project: proj, bot,
      title: need(f, "title"), body: need(f, "body"), pinned: f.pin === true,
      source_node_id: env("NEBULA_NODE_ID"),
    });
  },

  "mem list": (_p, f) => api("GET", "/api/v1/memories" + qs({
    project: str(f, "project"), kind: str(f, "kind"), pinned: f.pinned === true ? "true" : undefined, bot: str(f, "bot"),
  })),

  "bot new": (_p, f) => api("POST", "/api/v1/bots", {
    name: need(f, "name"), job: str(f, "job") ?? "", instructions: str(f, "instructions") ?? "", kind: str(f, "kind"),
    model: str(f, "model"), effort: str(f, "effort"), avatar_url: str(f, "avatar"),
    projects: str(f, "projects")?.split(",").map((s) => s.trim()).filter(Boolean),
  }),

  "bot list": () => api("GET", "/api/v1/bots"),

  "bot show": (p) => api("GET", "/api/v1/bots/" + encodeURIComponent(needPos(p, 0, "id|slug"))),

  "auto add": (_p, f) => api("POST", "/api/v1/bots/" + encodeURIComponent(need(f, "bot")) + "/automations", {
    title: need(f, "title"), prompt: need(f, "prompt"), schedule: need(f, "schedule"), notify: str(f, "notify"),
  }),

  "auto list": (_p, f) => api("GET", "/api/v1/bots/" + encodeURIComponent(need(f, "bot")) + "/automations"),

  "auto run": (p) => api("POST", "/api/v1/automations/" + encodeURIComponent(needPos(p, 0, "automation_id")) + "/run"),

  "run done": (p, f) => {
    const id = p[0] ?? env("NH_RUN_ID");
    if (!id) throw new UsageError("missing <run_id> (or set NH_RUN_ID)");
    const notify = need(f, "notify");
    if (notify !== "true" && notify !== "false") throw new UsageError("--notify must be true or false");
    return api("POST", "/api/v1/runs/" + encodeURIComponent(id) + "/done", {
      summary: need(f, "summary"), notify: notify === "true", ok: f.failed !== true,
    });
  },

  "notify": (_p, f) => api("POST", "/api/v1/notifications", {
    title: need(f, "title"), body: str(f, "body") ?? "", bot: str(f, "bot"), link: str(f, "link"),
  }),

  "mem supersede": (p, f) => api("POST", "/api/v1/memories/" + encodeURIComponent(needPos(p, 0, "id")) + "/supersede", {
    title: need(f, "title"), body: need(f, "body"), kind: str(f, "kind"),
  }),

  "mem delete": (p) => api("DELETE", "/api/v1/memories/" + encodeURIComponent(needPos(p, 0, "memory_id"))),

  "artifact publish": (p, f) => {
    const target = needPos(p, 0, "file-or-dir");
    const isDir = existsSync(target) && statSync(target).isDirectory();
    return upload(target, {
      card_id: cardId(f), parent_id: parentId(f), kind: need(f, "kind"), title: need(f, "title"),
      summary: str(f, "summary"), entry: str(f, "entry") ?? (isDir ? "index.html" : basename(target)),
    });
  },

  "spawn": (_p, f) => {
    if (str(f, "worktree") && str(f, "new-worktree")) throw new UsageError("pass --worktree or --new-worktree, not both");
    if (str(f, "from") && !str(f, "new-worktree")) throw new UsageError("--from needs --new-worktree");
    return api("POST", "/api/v1/spawn", {
      card_id: str(f, "card") ?? env("NEBULA_CARD_ID"), parent_node_id: parentId(f), parent_session_id: env("NEBULA_AGENT_ID"),
      project: need(f, "project"), role: need(f, "role"), prompt: str(f, "prompt"),
      host: str(f, "host"), worktree: str(f, "worktree"), new_worktree: str(f, "new-worktree"), from: str(f, "from"),
      model: str(f, "model"), effort: str(f, "effort"), title: str(f, "title"), kind: str(f, "kind"),
    }, Math.max(TIMEOUT, 90_000));
  },

  "status": () => api("GET", "/api/v1/status", undefined, Math.max(TIMEOUT, 30_000)),
  "hosts": () => api("GET", "/api/v1/hosts?live=1", undefined, Math.max(TIMEOUT, 30_000)),
  "projects": () => api("GET", "/api/v1/projects?live=1", undefined, Math.max(TIMEOUT, 30_000)),
  "worktrees": (_p, f) => api("GET", "/api/v1/worktrees" + fleetQs(f), undefined, Math.max(TIMEOUT, 30_000)),
  "worktree new": (p, f) => api("POST", "/api/v1/worktrees", {
    project: need(f, "project"), host: str(f, "host"), branch: p.length ? p.join(" ") : need(f, "branch"), from: str(f, "from"),
  }, Math.max(TIMEOUT, 90_000)),
  "agents": (_p, f) => api("GET", "/api/v1/agents" + fleetQs(f), undefined, Math.max(TIMEOUT, 30_000)),
  "agent show": (p, f) => api("GET", agentPath(p, f)),
  "agent read": (p, f) => api("GET", agentPath(p, f, "/read", { lines: str(f, "lines") }), undefined, Math.max(TIMEOUT, 30_000)),
  "agent send": (p, f) => {
    const text = p.slice(1).join(" ") || str(f, "text");
    if (!text) throw new UsageError("missing <text>");
    return api("POST", agentPath(p, f, "/send"), { text }, Math.max(TIMEOUT, 45_000));
  },
  "agent approve": (p, f) => api("POST", agentPath(p, f, "/approve"), {}),
  "agent archive": (p, f) => api("POST", agentPath(p, f, "/archive"), { unarchive: f.unarchive === true }),
  "agent delete": (p, f) => api("DELETE", agentPath(p, f)),
  "agent wait": (p, f) => {
    if (!p.length) throw new UsageError("missing <id|name>...");
    const timeout = Number(str(f, "timeout") ?? 600);
    if (!Number.isInteger(timeout) || timeout <= 0) throw new UsageError("--timeout must be a positive number of seconds");
    return api("POST", "/api/v1/agents/wait", { agents: p, project: str(f, "project"), host: str(f, "host"), timeout, any: f.any === true || undefined },
      (timeout + 30) * 1000);
  },
};

function fleetQs(f: Record<string, string | boolean>) {
  return qs({ project: str(f, "project"), host: str(f, "host"), tree: f.tree === true ? "1" : undefined, archived: f.archived === true ? "1" : undefined });
}

function agentPath(p: string[], f: Record<string, string | boolean>, suffix = "", extra: Record<string, string | undefined> = {}) {
  return "/api/v1/agents/" + encodeURIComponent(needPos(p, 0, "id|name")) + suffix + qs({ project: str(f, "project"), host: str(f, "host"), ...extra });
}

const DOT: Record<string, string> = { needs: "●!", running: "●", done: "✓", queued: "○", off: "·" };

/** The TUI's connectors: `├─` for a sibling below, `└─` for the last, `│` carried down while a parent has more children. */
function renderLineage(items: any[]): string {
  const lines: string[] = [];
  const label = (n: any) => {
    const wt = n.type === "worktree" ? `(wt) ${n.label}${n.is_main ? " [main]" : ""}` : `${n.label}${n.kind ? " · " + n.kind : ""}`;
    return `${DOT[n.dot] ?? "·"} ${wt} @${n.host}${n.type === "agent" ? "  " + n.id : ""}${n.archived ? " (archived)" : ""}`;
  };
  const walk = (ns: any[], prefix: string) => ns.forEach((n, i) => {
    const last = i === ns.length - 1;
    lines.push(prefix + (last ? "└─ " : "├─ ") + label(n));
    const inner = prefix + (last ? "   " : "│  ");
    if (n.type === "worktree" && n.from) lines.push(inner + "   from " + n.from);
    walk(n.children ?? [], inner);
  });
  let group = "";
  for (const r of items) {
    const g = r.project + "@" + r.host;
    if (g !== group) { lines.push((group ? "\n" : "") + g); group = g; }
    walk([r], "");
  }
  return lines.join("\n");
}

function renderStatus(r: any): string {
  const n = (a: any) => `${a.running} running · ${a.needs} needs · ${a.total} total`;
  const out = ["hosts:"];
  for (const h of r.hosts ?? []) out.push(`  ${h.reachable ? "●" : "·"} ${h.name}${h.local ? " (local)" : ""}  ${h.reachable ? n(h.agents) : h.error ?? "unreachable"}`);
  out.push(`agents: ${n(r.agents)}    cards in doing/review: ${r.cards}`);
  out.push("projects: " + (r.projects ?? []).map((p: any) => `${p.name}@${p.hosts.join(",") || "-"}`).join("  "));
  if ((r.active ?? []).length) out.push("active:", ...r.active.map((a: any) => `  ${DOT[a.dot]} ${a.name}  ${a.project}@${a.host} ${a.worktree}  ${a.id}`));
  return out.join("\n");
}

function pick(v: unknown, path: string): unknown {
  return path.split(".").reduce<any>((o, k) => (o == null ? undefined : o[k]), v);
}

function renderTree(r: any): string {
  const c = r.card ?? {};
  const lines = ["#" + c.number + " [" + c.stage + "] " + c.title + "  (" + c.id + ")"];
  const kids = new Map<string | null, any[]>();
  for (const n of r.outline ?? []) {
    const k = n.parent_id ?? null;
    if (!kids.has(k)) kids.set(k, []);
    kids.get(k)!.push(n);
  }
  const visit = (id: string | null, depth: number) => {
    for (const n of (kids.get(id) ?? []).sort((a, b) => a.seq - b.seq)) {
      lines.push("  ".repeat(depth + 1) + "- " + n.kind + " [" + n.status + "] " + n.title + "  " + n.id + (n.summary ? "\n" + "  ".repeat(depth + 2) + n.summary : ""));
      visit(n.id, depth + 1);
    }
  };
  visit(null, 0);
  return lines.join("\n");
}

async function main() {
  let rawArgv = Bun.argv.slice(2);
  const sshHost = env("NH_SSH_HOST");
  if (sshHost && !env("NH_LOCAL_EXEC") && rawArgv.length > 0 && rawArgv[0] !== "help" && rawArgv[0] !== "-h" && rawArgv[0] !== "--help") {
    const staged = stageLocalFiles(rawArgv);
    const quoted = staged.argv.map((a) => "'" + a.replace(/'/g, "'\\''") + "'").join(" ");
    const envPrefix = ["NEBULA_CARD_ID", "NEBULA_NODE_ID", "NEBULA_AGENT_ID"]
      .filter((k) => process.env[k])
      .map((k) => `${k}='${process.env[k]!.replace(/'/g, "'\\''")}'`)
      .join(" ");
    const cmd = `${envPrefix ? envPrefix + " " : ""}NH_LOCAL_EXEC=1 ~/.local/bin/nh ${staged.dir ? "--stdin-tar " : ""}${quoted}`;
    const tar = staged.dir
      ? Bun.spawn(["tar", "-chf", "-", "--no-xattrs", "--exclude", ".DS_Store", "--exclude", "node_modules", "--exclude", ".git", "-C", staged.dir, "."], { stdout: "pipe", stderr: "inherit", env: { ...process.env, COPYFILE_DISABLE: "1" } })
      : undefined;
    const proc = Bun.spawn(["ssh", "-o", "BatchMode=yes", "-o", "ConnectTimeout=5", sshHost, cmd], {
      stdin: tar ? tar.stdout : undefined, stdout: "inherit", stderr: "inherit",
    });
    const [code, tarCode] = await Promise.all([proc.exited, tar?.exited]);
    if (staged.dir) rmSync(staged.dir, { recursive: true, force: true });
    process.exit(code || (tarCode ?? 0));
  }
  let recvDir: string | undefined;
  if (rawArgv[0] === "--stdin-tar") {
    rawArgv = rawArgv.slice(1);
    recvDir = mkdtempSync(join(tmpdir(), "nh-recv-"));
    const tar = Bun.spawnSync(["tar", "-xf", "-", "-C", recvDir], { stdin: "inherit", stderr: "inherit" });
    if (tar.exitCode !== 0) throw new Error("could not unpack the files sent over ssh");
    process.chdir(recvDir);
  }
  try {
    await run(rawArgv);
  } finally {
    if (recvDir) rmSync(recvDir, { recursive: true, force: true });
  }
}

async function run(rawArgv: string[]) {
  const { pos, flags } = parseArgs(rawArgv);
  if (flags.help || !pos.length || pos[0] === "help") { console.log(HELP); return; }
  const two = pos[0] + " " + (pos[1] ?? "");
  const [name, rest] = commands[two] ? [two, pos.slice(2)] : [pos[0]!, pos.slice(1)];
  const handler = commands[name];
  if (!handler) throw new UsageError("unknown command: " + pos.slice(0, 2).join(" "));
  const out = await handler(rest, flags);
  const field = str(flags, "field");
  if (field) {
    console.log(field.split(",").map((p) => { const v = pick(out, p); return typeof v === "object" ? JSON.stringify(v) : String(v ?? ""); }).join("\t"));
    return;
  }
  const human = flags.json !== true && (flags.pretty === true || process.stdout.isTTY);
  if (human && name === "tree") console.log(renderTree(out));
  else if (human && (name === "agents" || name === "worktrees") && flags.tree === true) console.log(renderLineage((out as any).items ?? []));
  else if (human && name === "status") console.log(renderStatus(out));
  else if (human && name === "agent read") console.log((out as any).output);
  else console.log(human ? JSON.stringify(out, null, 2) : JSON.stringify(out));
}

main().catch((e) => {
  if (e instanceof UsageError) {
    console.error(JSON.stringify({ error: e.message, usage: "nh --help" }));
    process.exit(2);
  }
  if (e instanceof ApiError) {
    console.error(JSON.stringify({ error: e.message, status: e.status, body: e.body }));
    process.exit(1);
  }
  const msg = e?.name === "TimeoutError" ? "timeout after " + TIMEOUT + "ms: " + API : (e?.message ?? String(e));
  console.error(JSON.stringify({ error: msg, api: API }));
  process.exit(1);
});
