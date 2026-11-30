import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { BotIcon, HomeIcon, MenuIcon, MessageSquareIcon, PlusIcon, SendIcon } from "lucide-react";
import { Button } from "@/components/ui/button";
import { Pill } from "@/components/ui/pill";
import { Sheet, SheetContent, SheetTitle } from "@/components/ui/sheet";
import { UsageNavbar } from "@/components/UsageNavbar";
import { setToken } from "@/lib/api";
import { cn } from "@/lib/utils";
import {
  type Card, type CardDetail, type CardRow, type Memory, type Node, type NodeAction, type Stage, V2Error, describeV2Error, getCard, getContext, listCards, spawnAgent,
} from "@/lib/v2-api";
import { type Connection, type V2Event, useV2Events } from "@/lib/v2-sse";
import { CardTreePane } from "./CardTreePane";
import { ContextRail } from "./ContextRail";
import { NodeStatusDot, STAGE_TONE } from "./bits";
import { SearchMemoryView } from "./SearchMemoryView";
import { NewCardDialog, SpawnDialog, type SpawnTarget } from "./SpawnDialog";

type Mode = "tree" | "search";
const GROUPS: Stage[] = ["doing", "review", "next", "backlog", "done"];
const HOME_PROJECT = "home";

interface UrlState { mode: Mode; card: string | null; node: string | null; q: string; project: string | null }

function readUrl(): UrlState {
  const p = new URLSearchParams(window.location.search);
  return { mode: p.get("mode") === "search" ? "search" : "tree", card: p.get("card"), node: p.get("node"), q: p.get("q") ?? "", project: p.get("project") };
}

function writeUrl(s: UrlState) {
  const p = new URLSearchParams();
  if (s.mode === "search") p.set("mode", "search");
  if (s.project) p.set("project", s.project);
  if (s.card) p.set("card", s.card);
  if (s.node) p.set("node", s.node);
  if (s.q) p.set("q", s.q);
  const next = `${window.location.pathname}${p.size ? `?${p}` : ""}`;
  if (next !== window.location.pathname + window.location.search) window.history.replaceState(null, "", next);
}

function upsert<T extends { id: string }>(list: T[], item: T): T[] {
  const at = list.findIndex((x) => x.id === item.id);
  if (at < 0) return [...list, item];
  const next = [...list];
  next[at] = { ...next[at], ...item };
  return next;
}

const entity = <T,>(data: unknown, key: string): T | null => {
  if (!data || typeof data !== "object") return null;
  const inner = (data as Record<string, unknown>)[key];
  return (inner && typeof inner === "object" ? inner : data) as T;
};

const LIVE_LABEL: Record<Connection, string> = { live: "live", connecting: "se conectează", down: "offline" };
const LIVE_CLASS: Record<Connection, string> = { live: "bg-ok", connecting: "bg-warn", down: "bg-err" };

function useRefreshCards() {
  const [cards, setCards] = useState<CardRow[]>([]);
  const [error, setError] = useState<unknown>(null);
  const timer = useRef<ReturnType<typeof setTimeout>>(undefined);
  const refresh = useCallback(() => {
    clearTimeout(timer.current);
    timer.current = setTimeout(() => {
      listCards().then((r) => { setCards(r.items); setError(null); }).catch(setError);
    }, 250);
  }, []);
  useEffect(() => () => clearTimeout(timer.current), []);
  return { cards, setCards, error, refresh };
}

export function WorkspaceV2() {
  const initial = useMemo(readUrl, []);
  const [mode, setMode] = useState<Mode>(initial.mode);
  const [project, setProject] = useState<string | null>(initial.project);
  const [cardId, setCardId] = useState<string | null>(initial.card);
  const [nodeId, setNodeId] = useState<string | null>(initial.node);
  const [query, setQuery] = useState(initial.q);
  const [projects, setProjects] = useState<string[]>([]);
  const [detail, setDetail] = useState<CardDetail | null>(null);
  const [detailError, setDetailError] = useState<string | null>(null);
  const [memoryVersion, setMemoryVersion] = useState(0);
  const [spawn, setSpawn] = useState<SpawnTarget | null>(null);
  const [newCard, setNewCard] = useState(false);
  const [menu, setMenu] = useState(false);
  const { cards, setCards, error: cardsError, refresh: refreshCards } = useRefreshCards();
  const search = useRef<HTMLInputElement>(null);

  useEffect(() => { writeUrl({ mode, card: cardId, node: nodeId, q: query, project }); }, [mode, cardId, nodeId, query, project]);

  useEffect(() => {
    refreshCards();
    getContext().then((c) => setProjects(c.projects.map((p) => p.name))).catch(() => undefined);
  }, [refreshCards]);

  const loadDetail = useCallback((id: string) => {
    getCard(id).then((d) => {
      setDetail(d); setDetailError(null);
      setNodeId((current) => current && d.nodes.some((n) => n.id === current) ? current : [...d.nodes].sort((a, b) => a.seq - b.seq).find((n) => !n.parent_id)?.id ?? null);
    }).catch((e) => setDetailError(describeV2Error(e)));
  }, []);
  useEffect(() => { if (cardId) loadDetail(cardId); else setDetail(null); }, [cardId, loadDetail]);

  const onEvent = useCallback((event: V2Event) => {
    switch (event.type) {
      case "card.upsert": {
        const card = entity<Card>(event.data, "card");
        if (!card?.id) return;
        setCards((old) => old.some((c) => c.id === card.id) ? old.map((c) => c.id === card.id ? { ...c, ...card } : c) : (refreshCards(), old));
        setDetail((d) => d && d.card.id === card.id ? { ...d, card: { ...d.card, ...card } } : d);
        return;
      }
      case "node.upsert": {
        const node = entity<Node>(event.data, "node");
        if (!node?.id) return;
        setDetail((d) => d && d.card.id === node.card_id ? { ...d, nodes: upsert(d.nodes, node) } : d);
        refreshCards();
        return;
      }
      case "card.deleted": {
        const id = (event.data as { id?: string } | null)?.id;
        if (!id) return;
        setCards((old) => old.filter((c) => c.id !== id));
        setCardId((cur) => cur === id ? null : cur);
        setDetail((d) => d?.card.id === id ? null : d);
        return;
      }
      case "node.deleted": {
        const ids = (event.data as { ids?: string[] } | null)?.ids;
        if (!ids) return;
        setDetail((d) => d && { ...d, nodes: d.nodes.filter((n) => !ids.includes(n.id)), actions: d.actions.filter((a) => !ids.includes(a.node_id)) });
        setNodeId((cur) => cur && ids.includes(cur) ? null : cur);
        refreshCards();
        return;
      }
      case "action.created": {
        const action = entity<NodeAction>(event.data, "action");
        if (!action?.id) return;
        setDetail((d) => d && d.card.id === action.card_id ? { ...d, actions: upsert(d.actions, action) } : d);
        return;
      }
      case "memory.deleted":
      case "memory.upsert":
        if (entity<Memory>(event.data, "memory")?.id) setMemoryVersion((v) => v + 1);
    }
  }, [refreshCards, setCards]);
  const connection = useV2Events(onEvent);
  useEffect(() => {
    if (connection !== "live") return;
    refreshCards();
    if (cardId) loadDetail(cardId);
    // A fresh stream resyncs whatever it may have missed while down.
  }, [connection]);

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      const t = e.target as HTMLElement | null;
      if (e.key !== "/" || t?.closest("input, textarea, select, [contenteditable=true]")) return;
      e.preventDefault();
      search.current?.focus();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, []);

  const openCard = (id: string, node: string | null = null) => {
    setMode("tree"); setMenu(false);
    if (id !== cardId) { setDetail(null); setCardId(id); }
    setNodeId(node);
  };

  const allProjects = useMemo(() => [...new Set([...projects, ...cards.flatMap((c) => c.project ? [c.project] : [])])].sort(), [projects, cards]);
  const universalChats = useMemo(() => cards.filter((c) => !c.archived_at && c.project === null).sort((a, b) => b.updated_at - a.updated_at), [cards]);
  const visible = cards.filter((c) => !c.archived_at && c.project !== null && (project === null || c.project === project));
  const needs = visible.filter((c) => c.needs_count > 0 && c.stage !== "done");
  const counts = (p: string | null) => {
    const list = cards.filter((c) => !c.archived_at && c.project !== null && (p === null || c.project === p));
    return { cards: list.length, needs: list.reduce((n, c) => n + c.needs_count, 0), running: list.reduce((n, c) => n + c.running_count, 0) };
  };
  const startUniversalChat = () => { setMode("tree"); setCardId(null); setNodeId(null); setDetail(null); setMenu(false); };

  if (cardsError instanceof V2Error && cardsError.status === 401) return <TokenGate />;

  const cardButton = (c: CardRow) => (
    <li key={c.id}>
      <button type="button" onClick={() => openCard(c.id)} aria-current={c.id === cardId ? "true" : undefined}
        className={cn("flex w-full items-center gap-1.5 rounded-sm px-2 py-1.5 text-left text-ui", c.id === cardId ? "bg-sel2" : "hover:bg-bg2")}>
        <NodeStatusDot status={c.needs_count ? "needs" : c.running_count ? "running" : c.stage === "done" ? "done" : "todo"} />
        <span className="font-mono text-meta text-muted-foreground">#{c.number}</span>
        <span className="min-w-0 flex-1 truncate">{c.title}</span>
        {project === null && c.project && <Pill tone="project" className="max-w-20 truncate">{c.project}</Pill>}
        <span className="font-mono text-tag text-dim" title="noduri">{c.node_count}</span>
      </button>
    </li>
  );

  const sidebar = (
    <aside aria-label="Proiecte și carduri" className="flex h-full min-h-0 flex-col overflow-y-auto bg-sidebar">
      <section className="flex flex-col gap-1 border-b border-sidebar-border p-2">
        <div className="flex items-center justify-between px-1">
          <h2 className="text-meta font-semibold text-muted-foreground">Chaturi universale</h2>
          <span className="font-mono text-tag text-dim">{universalChats.length}</span>
        </div>
        <Button type="button" size="sm" variant="hud" onClick={startUniversalChat}>
          <HomeIcon />+ Chat universal nou
        </Button>
        {universalChats.length > 0 && (
          <ul className="mt-1 flex flex-col gap-px">
            {universalChats.map((c) => (
              <li key={c.id}>
                <button type="button" onClick={() => openCard(c.id)} aria-current={c.id === cardId ? "true" : undefined}
                  className={cn("flex w-full items-center gap-1.5 rounded-sm px-2 py-1.5 text-left text-ui", c.id === cardId ? "bg-sel2" : "hover:bg-bg2")}>
                  <MessageSquareIcon className="size-3.5 shrink-0 text-primary" />
                  <span className="min-w-0 flex-1 truncate">{c.title}</span>
                  <NodeStatusDot status={c.needs_count ? "needs" : c.running_count ? "running" : c.stage === "done" ? "done" : "todo"} />
                </button>
              </li>
            ))}
          </ul>
        )}
      </section>
      <section className="flex flex-col gap-px border-b border-sidebar-border p-2">
        <h2 className="px-1 pb-1 text-meta font-semibold text-muted-foreground">Proiecte</h2>
        {[null, ...allProjects].map((p) => {
          const n = counts(p);
          return (
            <button key={p ?? "*"} type="button" onClick={() => setProject(p)} aria-current={project === p ? "true" : undefined}
              className={cn("flex items-center gap-1.5 rounded-sm px-2 py-1 text-left text-ui", project === p ? "bg-sel2 font-semibold" : "hover:bg-bg2")}>
              <span className={cn("min-w-0 flex-1 truncate", p && "font-mono")}>{p ?? "Toate proiectele"}</span>
              {n.needs > 0 && <Pill tone="needs">{n.needs}</Pill>}
              {n.running > 0 && <Pill tone="doing">{n.running}</Pill>}
              <span className="font-mono text-tag text-dim">{n.cards}</span>
            </button>
          );
        })}
      </section>
      <section className="flex flex-col gap-2 p-2">
        {cardsError ? <p role="alert" className="px-1 text-meta text-err">{describeV2Error(cardsError)}</p> : null}
        {needs.length > 0 && (
          <div>
            <h3 className="px-1 pb-1 text-tag font-semibold text-err uppercase">Needs you ({needs.length})</h3>
            <ul className="flex flex-col gap-px">{needs.map(cardButton)}</ul>
          </div>
        )}
        {GROUPS.map((stage) => {
          const list = visible.filter((c) => c.stage === stage && !(c.needs_count > 0 && c.stage !== "done")).sort((a, b) => b.updated_at - a.updated_at);
          if (!list.length) return null;
          return (
            <div key={stage}>
              <h3 className="flex items-center gap-1.5 px-1 pb-1"><Pill tone={STAGE_TONE[stage]}>{stage}</Pill><span className="text-tag text-dim">{list.length}</span></h3>
              <ul className="flex flex-col gap-px">{list.map(cardButton)}</ul>
            </div>
          );
        })}
        {!visible.length && !cardsError && <p className="px-1 text-meta text-muted-foreground">Niciun card. Creează unul cu „+ Card nou”.</p>}
      </section>
    </aside>
  );

  const tab = (label: string, active: boolean, onClick: () => void) => (
    <button type="button" onClick={onClick} aria-current={active ? "page" : undefined}
      className={cn("h-full border-b-2 px-2 font-mono text-meta font-semibold tracking-wide whitespace-nowrap", active ? "border-primary text-foreground" : "border-transparent text-muted-foreground hover:text-foreground")}>
      {label}
    </button>
  );

  const main = mode === "search" ? (
    <SearchMemoryView query={query} onQuery={setQuery} project={project} memoryVersion={memoryVersion} onOpen={openCard} />
  ) : detail && cardId && (detail.card.id === cardId || String(detail.card.number) === cardId.replace(/^#/, "")) ? (
    <div className="flex min-h-0 flex-1">
      <CardTreePane detail={detail} selected={nodeId} onSelect={setNodeId}
        onCard={(card) => { setDetail((d) => d && { ...d, card: { ...d.card, ...card } }); refreshCards(); }}
        onNode={(node) => setDetail((d) => d && { ...d, nodes: upsert(d.nodes, node) })}
        onAction={(action) => setDetail((d) => d && { ...d, actions: upsert(d.actions, action) })}
        onRemoved={(id) => { setCards((old) => old.filter((c) => c.id !== id)); setCardId(null); setDetail(null); refreshCards(); }}
        onNodesRemoved={(ids) => { setDetail((d) => d && { ...d, nodes: d.nodes.filter((n) => !ids.includes(n.id)) }); setNodeId(null); }} />
      <div className="hidden xl:flex">
        <ContextRail detail={detail} onSelect={setNodeId}
          onSpawn={(role) => setSpawn({ project: detail.card.project ?? HOME_PROJECT, role, card: detail.card, parent: detail.nodes.find((n) => n.id === nodeId) ?? null })} />
      </div>
    </div>
  ) : (
    <div className="flex flex-1 flex-col items-center justify-center p-6">
      {detailError && cardId ? <p role="alert" className="text-ui text-err">{detailError}</p> : cardId ? <p className="text-ui text-muted-foreground">Se încarcă…</p> : (
        <UniversalChatHome projectCount={allProjects.length} onStarted={(cId, nId) => { refreshCards(); openCard(cId, nId); }} />
      )}
    </div>
  );

  return (
    <div className="flex min-h-0 flex-1 flex-col">
      <UsageNavbar />
      <header className="flex h-11 shrink-0 items-center gap-2 border-b border-border bg-bg1 px-2">
        <Button type="button" variant="ghost" size="icon-sm" aria-label="Meniu" className="md:hidden" onClick={() => setMenu(true)}><MenuIcon /></Button>
        <nav aria-label="Moduri" className="flex h-full items-stretch gap-1 overflow-x-auto">
          {tab("⌂ HOME", false, () => window.location.assign("/"))}
          {tab("TREE V2", mode === "tree", () => setMode("tree"))}
          {tab("SEARCH & MEMORY", mode === "search", () => setMode("search"))}
          {tab("CODE", false, () => window.location.assign("/code"))}
          {tab("KANBAN", false, () => window.location.assign("/board"))}
        </nav>
        <span className="flex-1" />
        <form className="hidden sm:block" onSubmit={(e) => { e.preventDefault(); setQuery(search.current?.value ?? ""); setMode("search"); }}>
          <input ref={search} key={query} defaultValue={query} placeholder="Caută  /" aria-label="Căutare globală" className="field h-7 w-44 px-2 text-meta lg:w-64" />
        </form>
        <span className="flex items-center gap-1 text-tag text-muted-foreground" role="status" title={`SSE: ${LIVE_LABEL[connection]}`}>
          <span className={cn("inline-block size-[7px] rounded-full", LIVE_CLASS[connection])} />
          <span className="hidden lg:inline">{LIVE_LABEL[connection]}</span>
        </span>
        <Button type="button" size="sm" variant="outline" onClick={() => setNewCard(true)}><PlusIcon /><span className="hidden sm:inline">Card nou</span></Button>
        <Button type="button" size="sm" onClick={() => setSpawn({ project: project ?? detail?.card.project ?? allProjects[0] ?? HOME_PROJECT, role: "worker", card: mode === "tree" ? detail?.card : null })}>
          <BotIcon /><span className="hidden sm:inline">Spawn Agent</span>
        </Button>
      </header>
      <div className="flex min-h-0 flex-1">
        <div className="hidden w-72 shrink-0 border-r border-sidebar-border md:block">{sidebar}</div>
        <main className="flex min-h-0 min-w-0 flex-1 flex-col">{main}</main>
      </div>
      <Sheet open={menu} onOpenChange={setMenu}>
        <SheetContent side="left" className="w-[88vw] max-w-sm gap-0 p-0" aria-describedby={undefined}>
          <SheetTitle className="sr-only">Proiecte și carduri</SheetTitle>
          {sidebar}
        </SheetContent>
      </Sheet>
      <SpawnDialog target={spawn} projects={allProjects} onClose={() => setSpawn(null)}
        onSpawned={(card, node) => { setSpawn(null); refreshCards(); if (card === cardId) loadDetail(card); openCard(card, node); }} />
      <NewCardDialog open={newCard} project={project} projects={allProjects} onClose={() => setNewCard(false)}
        onCreated={(card) => { setNewCard(false); refreshCards(); openCard(card.id); }} />
    </div>
  );
}

function UniversalChatHome({ projectCount, onStarted }: { projectCount: number; onStarted: (cardId: string, nodeId: string) => void }) {
  const [prompt, setPrompt] = useState("");
  const [model, setModel] = useState("");
  const [effort, setEffort] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const submit = async () => {
    const text = prompt.trim();
    if (!text || busy) return;
    setBusy(true); setError(null);
    try {
      const res = await spawnAgent({ role: "home", project: null, prompt: text, ...(model ? { model } : {}), ...(effort ? { effort } : {}) });
      setPrompt("");
      onStarted(res.card.id, res.node.id);
    } catch (e) {
      setError(describeV2Error(e));
    } finally {
      setBusy(false);
    }
  };
  return (
    <div className="flex w-full max-w-2xl flex-col gap-4">
      <div className="text-center">
        <div className="mb-2 inline-flex items-center gap-1.5 rounded-full border border-border bg-bg1 px-2.5 py-0.5 font-mono text-tag text-muted-foreground">
          <HomeIcon className="size-3 text-primary" />
          Home Agent universal · acces la toate proiectele ({projectCount})
        </div>
        <h1 className="text-lg font-semibold tracking-tight">Cu ce începem?</h1>
        <p className="mt-1 text-ui text-muted-foreground">
          Nu trebuie să alegi proiect sau worktree — scrie direct și agentul universal citește contextul global, creează planuri/carduri și poate porni orchestratori pe orice proiect.
        </p>
      </div>
      <form onSubmit={(e) => { e.preventDefault(); void submit(); }} className="flex flex-col overflow-hidden rounded-lg border border-border bg-bg1 focus-within:border-primary/60">
        <textarea
          value={prompt}
          onChange={(e) => setPrompt(e.target.value)}
          onKeyDown={(e) => { if (e.key === "Enter" && !e.shiftKey) { e.preventDefault(); void submit(); } }}
          placeholder="Ex: Verifică ce e deschis pe toate proiectele și pornește un orchestrator pentru..."
          rows={4}
          autoFocus
          className="w-full resize-none bg-transparent p-3.5 text-ui text-foreground outline-none placeholder:text-dim"
        />
        <div className="flex items-center justify-between gap-2 border-t border-border/70 bg-bg2/40 px-3 py-2">
          <div className="flex items-center gap-1.5">
            <select value={model} onChange={(e) => setModel(e.target.value)} aria-label="Model"
              className="rounded-sm border border-border bg-bg1 px-2 py-1 font-mono text-tag text-muted-foreground outline-none">
              <option value="">model implicit</option>
              <option value="claude-opus-5-5">opus 5.5</option>
              <option value="claude-sonnet-5-5">sonnet 5.5</option>
              <option value="claude-haiku-5-5">haiku 5.5</option>
            </select>
            <select value={effort} onChange={(e) => setEffort(e.target.value)} aria-label="Efort"
              className="rounded-sm border border-border bg-bg1 px-2 py-1 font-mono text-tag text-muted-foreground outline-none">
              <option value="">efort implicit</option>
              <option value="low">low</option>
              <option value="medium">medium</option>
              <option value="high">high</option>
              <option value="max">max</option>
            </select>
          </div>
          <Button type="submit" size="sm" disabled={busy || !prompt.trim()}>
            <SendIcon />{busy ? "Se pornește…" : "Trimite"}
          </Button>
        </div>
      </form>
      {error && <p role="alert" className="text-center text-meta text-err">{error}</p>}
    </div>
  );
}

function TokenGate() {
  const [value, setValue] = useState("");
  return (
    <main className="flex flex-1 items-center justify-center p-6">
      <form className="flex w-full max-w-sm flex-col gap-3" onSubmit={(e) => { e.preventDefault(); setToken(value.trim()); window.location.reload(); }}>
        <h1 className="text-[15px] font-semibold">Token API v1</h1>
        <p className="text-ui text-muted-foreground">Serverul v1 a respins cererea. Introdu NH_API_TOKEN.</p>
        <input type="password" value={value} onChange={(e) => setValue(e.target.value)} aria-label="Token" className="field h-9 px-3 text-ui" autoFocus />
        <Button type="submit" disabled={!value.trim()}>Continuă</Button>
      </form>
    </main>
  );
}
