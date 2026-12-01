import { existsSync, mkdirSync } from "node:fs";
import { join } from "node:path";
import { homedir } from "node:os";
import type { Automation, Bot, Run } from "@nebula/shared";
import type { Store } from "./db";
import type { Notifier } from "./notify";
import { shouldNotify } from "./notify";
import * as nebula from "./nebula";
import type { Allowlist } from "./allowlist";

export const RUN_TIMEOUT_MS = 30 * 60_000;
const SETTLED = new Set(["finished", "terminated", "disconnected"]);
const DEFAULTS: Record<Bot["kind"], { model: string | null; effort: string | null }> = {
  claude: { model: "claude-sonnet-5-5", effort: "medium" },
  codex: { model: null, effort: "medium" },
  antigravity: { model: null, effort: null },
};

export const botsDir = () => process.env.NH_BOTS_DIR ?? join(homedir(), "bots");
export const botProject = (bot: Pick<Bot, "project">) => bot.project;
const avatarFor = (slug: string) => `https://api.dicebear.com/9.x/bottts-neutral/svg?seed=${encodeURIComponent(slug)}`;

/** The nebula side of a bot: its workspace project and its sessions. Tests substitute it. */
export interface BotRuntime {
  prepareWorkspace(bot: Bot, docs: string): Promise<void>;
  spawn(bot: Bot, a: { name: string; prompt?: string; env?: Record<string, string> }): Promise<string | null>;
  sessions(bot: Bot): Promise<nebula.AgentInfo[]>;
  session(project: string, id: string): Promise<nebula.AgentInfo | null>;
  /** Respawns a session whose PTY is gone, resuming its conversation. */
  restart(project: string, id: string): Promise<void>;
  read(project: string, id: string): Promise<string>;
  /** `timeoutMs` kills the CLI call, so a send never lands after the chat has answered. */
  send(project: string, session: string, text: string, timeoutMs?: number): Promise<void>;
}

export class Bots {
  constructor(private store: Store, private runtime: BotRuntime, private notifier: Notifier, private apiUrl: string,
    private allowlist: Allowlist = async () => [], private timing = CHAT_TIMING) {}

  async create(input: { name: string; job: string; instructions: string; kind?: Bot["kind"]; model?: string | null;
    effort?: string | null; projects?: string[]; avatar_url?: string | null }): Promise<{ bot: Bot; error?: string }> {
    const slug = this.store.uniqueBotSlug(input.name);
    const kind = input.kind ?? "claude";
    let bot = this.store.createBot({
      slug, name: input.name, job: input.job, instructions: input.instructions, kind,
      model: input.model === undefined ? DEFAULTS[kind].model : input.model,
      effort: input.effort === undefined ? DEFAULTS[kind].effort : input.effort,
      projects: input.projects ?? [], avatar_url: input.avatar_url || avatarFor(slug), workspace_path: join(botsDir(), slug),
    });
    try {
      await this.runtime.prepareWorkspace(bot, this.docs(bot));
      await this.allowlist(botProject(bot));
      const id = await this.runtime.spawn(bot, { name: bot.name });
      if (id) bot = this.store.patchBot(bot.id, { chat_session_id: id });
      return { bot };
    } catch (err) {
      return { bot, error: (err as Error).message };
    }
  }

  async update(bot: Bot, patch: Parameters<Store["patchBot"]>[1]): Promise<Bot> {
    const next = this.store.patchBot(bot.id, patch);
    await this.runtime.prepareWorkspace(next, this.docs(next)).catch((err) => console.error("bot docs", next.slug, err));
    return next;
  }

  /** Sends to the bot's chat session, reviving its PTY when the idle reaper, a daemon restart or a never-started prewarm left none;
   * starts a new session with the text as its first prompt when the old one is gone. */
  async chat(bot: Bot, text: string): Promise<{ session_id: string | null; restarted: boolean }> {
    const deadline = Date.now() + this.timing.timeoutMs;
    const project = botProject(bot);
    const s = bot.chat_session_id ? await within(this.runtime.session(project, bot.chat_session_id), deadline) : null;
    if (s && !s.archived && s.status !== "terminated") {
      if (s.alive) await this.sendBy(project, s.id, text, deadline);
      else await this.reviveAndSend(project, s.id, text, deadline);
      return { session_id: s.id, restarted: false };
    }
    const id = await this.runtime.spawn(bot, { name: bot.name, prompt: text });
    this.store.patchBot(bot.id, { chat_session_id: id });
    return { session_id: id, restarted: true };
  }

  /** Sends to a session of this host whose PTY is gone, after reviving it; false, with nothing sent, when the session is
   * live, archived or unknown. */
  async revive(project: string, id: string, text: string): Promise<boolean> {
    const deadline = Date.now() + this.timing.timeoutMs;
    const s = await within(this.runtime.session(project, id), deadline);
    if (!s || s.archived || s.alive) return false;
    await this.reviveAndSend(project, s.id, text, deadline);
    return true;
  }

  /** The screen settling is only a guess that the CLI can take input, so delivery counts once the session's status moves,
   * which the CLI's prompt-submit hook (or its busy progress edge) does as soon as it starts the turn. */
  private async reviveAndSend(project: string, id: string, text: string, deadline: number): Promise<void> {
    await within(this.runtime.restart(project, id), deadline);
    await untilScreenSettles(() => within(this.runtime.read(project, id), deadline), deadline - this.timing.confirmMs, this.timing);
    const before = await within(this.runtime.session(project, id), deadline);
    await this.sendBy(project, id, text, deadline);
    while (Date.now() < deadline) {
      const now = await within(this.runtime.session(project, id), deadline);
      if (now?.status !== before?.status || now?.status_changed_at !== before?.status_changed_at) return;
      await Bun.sleep(this.timing.pollMs);
    }
    throw new nebula.NebulaError("the session came back but did not take the message; check its terminal before sending again", 1);
  }

  /** Bun.spawn reads a 0 timeout as none, so a send is not started once the deadline has passed. */
  private async sendBy(project: string, id: string, text: string, deadline: number): Promise<void> {
    const left = deadline - Date.now();
    if (left <= 0) throw new nebula.NebulaError("the session did not answer in time; nothing was sent", 1);
    await within(this.runtime.send(project, id, text, left), deadline);
  }

  async startRun(a: Automation, now = Date.now()): Promise<Run> {
    const bot = this.store.getBot(a.bot_id);
    if (!bot) throw new Error(`bot ${a.bot_id} not found`);
    const run = this.store.createRun({ bot_id: bot.id, automation_id: a.id, started_at: now });
    this.store.patchAutomation(a.id, { last_run_at: now });
    const prompt = [
      `[nebula-bot] NH_RUN_ID=${run.id} BOT=${bot.slug} AUTOMATION="${a.title}" NH_API_URL=${this.apiUrl}`,
      "",
      a.prompt,
      "",
      `When you are done, finish with: nh run done ${run.id} --summary '...' --notify true|false`,
      `(--notify true only when the result deserves a push; add --failed when the task failed.)`,
    ].join("\n");
    try {
      const sessionId = await this.runtime.spawn(bot, {
        name: `${bot.name} · ${a.title} · ${run.id.slice(-6).toLowerCase()}`, prompt, env: { NH_RUN_ID: run.id },
      });
      return this.store.patchRun(run.id, { session_id: sessionId });
    } catch (err) {
      return this.finishRun(run.id, { summary: `could not start: ${(err as Error).message}`.slice(0, 1000), notify: true, ok: false });
    }
  }

  /** Settles a running run and notifies by its automation's rule; a run already settled is returned unchanged. */
  finishRun(id: string, input: { summary: string; notify: boolean; ok: boolean }, now = Date.now()): Run {
    const current = this.store.getRun(id);
    if (!current) throw new Error(`run ${id} not found`);
    if (current.status !== "running") return current;
    const run = this.store.patchRun(id, { status: input.ok ? "ok" : "failed", summary: input.summary, notify: input.notify, finished_at: now });
    const automation = run.automation_id ? this.store.getAutomation(run.automation_id) : null;
    const bot = this.store.getBot(run.bot_id);
    if (shouldNotify(automation?.notify ?? "always", run)) {
      const failed = run.status === "failed";
      this.notifier.notify({
        kind: failed ? "run.failed" : "run.ok", bot, run_id: run.id,
        title: `${bot?.name ?? "Bot"} · ${automation?.title ?? "run"}${failed ? " · eșuat" : ""}`,
        body: run.summary || (failed ? "Rularea a eșuat." : "Gata."),
        link: bot ? (failed ? `/bots/${bot.id}/browser` : `/bots/${bot.id}?run=${run.id}`) : null,
      });
    }
    return run;
  }

  /** Fails runs past the timeout, and runs whose session settled without calling nh run done. */
  async sweepRuns(now = Date.now()): Promise<void> {
    const running = this.store.runningRuns();
    const byBot = new Map<string, Run[]>();
    for (const run of running) {
      if (now - run.started_at > RUN_TIMEOUT_MS) {
        this.finishRun(run.id, { summary: "timed out after 30 min without nh run done", notify: true, ok: false }, now);
      } else if (run.session_id) {
        byBot.set(run.bot_id, [...(byBot.get(run.bot_id) ?? []), run]);
      }
    }
    for (const [botId, runs] of byBot) {
      const bot = this.store.getBot(botId);
      if (!bot) continue;
      let sessions: nebula.AgentInfo[];
      try { sessions = await this.runtime.sessions(bot); } catch { continue; }
      for (const run of runs) {
        const s = sessions.find((x) => x.id === run.session_id);
        const gone = !s || s.archived === true;
        if (gone || SETTLED.has(s.status)) {
          this.finishRun(run.id, { summary: `session ${gone ? "is gone" : s.status} without nh run done`, notify: true, ok: false }, now);
        }
      }
    }
  }

  docs(bot: Bot): string {
    const projects = this.store.listProjects();
    const lines = bot.projects.map((name) => {
      const path = projects.find((p) => p.name === name)?.meta_json.path;
      return `- ${name}${typeof path === "string" ? ` — ${path}` : ""}`;
    });
    const browser = process.env.NH_AGENT_BROWSER ?? "agent-browser";
    return `# ${bot.name}

You are **${bot.name}**, a bot on Nebula Home. This directory (${bot.workspace_path}) is your workspace.

## Job
${bot.job || "(not set)"}

## Instructions
${bot.instructions || "(none)"}

## Projects you may work on
${lines.length ? lines.join("\n") : "Only this workspace."}

## Memory
Your memory lives in home.db, not in files.
- Read it at the start of every task: \`nh mem list --bot ${bot.slug}\`
- Save what will matter next time: \`nh mem add --bot ${bot.slug} --kind fact|decision|preference|procedure|lesson --title T --body B\`

## Artifacts
Every HTML page or report you produce is published to Nebula Home; never leave a page only on disk.
- Once per task: \`nh card ensure --title "<task>"\`, and pass its id as \`--card\`.
- Then: \`nh artifact publish <file|dir> --kind recap|diagram|prototype --title T --card <id>\` (a directory opens at its index.html).

## Browser
Use only your own browser profile: \`${browser} --session bot-${bot.slug} --profile ${join(bot.workspace_path, "browser")}${process.platform === "linux" ? ' --args "--no-sandbox"' : ""} …\`.
When a site needs a login or a captcha you cannot pass, stop and ask the user to take over from the Browser view:
\`nh notify --bot ${bot.slug} --title "Login needed" --body "<site and why>"\`

## Runs
An automation run is a fresh session whose first prompt starts with \`[nebula-bot] NH_RUN_ID=<id>\`.
Do the task, then always finish with \`nh run done <id> --summary '<result>' --notify true|false\`
(\`--notify true\` only when the result deserves a push to the user's phone; add \`--failed\` when the task failed).
A run that ends without \`nh run done\`, or lasts over 30 minutes, is marked failed and the user is notified.

## Chat
Outside runs you are talking with the user directly. Answer in the user's language.
`;
  }
}

async function git(cwd: string, ...args: string[]): Promise<void> {
  const p = Bun.spawn(["git", "-C", cwd, "-c", "user.name=nebula-bot", "-c", "user.email=bot@nebula.local", ...args],
    { stdout: "pipe", stderr: "pipe" });
  const [err, code] = await Promise.all([new Response(p.stderr).text(), p.exited]);
  if (code !== 0) throw new Error(`git ${args[0]}: ${err.trim()}`);
}

export const nebulaRuntime: BotRuntime = {
  async prepareWorkspace(bot, docs) {
    const dir = bot.workspace_path;
    const fresh = !existsSync(join(dir, ".git"));
    mkdirSync(dir, { recursive: true });
    await Bun.write(join(dir, "CLAUDE.md"), docs);
    await Bun.write(join(dir, "AGENTS.md"), docs);
    if (!fresh) return;
    await Bun.write(join(dir, ".gitignore"), "browser/\n");
    await git(dir, "init", "-q", "-b", "main");
    await git(dir, "add", "CLAUDE.md", "AGENTS.md", ".gitignore");
    await git(dir, "commit", "-q", "-m", `bot ${bot.slug}`);
    await nebula.addProject(dir);
  },
  async spawn(bot, a) {
    const out = await nebula.newAgent({ project: botProject(bot), name: a.name, prompt: a.prompt, kind: bot.kind, model: bot.model,
      effort: bot.effort, env: a.env });
    return typeof out.id === "string" ? out.id : null;
  },
  sessions: (bot) => nebula.projectSessions(botProject(bot)),
  session: (project, id) => nebula.showSession(id, project),
  restart: (project, id) => nebula.restartSession(id, project),
  read: (project, id) => nebula.readSession(id, project),
  async send(project, session, text, timeoutMs) {
    await nebula.sendToSession(session, text, project, timeoutMs);
  },
};

/** `timeoutMs` bounds the whole chat send under the browser's 30 s abort (web/app/src/lib/v2-api.ts); `confirmMs` of it
 * is kept for the send and its turn to start. */
export const CHAT_TIMING = { settleMs: 1_200, pollMs: 300, confirmMs: 5_000, timeoutMs: 20_000 };

async function within<T>(work: Promise<T>, deadline: number): Promise<T> {
  let timer: Timer | undefined;
  const late = new Promise<never>((_, reject) => {
    timer = setTimeout(() => reject(new nebula.NebulaError("the session did not answer in time", 1)), Math.max(0, deadline - Date.now()));
  });
  try {
    return await Promise.race([work, late]);
  } finally {
    clearTimeout(timer);
  }
}

/** A respawned CLI drops what is typed while it boots, and the daemon reports no readiness, so input waits until its
 * screen has drawn and held still: measured on Claude, a send after 1 s of an unchanged screen is delivered. */
async function untilScreenSettles(read: () => Promise<string>, until: number, { settleMs, pollMs }: typeof CHAT_TIMING): Promise<void> {
  let last = "";
  let since = 0;
  while (Date.now() < until) {
    const screen = (await read().catch(() => "")).trim();
    if (!screen || screen !== last) { last = screen; since = Date.now(); }
    else if (Date.now() - since >= settleMs) return;
    await Bun.sleep(pollMs);
  }
  throw new nebula.NebulaError("the session did not come up in time; nothing was sent", 1);
}
