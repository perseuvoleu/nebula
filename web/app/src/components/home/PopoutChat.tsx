import { useEffect, useMemo, useRef, useState } from "react";
import { ExternalLinkIcon } from "lucide-react";
import { cn } from "@/lib/utils";
import { splitProject } from "@/lib/lineage";
import { type CardRow, describeV2Error, getCard, listCards, spawnAgent, v1 } from "@/lib/v2-api";
import { Dialog, DialogContent, DialogTitle } from "@/components/ui/dialog";
import { StatusDot } from "@/components/ui/status-dot";
import { LineageTree } from "@/components/LineageTree";

/** What the popout talks to: a new universal chat, a new orchestrator on the scoped project, or an existing chat's session. */
type Target = { kind: "new-universal" } | { kind: "new-project"; project: string } | { kind: "chat"; cardId: string };

interface Live { cardId: string; session: string | null; host: string | undefined; title: string }
interface HostItem { name: string; label: string; local: boolean; online: boolean }

function useHosts(open: boolean) {
  const [hosts, setHosts] = useState<HostItem[]>([]);
  useEffect(() => {
    if (!open) return;
    v1<{ items: HostItem[] }>("GET", "hosts").then((r) => setHosts(r.items)).catch(() => undefined);
  }, [open]);
  return hosts;
}

const READ_MS = 2500;

/** The last universal chat this browser used, so ⌘K reopens where the conversation was. */
const LAST_KEY = "nebula.popout.card";
const remembered = () => { try { return localStorage.getItem(LAST_KEY); } catch { return null; } };
const remember = (id: string) => { try { localStorage.setItem(LAST_KEY, id); } catch { /* per-browser convenience */ } };

function useUniversalChats(open: boolean) {
  const [chats, setChats] = useState<CardRow[]>([]);
  const [tick, setTick] = useState(0);
  useEffect(() => {
    if (!open) return;
    listCards().then((r) => setChats(r.items.filter((c) => !c.archived_at && c.project === null).sort((a, b) => b.updated_at - a.updated_at)))
      .catch(() => undefined);
  }, [open, tick]);
  return { chats, refresh: () => setTick((n) => n + 1) };
}

/** The card's latest session node is the chat's agent; its screen is read through the cross-host agents API. */
function useLive(cardId: string | null): Live | null {
  const [live, setLive] = useState<Live | null>(null);
  useEffect(() => {
    if (!cardId) { setLive(null); return; }
    let gone = false;
    getCard(cardId).then((d) => {
      if (gone) return;
      const node = d.nodes.filter((n) => n.kind === "session" && n.session_id).at(-1);
      setLive({ cardId, session: node?.session_id ?? null, host: node?.session_host && node.session_host !== "local" ? node.session_host : undefined, title: d.card.title });
    }).catch(() => { if (!gone) setLive({ cardId, session: null, host: undefined, title: "" }); });
    return () => { gone = true; };
  }, [cardId]);
  return live;
}

function useScreen(live: Live | null, open: boolean) {
  const [screen, setScreen] = useState<string>("");
  const [error, setError] = useState<string | null>(null);
  const session = live?.session ?? null;
  const host = live?.host;
  useEffect(() => {
    if (!open || !session) { setScreen(""); return; }
    const abort = new AbortController();
    let timer: ReturnType<typeof setTimeout>;
    const read = async () => {
      try {
        const r = await v1<{ output: string }>("GET", `agents/${encodeURIComponent(session)}/read`, { host, lines: 160 }, undefined, abort.signal);
        if (!abort.signal.aborted) { setScreen(r.output.replace(/\s+$/, "")); setError(null); }
      } catch (e) {
        if (!abort.signal.aborted) setError(describeV2Error(e));
      }
      if (!abort.signal.aborted) timer = setTimeout(read, READ_MS);
    };
    void read();
    return () => { abort.abort(); clearTimeout(timer); };
  }, [session, host, open]);
  return { screen, error };
}

/**
 * ⌘K: a floating chat over whatever page is open. It starts on the last universal chat (or a new one), switches to
 * another chat or to the scoped project without leaving the page, and hands the chat to HOME with "Open in HOME".
 */
export function PopoutChat({ open, onOpenChange, projectScope, onOpenHome }: {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  projectScope: string | null;
  onOpenHome: (cardId: string) => void;
}) {
  const { chats, refresh } = useUniversalChats(open);
  const hosts = useHosts(open);
  const [target, setTarget] = useState<Target | null>(null);
  const [host, setHost] = useState<string>("");
  const [text, setText] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const inputRef = useRef<HTMLTextAreaElement>(null);
  const screenRef = useRef<HTMLPreElement>(null);

  const chosen: Target = useMemo(() => {
    if (target) return target;
    const last = remembered();
    const hit = chats.find((c) => c.id === last) ?? chats.find((c) => c.running_count > 0 || c.needs_count > 0);
    return hit ? { kind: "chat", cardId: hit.id } : { kind: "new-universal" };
  }, [target, chats]);
  const cardId = chosen.kind === "chat" ? chosen.cardId : null;
  const live = useLive(cardId);
  const { screen, error: readError } = useScreen(live, open);

  useEffect(() => { if (open) setTimeout(() => inputRef.current?.focus(), 0); }, [open, cardId]);
  useEffect(() => { const el = screenRef.current; if (el) el.scrollTop = el.scrollHeight; }, [screen]);
  useEffect(() => { if (cardId) remember(cardId); }, [cardId]);

  const scope = projectScope ? splitProject(projectScope) : null;
  const value = chosen.kind === "chat" ? `chat:${chosen.cardId}` : chosen.kind;
  const pick = (v: string) => {
    setError(null);
    if (v === "new-universal") setTarget({ kind: "new-universal" });
    else if (v === "new-project" && scope) setTarget({ kind: "new-project", project: projectScope! });
    else if (v.startsWith("chat:")) setTarget({ kind: "chat", cardId: v.slice(5) });
  };

  const submit = async () => {
    const prompt = text.trim();
    if (!prompt || busy) return;
    setBusy(true); setError(null);
    try {
      if (chosen.kind === "chat") {
        if (!live?.session) throw new Error("Chatul nu are încă o sesiune pornită.");
        await v1("POST", `agents/${encodeURIComponent(live.session)}/send`, { host: live.host }, { text: prompt });
      } else {
        const targetHost = host || (chosen.kind === "new-project" ? scope?.host : undefined);
        const res = chosen.kind === "new-project" && scope
          ? await spawnAgent({ role: "orchestrator", project: scope.project, ...(targetHost ? { host: targetHost } : {}), prompt })
          : await spawnAgent({ role: "home", project: null, ...(targetHost ? { host: targetHost } : {}), prompt });
        refresh();
        setTarget({ kind: "chat", cardId: res.card.id });
      }
      setText("");
    } catch (e) {
      setError(describeV2Error(e));
    } finally {
      setBusy(false);
    }
  };

  const status = chats.find((c) => c.id === cardId);
  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent showCloseButton={false} aria-describedby={undefined}
        className="flex h-[min(86dvh,860px)] w-[min(92vw,960px)] max-w-none sm:max-w-none flex-col gap-0 overflow-hidden border-edge-hover bg-bg1 p-0 font-mono text-[11.5px] max-md:h-[90dvh] max-md:w-[calc(100vw-1rem)]">
        <DialogTitle className="sr-only">Popout Chat</DialogTitle>
        <header className="flex shrink-0 items-center gap-2 border-b border-edge bg-bg0 px-3 py-1.5">
          <span className="text-primary">c</span>
          {status && <StatusDot dot={status.needs_count ? "needs" : status.running_count ? "running" : "done"} className="size-1.5" />}
          <label className="min-w-0 flex-1">
            <span className="sr-only">Context</span>
            <select value={value} onChange={(e) => pick(e.target.value)} aria-label="Context"
              className="h-6 w-full min-w-0 truncate rounded-xs border border-edge bg-bg1 px-1.5 text-[11px] text-foreground outline-none focus-visible:ring-2 focus-visible:ring-ring">
              <option value="new-universal">◆ Universal · chat nou</option>
              {scope && <option value="new-project">▸ {projectScope} · orchestrator nou</option>}
              {chats.length > 0 && (
                <optgroup label="Chaturi universale">
                  {chats.map((c) => <option key={c.id} value={`chat:${c.id}`}>{c.title}</option>)}
                </optgroup>
              )}
            </select>
          </label>
          {chosen.kind !== "chat" ? (
            <label className="shrink-0">
              <span className="sr-only">Mașină</span>
              <select value={host} onChange={(e) => setHost(e.target.value)} aria-label="Mașină"
                className="h-6 max-w-44 truncate rounded-xs border border-edge bg-bg1 px-1.5 text-[11px] text-remote outline-none focus-visible:ring-2 focus-visible:ring-ring">
                <option value="">
                  @{hosts.find((h) => h.local)?.name ?? "leaseweb"} (implicit)
                </option>
                {hosts.filter((h) => !h.local).map((h) => (
                  <option key={h.name} value={h.name} disabled={!h.online}>
                    @{h.name}{h.online ? "" : " (offline)"}
                  </option>
                ))}
              </select>
            </label>
          ) : (
            <span className="shrink-0 text-[10.5px] text-remote">@{live?.host ?? (hosts.find((h) => h.local)?.name ?? "leaseweb")}</span>
          )}
          {cardId && (
            <button type="button" onClick={() => { onOpenChange(false); onOpenHome(cardId); }}
              className="inline-flex h-6 shrink-0 items-center gap-1 rounded-xs border border-primary/50 bg-primary/15 px-1.5 text-[10px] font-semibold text-primary outline-none hover:border-primary focus-visible:ring-2 focus-visible:ring-ring">
              <ExternalLinkIcon aria-hidden className="size-3" />Open in HOME
            </button>
          )}
          <kbd className="rounded-xs bg-bg2 px-1.5 py-0.5 text-[9.5px] text-dim">Esc</kbd>
        </header>
        <div className="flex min-h-0 flex-1 flex-col">
          {chosen.kind === "chat" ? (
            <>
              <pre ref={screenRef} aria-live="polite" aria-label="Ecranul sesiunii"
                className="min-h-0 flex-1 overflow-auto px-3 py-2 text-[11px] leading-[1.3] whitespace-pre-wrap text-muted-foreground">
                {live && !live.session ? "Chatul nu are încă o sesiune." : screen || (readError ? "" : "Se încarcă…")}
              </pre>
              {readError && <p role="alert" className="shrink-0 border-t border-line-err px-3 py-1 text-[10.5px] text-err">{readError}</p>}
              {live?.session && (
                <LineageTree key={live.session} source={{ kind: "card", cardId: live.cardId }} title="subagenți" hideWhenEmpty
                  className="max-h-28 shrink-0 border-t border-edge" />
              )}
            </>
          ) : (
            <p className="flex-1 px-3 py-3 text-muted-foreground">
              {chosen.kind === "new-project"
                ? `Pornește un orchestrator pe ${chosen.project}. Rămâi pe pagina curentă.`
                : "Chat universal nou: agentul vede toate proiectele și host-urile prin nh (nh status, nh agents --tree, nh spawn)."}
            </p>
          )}
        </div>
        {error && <p role="alert" className="shrink-0 border-t border-line-err bg-tint-need px-3 py-1 text-[10.5px] text-err">{error}</p>}
        <form onSubmit={(e) => { e.preventDefault(); void submit(); }} className="flex shrink-0 items-end gap-2 border-t border-edge bg-bg0 px-2 py-2">
          <textarea ref={inputRef} value={text} onChange={(e) => setText(e.target.value)} rows={2} aria-label="Mesaj"
            onKeyDown={(e) => { if (e.key === "Enter" && !e.shiftKey) { e.preventDefault(); void submit(); } }}
            placeholder={chosen.kind === "chat" ? "Răspunde sesiunii… (Enter trimite)" : "Scrie primul mesaj… (Enter pornește)"}
            className="min-h-0 flex-1 resize-none bg-transparent font-sans text-[13px] text-foreground outline-none placeholder:text-dim" />
          <button type="submit" disabled={busy || !text.trim()}
            className={cn("inline-flex h-7 shrink-0 items-center rounded-xs border border-primary/50 bg-sel2 px-2.5 text-[10.5px] font-semibold text-foreground outline-none hover:border-primary focus-visible:ring-2 focus-visible:ring-ring disabled:cursor-not-allowed disabled:opacity-40")}>
            {busy ? "…" : chosen.kind === "chat" ? "Trimite" : "Pornește"}
          </button>
        </form>
      </DialogContent>
    </Dialog>
  );
}
