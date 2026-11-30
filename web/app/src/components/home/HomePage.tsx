import { useCallback, useEffect, useRef, useState, type FormEvent } from "react";
import { ArrowLeftIcon, TerminalIcon } from "lucide-react";
import { api, describeError } from "@/lib/api";
import { compactAge } from "@/lib/activity-age";
import { cardAction, ulid } from "@/lib/board-actions";
import { type Artifact, type Card, type CardSession, type CardShow, type NeedsYou, STAGES, STAGE_LABEL, type Stage, type Workspace, firstWait, openTarget, projectName, sessionProject } from "@/lib/board";
import { type Decision, useHomeSessions } from "@/lib/board-reads";
import { useConversation } from "@/lib/conversation";
import { type HomeBoard, type HomeProject, STAGE_LETTER, STAGE_TEXT, refHost } from "@/lib/home";
import { sessionDot, statusLabel } from "@/lib/status";
import type { NewResponse, Worktree } from "@/lib/types";
import { cn } from "@/lib/utils";
import { MAX_MESSAGE } from "@/components/Composer";
import { ConversationView } from "@/components/ConversationView";
import { StatusDot } from "@/components/ui/status-dot";
import { Dialog, DialogContent, DialogTitle } from "@/components/ui/dialog";
import { ArtifactItem } from "@/components/board/CardArtifacts";
import { CardTreePane } from "@/components/v2/CardTreePane";
import { type CardDetail as V2CardDetail, type CardRow as V2CardRow, describeV2Error, getCard as getV2Card, listCards as listV2Cards, spawnAgent as spawnV2Agent } from "@/lib/v2-api";
import { useV2Events } from "@/lib/v2-sse";

const ART_ICON: Record<string, [string, string]> = {
  recap: ["◆", "text-special"], "e2e-run": ["▣", "text-ok"], diagram: ["◇", "text-info"], ticket: ["▤", "text-warn"],
  decision: ["◆", "text-special"], prototype: ["◫", "text-primary"],
};

const rowCls = (selected: boolean) => cn(
  "flex h-[21px] w-full min-w-0 cursor-pointer items-center gap-[5px] border-l-2 px-1.5 text-left outline-none focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-inset max-md:h-11",
  selected ? "border-l-primary bg-sel2" : "border-l-transparent hover:bg-bg1",
);

function SecHead({ children }: { children: React.ReactNode }) {
  return <h2 className="flex items-center gap-[5px] px-1.5 pt-1 pb-0.5 text-[9.5px] tracking-[0.06em] whitespace-nowrap text-dim uppercase select-none">{children}</h2>;
}

function CardRow({ card, selected, needs, onSelect }: { card: Card; selected: boolean; needs: boolean; onSelect: () => void }) {
  const host = refHost(card.ref);
  return (
    <li>
      <button type="button" onClick={onSelect} aria-current={selected ? "true" : undefined} className={rowCls(selected)}>
        {needs ? <StatusDot dot="needs" className="size-1.5" /> : <span className="w-5 shrink-0 text-[9.5px] text-dim tabular-nums">#{card.number}</span>}
        <span className="min-w-0 flex-1 truncate text-foreground">{card.title}</span>
        {host ? <span className="max-w-[74px] shrink-0 truncate text-[9px] text-remote">@{host}</span>
          : <span className={cn("max-w-[74px] shrink-0 truncate text-[10px]", selected ? "text-muted-foreground" : "text-dim")}>{projectName(card.project)}</span>}
      </button>
    </li>
  );
}

function HomeLeft({ home, projects, totalCount, projectScope, onProjectScope, selected, stage, onStage, onSelect, v2Cards, v2Selected, onSelectV2, onNewUniversal }: {
  home: HomeBoard;
  projects: HomeProject[];
  totalCount: number;
  projectScope: string | null;
  onProjectScope: (project: string | null) => void;
  selected: string | null;
  stage: Stage | null;
  onStage: (stage: Stage | null) => void;
  onSelect: (card: Card) => void;
  v2Cards: V2CardRow[];
  v2Selected: string | "new-universal" | null;
  onSelectV2: (id: string) => void;
  onNewUniversal: () => void;
}) {
  const [leftTab, setLeftTab] = useState<"board" | "projects">("board");
  const shown = stage ? [stage] : STAGES;
  const universalChats = v2Cards.filter((c) => !c.archived_at && c.project === null);
  const treeCards = v2Cards.filter((c) => !c.archived_at && c.project !== null && (!projectScope || c.project === projectScope));
  return (
    <div className="flex min-h-0 w-full flex-1 flex-col overflow-y-auto md:w-[245px] md:flex-none md:shrink-0 md:overflow-hidden md:border-r">
      <section aria-label="Chaturi universale" className="shrink-0 border-b bg-bg1">
        <SecHead>
          <span className="text-primary">◆</span>universal<span className="font-semibold text-muted-foreground tabular-nums">{universalChats.length}</span>
          <span className="flex-1" />
          <button type="button" onClick={onNewUniversal}
            className={cn("rounded-xs px-1 text-[9.5px] tracking-normal normal-case outline-none hover:bg-bg2 focus-visible:ring-1 focus-visible:ring-ring",
              v2Selected === "new-universal" ? "bg-sel2 font-semibold text-foreground" : "text-primary")}>
            + chat nou
          </button>
        </SecHead>
        {universalChats.length > 0 && (
          <ul className="max-h-28 overflow-y-auto">
            {universalChats.map((c) => (
              <li key={c.id}>
                <button type="button" onClick={() => onSelectV2(c.id)} aria-current={v2Selected === c.id ? "true" : undefined} className={rowCls(v2Selected === c.id)}>
                  <StatusDot dot={c.needs_count ? "needs" : c.running_count ? "running" : c.stage === "done" ? "done" : "off"} className="size-1.5" />
                  <span className="min-w-0 flex-1 truncate text-foreground">{c.title}</span>
                  <span className="shrink-0 text-[9.5px] text-dim tabular-nums">{c.node_count}</span>
                </button>
              </li>
            ))}
          </ul>
        )}
      </section>
      {treeCards.length > 0 && (
        <section aria-label="Carduri arbore (home.db)" className="shrink-0 border-b bg-bg1 md:max-h-32 md:overflow-y-auto">
          <SecHead><span className="text-info">◈</span>trees<span className="font-semibold text-muted-foreground tabular-nums">{treeCards.length}</span></SecHead>
          <ul>
            {treeCards.map((c) => (
              <li key={c.id}>
                <button type="button" onClick={() => onSelectV2(c.id)} aria-current={v2Selected === c.id ? "true" : undefined} className={rowCls(v2Selected === c.id)}>
                  <StatusDot dot={c.needs_count ? "needs" : c.running_count ? "running" : c.stage === "done" ? "done" : "off"} className="size-1.5" />
                  <span className="w-5 shrink-0 text-[9.5px] text-dim tabular-nums">#{c.number}</span>
                  <span className="min-w-0 flex-1 truncate text-foreground">{c.title}</span>
                  <span className="shrink-0 text-[9.5px] text-dim tabular-nums">{c.node_count}</span>
                </button>
              </li>
            ))}
          </ul>
        </section>
      )}
      {home.needs.length > 0 && (
        <section aria-label="Te așteaptă" className="shrink-0 border-b bg-bg1 md:max-h-[40%] md:overflow-y-auto">
          <SecHead><StatusDot dot="needs" label={null} className="size-1.5" />needs<span className="font-semibold text-muted-foreground tabular-nums">{home.needs.length}</span></SecHead>
          <ul>
            {home.needs.map((c) => (
              <li key={c.id}>
                <button type="button" onClick={() => onSelect(c)} aria-current={selected === c.id ? "true" : undefined} className={rowCls(selected === c.id)}>
                  <StatusDot dot="needs" className="size-1.5" />
                  <span className="min-w-0 flex-1 truncate text-foreground">{c.title}</span>
                  <span className="max-w-[74px] shrink-0 truncate text-[10px] text-dim">{projectName(c.project)}</span>
                </button>
              </li>
            ))}
          </ul>
        </section>
      )}
      <div role="tablist" aria-label="Mod listă" className="flex h-[22px] shrink-0 items-center gap-0.5 border-b bg-bg1 px-1 max-md:h-9">
        <button type="button" role="tab" aria-selected={leftTab === "board"} onClick={() => setLeftTab("board")}
          className={cn("inline-flex h-full items-center border-b-2 px-1.5 text-[10px] font-semibold outline-none focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-inset",
            leftTab === "board" ? "border-primary text-foreground" : "border-transparent text-dim hover:text-foreground")}>
          BOARD
        </button>
        <button type="button" role="tab" aria-selected={leftTab === "projects"} onClick={() => setLeftTab("projects")}
          className={cn("inline-flex h-full items-center border-b-2 px-1.5 text-[10px] font-semibold outline-none focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-inset",
            leftTab === "projects" ? "border-primary text-foreground" : "border-transparent text-dim hover:text-foreground")}>
          PROIECTE
        </button>
      </div>
      {leftTab === "board" ? (
        <>
          <div role="group" aria-label="Etape" className="grid shrink-0 grid-cols-5 border-b bg-bg1">
            {STAGES.map((s) => (
              <button key={s} type="button" aria-pressed={stage === s} aria-label={`${STAGE_LABEL[s]} ${home.byStage[s].length}`} onClick={() => onStage(stage === s ? null : s)}
                className={cn("flex h-[22px] items-center justify-center gap-[3px] border-b-2 text-[9.5px] outline-none focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-inset max-md:h-9",
                  stage === s ? "border-primary bg-sel2 font-bold text-foreground" : "border-transparent text-dim hover:bg-bg2 hover:text-foreground")}>
                <span className={STAGE_TEXT[s]}>{STAGE_LETTER[s]}</span><span className="tabular-nums">{home.byStage[s].length}</span>
              </button>
            ))}
          </div>
          <div className="md:min-h-0 md:flex-1 md:overflow-y-auto">
            {shown.map((s) => (
              <section key={s} aria-label={STAGE_LABEL[s]}>
                <SecHead><span className={STAGE_TEXT[s]}>■ {STAGE_LABEL[s]}</span><span className="font-semibold text-muted-foreground tabular-nums">{home.byStage[s].length}</span></SecHead>
                <ul>
                  {home.byStage[s].map((c) => (
                    <CardRow key={c.id} card={c} selected={selected === c.id} needs={home.waiting.some((w) => w.card === c.id)} onSelect={() => onSelect(c)} />
                  ))}
                </ul>
              </section>
            ))}
          </div>
        </>
      ) : (
        <section aria-label="Proiecte" className="md:min-h-0 md:flex-1 md:overflow-y-auto">
          <ul>
            <li>
              <button type="button" onClick={() => onProjectScope(null)} aria-current={projectScope === null ? "true" : undefined} className={rowCls(projectScope === null)}>
                <span className="min-w-0 flex-1 truncate text-foreground">All projects</span>
                <span className="shrink-0 text-[10px] text-dim tabular-nums">{totalCount}</span>
              </button>
            </li>
            {projects.map((p) => {
              const dot = p.needs > 0 ? "needs" : p.working > 0 ? "running" : "off";
              return (
                <li key={p.name}>
                  <button type="button" onClick={() => onProjectScope(p.name)} aria-current={projectScope === p.name ? "true" : undefined} className={rowCls(projectScope === p.name)}>
                    <StatusDot dot={dot} label={null} className="size-1.5" />
                    <span className="min-w-0 flex-1 truncate text-foreground">{p.name}</span>
                    <span className="shrink-0 text-[10px] text-dim tabular-nums">{p.cards}</span>
                  </button>
                </li>
              );
            })}
          </ul>
        </section>
      )}
    </div>
  );
}

function CardChat({ label, placeholder, disabled = false, autoFocus = false, showModel = false, send }: {
  label: string; placeholder: string; disabled?: boolean; autoFocus?: boolean; showModel?: boolean;
  send: (text: string, opts?: { kind?: string; model?: string; effort?: string }) => Promise<void>;
}) {
  const [text, setText] = useState("");
  const [modelPick, setModelPick] = useState("");
  const [effort, setEffort] = useState("");
  const [sending, setSending] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const mounted = useRef(true);
  const inFlight = useRef(false);
  useEffect(() => {
    mounted.current = true;
    return () => { mounted.current = false; };
  }, []);

  const canSend = !disabled && !sending && text.trim().length > 0 && text.length <= MAX_MESSAGE;

  const submit = async (e: FormEvent) => {
    e.preventDefault();
    if (!canSend || inFlight.current) return;
    inFlight.current = true;
    const payload = text;
    setText("");
    setSending(true);
    setError(null);
    try {
      const parsed = parseModelPick(modelPick);
      await send(payload, showModel ? { ...parsed, ...(effort ? { effort } : {}) } : undefined);
    } catch (failure) {
      if (!mounted.current) return;
      setText(payload);
      setError(describeError(failure));
    } finally {
      inFlight.current = false;
      if (mounted.current) setSending(false);
    }
  };

  return (
    <div className="shrink-0 border-t bg-bg1">
      {error && <p role="alert" className="border-b border-line-err bg-tint-need px-2 py-0.5 text-[10.5px] text-err">{error}</p>}
      <form onSubmit={submit} aria-label={label} className="flex h-7 items-center gap-1.5 px-2 max-md:h-11">
        <span aria-hidden className="text-primary">›</span>
        <input
          type="text"
          data-home-reply=""
          value={text}
          onChange={(e) => setText(e.target.value)}
          onKeyDown={(e) => { if (e.key === "Escape") e.currentTarget.blur(); }}
          disabled={sending || disabled}
          autoFocus={autoFocus}
          maxLength={MAX_MESSAGE}
          aria-label={label}
          placeholder={placeholder}
          className="min-w-0 flex-1 bg-transparent text-foreground outline-none placeholder:text-dim disabled:opacity-60"
        />
        {showModel && (
          <>
            <select value={modelPick} onChange={(e) => setModelPick(e.target.value)} aria-label="Model"
              className="h-5 max-w-36 rounded-xs border bg-bg0 px-1 font-mono text-[10px] text-muted-foreground outline-none max-md:h-8">
              <ModelPickOptions />
            </select>
            <select value={effort} onChange={(e) => setEffort(e.target.value)} aria-label="Efort"
              className="h-5 rounded-xs border bg-bg0 px-1 font-mono text-[10px] text-muted-foreground outline-none max-md:h-8">
              <option value="">efort</option>
              <option value="low">low</option>
              <option value="medium">med</option>
              <option value="high">high</option>
              <option value="xhigh">xhigh</option>
              <option value="max">max</option>
            </select>
          </>
        )}
        <button
          type="submit"
          disabled={!canSend}
          className="inline-flex h-5 shrink-0 items-center rounded-xs border border-primary/50 bg-sel2 px-2 text-[10px] font-semibold text-foreground outline-none hover:border-primary focus-visible:ring-2 focus-visible:ring-ring disabled:cursor-not-allowed disabled:opacity-40 max-md:h-8 max-md:px-3"
        >
          Trimite
        </button>
      </form>
    </div>
  );
}

function ArchivedSession({ onReopen, onNewChat }: { onReopen: () => Promise<void>; onNewChat: (() => void) | null }) {
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const reopen = async () => {
    setBusy(true);
    setError(null);
    try {
      await onReopen();
    } catch (failure) {
      setError(describeError(failure));
    } finally {
      setBusy(false);
    }
  };
  return (
    <div className="flex min-h-0 flex-1 flex-col items-center justify-center gap-2 border-t px-4 text-center">
      <p className="text-muted-foreground">Sesiunea e arhivată</p>
      {error && <p role="alert" className="text-[10.5px] text-err">{error}</p>}
      <div className="flex flex-wrap justify-center gap-[5px]">
        <button type="button" onClick={() => void reopen()} disabled={busy} className={cn(actCls, "disabled:opacity-40")}>Redeschide sesiunea</button>
        {onNewChat && <button type="button" onClick={onNewChat} className={actCls}>Chat nou</button>}
      </div>
    </div>
  );
}

/** Starts a session on `card` in `project`, in the card's checkout when this gateway lists it, else the primary one. */
async function startOnCard(card: Card, project: string, text: string, opts?: { kind?: string; model?: string; effort?: string }): Promise<void> {
  const { worktrees } = await api<{ worktrees: Worktree[] }>("worktrees", { project });
  const tree = worktrees.find((w) => w.path === card.checkout?.path) ?? worktrees.find((w) => w.is_main) ?? worktrees[0];
  if (!tree) throw new Error(`${project} nu are niciun checkout.`);
  await api<NewResponse>("new", {}, {
    project, worktree: tree.path, kind: opts?.kind ?? "claude", text, card: card.ref,
    ...(opts?.model ? { model: opts.model } : {}),
    ...(opts?.effort ? { effort: opts.effort } : {}),
  }, { timeoutMs: 40000 });
}

const actCls = "inline-flex h-5 items-center gap-1 rounded-xs border px-1.5 text-[10px] whitespace-nowrap text-foreground outline-none hover:border-primary hover:bg-bg1 focus-visible:ring-2 focus-visible:ring-ring max-md:h-9 max-md:px-2.5";

function ArtifactDialog({ artifact, onClose }: { artifact: Artifact | null; onClose: () => void }) {
  return (
    <Dialog open={artifact !== null} onOpenChange={(open) => { if (!open) onClose(); }}>
      <DialogContent className="max-h-[90dvh] gap-3 overflow-y-auto border-primary font-mono sm:max-w-[min(1140px,94vw)]" aria-describedby={undefined}>
        <DialogTitle className="flex items-center gap-2 text-[11px]">
          <span className="font-bold text-primary">⌘X</span>
          {artifact && <span className="rounded-xs bg-bg1 px-1 text-[10px] text-muted-foreground">{artifact.kind}</span>}
          <span className="truncate">{artifact?.title}</span>
        </DialogTitle>
        {artifact && <ArtifactItem artifact={artifact} now={Date.now()} />}
      </DialogContent>
    </Dialog>
  );
}

export function CardPane({ card, show, home, workspace, decisions, picked, onPick, onApprove, onOpenCode, onRefresh, onBack }: {
  card: Card;
  show: CardShow | null;
  home: HomeBoard;
  workspace: Workspace;
  decisions: Decision[];
  picked: { card: string; idx: number } | null;
  onPick: (next: { card: string; idx: number } | null) => void;
  onApprove: (card: Card, wait: NeedsYou) => void;
  onOpenCode: (card: Card, sessions: CardSession[] | null, session?: CardSession | null) => void;
  onRefresh: () => void;
  onBack?: () => void;
}) {
  const sessions = show?.sessions ?? [];
  const wait = firstWait(home.waiting.filter((w) => w.card === card.id));
  const target = wait ?? openTarget(sessions);
  const defaultIdx = Math.max(0, sessions.findIndex((s) => target && s.id === target.id && s.host === target.host));
  const idx = picked?.card === card.id ? picked.idx : defaultIdx;
  const session = sessions[idx] ?? null;
  const homeSessions = useHomeSessions(!card.project && session ? [session] : [], workspace);
  const project = session
    ? (card.project ? sessionProject(card.project, session.host, workspace) : homeSessions.get(`${session.host}/${session.id}`) ?? null)
    : null;
  const [pendingMsgs, setPendingMsgs] = useState<{ id: string; text: string; state: "sending" | "sent" }[]>([]);
  const live = show && session && project ? { project, id: session.id } : null;
  const { state, controller } = useConversation(live?.project ?? null, live?.id ?? null);
  const startProject = card.project
    ? sessionProject(card.project, card.checkout?.host ?? workspace.host, workspace) ?? sessionProject(card.project, workspace.host, workspace)
    : null;
  const [openArt, setOpenArt] = useState<Artifact | null>(null);
  const artifacts = (show?.artifacts ?? []).filter((a) => a.kind !== "decision");
  const now = Date.now();
  const cardDecisions = decisions.filter((d) => d.card === card.id);
  const dot = wait ? "needs" : card.stage === "done" ? "done" : sessions.some((s) => s.status === "running") ? "running" : card.stage === "review" ? "done" : "off";
  const branch = card.checkout?.branch ?? "main";
  const openCode = () => onOpenCode(card, show ? sessions : null, session);
  const newChat = () => {
    setPendingMsgs([]);
    onPick({ card: card.id, idx: sessions.length });
  };
  const sendWithOptimistic = async (text: string, run: () => Promise<void>) => {
    const id = ulid();
    setPendingMsgs((prev) => [...prev, { id, text, state: "sending" }]);
    try {
      await run();
      setPendingMsgs((prev) => prev.map((p) => p.id === id ? { ...p, state: "sent" } : p));
    } catch (err) {
      setPendingMsgs((prev) => prev.filter((p) => p.id !== id));
      throw err;
    }
  };
  return (
    <section aria-label={`Card ${card.ref}`} className="flex min-h-0 min-w-0 flex-1 flex-col">
      <div className="flex min-h-[27px] shrink-0 items-center gap-1.5 border-b px-2 py-1 max-md:flex-wrap">
        {onBack && (
          <button type="button" onClick={onBack} className="-ml-1 inline-flex size-9 items-center justify-center rounded-xs outline-none focus-visible:ring-2 focus-visible:ring-ring" aria-label="Înapoi">
            <ArrowLeftIcon aria-hidden className="size-4" />
          </button>
        )}
        <StatusDot dot={dot} className="size-1.5" />
        <span className="shrink-0 text-dim tabular-nums">{card.ref.split("@")[0]}{refHost(card.ref) && <span className="text-remote">@{refHost(card.ref)}</span>}</span>
        <h1 className="min-w-0 truncate font-semibold text-foreground max-md:basis-[calc(100%-6rem)]">{card.title}</h1>
        <span className={cn("shrink-0 rounded-xs bg-bg1 px-1 text-[10px] leading-[1.4]", STAGE_TEXT[card.stage])}>{STAGE_LABEL[card.stage]}</span>
        <button type="button" onClick={openCode} title={`Deschide ${projectName(card.project)} / ${branch} în CODE (Enter)`}
          className="inline-flex shrink-0 items-center gap-1 rounded-xs border border-line-info bg-tint-branch px-1.5 py-px text-[10.5px] whitespace-nowrap text-info outline-none hover:border-primary hover:bg-sel2 hover:text-foreground focus-visible:border-primary focus-visible:ring-2 focus-visible:ring-ring">
          <span className="font-semibold text-primary">{projectName(card.project)}</span><span className="text-dim">/</span><span>{branch}</span>
          {card.checkout && card.checkout.host !== workspace.host && <span className="text-remote">@{card.checkout.host}</span>}
          <kbd className="ml-0.5 font-mono text-[9px] text-dim">⏎</kbd>
        </button>
      </div>
      <div className="flex shrink-0 flex-wrap items-center gap-x-1 gap-y-0.5 border-b px-2 py-[3px] text-[10px] text-dim">
        {sessions.length > 0 && (
          <ol aria-label="Lanț de sesiuni" className="flex flex-wrap items-center gap-x-1 gap-y-0.5">
            {sessions.map((s, k) => (
              <li key={`${s.host}/${s.id}`} className="contents">
                {k > 0 && <span aria-hidden>→</span>}
                <button type="button" onClick={() => onPick({ card: card.id, idx: k })} aria-current={k === idx ? "step" : undefined}
                  className={cn("inline-flex h-[18px] items-center gap-1 rounded-xs px-[5px] whitespace-nowrap outline-none focus-visible:ring-2 focus-visible:ring-ring max-md:h-8",
                    k === idx ? "bg-sel2 text-foreground" : "hover:bg-bg1 hover:text-foreground")}>
                  <StatusDot dot={wait && wait.id === s.id ? "needs" : sessionDot(s.status)} className="size-1.5" />{s.name}
                  {s.writer && <span className="text-warn" aria-label="scrie în checkout">✎</span>}
                </button>
              </li>
            ))}
          </ol>
        )}
        {startProject && (
          <button type="button" onClick={newChat} aria-pressed={!session}
            className={cn("inline-flex h-[18px] items-center rounded-xs px-[5px] whitespace-nowrap outline-none focus-visible:ring-2 focus-visible:ring-ring max-md:h-8",
              !session ? "bg-sel2 text-foreground" : "text-primary hover:bg-bg1 hover:text-foreground")}>
            + chat nou
          </button>
        )}
        <button type="button" onClick={openCode} aria-keyshortcuts="Enter" title="Deschide în cod (Enter)"
          className="ml-auto inline-flex h-[20px] shrink-0 items-center gap-1 rounded-xs border border-primary/50 bg-primary/15 px-1.5 text-[10px] font-semibold whitespace-nowrap text-primary outline-none hover:border-primary hover:bg-primary/25 focus-visible:ring-2 focus-visible:ring-ring max-md:h-8 max-md:px-2">
          <TerminalIcon aria-hidden className="size-3" />
          <span>cod</span>
          <kbd className="font-mono text-[9px] text-primary/70">⏎</kbd>
        </button>
      </div>
      <div className={cn("min-h-0 overflow-y-auto", live ? "max-h-[40%] shrink-0" : "flex-1")}>
        {!live && (session || pendingMsgs.length > 0) && (
          <section aria-label="Chat" className="max-w-[820px] px-2.5 py-2">
            {session && (
              <div className="mb-1.5 flex items-center gap-1.5 text-[10px] text-dim">
                <span>{session.name}</span><span>{compactAge(session.status_changed_at, now)}</span>
                <span>· {statusLabel(wait && wait.id === session.id ? "needs_feedback" : session.status)}</span>
              </div>
            )}
            {session && !project && <p className="mb-1.5 text-dim">Mesajele sesiunii se văd în CODE, pe laptopul ei.</p>}
            <ol className="flex flex-col gap-1.5">
              {pendingMsgs.map((p) => (
                <li key={p.id} data-role="user" data-pending=""
                  className="max-w-[85%] self-end rounded-sm border border-primary/40 bg-sel2 px-2.5 py-1.5">
                  <div className="mb-0.5 text-right text-[10px] text-primary/80">
                    tu · {p.state === "sending" ? "se trimite…" : "acum"}
                  </div>
                  <p className="leading-[1.45] break-words whitespace-pre-wrap text-foreground">{p.text}</p>
                </li>
              ))}
              {pendingMsgs.length > 0 && (
                <li role="status" aria-live="polite" data-role="assistant-loader"
                  className="max-w-[85%] self-start rounded-sm border border-edge bg-bg1 px-2.5 py-1.5 text-muted-foreground">
                  <div className="flex items-center gap-1.5 text-[10.5px]">
                    <span aria-hidden className="inline-flex items-center gap-1">
                      <span className="size-1.5 animate-pulse rounded-full bg-warn motion-reduce:animate-none" />
                      <span className="size-1.5 animate-pulse rounded-full bg-warn [animation-delay:200ms] motion-reduce:animate-none" />
                      <span className="size-1.5 animate-pulse rounded-full bg-warn [animation-delay:400ms] motion-reduce:animate-none" />
                    </span>
                    <span>{session ? `${session.name} lucrează…` : "Se pornește agentul…"}</span>
                  </div>
                </li>
              )}
            </ol>
          </section>
        )}
        {!show && <p aria-busy="true" className="px-2.5 py-1.5 text-dim">Se încarcă…</p>}
        {(wait || artifacts.length > 0) && (
          <div className="flex flex-wrap items-center gap-[5px] px-2.5 pt-1 pb-1.5">
            {wait && (
              <button type="button" onClick={() => onApprove(card, wait)} aria-keyshortcuts="a"
                className={cn(actCls, "border-line-danger text-err hover:border-err hover:bg-btn-danger")}>
                ✓ aprobă {wait.name} <kbd className="font-mono text-[9.5px] text-dim">a</kbd>
              </button>
            )}
            {artifacts.length > 0 && (
              <button type="button" onClick={() => setOpenArt(artifacts[0])} aria-keyshortcuts="v" className={actCls}>⌘X artefacte ({artifacts.length}) <kbd className="font-mono text-[9.5px] text-dim">v</kbd></button>
            )}
          </div>
        )}
        {artifacts.length > 0 && (
          <section aria-label="Artefacte" className="border-t border-hair px-2.5 pt-1 pb-1.5">
            <h2 className="flex items-center gap-[5px] pt-0.5 pb-[3px] text-[9.5px] tracking-[0.06em] text-dim uppercase">
              <span className="text-primary">⌘X</span>artefacte<span className="font-semibold text-muted-foreground">{artifacts.length}</span>
              <span className="flex-1" /><span className="tracking-normal normal-case">v sau click deschide</span>
            </h2>
            <ul>
              {artifacts.map((a) => {
                const [icon, tone] = ART_ICON[a.kind] ?? ["◆", "text-primary"];
                return (
                  <li key={a.id}>
                    <button type="button" onClick={() => setOpenArt(a)} data-artifact={a.id}
                      className="flex h-[21px] w-full min-w-0 items-center gap-1.5 rounded-r-xs border-l-2 border-l-transparent px-1.5 text-left outline-none hover:border-l-primary hover:bg-bg1 focus-visible:ring-2 focus-visible:ring-ring max-md:h-10">
                      <span aria-hidden className={cn("w-3 flex-none text-center", tone)}>{icon}</span>
                      <span className="min-w-0 flex-1 truncate text-foreground">{a.title}</span>
                      <span className="flex-none rounded-xs bg-bg1 px-1 text-[9.5px] text-dim">{a.kind}</span>
                      <span className="flex-none text-[10px] whitespace-nowrap text-dim">{[a.session?.name, compactAge(a.created_at, now)].filter(Boolean).join(" · ")}</span>
                    </button>
                  </li>
                );
              })}
            </ul>
          </section>
        )}
        {(cardDecisions.length > 0 || (show?.log.length ?? 0) > 0) && (
          <section aria-label="Jurnal" className="border-t border-hair px-2.5 pt-1 pb-1.5">
            {cardDecisions.map((d) => (
              <p key={d.id} className="my-0.5 border-l-2 border-l-special px-2 py-[3px] text-[11px]">
                <span className="text-special">◆</span> {d.title} <span className="text-dim">{compactAge(d.created_at, now)}</span>
              </p>
            ))}
            {show?.log.map((n) => (
              <p key={n.id} className="my-0.5 border-l-2 border-l-edge px-2 py-[3px] text-[11px]">
                <span className="text-muted-foreground">{n.author.name}:</span> {n.text} <span className="text-dim">{compactAge(n.created_at, now)}</span>
              </p>
            ))}
          </section>
        )}
      </div>
      {!show ? (
        <CardChat key="loading" label="Mesaj" placeholder="Se încarcă…" disabled send={async () => {}} />
      ) : live && session && state?.phase === "archived" ? (
        <ArchivedSession onNewChat={startProject ? newChat : null} onReopen={async () => {
          await cardAction(card.ref, "reopen", { session: session.id, host: session.host, project: live.project });
          await controller?.load();
        }} />
      ) : live ? (
        <div className="flex min-h-0 flex-1 flex-col border-t font-sans text-base leading-normal">
          {state && controller && <ConversationView key={`${controller.project}/${controller.sessionId}`} project={controller.project} row={null} state={state} controller={controller} chrome={null} />}
        </div>
      ) : !session && startProject ? (
        <CardChat key={`start/${startProject}`} showModel autoFocus={picked?.card === card.id} label={`Pornește o sesiune pe ${card.ref}`} placeholder={`Scrie primul mesaj, pornește o sesiune în ${startProject}… (i)`}
          send={(text, opts) => sendWithOptimistic(text, async () => {
            await startOnCard(card, startProject, text, opts);
            onRefresh();
          })} />
      ) : (
        <CardChat key="note" label={`Mesaj pe ${card.ref}`} placeholder="Adaugă un mesaj pe card… (i)"
          send={async (text) => {
            await cardAction(card.ref, "note", { text, id: ulid() });
            onRefresh();
          }} />
      )}
      <ArtifactDialog artifact={openArt} onClose={() => setOpenArt(null)} />
    </section>
  );
}

function DecisionsRail({ card, cards, decisions, workspace, onDecisions, onSelect }: {
  card: Card | null; cards: Card[]; decisions: Decision[]; workspace: Workspace; onDecisions: () => void; onSelect: (card: Card) => void;
}) {
  const shown = [...decisions].sort((a, b) => b.created_at - a.created_at).slice(0, 12);
  return (
    <aside aria-label="Context și decizii" className="hidden w-[215px] shrink-0 flex-col border-l lg:flex">
      {card && (
        <div className="border-b bg-bg1 px-1.5 py-[5px] text-[10px]">
          <div className="flex min-w-0 items-center gap-1">
            <span className="font-semibold text-primary">{projectName(card.project)}</span><span className="text-dim">/</span>
            <span className="truncate text-info">{card.checkout?.branch ?? "main"}</span>
          </div>
          {card.checkout && (
            <div className="mt-[3px] flex min-w-0 items-center gap-1">
              <StatusDot dot={card.checkout.host === workspace.host ? "done" : "off"} label={null} className="size-1.5" />
              <span className="shrink-0 text-remote">@{card.checkout.host}</span>
              <span className="truncate text-dim" title={card.checkout.path}>{card.checkout.path}</span>
            </div>
          )}
        </div>
      )}
      <a href="/decisions" onClick={(e) => { e.preventDefault(); onDecisions(); }}
        className="flex items-center gap-[5px] px-1.5 pt-1 pb-0.5 text-[9.5px] tracking-[0.06em] text-dim uppercase outline-none hover:text-foreground focus-visible:ring-2 focus-visible:ring-ring">
        <span className="text-special">◆</span>decisions<span className="font-semibold text-muted-foreground tabular-nums">{decisions.length}</span><span className="flex-1" /><span>4</span>
      </a>
      <ul className="min-h-0 flex-1 overflow-y-auto">
        {shown.map((d) => {
          const dc = cards.find((c) => c.id === d.card);
          return (
            <li key={d.id}>
              <button type="button" onClick={() => dc && onSelect(dc)} disabled={!dc}
                className="block w-full border-b border-l-2 border-hair border-l-transparent px-1.5 py-[3px] text-left outline-none enabled:hover:bg-bg1 focus-visible:ring-2 focus-visible:ring-ring">
                <span className="block truncate text-[10.5px] text-foreground">{d.title}</span>
                <span className="block truncate text-[9.5px] text-dim">{projectName(d.project)}{dc ? ` · ${dc.ref}` : ""}</span>
              </button>
            </li>
          );
        })}
      </ul>
    </aside>
  );
}

function parseModelPick(pick: string): { kind?: string; model?: string } {
  if (!pick) return {};
  const [kind, model] = pick.split(":");
  return { ...(kind ? { kind } : {}), ...(model && model !== "default" ? { model } : {}) };
}

function ModelPickOptions() {
  return (
    <>
      <option value="">Claude (implicit)</option>
      <optgroup label="Claude">
        <option value="claude:claude-opus-5-5">Claude Opus 5.5</option>
        <option value="claude:claude-sonnet-5-5">Claude Sonnet 5.5</option>
        <option value="claude:claude-haiku-5-5">Claude Haiku 5.5</option>
        <option value="claude:claude-fable-5-2">Claude Fable 5.2</option>
      </optgroup>
      <optgroup label="Codex">
        <option value="codex:default">Codex (implicit)</option>
        <option value="codex:gpt-6.2-astra">Codex GPT-6.2 Astra</option>
        <option value="codex:gpt-6-luna">Codex GPT-6 Luna</option>
      </optgroup>
      <optgroup label="Antigravity / Gemini">
        <option value="antigravity:default">Antigravity (implicit)</option>
        <option value="antigravity:gemini-4-neon">Gemini 4 Neon</option>
      </optgroup>
      <optgroup label="Altele">
        <option value="pi:default">Pi (implicit)</option>
      </optgroup>
    </>
  );
}

function UniversalComposer({ onStarted, onBack }: { onStarted: (cardId: string, nodeId: string) => void; onBack?: () => void }) {
  const [text, setText] = useState("");
  const [modelPick, setModelPick] = useState("");
  const [effort, setEffort] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const submit = async () => {
    const prompt = text.trim();
    if (!prompt || busy) return;
    setBusy(true); setError(null);
    try {
      const { kind, model } = parseModelPick(modelPick);
      const res = await spawnV2Agent({ role: "home", project: null, prompt, ...(kind ? { kind } : {}), ...(model ? { model } : {}), ...(effort ? { effort } : {}) });
      setText("");
      onStarted(res.card.id, res.node.id);
    } catch (e) { setError(describeV2Error(e)); } finally { setBusy(false); }
  };
  return (
    <section aria-label="Chat universal" className="flex min-h-0 min-w-0 flex-1 flex-col">
      <div className="flex min-h-[27px] shrink-0 items-center gap-1.5 border-b px-2 py-1">
        {onBack && (
          <button type="button" onClick={onBack} className="-ml-1 inline-flex size-9 items-center justify-center rounded-xs outline-none focus-visible:ring-2 focus-visible:ring-ring" aria-label="Înapoi">
            <ArrowLeftIcon aria-hidden className="size-4" />
          </button>
        )}
        <span className="text-primary">◆</span>
        <h1 className="font-semibold text-foreground">Chat universal (Home Agent)</h1>
        <span className="text-dim">· toate proiectele, fără proiect/worktree de ales</span>
      </div>
      <div className="flex flex-1 flex-col items-center justify-center p-4">
        <div className="w-full max-w-2xl">
          <p className="mb-3 text-muted-foreground">
            Scrie direct ce vrei să verifici, planifici sau delegi — agentul universal citește contextul global (<code>home.db</code> + <code>nh</code>) și poate porni orchestratori pe orice proiect.
          </p>
          <form onSubmit={(e) => { e.preventDefault(); void submit(); }} className="flex flex-col border bg-bg1">
            <textarea
              value={text}
              onChange={(e) => setText(e.target.value)}
              onKeyDown={(e) => { if (e.key === "Enter" && !e.shiftKey) { e.preventDefault(); void submit(); } }}
              placeholder="Scrie un mesaj... (Enter trimite, Shift+Enter rând nou)"
              rows={4}
              autoFocus
              className="w-full resize-none bg-transparent p-2.5 text-foreground outline-none placeholder:text-dim"
            />
            <div className="flex items-center justify-end gap-1.5 border-t bg-bg0 px-2 py-1.5">
              <select value={modelPick} onChange={(e) => setModelPick(e.target.value)} aria-label="Model"
                className="rounded-xs border bg-bg1 px-1.5 py-0.5 text-[10.5px] text-muted-foreground outline-none">
                <ModelPickOptions />
              </select>
              <select value={effort} onChange={(e) => setEffort(e.target.value)} aria-label="Efort"
                className="rounded-xs border bg-bg1 px-1.5 py-0.5 text-[10.5px] text-muted-foreground outline-none">
                <option value="">efort implicit</option>
                <option value="low">low</option>
                <option value="medium">medium</option>
                <option value="high">high</option>
                <option value="xhigh">xhigh</option>
                <option value="max">max</option>
              </select>
              <button type="submit" disabled={busy || !text.trim()}
                className="inline-flex h-6 items-center rounded-xs border border-primary/50 bg-sel2 px-2.5 text-[10.5px] font-semibold text-foreground hover:border-primary disabled:opacity-40">
                {busy ? "Se pornește…" : "Trimite ↑"}
              </button>
            </div>
          </form>
          {error && <p role="alert" className="mt-2 text-err">{error}</p>}
        </div>
      </div>
    </section>
  );
}

export function HomePage({ home, projects, totalCount, projectScope, onProjectScope, card, missingCard, show, workspace, decisions, phone, stale, loaded, stage, onStage, picked, onPick, onSelect, onBack, onApprove, onOpenCode, onRefresh, onDecisions }: {
  home: HomeBoard;
  projects: HomeProject[];
  totalCount: number;
  projectScope: string | null;
  onProjectScope: (project: string | null) => void;
  card: Card | null;
  missingCard: boolean;
  show: CardShow | null;
  workspace: Workspace;
  decisions: Decision[];
  phone: boolean;
  stale: boolean;
  loaded: boolean;
  stage: Stage | null;
  onStage: (stage: Stage | null) => void;
  picked: { card: string; idx: number } | null;
  onPick: (next: { card: string; idx: number } | null) => void;
  onSelect: (card: Card) => void;
  onBack: () => void;
  onApprove: (card: Card, wait: NeedsYou) => void;
  onOpenCode: (card: Card, sessions: CardSession[] | null, session?: CardSession | null) => void;
  onRefresh: () => void;
  onDecisions: () => void;
}) {
  const [v2Cards, setV2Cards] = useState<V2CardRow[]>([]);
  const [v2Selected, setV2Selected] = useState<string | "new-universal" | null>(null);
  const [v2Detail, setV2Detail] = useState<V2CardDetail | null>(null);
  const [v2NodeId, setV2NodeId] = useState<string | null>(null);
  const refreshV2 = useCallback(() => {
    listV2Cards().then((r) => setV2Cards(r.items)).catch(() => undefined);
  }, []);
  useEffect(() => { refreshV2(); }, [refreshV2]);
  useEffect(() => {
    if (!v2Selected || v2Selected === "new-universal") { setV2Detail(null); return; }
    getV2Card(v2Selected).then((d) => {
      setV2Detail(d);
      setV2NodeId((cur) => cur && d.nodes.some((n) => n.id === cur) ? cur : d.nodes[0]?.id ?? null);
    }).catch(() => undefined);
  }, [v2Selected]);
  useV2Events(useCallback(() => {
    refreshV2();
    if (v2Selected && v2Selected !== "new-universal") getV2Card(v2Selected).then(setV2Detail).catch(() => undefined);
  }, [refreshV2, v2Selected]));

  if (!loaded && v2Cards.length === 0) return (
    <p role={stale ? "alert" : undefined} aria-busy={!stale} className="p-4 font-mono text-dim">{stale ? "Board-ul nu poate fi citit acum." : "Se încarcă…"}</p>
  );
  const v2Pane = v2Selected === "new-universal" ? (
    <UniversalComposer onBack={phone ? () => setV2Selected(null) : undefined} onStarted={(cId, nId) => { refreshV2(); setV2Selected(cId); setV2NodeId(nId); }} />
  ) : v2Selected && v2Detail ? (
    <div className="flex min-h-0 min-w-0 flex-1 flex-col font-sans text-base leading-normal">
      <CardTreePane detail={v2Detail} selected={v2NodeId} onSelect={setV2NodeId}
        onCard={(c) => { setV2Detail((d) => d && { ...d, card: { ...d.card, ...c } }); refreshV2(); }}
        onNode={(n) => setV2Detail((d) => d && { ...d, nodes: d.nodes.some((x) => x.id === n.id) ? d.nodes.map((x) => x.id === n.id ? n : x) : [...d.nodes, n] })}
        onAction={(a) => setV2Detail((d) => d && { ...d, actions: [...d.actions, a] })} />
    </div>
  ) : null;
  const pane = v2Pane ?? (card ? (
    <CardPane key={card.id} card={card} show={show?.id === card.id ? show : null} home={home} workspace={workspace} decisions={decisions}
      picked={picked} onPick={onPick} onApprove={onApprove} onOpenCode={onOpenCode} onRefresh={onRefresh} onBack={phone ? onBack : undefined} />
  ) : null);
  const missing = !v2Pane && missingCard ? (
    <section aria-label="Card negăsit" className="flex min-h-0 flex-1 flex-col p-4">
      {phone && (
        <button type="button" onClick={onBack} className="-ml-1 mb-2 inline-flex size-9 items-center justify-center self-start rounded-xs outline-none focus-visible:ring-2 focus-visible:ring-ring" aria-label="Înapoi">
          <ArrowLeftIcon aria-hidden className="size-4" />
        </button>
      )}
      <p role="alert" className="text-dim">Card negăsit.</p>
    </section>
  ) : null;
  const left = (
    <HomeLeft
      home={home}
      projects={projects}
      totalCount={totalCount}
      projectScope={projectScope}
      onProjectScope={onProjectScope}
      selected={phone || v2Selected ? null : card?.id ?? null}
      stage={stage}
      onStage={onStage}
      onSelect={(c) => { setV2Selected(null); onSelect(c); }}
      v2Cards={v2Cards}
      v2Selected={v2Selected}
      onSelectV2={(id) => { setV2Selected(id); setV2NodeId(null); }}
      onNewUniversal={() => setV2Selected("new-universal")}
    />
  );
  if (phone) return <div className="flex min-h-0 flex-1 flex-col font-mono text-[12.5px] leading-[1.35]">{pane ?? missing ?? left}</div>;
  return (
    <div className="flex min-h-0 flex-1 font-mono text-[11.5px] leading-[1.35]">
      {left}
      {pane ?? missing ?? <p className="flex-1 p-4 text-dim">Niciun card încă. Agenții le adaugă cu <code>nebula todo add</code>.</p>}
      <DecisionsRail card={card} cards={home.cards} decisions={decisions} workspace={workspace} onDecisions={onDecisions} onSelect={onSelect} />
    </div>
  );
}

