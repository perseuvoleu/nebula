import { sshNebula } from "./hosts";

const BIN = process.env.NH_NEBULA_BIN ?? "nebula";
const ROLES = new Set(["worker", "review", "fix", "verify", "research"]);

export class NebulaError extends Error {
  constructor(message: string, readonly exitCode: number) { super(message); }
}

async function run(args: string[], env: Record<string, string> = {}, timeoutMs?: number): Promise<string> {
  const proc = Bun.spawn([BIN, ...args], { env: { ...process.env, ...env }, stdout: "pipe", stderr: "pipe", timeout: timeoutMs });
  const [out, err, code] = await Promise.all([new Response(proc.stdout).text(), new Response(proc.stderr).text(), proc.exited]);
  if (code !== 0) throw new NebulaError((err || out).trim() || `nebula exited ${code}`, code);
  return out;
}

const projectArg = (project?: string, host?: string) =>
  project ? ["--project", host && !project.includes("@") ? `${project}@${host}` : project] : [];

const parseJson = (out: string): unknown => {
  try { return JSON.parse(out); } catch { return { output: out.trim() }; }
};

export async function listSessions(project?: string): Promise<unknown> {
  return parseJson(await run(["agent", "list", ...(project ? projectArg(project) : ["--all"])]));
}

export async function listWorktrees(project?: string): Promise<unknown> {
  return parseJson(await run(["worktree", "list", ...(project ? projectArg(project) : ["--all"])]));
}

export interface SpawnArgs {
  project?: string | null; role: string; prompt: string; kind?: string; model?: string; effort?: string;
  host?: string; worktree?: string; title?: string; cardId: string; nodeId: string;
}

/** The daemon spawns the session, so env alone does not reach it: the card and node ids also lead the prompt. */
export async function spawnSession(a: SpawnArgs): Promise<Record<string, unknown>> {
  const isHome = a.role === "home" || !a.project;
  const targetProject = a.project || process.env.NH_HOME_PROJECT || "nebula";
  const header = `[nebula-home] NEBULA_CARD_ID=${a.cardId} NEBULA_NODE_ID=${a.nodeId} NH_API_URL=${process.env.NH_PUBLIC_URL ?? `http://127.0.0.1:${process.env.NH_PORT ?? 4310}`}${isHome ? " MODE=universal-home (all projects; use nh context, nh search, nh tree, nh project create, nh spawn --project <p> --host <leaseweb|host> --role orchestrator)" : ""}`;
  const isRemoteHost = Boolean(a.host && a.host !== "local" && a.host !== "leaseweb");
  const baseArgs = ["agent", "new", "--worktree", a.worktree || "primary", "--prompt", `${header}\n\n${a.prompt}`];
  if (a.kind) baseArgs.push("--kind", a.kind);
  if (a.model) baseArgs.push("--model", a.model);
  if (a.effort) baseArgs.push("--effort", a.effort);
  if (ROLES.has(a.role)) baseArgs.push("--role", a.role);
  if (a.title) baseArgs.push("--name", a.title);

  try {
    const out = parseJson(await run([...baseArgs.slice(0, 2), ...projectArg(targetProject, a.host), ...baseArgs.slice(2)], { NEBULA_CARD_ID: a.cardId, NEBULA_NODE_ID: a.nodeId }));
    return out && typeof out === "object" ? (out as Record<string, unknown>) : { output: out };
  } catch (err) {
    if (!isRemoteHost || !a.host) throw err;
    const out = await sshNebula(a.host, [...baseArgs.slice(0, 2), "--project", targetProject, ...baseArgs.slice(2)], 40_000, { NEBULA_CARD_ID: a.cardId, NEBULA_NODE_ID: a.nodeId });
    const parsed = parseJson(out);
    return parsed && typeof parsed === "object" ? (parsed as Record<string, unknown>) : { output: parsed };
  }
}

export async function addProject(path: string): Promise<string> {
  return run(["add", path]);
}

export interface AgentInfo { id: string; name: string; status: string; status_changed_at?: number; archived?: boolean; alive?: boolean }

export async function projectSessions(project: string): Promise<AgentInfo[]> {
  const rows = parseJson(await run(["agent", "list", "--project", project]));
  return Array.isArray(rows) ? (rows as AgentInfo[]) : [];
}

/** `agent show` by id, the only listing that says whether the PTY is live; null when the id is gone. */
export async function showSession(id: string, project: string): Promise<AgentInfo | null> {
  try {
    return parseJson(await run(["agent", "show", "--project", project, "--", id])) as AgentInfo;
  } catch (err) {
    if (err instanceof NebulaError && /no agent named/.test(err.message)) return null;
    throw err;
  }
}

export async function restartSession(id: string, project: string): Promise<void> {
  await run(["agent", "restart", "--project", project, "--", id]);
}

export async function readSession(id: string, project: string): Promise<string> {
  return run(["agent", "read", "--project", project, "--", id]);
}

export async function newAgent(a: { project: string; name: string; prompt?: string; kind?: string; model?: string | null;
  effort?: string | null; env?: Record<string, string> }): Promise<Record<string, unknown>> {
  const args = ["agent", "new", "--project", a.project, "--worktree", "primary", "--name", a.name];
  if (a.kind) args.push("--kind", a.kind);
  if (a.model) args.push("--model", a.model);
  if (a.effort) args.push("--effort", a.effort);
  if (a.prompt) args.push("--prompt", a.prompt);
  const out = parseJson(await run(args, a.env));
  return out && typeof out === "object" ? (out as Record<string, unknown>) : { output: out };
}

export async function sendToSession(name: string, text: string, project?: string, timeoutMs?: number): Promise<string> {
  const flag = text.includes("\n") || Buffer.byteLength(text) > 1000 ? ["--paste"] : [];
  return (await run(["agent", "send", ...projectArg(project), ...flag, "--", name, text], {}, timeoutMs)).trim();
}

/** `agent key` takes the stable agent id; resolve a session name through `agent list` first. */
export async function approveSession(ref: string, project?: string): Promise<string> {
  let id = ref;
  if (!/^[0-9A-HJKMNP-TV-Z]{26}$/.test(ref)) {
    const rows = (await listSessions(project)) as { id: string; name: string }[];
    const hit = Array.isArray(rows) ? rows.find((r) => r.name === ref) : undefined;
    if (!hit) throw new NebulaError(`no session named ${ref}`, 2);
    id = hit.id;
  }
  return (await run(["agent", "key", ...projectArg(project), id, "Enter"])).trim();
}
