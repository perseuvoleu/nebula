export interface ScreenKey { id: string; host: string; project: string; lines: number }
export type ScreenRead = () => Promise<{ output: string; host: string }>;
export type ScreenFrame =
  | { event: "screen"; data: { output: string; host: string; at: number } }
  | { event: "error"; data: { error: string; code: number } };
type Listener = (frame: ScreenFrame) => void;

interface Watch {
  key: ScreenKey; read: ScreenRead; listeners: Set<Listener>;
  last?: ScreenFrame & { event: "screen" }; hash?: number | bigint;
  delay: number; timer?: ReturnType<typeof setTimeout>; reading: boolean; again: boolean; stopped: boolean;
}

export interface ScreenHubOptions {
  /** The read cadence while the screen changes or right after a poke. */
  fastMs?: number;
  /** The cadence an unchanged screen backs off to. */
  slowMs?: number;
  /** The HTTP-like status a failed read reports: 503 for an offline host, 404 for a gone session. */
  code?: (e: unknown) => number;
}

const statusOf = (e: unknown) => {
  const status = (e as { status?: unknown })?.status;
  return typeof status === "number" ? status : 502;
};

/** One read loop per watched session, shared by every viewer; a viewer hears a screen only when it changes. */
export class ScreenHub {
  private watches = new Map<string, Watch>();
  private fastMs: number;
  private slowMs: number;
  private code: (e: unknown) => number;

  constructor(opts: ScreenHubOptions = {}) {
    this.fastMs = opts.fastMs ?? 375;
    this.slowMs = opts.slowMs ?? 1500;
    this.code = opts.code ?? statusOf;
  }

  /** Starts the session's loop for its first viewer; the returned function leaves, and the last to leave stops the loop. */
  subscribe(key: ScreenKey, read: ScreenRead, listener: Listener): () => void {
    const name = [key.host, key.project, key.id, key.lines].join("\0");
    let w = this.watches.get(name);
    if (!w) {
      w = { key, read, listeners: new Set(), delay: this.fastMs, reading: false, again: false, stopped: false };
      this.watches.set(name, w);
      void this.tick(w);
    } else if (w.last) listener(w.last);
    w.listeners.add(listener);
    const watch = w;
    return () => {
      if (!watch.listeners.delete(listener) || watch.listeners.size) return;
      watch.stopped = true;
      clearTimeout(watch.timer);
      this.watches.delete(name);
    };
  }

  /** Reads every watched copy of the session at once, as after a message was sent to it. */
  poke(id: string) {
    for (const w of this.watches.values()) {
      if (w.key.id !== id) continue;
      w.delay = this.fastMs;
      if (w.reading) w.again = true;
      else { clearTimeout(w.timer); void this.tick(w); }
    }
  }

  /** Running read loops. */
  loops(): number {
    return this.watches.size;
  }

  private async tick(w: Watch) {
    if (w.stopped) return;
    w.reading = true;
    let frame: ScreenFrame | null = null;
    try {
      const { output, host } = await w.read();
      const hash = Bun.hash(output);
      if (hash === w.hash) w.delay = Math.min(this.slowMs, Math.round(w.delay * 1.5));
      else {
        w.hash = hash;
        w.delay = this.fastMs;
        frame = w.last = { event: "screen", data: { output, host, at: Date.now() } };
      }
    } catch (e) {
      w.hash = undefined;
      w.delay = this.slowMs;
      frame = { event: "error", data: { error: (e as Error)?.message ?? String(e), code: this.code(e) } };
    }
    w.reading = false;
    if (w.stopped) return;
    if (frame) for (const listener of [...w.listeners]) listener(frame);
    if (w.again) { w.again = false; w.delay = this.fastMs; void this.tick(w); return; }
    w.timer = setTimeout(() => void this.tick(w), w.delay);
  }
}
