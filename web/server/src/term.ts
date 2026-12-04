import type { ServerWebSocket } from "bun";
import { hostname } from "node:os";
import { TERMINAL_NAME, TMUX_PATH } from "./terminals";

export interface HostInfo {
  name: string;
  label: string;
  ssh: string | null;
  online: boolean;
  local: boolean;
}

const HOSTS_TTL_MS = 2500;
let hostsCache: { at: number; value: Promise<HostInfo[]> } | null = null;

/** Cached briefly, since one request can ask several times and `tailscale status` costs 15–95 ms. */
export function listHosts(): Promise<HostInfo[]> {
  if (hostsCache && Date.now() - hostsCache.at < HOSTS_TTL_MS) return hostsCache.value;
  const value = readHosts();
  hostsCache = { at: Date.now(), value };
  return value;
}

async function readHosts(): Promise<HostInfo[]> {
  const localName = hostname().replace(/\.local$/, "") || "leaseweb";
  const hosts: HostInfo[] = [{ name: localName, label: `${localName} (local)`, ssh: null, online: true, local: true }];
  try {
    const proc = Bun.spawn(["tailscale", "status", "--json"], { stdout: "pipe", stderr: "pipe" });
    const out = await new Response(proc.stdout).text();
    if ((await proc.exited) === 0 && out.trim()) {
      const data = JSON.parse(out) as { Peer?: Record<string, { HostName?: string; DNSName?: string; Online?: boolean; OS?: string }> };
      for (const peer of Object.values(data.Peer ?? {})) {
        const dns = (peer.DNSName ?? "").replace(/\.$/, "").split(".")[0] || "";
        const rawName = (peer.HostName ?? dns).trim();
        const ssh = dns || rawName;
        if (!ssh || ssh === localName) continue;
        hosts.push({
          name: ssh,
          label: rawName !== ssh ? `${rawName} (${ssh})` : ssh,
          ssh,
          online: Boolean(peer.Online),
          local: false,
        });
      }
    }
  } catch {
    // tailscale not available
  }
  return hosts;
}

const PTY_BRIDGE_PY = `
import fcntl, json, os, pty, select, signal, struct, sys, termios

cols = int(sys.argv[1]) if len(sys.argv) > 1 else 120
rows = int(sys.argv[2]) if len(sys.argv) > 2 else 36
cmd = sys.argv[3:] or [os.environ.get("SHELL", "/bin/bash"), "-l"]

pid, fd = pty.fork()
if pid == 0:
    os.environ["TERM"] = "xterm-256color"
    os.environ["COLORTERM"] = "truecolor"
    os.execvp(cmd[0], cmd)

def set_size(c, r):
    try:
        fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", r, c, 0, 0))
    except OSError:
        pass

set_size(cols, rows)
stdin_fd = sys.stdin.fileno()
stdout_fd = sys.stdout.fileno()
os.set_blocking(fd, False)
os.set_blocking(stdin_fd, False)

buf = b""
try:
    while True:
        rlist, _, _ = select.select([fd, stdin_fd], [], [], 0.25)
        if fd in rlist:
            try:
                data = os.read(fd, 16384)
                if not data:
                    break
                os.write(stdout_fd, data)
            except OSError:
                break
        if stdin_fd in rlist:
            try:
                chunk = os.read(stdin_fd, 16384)
                if not chunk:
                    break
                buf += chunk
                while b"\\n" in buf:
                    line, buf = buf.split(b"\\n", 1)
                    if not line:
                        continue
                    try:
                        msg = json.loads(line.decode("utf-8"))
                        t = msg.get("t")
                        if t == "i":
                            os.write(fd, msg["d"].encode("utf-8"))
                        elif t == "r":
                            set_size(int(msg["c"]), int(msg["r"]))
                    except Exception:
                        pass
            except OSError:
                break
        wpid, _ = os.waitpid(pid, os.WNOHANG)
        if wpid == pid:
            break
finally:
    try:
        os.kill(pid, signal.SIGHUP)
    except OSError:
        pass
`;

export interface TermWsData {
  host: string;
  cols: number;
  rows: number;
  cwd?: string;
  /** A Multiview terminal's tmux session to attach instead of a fresh shell; closing the socket only detaches. */
  tmux?: string;
  proc?: ReturnType<typeof Bun.spawn>;
}

const SAFE_HOST = /^[A-Za-z0-9._@-]{1,120}$/;

export const termWebsocket = {
  open(ws: ServerWebSocket<TermWsData>) {
    const { host, cols, rows } = ws.data;
    const localName = hostname().replace(/\.local$/, "") || "leaseweb";
    const isLocal = !host || host === "local" || host === localName;
    if (!isLocal && !SAFE_HOST.test(host)) {
      ws.send(`\r\n\x1b[31mInvalid host: ${host}\x1b[0m\r\n`);
      ws.close(1008, "invalid host");
      return;
    }
    const { tmux } = ws.data;
    if (tmux && !TERMINAL_NAME.test(tmux)) {
      ws.close(1008, "invalid terminal");
      return;
    }
    const attach = tmux && `${TMUX_PATH}; exec tmux attach-session -t =${tmux}`;
    const shell = process.env.SHELL || "/bin/bash";
    const targetCmd = isLocal
      ? (attach ? ["sh", "-c", attach] : [shell, "-l"])
      : ["ssh", "-tt", "-o", "ConnectTimeout=6", host, ...(attach ? [attach] : [])];
    const { TMUX: _nested, ...env } = process.env;
    const proc = Bun.spawn(["python3", "-u", "-c", PTY_BRIDGE_PY, String(cols), String(rows), ...targetCmd], {
      stdin: "pipe",
      stdout: "pipe",
      stderr: "pipe",
      cwd: isLocal ? (ws.data.cwd || process.env.HOME || "/") : process.env.HOME,
      env: { ...env, TERM: "xterm-256color" },
    });
    ws.data.proc = proc;

    const pump = async (stream: ReadableStream<Uint8Array> | null) => {
      if (!stream) return;
      const reader = stream.getReader();
      try {
        while (true) {
          const { done, value } = await reader.read();
          if (done) break;
          if (ws.readyState === 1) ws.send(value);
        }
      } catch { /* closed */ }
    };
    void pump(proc.stdout as ReadableStream<Uint8Array>);
    void pump(proc.stderr as ReadableStream<Uint8Array>);
    void proc.exited.then((code) => {
      if (ws.readyState === 1) {
        ws.send(`\r\n\x1b[90m[proces închis · exit ${code}]\x1b[0m\r\n`);
        ws.close(1000, "exited");
      }
    });
  },
  message(ws: ServerWebSocket<TermWsData>, msg: string | Buffer) {
    const proc = ws.data.proc;
    if (!proc || !proc.stdin || typeof proc.stdin === "number") return;
    const text = typeof msg === "string" ? msg : msg.toString("utf8");
    try {
      if (text.startsWith("{")) {
        const parsed = JSON.parse(text) as { type?: string; cols?: number; rows?: number; data?: string };
        if (parsed.type === "resize" && parsed.cols && parsed.rows) {
          proc.stdin.write(JSON.stringify({ t: "r", c: parsed.cols, r: parsed.rows }) + "\n");
          return;
        }
        if (parsed.type === "input" && typeof parsed.data === "string") {
          proc.stdin.write(JSON.stringify({ t: "i", d: parsed.data }) + "\n");
          return;
        }
      }
    } catch { /* treat as raw input */ }
    proc.stdin.write(JSON.stringify({ t: "i", d: text }) + "\n");
  },
  close(ws: ServerWebSocket<TermWsData>) {
    try { ws.data.proc?.kill(); } catch { /* ignore */ }
  },
};
