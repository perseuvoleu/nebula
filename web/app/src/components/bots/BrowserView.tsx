import { useCallback, useEffect, useRef, useState, type ClipboardEvent, type FormEvent, type KeyboardEvent, type PointerEvent } from "react";
import { GlobeIcon, MousePointerClickIcon, PlayIcon, RefreshCwIcon, SquareIcon } from "lucide-react";
import { getToken } from "@/lib/api";
import { authHeaders } from "@/lib/v2-api";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { StatusDot } from "@/components/ui/status-dot";

type Phase = "connecting" | "live" | "reconnecting" | "stopped" | "error";

const PHASE_LABEL: Record<Phase, string> = {
  connecting: "se conectează…", live: "live", reconnecting: "se reconectează…", stopped: "oprit", error: "eroare",
};

/** Close codes sent by web/server/src/browser.ts. */
const CLOSE_NOT_RUNNING = 4404;
const CLOSE_NO_BOT = 4400;

const MOUSE_BUTTON = ["left", "middle", "right"] as const;

/** CDP modifier bitmask: Alt 1, Ctrl 2, Meta 4, Shift 8. */
const modifiers = (e: { altKey: boolean; ctrlKey: boolean; metaKey: boolean; shiftKey: boolean }) =>
  (e.altKey ? 1 : 0) | (e.ctrlKey ? 2 : 0) | (e.metaKey ? 4 : 0) | (e.shiftKey ? 8 : 0);

async function browserAction(botId: string, action: "start" | "stop", url?: string) {
  const response = await fetch(`/api/v1/bots/${encodeURIComponent(botId)}/browser/${action}`, {
    method: "POST", headers: { ...authHeaders(), "Content-Type": "application/json" }, body: JSON.stringify(url ? { url } : {}),
  });
  const data = await response.json().catch(() => null) as { running?: boolean; url?: string; error?: string } | null;
  if (!response.ok) throw new Error(data?.error ?? `Cererea a eșuat (${response.status})`);
  return data ?? {};
}

/** Live view of a bot's headless browser: frames from the agent-browser stream, input forwarded while "Preia controlul" is on. */
export function BrowserView({ botId }: { botId: string }) {
  const canvasRef = useRef<HTMLCanvasElement>(null);
  const wsRef = useRef<WebSocket | null>(null);
  const viewport = useRef({ width: 1280, height: 720 });
  const urlFocused = useRef(false);
  const clicks = useRef({ at: 0, x: 0, y: 0, count: 0 });
  const [phase, setPhase] = useState<Phase>("connecting");
  const [url, setUrl] = useState("");
  const [draft, setDraft] = useState("");
  const [takeover, setTakeover] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [hasFrame, setHasFrame] = useState(false);
  const [nonce, setNonce] = useState(0);

  useEffect(() => {
    let disposed = false;
    let retry = 0;
    let timer: ReturnType<typeof setTimeout> | undefined;
    const connect = () => {
      const proto = window.location.protocol === "https:" ? "wss:" : "ws:";
      const params = new URLSearchParams({ pacing: "ack", maxFps: "15" });
      const token = getToken();
      if (token) params.set("token", token);
      const ws = new WebSocket(`${proto}//${window.location.host}/api/v1/bots/${encodeURIComponent(botId)}/browser?${params}`);
      wsRef.current = ws;
      setPhase(retry ? "reconnecting" : "connecting");
      ws.onopen = () => { retry = 0; setPhase("live"); setError(null); };
      ws.onmessage = (event) => {
        if (typeof event.data !== "string") return;
        const msg = JSON.parse(event.data) as { type: string; seq?: number; data?: string; url?: string; error?: string;
          metadata?: { deviceWidth?: number; deviceHeight?: number }; viewportWidth?: number; viewportHeight?: number };
        if (msg.type === "frame" && msg.data) {
          const image = new Image();
          image.onload = () => {
            const canvas = canvasRef.current;
            if (canvas) {
              if (canvas.width !== image.naturalWidth) canvas.width = image.naturalWidth;
              if (canvas.height !== image.naturalHeight) canvas.height = image.naturalHeight;
              canvas.getContext("2d")?.drawImage(image, 0, 0);
              setHasFrame(true);
            }
            if (ws.readyState === WebSocket.OPEN) ws.send(JSON.stringify({ type: "ack", seq: msg.seq }));
          };
          image.src = `data:image/jpeg;base64,${msg.data}`;
          if (msg.metadata?.deviceWidth && msg.metadata.deviceHeight) viewport.current = { width: msg.metadata.deviceWidth, height: msg.metadata.deviceHeight };
        } else if (msg.type === "url" && msg.url) {
          setUrl(msg.url);
          if (!urlFocused.current) setDraft(msg.url);
        } else if (msg.type === "tabs") {
          const active = (msg as unknown as { tabs?: { active?: boolean; url?: string }[] }).tabs?.find((t) => t.active);
          if (active?.url) { setUrl(active.url); if (!urlFocused.current) setDraft(active.url); }
        } else if (msg.type === "nh_error" && msg.error) {
          setError(msg.error);
        }
      };
      ws.onclose = (event) => {
        if (disposed || wsRef.current !== ws) return;
        wsRef.current = null;
        if (event.code === CLOSE_NOT_RUNNING) { setPhase("stopped"); return; }
        if (event.code === CLOSE_NO_BOT) { setPhase("error"); setError("Botul nu există"); return; }
        setPhase("reconnecting");
        timer = setTimeout(connect, Math.min(8000, 500 * 2 ** retry++));
      };
    };
    connect();
    return () => {
      disposed = true;
      if (timer) clearTimeout(timer);
      wsRef.current?.close();
      wsRef.current = null;
    };
  }, [botId, nonce]);

  const send = useCallback((message: Record<string, unknown>) => {
    const ws = wsRef.current;
    if (ws && ws.readyState === WebSocket.OPEN) ws.send(JSON.stringify(message));
  }, []);

  const run = async (action: () => Promise<void>) => {
    setBusy(true);
    setError(null);
    try { await action(); } catch (failure) { setError(failure instanceof Error ? failure.message : String(failure)); } finally { setBusy(false); }
  };

  const start = (target?: string) => run(async () => {
    const res = await browserAction(botId, "start", target);
    if (res.url) { setUrl(res.url); setDraft(res.url); }
    setNonce((n) => n + 1);
  });
  const stop = () => run(async () => {
    await browserAction(botId, "stop");
    wsRef.current = null;
    setPhase("stopped");
    setTakeover(false);
  });

  const navigate = (event: FormEvent) => {
    event.preventDefault();
    const target = draft.trim();
    if (!target) return;
    if (phase === "live") send({ type: "nh_navigate", url: target });
    else void start(target);
  };

  const toPage = (event: { clientX: number; clientY: number }) => {
    const rect = canvasRef.current!.getBoundingClientRect();
    return {
      x: Math.round(((event.clientX - rect.left) / rect.width) * viewport.current.width),
      y: Math.round(((event.clientY - rect.top) / rect.height) * viewport.current.height),
    };
  };

  const onPointerDown = (event: PointerEvent<HTMLCanvasElement>) => {
    if (!takeover) return;
    event.preventDefault();
    event.currentTarget.focus();
    event.currentTarget.setPointerCapture(event.pointerId);
    const { x, y } = toPage(event);
    const last = clicks.current;
    const repeat = Date.now() - last.at < 450 && Math.abs(last.x - x) < 6 && Math.abs(last.y - y) < 6;
    clicks.current = { at: Date.now(), x, y, count: repeat ? last.count + 1 : 1 };
    send({ type: "input_mouse", eventType: "mousePressed", x, y, button: MOUSE_BUTTON[event.button] ?? "left",
      clickCount: clicks.current.count, modifiers: modifiers(event) });
  };
  const onPointerUp = (event: PointerEvent<HTMLCanvasElement>) => {
    if (!takeover) return;
    const { x, y } = toPage(event);
    send({ type: "input_mouse", eventType: "mouseReleased", x, y, button: MOUSE_BUTTON[event.button] ?? "left",
      clickCount: clicks.current.count, modifiers: modifiers(event) });
  };
  const moving = useRef<number | null>(null);
  const onPointerMove = (event: PointerEvent<HTMLCanvasElement>) => {
    if (!takeover || moving.current !== null) return;
    const { x, y } = toPage(event);
    const button = event.buttons & 1 ? "left" : "none";
    moving.current = requestAnimationFrame(() => {
      moving.current = null;
      send({ type: "input_mouse", eventType: "mouseMoved", x, y, button, modifiers: modifiers(event) });
    });
  };

  useEffect(() => {
    const canvas = canvasRef.current;
    if (!canvas || !takeover) return;
    const onWheel = (event: WheelEvent) => {
      event.preventDefault();
      const { x, y } = toPage(event);
      send({ type: "input_mouse", eventType: "mouseWheel", x, y, deltaX: event.deltaX, deltaY: event.deltaY, modifiers: modifiers(event) });
    };
    canvas.addEventListener("wheel", onWheel, { passive: false });
    return () => canvas.removeEventListener("wheel", onWheel);
  }, [takeover, send]);

  const onKey = (eventType: "keyDown" | "keyUp") => (event: KeyboardEvent<HTMLCanvasElement>) => {
    if (!takeover) return;
    event.preventDefault();
    const text = eventType === "keyDown" && event.key.length === 1 && !event.ctrlKey && !event.metaKey ? event.key : undefined;
    send({ type: "input_keyboard", eventType, key: event.key, code: event.code, windowsVirtualKeyCode: event.keyCode,
      modifiers: modifiers(event), ...(text ? { text } : {}) });
  };
  const onPaste = (event: ClipboardEvent<HTMLCanvasElement>) => {
    if (!takeover) return;
    event.preventDefault();
    for (const ch of event.clipboardData.getData("text/plain").replace(/[\r\n]+/g, " ")) {
      send({ type: "input_keyboard", eventType: "keyDown", key: ch, text: ch });
      send({ type: "input_keyboard", eventType: "keyUp", key: ch });
    }
  };

  const live = phase === "live";
  return (
    <section aria-label="Browserul botului" className="flex min-h-0 flex-1 flex-col bg-bg0">
      <div className="flex shrink-0 flex-wrap items-center gap-2 border-b bg-bg1 px-2.5 py-1.5 text-meta">
        <span className="inline-flex items-center gap-1 text-muted-foreground" aria-live="polite">
          <StatusDot dot={live ? "done" : phase === "stopped" ? "off" : phase === "error" ? "needs" : "running"} label={null} className="size-1.5" />
          {PHASE_LABEL[phase]}
        </span>
        <form onSubmit={navigate} className="flex min-w-48 flex-1 items-center gap-1">
          <GlobeIcon className="size-3.5 shrink-0 text-muted-foreground" aria-hidden />
          <Input aria-label="Adresă" value={draft} placeholder="example.com" onChange={(e) => setDraft(e.target.value)}
            onFocus={() => { urlFocused.current = true; }} onBlur={() => { urlFocused.current = false; }} className="h-7 font-mono text-meta" />
          <Button type="submit" size="sm" variant="outline" disabled={busy || !draft.trim()}>Deschide</Button>
        </form>
        {live
          ? <Button type="button" size="sm" variant="outline" disabled={busy} onClick={() => void stop()}><SquareIcon />Oprește</Button>
          : <Button type="button" size="sm" disabled={busy || phase === "error"} onClick={() => void start(draft.trim() || undefined)}><PlayIcon />Pornește</Button>}
        <Button type="button" size="sm" variant={takeover ? "secondary" : "outline"} aria-pressed={takeover} disabled={!live}
          onClick={() => { setTakeover((on) => !on); requestAnimationFrame(() => canvasRef.current?.focus()); }}>
          <MousePointerClickIcon />Preia controlul
        </Button>
        <Button type="button" size="icon-sm" variant="ghost" aria-label="Reconectează" onClick={() => setNonce((n) => n + 1)}>
          <RefreshCwIcon />
        </Button>
      </div>
      {error && <p role="alert" className="shrink-0 px-3 py-1 text-xs text-err">{error}</p>}
      <div className="relative min-h-0 flex-1 overflow-auto p-1.5">
        <canvas ref={canvasRef} width={1280} height={720} tabIndex={takeover ? 0 : -1} aria-label={url ? `Pagina ${url}` : "Ecranul browserului"}
          onPointerDown={onPointerDown} onPointerUp={onPointerUp} onPointerMove={onPointerMove}
          onKeyDown={onKey("keyDown")} onKeyUp={onKey("keyUp")} onPaste={onPaste} onContextMenu={(e) => { if (takeover) e.preventDefault(); }}
          className={`block h-auto w-full rounded-sm border bg-white outline-none ${takeover ? "cursor-default touch-none ring-2 ring-primary/60" : "cursor-not-allowed"} ${hasFrame && live ? "" : "opacity-40"}`} />
        {!live && (
          <div className="absolute inset-0 grid place-items-center">
            <p className="rounded-sm bg-bg1/90 px-3 py-2 text-ui text-muted-foreground">
              {phase === "stopped" ? "Browserul e oprit. Apasă Pornește." : phase === "error" ? (error ?? "Eroare") : "Se conectează la browser…"}
            </p>
          </div>
        )}
      </div>
    </section>
  );
}
