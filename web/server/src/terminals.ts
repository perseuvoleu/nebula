import { HostOffline, RemoteError, ensureControlDir, quote, sshArgs } from "./hosts";
import type { HostInfo } from "./term";

/** Only tmux sessions with this prefix are Multiview terminals; the user's own tmux sessions are never listed or killed. */
export const TERMINAL_NAME = /^nebula-mv-[a-z0-9-]{1,60}$/;
/** tmux lives in Homebrew on the laptops, which a non-login ssh shell leaves off PATH. */
export const TMUX_PATH = 'export PATH="/opt/homebrew/bin:/usr/local/bin:$HOME/.local/bin:$PATH"';
const LIST_TTL_MS = 4000;
const FORMAT = ["#{session_name}", "#{@nebula_project}", "#{@nebula_label}", "#{session_path}", "#{session_created}"].join("\t");

export interface Terminal { id: string; tmux: string; name: string; project: string; host: string; cwd: string; created: number }

/** Runs tmux with `args` on a host: this machine directly, the others over the shared ssh master. */
export type TmuxRun = (host: HostInfo, args: string[]) => Promise<string>;

/** `socket` selects a private tmux server (`tmux -L`), which keeps tests away from the user's own sessions. */
export const tmuxArgv = (socket?: string) => ["tmux", ...(socket ? ["-L", socket] : [])];

export const tmuxRun = (socket?: string): TmuxRun => async (host, args) => {
  const argv = [...tmuxArgv(socket), ...args];
  const { TMUX: _nested, ...env } = process.env;
  let cmd = ["sh", "-c", `${TMUX_PATH}; exec "$@"`, "sh", ...argv];
  if (!host.local) {
    ensureControlDir();
    cmd = sshArgs(host.ssh ?? host.name, `${TMUX_PATH}; ${argv.map(quote).join(" ")}`);
  }
  const proc = Bun.spawn(cmd, { stdout: "pipe", stderr: "pipe", env, timeout: 8000 });
  const [out, err, code] = await Promise.all([new Response(proc.stdout).text(), new Response(proc.stderr).text(), proc.exited]);
  if (code === 255 && !host.local) throw new HostOffline(`${host.name} is unreachable over ssh; nothing was done there`);
  if (code !== 0) throw new RemoteError((err || out).trim() || `tmux on ${host.name} exited ${code}`);
  return out;
};

const slug = (s: string) => s.toLowerCase().replace(/[^a-z0-9]+/g, "-").replace(/^-+|-+$/g, "").slice(0, 40) || "term";

export class BadTerminal extends Error {}

/** Persistent shells for Multiview: tmux sessions that outlive the browser tab, tagged with their project and label. */
export class Terminals {
  private cache: { at: number; value: Promise<Terminal[]> } | null = null;

  constructor(private hosts: () => Promise<HostInfo[]>, private run: TmuxRun = tmuxRun(), private ttlMs = LIST_TTL_MS) {}

  /** Every online host's terminals; a host that cannot answer (asleep, no tmux server yet) lists none. */
  list(): Promise<Terminal[]> {
    if (this.cache && Date.now() - this.cache.at < this.ttlMs) return this.cache.value;
    const value = this.read();
    this.cache = { at: Date.now(), value };
    return value;
  }

  async create(input: { project: string; host: string; cwd: string; name?: string }): Promise<Terminal> {
    const host = await this.host(input.host);
    const mine = (await this.list()).filter((t) => t.project === input.project && t.host === host.name);
    const name = input.name?.trim() || `shell ${mine.length + 1}`;
    const tmux = `nebula-mv-${slug(input.project)}-${crypto.randomUUID().slice(0, 6)}`;
    await this.run(host, ["new-session", "-d", "-s", tmux, "-c", input.cwd, ";",
      "set-option", "-t", tmux, "@nebula_project", input.project, ";",
      "set-option", "-t", tmux, "@nebula_label", name, ";",
      "set-option", "-t", tmux, "mouse", "on", ";",
      "set-option", "-t", tmux, "status", "off"]);
    this.cache = null;
    return { id: tmux, tmux, name, project: input.project, host: host.name, cwd: input.cwd, created: Math.floor(Date.now() / 1000) };
  }

  async kill(hostName: string, id: string): Promise<void> {
    if (!TERMINAL_NAME.test(id)) throw new BadTerminal(`${id} is not a Multiview terminal`);
    await this.run(await this.host(hostName), ["kill-session", "-t", "=" + id]);
    this.cache = null;
  }

  private async host(name: string): Promise<HostInfo> {
    const all = await this.hosts();
    const host = !name || name === "local" ? all.find((h) => h.local) : all.find((h) => h.name === name || h.ssh === name);
    if (!host) throw new HostOffline(`unknown host ${name}`);
    if (!host.online) throw new HostOffline(`${host.name} is offline (asleep or off the tailnet); nothing was done there`);
    return host;
  }

  private async read(): Promise<Terminal[]> {
    const hosts = (await this.hosts()).filter((h) => h.online);
    const lists = await Promise.all(hosts.map(async (h) => {
      const out = await this.run(h, ["list-sessions", "-F", FORMAT]).catch(() => "");
      return out.split("\n").flatMap((line): Terminal[] => {
        const [tmux = "", project = "", name = "", cwd = "", created = "0"] = line.split("\t");
        return TERMINAL_NAME.test(tmux) ? [{ id: tmux, tmux, name: name || tmux, project, host: h.name, cwd, created: Number(created) || 0 }] : [];
      });
    }));
    return lists.flat().sort((a, b) => a.project.localeCompare(b.project) || a.created - b.created || a.id.localeCompare(b.id));
  }
}
