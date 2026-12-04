import { type ReactNode, useEffect, useState } from "react";
import { api, describeError } from "@/lib/api";
import { type Card, type CardSession, type CardShow, type NeedsYou, type Stage, type Workspace, STAGE_LABEL, cardSlug, firstWait, hostProjects, knownHosts, openTarget, sessionProject } from "@/lib/board";
import { cardAction } from "@/lib/board-actions";
import { decisionRow, useCard, useDecisions, useHomeSessions } from "@/lib/board-reads";
import { approvalKey, filterByProject, homeBoard, homeOrder, homeProjects } from "@/lib/home";
import { TAB_KEYS, usePageKeys } from "@/lib/keys";
import { openCode, rememberedLaptop } from "@/lib/open-code";
import { type Selection, type Tab, parseSelection, tabOf } from "@/lib/route";
import { useUnreadCount } from "@/lib/notifications";
import { useBoard } from "@/lib/useBoard";
import { DecisionsPage } from "@/components/board/DecisionsPage";
import { OpenCodeDialog, OpenCodeToast } from "@/components/board/CardActions";
import { StatusDot } from "@/components/ui/status-dot";
import { KeysHelp, ModeLine, TabBar } from "./AppFrame";
import { CommandPalette } from "./CommandPalette";
import { PopoutChat } from "./PopoutChat";
import { FeaturesTab } from "./FeaturesTab";
import { MultiviewPage } from "./MultiviewPage";
import { HomePage } from "./HomePage";
import { TerminalTab } from "./TerminalTab";
import { SearchMemoryView } from "@/components/v2/SearchMemoryView";
import { BotsTab } from "@/components/bots/BotsTab";
import { NotificationsTab } from "@/components/notifications/NotificationsTab";
import { ConfirmDialog, type ConfirmTarget, dispatchCloseActive } from "@/components/v2/EntityActions";

const TAB_ROUTE: Record<Tab, Selection> = {
  home: { project: null, session: null, all: false, view: "home", card: null },
  features: { project: null, session: null, all: false, view: "features" },
  term: { project: null, session: null, all: false, view: "term" },
  code: { project: null, session: null, all: false },
  multiview: { view: "multiview", project: null, session: null, all: false },
  rag: { project: null, session: null, all: false, view: "rag" },
  decisions: { project: null, session: null, all: false, view: "decisions" },
  bots: { project: null, session: null, all: false, view: "bots", bot: null },
  notifications: { project: null, session: null, all: false, view: "notifications" },
};
const BOARD: Selection = { project: null, session: null, all: false, board: { project: null, card: null, decisions: false, table: false, peek: null } };

const HINTS: Record<Tab, [string, string][]> = {
  home: [["i", "reply"], ["c", "chat"], ["⌘K", "palette"], ["⏎", "open"], ["v", "artifacts"], ["a", "approve"], ["0", "all"], ["b", "kanban"], ["?", "keys"]],
  features: [["1", "home"], ["3", "term"], ["4", "code"], ["5", "rag"], ["6", "decisions"], ["7", "board"]],
  term: [["1", "home"], ["2", "features"], ["4", "code"], ["c", "chat"], ["⌘K", "palette"]],
  code: [["1", "home"], ["2", "features"], ["3", "term"], ["5", "rag"], ["6", "decisions"], ["b", "kanban"]],
  multiview: [["1", "home"], ["4", "code"]],
  rag: [["1", "home"], ["2", "features"], ["3", "term"], ["4", "code"], ["6", "decisions"]],
  decisions: [["1", "home"], ["2", "features"], ["3", "term"], ["4", "code"], ["5", "rag"]],
  bots: [["1", "home"], ["4", "code"], ["9", "notificări"], ["⌥W", "arhivează botul"]],
  notifications: [["1", "home"], ["8", "bots"]],
};

function DecisionsTab({ workspace, board, cards, projectScope }: {
  workspace: Workspace;
  board: ReturnType<typeof useBoard>["board"];
  cards: Card[];
  projectScope: string | null;
}) {
  const [query, setQuery] = useState("");
  const listed = useDecisions(true, [], query, board);
  const items = filterByProject(listed.items, projectScope);
  const homeSessions = useHomeSessions(items.flatMap((d) => d.project === null && d.session ? [d.session] : []), workspace);
  return (
    <DecisionsPage project={projectScope} query={query} onQueryChange={setQuery} loading={listed.loading} error={listed.error}
      decisions={items.map((d) => decisionRow(d, cards, workspace, homeSessions))} />
  );
}

function RagTab({ projectScope }: { projectScope: string | null }) {
  const [query, setQuery] = useState("");
  return (
    <div className="flex min-h-0 flex-1 flex-col font-mono text-[11.5px]">
      <SearchMemoryView query={query} onQuery={setQuery} project={projectScope} memoryVersion={0} onOpen={(cardId) => window.location.assign(`/v2?card=${encodeURIComponent(cardId)}`)} />
    </div>
  );
}

async function findSessionProject(host: string, id: string, workspace: Workspace): Promise<string | null> {
  const projects = hostProjects(host, workspace);
  if (!projects.length) return null;
  const results = await Promise.allSettled(
    projects.map(async (project) => {
      const data = await api<{ sessions: { id: string }[] }>("sessions", { project });
      return data.sessions.some((s) => s.id === id) ? project : null;
    }),
  );
  for (const r of results) {
    if (r.status === "fulfilled" && r.value) return r.value;
  }
  return null;
}

export function AgentApp({ selection, navigate, workspace, phone, code, boardView }: {
  selection: Selection;
  navigate: (next: Selection, replace?: boolean) => void;
  workspace: Workspace;
  phone: boolean;
  code: ReactNode;
  boardView?: ReactNode;
}) {
  const onKanban = Boolean(selection.board && boardView);
  const tab = tabOf(selection) ?? "home";
  const { board, stale } = useBoard(null);
  const [approved, setApproved] = useState<Set<string>>(new Set());
  const [projectScope, setProjectScope] = useState<string | null>(null);
  const [stage, setStage] = useState<Stage | null>(null);
  const [picked, setPicked] = useState<{ card: string; idx: number } | null>(null);
  const [closed, setClosed] = useState(false);
  const [universalTrigger, setUniversalTrigger] = useState(0);
  const [closeTrigger, setCloseTrigger] = useState(0);
  const [notice, setNotice] = useState<string | null>(null);
  const [confirm, setConfirm] = useState<ConfirmTarget | null>(null);
  const [help, setHelp] = useState(false);
  const [palette, setPalette] = useState(false);
  const [popout, setPopout] = useState(false);
  const [openV2, setOpenV2] = useState<{ id: string; n: number } | null>(null);
  const unread = useUnreadCount();
  const allHome = homeBoard(board, approved);
  const projects = homeProjects(board, approved, workspace.projects);
  const home = homeBoard(board, approved, projectScope);
  const order = homeOrder(home, stage);
  const bySlug = (slug: string) => home.cards.find((c) => cardSlug(c.ref) === slug || c.id === slug) ?? null;
  const routed = tab === "home" && selection.card ? bySlug(selection.card) : null;
  const missingCard = tab === "home" && !!selection.card && !!board && !routed;
  const card = selection.card ? routed : (phone || closed ? null : order[0] ?? null);
  const shown = useCard(tab === "home" && card ? cardSlug(card.ref) : null, board);
  const show = shown?.show ?? null;
  const decisions = filterByProject(useDecisions(tab === "home", [], "", board).items, projectScope);

  const codeRoute = (scope: string | null): Selection =>
    scope && workspace.projects.includes(scope)
      ? { project: scope, session: null, all: false }
      : { project: null, session: null, all: true };
  const goTab = (next: Tab) => navigate(next === "code" ? codeRoute(projectScope) : TAB_ROUTE[next]);
  const setScope = (next: string | null) => {
    setProjectScope(next);
    if (tab === "home" && selection.card) {
      const nextHome = homeBoard(board, approved, next);
      if (!nextHome.cards.some((c) => cardSlug(c.ref) === selection.card || c.id === selection.card)) {
        navigate(TAB_ROUTE.home, true);
      }
    } else if (tab === "code") {
      navigate(codeRoute(next));
    }
  };
  const select = (next: Card, replace = false) => { setClosed(false); navigate({ ...TAB_ROUTE.home, card: cardSlug(next.ref) }, replace); };
  const approve = (target: Card, wait: NeedsYou) => {
    const key = approvalKey(wait);
    setNotice(null);
    setApproved((old) => new Set([...old, key]));
    cardAction(target.ref, "approve", { session: wait.id, host: wait.host, expectedStatusAt: wait.status_changed_at })
      .then(() => setNotice(`${target.ref} · aprobat ${wait.name}`))
      .catch((failure) => {
        setApproved((old) => new Set([...old].filter((k) => k !== key)));
        setNotice(describeError(failure));
      });
  };
  const openInCode = async (target: Card, known: CardSession[] | null, chosen: CardSession | null = null) => {
    setNotice(null);
    let sessions = known;
    if (!sessions) {
      try {
        sessions = (await api<CardShow>(`cards/${encodeURIComponent(cardSlug(target.ref))}`)).sessions;
      } catch (failure) {
        setNotice(`${target.ref} · ${describeError(failure)}`);
        return;
      }
    }
    const session = chosen ?? firstWait(home.waiting.filter((w) => w.card === target.id)) ?? openTarget(sessions);
    if (!session) { setNotice(`${target.ref} · cardul nu are încă nicio sesiune.`); return; }
    const project = target.project
      ? sessionProject(target.project, session.host, workspace)
      : await findSessionProject(session.host, session.id, workspace);
    if (project) { navigate({ project, session: session.id, all: false }); return; }
    const hosts = knownHosts(board, sessions.map((s) => s.host)).map((h) => h.host);
    const on = rememberedLaptop() ?? hosts.find((h) => h !== "leaseweb") ?? hosts[0];
    const opener = document.activeElement instanceof HTMLElement ? document.activeElement : null;
    if (on) openCode.open(openCode.begin(), { cardRef: target.ref, cardId: target.id, target: session, on, hosts, opener, label: null, scope: null });
  };

  useEffect(() => {
    const onKeyDown = (e: KeyboardEvent) => {
      const code = e.code;
      const inFullscreen = Boolean(document.fullscreenElement);
      // ⌥W / ⌃W anywhere, or ⌘W in fullscreen (Keyboard Lock): close ONLY the active session tab
      if (code === "KeyW" && ((e.altKey && !e.metaKey && !e.ctrlKey) || (e.ctrlKey && !e.metaKey && !e.altKey) || (inFullscreen && e.metaKey && !e.altKey && !e.ctrlKey))) {
        e.preventDefault();
        e.stopPropagation();
        if (confirm || dispatchCloseActive()) return;
        if (tab === "code" && selection.session) {
          const { project: sessionProj, session: sessionId, all } = selection;
          setConfirm({
            what: `sesiunea «${sessionId}»`, primary: "archive",
            onArchive: async () => {
              await api("sessions/archive", {}, { id: sessionId, ...(sessionProj ? { project: sessionProj } : {}) });
              navigate({ project: sessionProj, session: null, all });
            },
          });
        } else if (tab === "home" && card && show) {
          const sessions = show.sessions;
          const activeIdx = picked?.card === card.id ? picked.idx : Math.max(0, sessions.length - 1);
          const active = sessions[activeIdx];
          if (active) {
            const proj = card.project ? sessionProject(card.project, active.host, workspace) : null;
            setConfirm({
              what: `sesiunea «${active.name}»`, primary: "archive",
              onArchive: async () => {
                await api("sessions/archive", {}, { id: active.id, ...(proj ? { project: proj } : {}) });
                setNotice(`Arhivat ${active.name}`);
                shown?.refresh();
                setPicked({ card: card.id, idx: activeIdx > 0 ? activeIdx - 1 : 0 });
              },
            });
          } else if (sessions.length > 1 && activeIdx > 0) {
            setPicked({ card: card.id, idx: activeIdx - 1 });
          } else {
            setClosed(true);
            setCloseTrigger((n) => n + 1);
            if (selection.card) navigate(TAB_ROUTE.home, true);
          }
        } else if (tab === "home") {
          setClosed(true);
          setCloseTrigger((n) => n + 1);
          if (selection.card) navigate(TAB_ROUTE.home, true);
        } else {
          goTab("home");
        }
        return;
      }
      // ⌥T anywhere, or ⌘T in fullscreen: + chat nou on current card (or universal chat if no card open)
      if ((code === "KeyT" && e.altKey && !e.metaKey && !e.ctrlKey) || (inFullscreen && code === "KeyT" && e.metaKey && !e.altKey && !e.ctrlKey)) {
        e.preventDefault();
        e.stopPropagation();
        if (tab === "home" && card && show) {
          setPicked({ card: card.id, idx: show.sessions.length });
        } else {
          if (tab !== "home") goTab("home");
          setUniversalTrigger((n) => n + 1);
        }
        return;
      }
      // ⌥N anywhere: new universal chat
      if (code === "KeyN" && e.altKey && !e.metaKey && !e.ctrlKey) {
        e.preventDefault();
        e.stopPropagation();
        if (tab !== "home") goTab("home");
        setUniversalTrigger((n) => n + 1);
        return;
      }
      // ⌘K / Ctrl+K: Command Palette with all shortcuts
      if (code === "KeyK" && (e.metaKey || e.ctrlKey) && !e.altKey) {
        e.preventDefault();
        e.stopPropagation();
        setPopout(false);
        setPalette((was) => !was);
        return;
      }
      // ⌘P, or Ctrl+P outside the palette (where it moves the selection up): the Command Palette
      if (code === "KeyP" && !e.altKey && (e.metaKey || (e.ctrlKey && !palette))) {
        e.preventDefault();
        e.stopPropagation();
        setPopout(false);
        setPalette((was) => !was);
        return;
      }
      // ⌘← / ⌘→ or ⌥← / ⌥→: step through sessions on active card
      if ((code === "ArrowLeft" || code === "ArrowRight") && (e.metaKey || e.altKey) && !e.shiftKey && tab === "home" && card && show && show.sessions.length > 1) {
        const target = e.target as HTMLElement | null;
        if (target?.closest("input, textarea, [contenteditable='true']")) return;
        e.preventDefault();
        const cur = picked?.card === card.id ? picked.idx : Math.max(0, show.sessions.length - 1);
        const delta = code === "ArrowRight" ? 1 : -1;
        const nextIdx = (cur + delta + show.sessions.length) % show.sessions.length;
        setPicked({ card: card.id, idx: nextIdx });
      }
    };
    window.addEventListener("keydown", onKeyDown, true);
    return () => window.removeEventListener("keydown", onKeyDown, true);
  }, [tab, selection, card, show, picked, navigate, confirm, palette]);

  usePageKeys((key) => {
    if (TAB_KEYS[key]) { goTab(TAB_KEYS[key]); return true; }
    if (key === "0") { setScope(null); return true; }
    if (key === "?") { setHelp(true); return true; }
    if (key === "b" || key === "7") { navigate(BOARD); return true; }
    if (key === "c") { setPalette(false); setPopout(true); return true; }
    if (tab !== "home") return false;
    if (key === "j" || key === "k" || key === "ArrowDown" || key === "ArrowUp") {
      const at = card ? order.findIndex((c) => c.id === card.id) : -1;
      const next = order[Math.min(order.length - 1, Math.max(0, at + (key === "j" || key === "ArrowDown" ? 1 : -1)))];
      if (next) select(next, true);
      return !!next;
    }
    if (!card) return false;
    if (key === "i") {
      const input = document.querySelector<HTMLElement>("[data-home-reply], #composer");
      if (input) { input.focus(); return true; }
      return false;
    }
    if (key === "Enter") {
      const sessions = show?.id === card.id ? show.sessions : null;
      const chosen = sessions && picked?.card === card.id && picked.idx < sessions.length ? sessions[picked.idx] : null;
      void openInCode(card, sessions, chosen);
      return true;
    }
    const wait = firstWait(home.waiting.filter((w) => w.card === card.id));
    if (key === "a" && wait) { approve(card, wait); return true; }
    if (key === "v") { document.querySelector<HTMLElement>("[data-artifact]")?.click(); return true; }
    return false;
  });

  const top = home.needs[0] ?? null;
  const right = tab === "home" && (
    <>
      {top ? (
        <button type="button" onClick={() => select(top)}
          className="inline-flex items-center gap-[5px] rounded-xs border border-line-err bg-tint-need px-[7px] text-foreground outline-none hover:border-err focus-visible:ring-2 focus-visible:ring-ring">
          <span className="font-semibold text-err">{home.counts.needs} needs you</span><span className="text-dim">·</span>
          <StatusDot dot="needs" label={null} className="size-1.5" /><span className="max-w-[210px] truncate">{top.title}</span>
        </button>
      ) : <span className="rounded-xs border border-line-ok bg-tint-ok px-[7px] text-ok">✓ 0 needs you</span>}
      {card && <><span className="text-dim">{projectScope ? `@${projectScope}` : "all"} ·</span><span className="text-dim">{card.ref}</span><span>{STAGE_LABEL[card.stage]}</span></>}
    </>
  );

  return (
    <div className="flex min-h-0 flex-1 flex-col">
      <TabBar tab={tab} onKanban={onKanban} counts={board ? home.counts : null} totalCount={allHome.counts.all} projectScope={projectScope} projects={projects} onProjectScope={setScope} onTab={goTab} onBoard={() => navigate(BOARD)} onHelp={() => setHelp(true)} unread={unread} />
      {!onKanban && tab === "home" && <OpenCodeToast id="open-code-status" cardHref={(ref) => `/board/c/${encodeURIComponent(cardSlug(ref))}`}
        onCardPage={(ref) => navigate({ ...BOARD, board: { ...BOARD.board!, card: cardSlug(ref) } })} />}
      {!onKanban && tab === "home" && notice && (
        <p role="status" className="flex shrink-0 items-center gap-2 border-b bg-bg1 px-3 py-1 font-mono text-[11px] text-primary">
          <span className="min-w-0 flex-1 truncate">{notice}</span>
          <button type="button" onClick={() => setNotice(null)} className="text-dim hover:text-foreground" aria-label="Închide mesajul">×</button>
        </p>
      )}
      <main id="board-main" tabIndex={-1} className="flex min-h-0 min-w-0 flex-1 flex-col outline-none">
        {onKanban ? boardView : (
          <>
            {tab === "home" && (
              <HomePage home={home} projects={projects} totalCount={allHome.counts.all} projectScope={projectScope} onProjectScope={setScope}
                card={card} missingCard={missingCard} show={show} workspace={workspace} decisions={decisions} phone={phone} stale={stale} loaded={!!board}
                stage={stage} onStage={setStage} picked={picked} onPick={setPicked} universalTrigger={universalTrigger} closeTrigger={closeTrigger} openV2={openV2}
                onSelect={(c) => select(c)} onBack={() => goTab("home")} onApprove={approve} onOpenCode={(c, sessions, session) => void openInCode(c, sessions, session ?? null)} onRefresh={() => shown?.refresh()} onDecisions={() => goTab("decisions")} />
            )}
            {tab === "multiview" && <MultiviewPage selection={selection} navigate={navigate} workspace={workspace} />}
            {tab === "features" && <FeaturesTab projectScope={projectScope} projects={workspace.projects} />}
            {tab === "term" && <TerminalTab />}
            {tab === "code" && code}
            {tab === "rag" && <RagTab projectScope={projectScope} />}
            {tab === "bots" && (
              <BotsTab botId={selection.bot ?? null} botTab={selection.botTab ?? "chat"} phone={phone}
                onOpen={(bot, botTab) => navigate({ ...TAB_ROUTE.bots, bot, ...(botTab ? { botTab } : {}) })} />
            )}
            {tab === "notifications" && (
              <NotificationsTab onOpenLink={(link) => { if (link.startsWith("/")) navigate(parseSelection(link)); else window.open(link, "_blank", "noopener"); }} />
            )}
            {tab === "decisions" && <DecisionsTab workspace={workspace} board={board} cards={board?.cards ?? []} projectScope={projectScope} />}
          </>
        )}
      </main>
      <ModeLine tab={tab} hints={HINTS[tab]} right={onKanban ? null : right} />
      <KeysHelp open={help} onOpenChange={setHelp} />
      <ConfirmDialog target={confirm} onClose={() => setConfirm(null)} />
      <PopoutChat open={popout} onOpenChange={setPopout} projectScope={projectScope}
        onOpenHome={(id) => { if (tab !== "home") goTab("home"); setOpenV2((was) => ({ id, n: (was?.n ?? 0) + 1 })); }} />
      <CommandPalette
        open={palette}
        onOpenChange={setPalette}
        onOpenPopout={() => setPopout(true)}
        projects={projects}
        cards={allHome.cards}
        onNewUniversal={() => { if (tab !== "home") goTab("home"); setUniversalTrigger((n) => n + 1); }}
        onNewCardChat={card && show ? () => { if (tab !== "home") goTab("home"); setPicked({ card: card.id, idx: show.sessions.length }); } : null}
        onTab={goTab}
        onBoard={() => navigate(BOARD)}
        onProject={(p) => { setScope(p); if (onKanban) goTab("home"); }}
        onCard={(c) => select(c)}
      />
      {!onKanban && tab === "home" && <OpenCodeDialog fallback={() => document.getElementById("board-main")} />}
    </div>
  );
}
