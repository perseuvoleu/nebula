import { useEffect, useState, type RefObject } from "react";
import { Terminal } from "@xterm/xterm";
import { FitAddon } from "@xterm/addon-fit";
import "@xterm/xterm/css/xterm.css";
import { getToken } from "@/lib/api";

export const SUMI_THEME = {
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

export type XtermStatus = "connecting" | "open" | "closed";

/**
 * Runs xterm.js in `containerRef` against the `/api/v1/term` websocket. `query` picks the host and, with `tmux`, a
 * Multiview terminal to attach; a new `nonce` reconnects.
 */
export function useXterm(containerRef: RefObject<HTMLDivElement | null>, query: Record<string, string>, nonce: number,
  closedNote = "[deconectat · apasă Reconectează]"): XtermStatus {
  const [status, setStatus] = useState<XtermStatus>("connecting");
  const key = JSON.stringify(query);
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
      ...query,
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
      term.write(`\r\n\x1b[90m${closedNote}\x1b[0m\r\n`);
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
  }, [key, nonce]);

  return status;
}
