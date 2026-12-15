import { useCallback, useEffect, useRef, useState, type ReactNode } from "react";
import { flushSync } from "react-dom";
import { api, describeError } from "@/lib/api";
import { Button } from "./ui/button";
import { Markdown } from "./Markdown";

/** Display retained terminal output as readable Markdown or an exact raw snapshot.
 *  `children` (messages sent from this browser) scroll with the output, so phones get one view. */
export function TerminalView({ project, session, children, revealKey = 0, onOutput }: {
  project: string; session: string; children?: ReactNode;
  /** Called with the retained output whenever it changes; `widened` when this read only reached further back. */
  onOutput?: (output: string, widened: boolean) => void;
  /** Changes when a message is sent, so the reader lands on it under the latest output. */
  revealKey?: number;
}) {
  const [output, setOutput] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [limit, setLimit] = useState(250);
  const [hasMore, setHasMore] = useState(false);
  const [loadingOlder, setLoadingOlder] = useState(false);
  const loadedLimit = useRef(250);
  const lastFetchWidened = useRef(false);
  const [reading, setReading] = useState(true);
  const scroller = useRef<HTMLDivElement>(null);
  const positions = useRef<{ reading: number | null; raw: number | null }>({ reading: null, raw: null });
  const changeView = (nextReading: boolean) => {
    const element = scroller.current;
    if (nextReading === reading || !element) return;
    const top = element.scrollTop;
    const follow = element.scrollHeight - top - element.clientHeight < 80;
    positions.current[reading ? "reading" : "raw"] = top;
    const target = positions.current[nextReading ? "reading" : "raw"] ?? top;
    setReading(nextReading);
    requestAnimationFrame(() => {
      if (scroller.current === element) element.scrollTop = follow ? element.scrollHeight : target;
    });
  };
  const more = useCallback(() => {
    if (hasMore && !loadingOlder && limit < 10000) {
      setLoadingOlder(true);
      setLimit(value => Math.min(10000, value * 2));
    }
  }, [hasMore, loadingOlder, limit]);

  useEffect(() => {
    const abort = new AbortController();
    let timer: ReturnType<typeof setTimeout> | undefined;
    const tick = async () => {
      if (document.hidden) { timer = setTimeout(tick, 2500); return; }
      try {
        const data = await api<{ output: string; hasMore: boolean }>("output", { project, id: session, lines: String(limit) }, undefined, { signal: abort.signal });
        if (abort.signal.aborted) return;
        const element = scroller.current;
        const distance = element ? element.scrollHeight - element.scrollTop : 0;
        const follow = element ? distance - element.clientHeight < 80 : true;
        const expanding = limit > loadedLimit.current;
        loadedLimit.current = limit;
        lastFetchWidened.current = expanding;
        // Commit now: a frame callback can run before React renders, and anchor against the old height.
        flushSync(() => { setOutput(data.output); setHasMore(data.hasMore); setError(null); setLoadingOlder(false); });
        if (element) {
          if (expanding) element.scrollTop = element.scrollHeight - distance;
          else if (follow) element.scrollTop = element.scrollHeight;
        }
      } catch (failure) {
        if (abort.signal.aborted) return;
        setError(describeError(failure)); setLoadingOlder(false);
      }
      timer = setTimeout(tick, 2500);
    };
    void tick();
    return () => { abort.abort(); if (timer) clearTimeout(timer); };
  }, [project, session, limit]);

  const lastOutput = useRef<string | null>(null);
  useEffect(() => {
    if (output === null || output === lastOutput.current) return;
    onOutput?.(output, lastFetchWidened.current);
    lastOutput.current = output;
  }, [output, onOutput]);

  useEffect(() => {
    const element = scroller.current;
    if (revealKey && element) requestAnimationFrame(() => { element.scrollTop = element.scrollHeight; });
  }, [revealKey]);

  return (
    <section className="flex min-h-0 min-w-0 flex-1 flex-col" aria-label="Output de terminal">
      <div className="flex shrink-0 flex-wrap items-center gap-1 border-b bg-bg0 px-2 py-1">
        <div className="flex shrink-0 gap-0.5 rounded-sm border bg-bg1 p-0.5" role="group" aria-label="Afișare output">
          <Button type="button" variant="ghost" size="sm" className="min-h-8 aria-pressed:bg-bg3 aria-pressed:text-foreground" aria-pressed={reading} onClick={() => changeView(true)}>Lectură</Button>
          <Button type="button" variant="ghost" size="sm" className="min-h-8 aria-pressed:bg-bg3 aria-pressed:text-foreground" aria-pressed={!reading} onClick={() => changeView(false)}>Terminal brut</Button>
        </div>
      </div>
      {error && <p role="alert" className="shrink-0 px-4 py-1 text-xs">{error}</p>}
      <div ref={scroller} aria-label="Conținut terminal" tabIndex={0} aria-live="off" onScroll={event => { if (event.currentTarget.scrollTop < 80) more(); }}
        className="min-h-0 min-w-0 flex-1 overflow-auto bg-term px-3 py-2 text-foreground">
        <div className="mb-2 flex justify-center text-xs text-muted-foreground">
          {hasMore ? <Button type="button" size="xs" variant="ghost" disabled={loadingOlder} onClick={more}>
            {loadingOlder ? "Se încarcă…" : "Output mai vechi"}
          </Button> : <span title="Doar scrollback-ul păstrat de daemon; nu reconstruim mesaje din text">Istoric păstrat de terminal</span>}
        </div>
        {reading ? <Markdown text={output ?? "Se încarcă outputul…"} /> :
          <pre className="font-mono text-ui leading-[1.45] whitespace-pre-wrap break-words">{output ?? "Se încarcă outputul…"}</pre>}
        {children}
      </div>
    </section>
  );
}
