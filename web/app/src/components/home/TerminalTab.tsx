import { useEffect, useRef, useState } from "react";
import { Terminal } from "@xterm/xterm";
import { FitAddon } from "@xterm/addon-fit";
import "@xterm/xterm/css/xterm.css";
import { RefreshCwIcon, TerminalIcon } from "lucide-react";
import { getToken } from "@/lib/api";
import { listHosts, type HostItem } from "@/lib/v2-api";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Button } from "@/components/ui/button";
import { StatusDot } from "@/components/ui/status-dot";

const SUMI_THEME = {
  background: "#16161d",
  foreground: "#dcd7ba",
  cursor: "#7aa89f",
  selectionBackground: "#2d4f67",
  black: "#16161d",
  red: "#c34043",
  green: "#76946a",
  yellow: "#c0a36e",
  blue: "#7e9cd8",
  magenta: "#957fb8",
  cyan: "#6a9589",
  white: "#c8c093",
  brightBlack: "#727169",
  brightRed: "#e82424",
  brightGreen: "#98bb6c",
  brightYellow: "#e6c384",
  brightBlue: "#7fb4ca",
  brightMagenta: "#938aa9",
  brightCyan: "#7aa89f",
  brightWhite: "#dcd7ba",
};

export function TerminalTab() {
  const [hosts, setHosts] = useState<HostItem[]>([{ name: "leaseweb", label: "leaseweb (local)", ssh: null, online: true, local: true }]);
  const [host, setHost] = useState("leaseweb");
  const [status, setStatus] = useState<"connecting" | "open" | "closed">("connecting");
  const [nonce, setNonce] = useState(0);
  const containerRef = useRef<HTMLDivElement>(null);

  useEffect(() => {
    listHosts().then((r) => {
      if (r.items.length > 0) setHosts(r.items);
    }).catch(() => undefined);
  }, []);

  useEffect(() => {
    const el = containerRef.current;
    if (!el) return;
    setStatus("connecting");

    const term = new Terminal({
      cursorBlink: true,
      fontFamily: '"JetBrains Mono", "SF Mono", ui-monospace, Menlo, monospace',
      fontSize: 13,
      lineHeight: 1.25,
      theme: SUMI_THEME,
      scrollback: 5000,
    });
    const fit = new FitAddon();
    term.loadAddon(fit);
    term.open(el);
    fit.fit();

    const proto = window.location.protocol === "https:" ? "wss:" : "ws:";
    const params = new URLSearchParams({
      host,
      cols: String(term.cols),
      rows: String(term.rows),
    });
    const tok = getToken();
    if (tok) params.set("token", tok);

    const ws = new WebSocket(`${proto}//${window.location.host}/api/v1/term?${params}`);
    ws.binaryType = "arraybuffer";

    ws.onopen = () => {
      setStatus("open");
      fit.fit();
      ws.send(JSON.stringify({ type: "resize", cols: term.cols, rows: term.rows }));
      term.focus();
    };
    ws.onmessage = (ev) => {
      if (ev.data instanceof ArrayBuffer) {
        term.write(new Uint8Array(ev.data));
      } else if (typeof ev.data === "string") {
        term.write(ev.data);
      }
    };
    ws.onclose = () => {
      setStatus("closed");
      term.write("\r\n\x1b[90m[deconectat · apasă Reconectează]\x1b[0m\r\n");
    };
    ws.onerror = () => setStatus("closed");

    const onData = term.onData((data) => {
      if (ws.readyState === WebSocket.OPEN) ws.send(JSON.stringify({ type: "input", data }));
    });
    const onResize = term.onResize(({ cols, rows }) => {
      if (ws.readyState === WebSocket.OPEN) ws.send(JSON.stringify({ type: "resize", cols, rows }));
    });
    const ro = new ResizeObserver(() => {
      try { fit.fit(); } catch { /* ignore */ }
    });
    ro.observe(el);

    return () => {
      ro.disconnect();
      onData.dispose();
      onResize.dispose();
      try { ws.close(); } catch { /* ignore */ }
      term.dispose();
    };
  }, [host, nonce]);

  return (
    <section aria-label="Terminal nativ" className="flex min-h-0 flex-1 flex-col bg-bg0">
      <div className="flex h-9 shrink-0 items-center gap-2 border-b bg-bg1 px-2.5 font-mono text-[11px]">
        <TerminalIcon className="size-3.5 text-primary" />
        <span className="font-semibold text-foreground">Terminal</span>
        <Select value={host} onValueChange={setHost}>
          <SelectTrigger size="sm" aria-label="Mașină" className="max-w-60">
            <SelectValue />
          </SelectTrigger>
          <SelectContent>
            {hosts.map((h) => (
              <SelectItem key={h.name} value={h.name}>
                {h.online ? "● " : "○ "}{h.label}
              </SelectItem>
            ))}
          </SelectContent>
        </Select>
        <span className="inline-flex items-center gap-1 text-[10px] text-muted-foreground">
          <StatusDot dot={status === "open" ? "done" : status === "connecting" ? "running" : "needs"} label={null} className="size-1.5" />
          {status === "open" ? "conectat" : status === "connecting" ? "se conectează…" : "deconectat"}
        </span>
        <span className="flex-1" />
        <Button type="button" size="sm" variant="outline" onClick={() => setNonce((n) => n + 1)} className="h-6 px-2 text-[10.5px]">
          <RefreshCwIcon className="size-3" />Reconectează
        </Button>
      </div>
      <div ref={containerRef} className="min-h-0 flex-1 overflow-hidden p-1.5" />
    </section>
  );
}
