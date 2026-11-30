import type { Hono } from "hono";
import type { Server, ServerWebSocket } from "bun";
import { existsSync } from "node:fs";
import { homedir } from "node:os";
import { join } from "node:path";

export interface BotRef { slug: string; workspace_path: string }
export type BotResolver = (id: string) => BotRef | null | undefined | Promise<BotRef | null | undefined>;

const SAFE_ID = /^[A-Za-z0-9_-]{1,120}$/;

/** Until the bots store exists, a bot is a directory under NH_BOTS_DIR named by its id (= slug). */
export const fsBotResolver: BotResolver = (id) => {
  if (!SAFE_ID.test(id)) return null;
  const dir = join(process.env.NH_BOTS_DIR || join(homedir(), "bots"), id);
  return existsSync(dir) ? { slug: id, workspace_path: dir } : null;
};

let resolveBot: BotResolver = fsBotResolver;

interface AbResult { success: boolean; data: Record<string, unknown> | null; error: string | null }

const sessionName = (bot: BotRef) => `bot-${bot.slug}`;

/** NH_AGENT_BROWSER is a command line, e.g. "mise exec node@24.22.3 -- agent-browser" on leaseweb. */
async function ab(session: string, args: string[], timeoutMs = 60_000): Promise<AbResult> {
  const bin = (process.env.NH_AGENT_BROWSER || "agent-browser").split(/\s+/).filter(Boolean);
  const proc = Bun.spawn([...bin, "--session", session, "--json", ...args], { stdout: "pipe", stderr: "pipe", stdin: "ignore" });
  const timer = setTimeout(() => proc.kill(), timeoutMs);
  const [out, err] = await Promise.all([new Response(proc.stdout).text(), new Response(proc.stderr).text(), proc.exited]);
  clearTimeout(timer);
  try {
    return JSON.parse(out.trim().split("\n").pop() || "") as AbResult;
  } catch {
    return { success: false, data: null, error: (err || out).trim() || `agent-browser exited ${proc.exitCode}` };
  }
}

/** Linux servers without user namespaces need Chrome's sandbox off. */
function launchArgs(): string[] {
  const extra = process.env.NH_AGENT_BROWSER_ARGS ?? (process.platform === "linux" ? "--no-sandbox" : "");
  return extra ? ["--args", extra] : [];
}

function normalizeUrl(raw: string): string {
  const url = raw.trim();
  if (!url) return "about:blank";
  return /^[a-z][a-z0-9+.-]*:/i.test(url) ? url : `https://${url}`;
}

interface StreamState { connected: boolean; port: number | null }

async function streamStatus(session: string): Promise<StreamState> {
  const r = await ab(session, ["stream", "status"]);
  const d = r.data ?? {};
  return { connected: r.success && d.connected === true, port: r.success && d.enabled === true && typeof d.port === "number" ? d.port : null };
}

async function freePort(): Promise<number> {
  const s = Bun.listen({ hostname: "127.0.0.1", port: 0, socket: { data() {} } });
  const port = s.port;
  s.stop(true);
  return port;
}

const locks = new Map<string, Promise<unknown>>();
function locked<T>(key: string, fn: () => Promise<T>): Promise<T> {
  const next = (locks.get(key) ?? Promise.resolve()).catch(() => undefined).then(fn);
  locks.set(key, next);
  void next.finally(() => { if (locks.get(key) === next) locks.delete(key); }).catch(() => undefined);
  return next;
}

export class BrowserError extends Error {
  constructor(message: string, readonly status: 404 | 502) { super(message); }
}

async function bot(id: string): Promise<BotRef> {
  const b = await resolveBot(id);
  if (!b) throw new BrowserError("bot not found", 404);
  return b;
}

export async function startBrowser(botId: string, url?: string): Promise<{ running: boolean; url?: string; port: number }> {
  const b = await bot(botId);
  const session = sessionName(b);
  return locked(session, async () => {
    const before = await streamStatus(session);
    if (!before.connected || url) {
      const r = await ab(session, ["--profile", join(b.workspace_path, "browser"), ...launchArgs(), "open", "--", normalizeUrl(url ?? "")]);
      if (!r.success) throw new BrowserError(r.error ?? "agent-browser open failed", 502);
    }
    let { port } = await streamStatus(session);
    if (port === null) {
      const r = await ab(session, ["stream", "enable", "--port", String(await freePort())]);
      if (!r.success) throw new BrowserError(r.error ?? "stream enable failed", 502);
      port = (await streamStatus(session)).port;
    }
    if (port === null) throw new BrowserError("stream port unknown", 502);
    const current = await ab(session, ["get", "url"]);
    return { running: true, port, ...(typeof current.data?.url === "string" ? { url: current.data.url } : {}) };
  });
}

export async function stopBrowser(botId: string): Promise<{ running: false }> {
  const session = sessionName(await bot(botId));
  return locked(session, async () => {
    const r = await ab(session, ["close"]);
    if (!r.success && (await streamStatus(session)).connected) throw new BrowserError(r.error ?? "close failed", 502);
    return { running: false as const };
  });
}

/** Mounts POST /bots/:id/browser/{start,stop} on the /api/v1 router; pass the store's resolver once bots live in home.db. */
export function mountBrowserRoutes(api: Hono, resolver?: BotResolver) {
  if (resolver) resolveBot = resolver;
  const fail = (err: unknown) => err instanceof BrowserError
    ? Response.json({ error: err.message }, { status: err.status })
    : Response.json({ error: String(err) }, { status: 500 });
  api.post("/bots/:id/browser/start", async (c) => {
    const raw = await c.req.json().catch(() => ({})) as { url?: unknown };
    try {
      const { port: _port, ...res } = await startBrowser(c.req.param("id"), typeof raw.url === "string" ? raw.url : undefined);
      return c.json(res);
    } catch (err) { return fail(err); }
  });
  api.post("/bots/:id/browser/stop", async (c) => {
    try { return c.json(await stopBrowser(c.req.param("id"))); } catch (err) { return fail(err); }
  });
}

export interface BrowserWsData {
  botId: string;
  /** pacing / maxFps from the client URL, forwarded so they cover the opening frame */
  upstreamQuery: string;
  upstream?: WebSocket;
  pending: string[];
  session?: string;
}

const BROWSER_WS = /^\/api\/v1\/bots\/([^/]+)\/browser$/;

/** Upgrades /api/v1/bots/:id/browser; returns null when the path is not this route. Auth is the caller's. */
export function upgradeBrowserWs(req: Request, url: URL, server: Server<BrowserWsData>): Response | undefined | null {
  const m = BROWSER_WS.exec(url.pathname);
  if (!m) return null;
  const q = new URLSearchParams();
  for (const k of ["pacing", "maxFps"]) { const v = url.searchParams.get(k); if (v) q.set(k, v); }
  const data: BrowserWsData = { botId: decodeURIComponent(m[1]), upstreamQuery: q.size ? `?${q}` : "", pending: [] };
  if (server.upgrade(req, { data })) return undefined;
  return new Response("upgrade failed", { status: 400 });
}

/** Close codes the live view acts on: 4404 = browser not running, 4400 = unknown bot. */
export const CLOSE_NOT_RUNNING = 4404;
export const CLOSE_NO_BOT = 4400;

export const browserWebsocket = {
  async open(ws: ServerWebSocket<BrowserWsData>) {
    const b = await resolveBot(ws.data.botId);
    if (!b) { ws.close(CLOSE_NO_BOT, "bot not found"); return; }
    const session = sessionName(b);
    ws.data.session = session;
    const { connected, port } = await streamStatus(session);
    if (ws.readyState !== 1) return;
    if (!connected || port === null) { ws.close(CLOSE_NOT_RUNNING, "browser not running"); return; }
    const up = new WebSocket(`ws://127.0.0.1:${port}/${ws.data.upstreamQuery}`);
    ws.data.upstream = up;
    up.onopen = () => {
      for (const m of ws.data.pending.splice(0)) up.send(m);
    };
    up.onmessage = (e) => { if (ws.readyState === 1) ws.send(typeof e.data === "string" ? e.data : new Uint8Array(e.data as ArrayBuffer)); };
    up.onclose = () => { if (ws.readyState === 1) ws.close(1011, "stream closed"); };
    up.onerror = () => { try { up.close(); } catch { /* closed */ } };
  },
  async message(ws: ServerWebSocket<BrowserWsData>, msg: string | Buffer) {
    const text = typeof msg === "string" ? msg : msg.toString("utf8");
    if (text.includes('"nh_navigate"')) {
      const parsed = (() => { try { return JSON.parse(text) as { type?: string; url?: unknown }; } catch { return null; } })();
      if (parsed?.type === "nh_navigate" && typeof parsed.url === "string" && ws.data.session) {
        const r = await ab(ws.data.session, ["open", "--", normalizeUrl(parsed.url)]);
        if (!r.success && ws.readyState === 1) ws.send(JSON.stringify({ type: "nh_error", error: r.error ?? "navigation failed" }));
        return;
      }
    }
    const up = ws.data.upstream;
    if (up && up.readyState === WebSocket.OPEN) up.send(text);
    else if (ws.data.pending.length < 64) ws.data.pending.push(text);
  },
  close(ws: ServerWebSocket<BrowserWsData>) {
    try { ws.data.upstream?.close(); } catch { /* closed */ }
  },
};
