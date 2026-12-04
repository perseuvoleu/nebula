import { chmodSync, existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { homedir } from "node:os";
import { join } from "node:path";
import type { HostInfo } from "./term";

export type RemoteRun = (host: string, args: string[], timeoutMs: number, env?: Record<string, string>) => Promise<string>;
export type RemoteRow = Record<string, unknown> & { id: string; name: string; kind: string; project: string; host: string; offline: boolean };
export interface RemoteSession { host: string; row: RemoteRow }

export class HostOffline extends Error {}
export class RemoteError extends Error {}

export const quote = (s: string) => "'" + s.replace(/'/g, "'\\''") + "'";

/** Under ~/.ssh because a socket path must stay under 104 bytes, which macOS's tmpdir alone nearly fills. */
export const SSH_CONTROL_DIR = join(homedir(), ".ssh", "nebula-ctl");
let controlDirReady = false;

/** One multiplexed connection per host, kept 10 minutes, so a call after the first skips the ssh handshake (about 450 ms to findl). */
export function sshArgs(host: string, cmd: string, controlDir = SSH_CONTROL_DIR): string[] {
  return ["ssh", "-o", "BatchMode=yes", "-o", "ConnectTimeout=5", "-o", "ControlMaster=auto", "-o", `ControlPath=${controlDir}/%C`,
    "-o", "ControlPersist=10m", "--", host, cmd];
}

export function ensureControlDir() {
  if (controlDirReady) return;
  mkdirSync(SSH_CONTROL_DIR, { recursive: true, mode: 0o700 });
  chmodSync(SSH_CONTROL_DIR, 0o700);
  controlDirReady = true;
}

/** ssh exits 255 when it cannot reach the host, so that case reads as offline rather than as a nebula failure. */
export const sshNebula: RemoteRun = async (host, args, timeoutMs, env = {}) => {
  const vars = Object.entries(env).map(([k, v]) => `${k}=${quote(v)} `).join("");
  const cmd = `export PATH="$HOME/.local/bin:$HOME/.cargo/bin:$PATH"; ${vars}nebula ${args.map(quote).join(" ")}`;
  ensureControlDir();
  const proc = Bun.spawn(sshArgs(host, cmd), { stdout: "pipe", stderr: "pipe", timeout: timeoutMs });
  const [out, err, code] = await Promise.all([new Response(proc.stdout).text(), new Response(proc.stderr).text(), proc.exited]);
  if (code === 255) throw new HostOffline(`${host} is unreachable over ssh (asleep or off the tailnet); nothing was done there`);
  if (code !== 0) throw new RemoteError((err || out).trim() || `nebula on ${host} exited ${code}`);
  return out;
};

export class LocalListError extends Error {}

/** A peer's relay mirrors this host's sessions without marking them, so these ids must never resolve to that peer. */
export const localSessionIds = async (): Promise<Set<string>> => {
  const bin = process.env.NEBULA_WEB_BINARY || process.env.NH_NEBULA_BIN || "nebula";
  try {
    const proc = Bun.spawn([bin, "agent", "list", "--all"], { stdout: "pipe", stderr: "pipe", timeout: 5000 });
    const [out, err, code] = await Promise.all([new Response(proc.stdout).text(), new Response(proc.stderr).text(), proc.exited]);
    if (code !== 0) throw new Error((err || out).trim() || `exited ${code}`);
    return new Set((JSON.parse(out) as { id: string }[]).map((r) => r.id));
  } catch (e) {
    throw new LocalListError(`cannot tell this host's sessions from a peer's copies: ${bin} agent list --all: ${(e as Error).message}`);
  }
};

interface Known { rows: RemoteRow[]; at: number; online: boolean }

/** Sessions of every other tailnet host, read from that host's own daemon; the last listing stays shown while the host is away. */
export class HostSessions {
  private known = new Map<string, Known>();
  private inflight = new Map<string, Promise<void>>();

  constructor(private hosts: () => Promise<HostInfo[]>, private remote: RemoteRun = sshNebula, private ttlMs = 5000, private cacheFile?: string) {
    if (cacheFile && existsSync(cacheFile)) {
      try {
        for (const [host, rows] of Object.entries(JSON.parse(readFileSync(cacheFile, "utf8")) as Record<string, RemoteRow[]>)) {
          this.known.set(host, { rows, at: 0, online: false });
        }
      } catch { /* a corrupt cache only loses the offline view */ }
    }
  }

  async rows(project?: string): Promise<RemoteRow[]> {
    const remotes = (await this.hosts()).filter((h) => !h.local && h.ssh);
    await Promise.all(remotes.map((h) => this.refresh(h)));
    const rows = remotes.flatMap((h) => {
      const k = this.known.get(h.name);
      return (k?.rows ?? []).filter((r) => !project || r.project === project).map((r) => ({ ...r, offline: !k?.online }));
    });
    if (!rows.length) return rows;
    const local = await localSessionIds();
    return rows.filter((r) => !local.has(r.id));
  }

  async find(id: string): Promise<RemoteSession | undefined> {
    for (const [host, k] of this.known) {
      const row = k.rows.find((r) => r.id === id);
      if (row) return (await localSessionIds()).has(id) ? undefined : { host, row: { ...row, offline: !k.online } };
    }
    return undefined;
  }

  /** The remote host named `name`, or undefined for this machine and unknown names. */
  async remoteHost(name: string): Promise<HostInfo | undefined> {
    return (await this.hosts()).find((h) => !h.local && (h.name === name || h.ssh === name));
  }

  async assertOnline(name: string): Promise<HostInfo | undefined> {
    const host = await this.remoteHost(name);
    if (host && !host.online) throw new HostOffline(`${name} is offline (asleep or off the tailnet); nothing was started there`);
    return host;
  }

  async run(name: string, args: string[], timeoutMs = 20_000, env?: Record<string, string>): Promise<string> {
    const host = await this.assertOnline(name);
    return this.remote(host?.ssh ?? name, args, timeoutMs, env);
  }

  async read(s: RemoteSession, lines: string): Promise<string> {
    if (s.row.offline) throw new HostOffline(`${s.host} is offline; its sessions show their last known state`);
    const read = (ref: string) => this.run(s.host, ["agent", "read", "--project", s.row.project, "--lines", lines, "--", ref]);
    try {
      return await read(s.row.id);
    } catch (e) {
      if (!(e instanceof RemoteError && e.message.includes(`no agent named "${s.row.id}"`))) throw e;
      const all = JSON.parse(await this.run(s.host, ["agent", "list", "--all"], 8000)) as { name: string; project: string }[];
      if (all.filter((r) => r.project === s.row.project && r.name === s.row.name).length !== 1) throw e;
      return read(s.row.name);
    }
  }

  async show(s: RemoteSession): Promise<Record<string, unknown>> {
    const { session_id: _native, ...detail } = JSON.parse(await this.run(s.host, ["agent", "show", "--project", s.row.project, "--", s.row.id])) as Record<string, unknown>;
    if (detail.id !== s.row.id) throw new RemoteError(`${s.host} answered for another agent than ${s.row.id}`);
    return detail;
  }

  /** Blocks only when nothing is known about the host yet; otherwise the last listing answers and a refresh runs behind it. */
  private refresh(h: HostInfo): Promise<void> {
    const k = this.known.get(h.name);
    if (!h.online) {
      if (k) k.online = false;
      return Promise.resolve();
    }
    if (k && Date.now() - k.at < this.ttlMs) return Promise.resolve();
    const pending = this.inflight.get(h.name) ?? this.list(h).finally(() => this.inflight.delete(h.name));
    this.inflight.set(h.name, pending);
    return k ? Promise.resolve() : pending;
  }

  private async list(h: HostInfo): Promise<void> {
    try {
      const parsed = JSON.parse(await this.remote(h.ssh ?? h.name, ["agent", "list", "--all"], 8000)) as Record<string, unknown>[];
      const rows = parsed.filter((r) => !r.archived).map(({ session_id: _native, ...r }) => ({ ...r, host: h.name, offline: false }) as RemoteRow);
      this.known.set(h.name, { rows, at: Date.now(), online: true });
      this.persist();
    } catch {
      const k = this.known.get(h.name);
      if (k) k.online = false;
      else this.known.set(h.name, { rows: [], at: Date.now(), online: false });
    }
  }

  private persist() {
    if (!this.cacheFile) return;
    try {
      writeFileSync(this.cacheFile, JSON.stringify(Object.fromEntries([...this.known].map(([h, k]) => [h, k.rows]))));
    } catch { /* the cache is a convenience */ }
  }
}
