import { Fragment, useCallback, useEffect, useRef, useState, type FormEvent, type ReactNode } from "react";
import { ArrowLeftIcon, TerminalIcon, XIcon } from "lucide-react";
import { api, describeError } from "@/lib/api";
import { compactAge } from "@/lib/activity-age";
import { cardAction, ulid } from "@/lib/board-actions";
import { type Artifact, type Card, type CardSession, type CardShow, type NeedsYou, STAGES, STAGE_LABEL, type Stage, type Workspace, firstWait, openTarget, projectName, sessionProject } from "@/lib/board";
import { type Decision, useHomeSessions } from "@/lib/board-reads";
import { useConversation } from "@/lib/conversation";
import { HOME_COLUMNS, HOME_COLUMN_SPEC, type HomeColumn, useHomeLayout } from "@/lib/home-layout";
import { FeaturesColumn } from "./FeaturesColumn";
import { type HomeBoard, type HomeProject, STAGE_LETTER, STAGE_TEXT, refHost } from "@/lib/home";
import { sessionDot, statusLabel } from "@/lib/status";
import type { NewResponse, Worktree } from "@/lib/types";
import { cn } from "@/lib/utils";
import { MAX_MESSAGE } from "@/components/Composer";
import { SlashMenu, useSlashAutocomplete } from "@/components/SlashMenu";
import { ConversationView } from "@/components/ConversationView";
import { StatusDot } from "@/components/ui/status-dot";
import { Dialog, DialogContent, DialogTitle } from "@/components/ui/dialog";
import { Button } from "@/components/ui/button";
import { Select, SelectContent, SelectGroup, SelectItem, SelectLabel, SelectSeparator, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Textarea } from "@/components/ui/textarea";
import { ArtifactItem } from "@/components/board/CardArtifacts";
import { CardTreePane } from "@/components/v2/CardTreePane";
import { CLOSE_ACTIVE_EVENT, ConfirmDialog, type ConfirmTarget, EntityActions } from "@/components/v2/EntityActions";
import { type CardDetail as V2CardDetail, type CardRow as V2CardRow, archiveCard as archiveV2Card, deleteCard as deleteV2Card, describeV2Error, getCard as getV2Card, listCards as listV2Cards, spawnAgent as spawnV2Agent } from "@/lib/v2-api";
import { type V2Event, useV2Events } from "@/lib/v2-sse";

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

function useWorktrees(projects: string[], on: boolean) {
  const [trees, setTrees] = useState<Worktree[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const key = projects.join(" ");
  useEffect(() => {
    if (!on) return;
    const abort = new AbortController();
    Promise.allSettled(key.split(" ").filter(Boolean).map((project) =>
      api<{ worktrees: Worktree[] }>("worktrees", { project }, undefined, { signal: abort.signal }).then((d) => d.worktrees)))
      .then((results) => {
        if (abort.signal.aborted) return;
        const lists = results.flatMap((r) => r.status === "fulfilled" ? [r.value] : []);
        const failed = results.find((r) => r.status === "rejected");
        setTrees(lists.flat());
        setError(failed && !lists.length ? describeError(failed.reason) : null);
      });
    return () => abort.abort();
  }, [key, on]);
  return { trees, error };
}

function WorktreeList({ projects, onOpen }: { projects: string[]; onOpen: (tree: Worktree) => void }) {
  const { trees, error } = useWorktrees(projects, true);
  if (error) return <p role="alert" className="px-1.5 py-1 text-[10.5px] text-err">{error}</p>;
  if (!trees) return <p aria-busy className="px-1.5 py-1 text-dim">Se încarcă…</p>;
  return (
    <section aria-label="Worktree-uri" className="md:min-h-0 md:flex-1 md:overflow-y-auto">
      {projects.map((project) => {
        const own = trees.filter((t) => t.project === project).sort((a, b) => Number(b.is_main) - Number(a.is_main) || a.branch.localeCompare(b.branch));
        if (!own.length) return null;
        return (
          <Fragment key={project}>
            {projects.length > 1 && <SecHead>{project}<span className="font-semibold text-muted-foreground tabular-nums">{own.length}</span></SecHead>}
            <ul>
              {own.map((t) => {
                const alive = t.sessions.filter((s) => s.alive).length;
                return (
                  <li key={t.path}>
                    <button type="button" onClick={() => onOpen(t)} title={t.path} className={rowCls(false)}>
                      <StatusDot dot={alive ? "running" : "off"} label={null} className="size-1.5" />
                      <span className="min-w-0 flex-1 truncate text-info">{t.branch}</span>
                      {t.is_main && <span className="shrink-0 text-[9.5px] text-dim">principal</span>}
                      <span className="shrink-0 text-[10px] text-dim tabular-nums" aria-label={`${t.sessions.length} sesiuni`}>{t.sessions.length}</span>
                    </button>
                  </li>
                );
              })}
            </ul>
          </Fragment>
        );
      })}
    </section>
  );
}

function HomeLeft({ home, projects, totalCount, projectScope, onProjectScope, selected, stage, onStage, onSelect, v2Cards, v2Selected, onSelectV2, onNewUniversal, onRemoveV2, enabled, onOpenWorktree }: {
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
  onRemoveV2: (id: string) => void;
  enabled: string[];
  onOpenWorktree: (tree: Worktree) => void;
}) {
  const v2Actions = (c: V2CardRow, what: string) => (
    <EntityActions what={what} className="opacity-0 group-hover:opacity-100 group-focus-within:opacity-100 max-md:opacity-100"
      onArchive={async () => { await archiveV2Card(c.id); onRemoveV2(c.id); }}
      onDelete={async () => { await deleteV2Card(c.id); onRemoveV2(c.id); }} />
  );
  const [leftTab, setLeftTab] = useState<"board" | "projects" | "wt">("board");
  const shown = stage ? [stage] : STAGES;
  const universalChats = v2Cards.filter((c) => !c.archived_at && c.project === null);
  return (
    <div className="flex min-h-0 w-full flex-1 flex-col overflow-y-auto md:min-h-0 md:overflow-hidden">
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
              <li key={c.id} className="group flex items-center pr-1">
                <button type="button" onClick={() => onSelectV2(c.id)} aria-current={v2Selected === c.id ? "true" : undefined} className={rowCls(v2Selected === c.id)}>
                  <StatusDot dot={c.needs_count ? "needs" : c.running_count ? "running" : c.stage === "done" ? "done" : "off"} className="size-1.5" />
                  <span className="min-w-0 flex-1 truncate text-foreground">{c.title}</span>
                  <span className="shrink-0 text-[9.5px] text-dim tabular-nums">{c.node_count}</span>
                </button>
                {v2Actions(c, `chatul universal «${c.title}»`)}
              </li>
            ))}
          </ul>
        )}
      </section>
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
        <button type="button" role="tab" aria-selected={leftTab === "wt"} onClick={() => setLeftTab("wt")}
          className={cn("inline-flex h-full items-center border-b-2 px-1.5 text-[10px] font-semibold outline-none focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-inset",
            leftTab === "wt" ? "border-primary text-foreground" : "border-transparent text-dim hover:text-foreground")}>
          WT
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
      ) : leftTab === "wt" ? (
        <WorktreeList projects={projectScope ? enabled.filter((p) => p === projectScope) : enabled} onOpen={onOpenWorktree} />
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
      await send(payload, showModel ? { ...parsed, ...(effort && effort !== "default" ? { effort } : {}) } : undefined);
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
            <ModelSelectShadcn value={modelPick} onChange={setModelPick} size="xs" />
            <EffortSelectShadcn value={effort} onChange={setEffort} size="xs" />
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
  const openCode = () => onOpenCode(card, show ? sessions : null, session);
  const archiveSession = async (s: CardSession, k: number) => {
    const proj = card.project ? sessionProject(card.project, s.host, workspace) : homeSessions.get(`${s.host}/${s.id}`) ?? null;
    await api("sessions/archive", {}, { id: s.id, ...(proj ? { project: proj } : {}) });
    onRefresh();
    if (k <= idx) onPick({ card: card.id, idx: Math.max(0, idx - 1) });
  };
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
      <div className="flex shrink-0 flex-wrap items-center gap-x-1 gap-y-0.5 border-b px-2 py-[3px] text-[10px] text-dim">
        {onBack && (
          <button type="button" onClick={onBack} className="-ml-1 inline-flex size-8 items-center justify-center rounded-xs text-foreground outline-none focus-visible:ring-2 focus-visible:ring-ring" aria-label="Înapoi">
            <ArrowLeftIcon aria-hidden className="size-4" />
          </button>
        )}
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
                <EntityActions what={`sesiunea «${s.name}»`} onArchive={() => archiveSession(s, k)} />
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
          {state && controller && (
            <ConversationView key={`${controller.project}/${controller.sessionId}`} project={controller.project} row={null} state={state} controller={controller} chrome={null}
              onSwitchProvider={startProject ? async (kind, model, effort) => {
                await startOnCard(card, startProject, "Continuă pe acest card.", { kind, model, effort });
                onRefresh();
                onPick({ card: card.id, idx: sessions.length });
              } : undefined} />
          )}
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
    <aside aria-label="Context și decizii" className="flex min-h-0 min-w-0 flex-1 flex-col">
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
  if (!pick || pick === "default") return {};
  const [kind, model] = pick.split(":");
  return { ...(kind ? { kind } : {}), ...(model && model !== "default" ? { model } : {}) };
}

function ModelSelectShadcn({ value, onChange, size = "sm" }: { value: string; onChange: (v: string) => void; size?: "xs" | "sm" }) {
  return (
    <Select value={value || "default"} onValueChange={onChange}>
      <SelectTrigger size={size} aria-label="Model" className={size === "xs" ? "max-w-36" : "max-w-48"}>
        <SelectValue />
      </SelectTrigger>
      <SelectContent align="end">
        <SelectGroup>
          <SelectLabel>Claude</SelectLabel>
          <SelectItem value="default">Claude (implicit)</SelectItem>
          <SelectItem value="claude:claude-opus-5-5">Claude Opus 5.5</SelectItem>
          <SelectItem value="claude:claude-sonnet-5-5">Claude Sonnet 5.5</SelectItem>
          <SelectItem value="claude:claude-haiku-5-5">Claude Haiku 5.5</SelectItem>
          <SelectItem value="claude:claude-fable-5-2">Claude Fable 5.2</SelectItem>
        </SelectGroup>
        <SelectSeparator />
        <SelectGroup>
          <SelectLabel>Codex</SelectLabel>
          <SelectItem value="codex:default">Codex (implicit)</SelectItem>
          <SelectItem value="codex:gpt-6.2-astra">Codex GPT-6.2 Astra</SelectItem>
          <SelectItem value="codex:gpt-6-luna">Codex GPT-6 Luna</SelectItem>
        </SelectGroup>
        <SelectSeparator />
        <SelectGroup>
          <SelectLabel>Antigravity / Gemini</SelectLabel>
          <SelectItem value="antigravity:gemini-4-neon-medium">Gemini 4 Neon (Medium)</SelectItem>
          <SelectItem value="antigravity:gemini-4-neon-high">Gemini 4 Neon (High)</SelectItem>
          <SelectItem value="antigravity:default">Antigravity (implicit)</SelectItem>
        </SelectGroup>
        <SelectSeparator />
        <SelectGroup>
          <SelectLabel>Altele</SelectLabel>
          <SelectItem value="pi:default">Pi (implicit)</SelectItem>
        </SelectGroup>
      </SelectContent>
    </Select>
  );
}

function EffortSelectShadcn({ value, onChange, size = "sm" }: { value: string; onChange: (v: string) => void; size?: "xs" | "sm" }) {
  return (
    <Select value={value || "default"} onValueChange={onChange}>
      <SelectTrigger size={size} aria-label="Efort">
        <SelectValue />
      </SelectTrigger>
      <SelectContent align="end">
        <SelectItem value="default">efort implicit</SelectItem>
        <SelectItem value="low">efort low</SelectItem>
        <SelectItem value="medium">efort medium</SelectItem>
        <SelectItem value="high">efort high</SelectItem>
        <SelectItem value="xhigh">efort xhigh</SelectItem>
        <SelectItem value="max">efort max</SelectItem>
      </SelectContent>
    </Select>
  );
}

function UniversalComposer({ onStarted, onBack }: { onStarted: (cardId: string, nodeId: string) => void; onBack?: () => void }) {
  const [text, setText] = useState("");
  const [modelPick, setModelPick] = useState("default");
  const [effort, setEffort] = useState("default");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const slash = useSlashAutocomplete(text, setText);
  const submit = async () => {
    const prompt = text.trim();
    if (!prompt || busy) return;
    setBusy(true); setError(null);
    try {
      const { kind, model } = parseModelPick(modelPick);
      const res = await spawnV2Agent({ role: "home", project: null, prompt, ...(kind ? { kind } : {}), ...(model ? { model } : {}), ...(effort && effort !== "default" ? { effort } : {}) });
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
        <span className="text-dim">· toate proiectele · tastează / pentru comenzi &amp; skill-uri</span>
      </div>
      <div className="flex flex-1 flex-col items-center justify-center p-4">
        <div className="w-full max-w-2xl">
          <p className="mb-3 text-muted-foreground">
            Scrie direct sau începe cu <code>/grill-with-docs</code>, <code>/perseu</code>, etc. — agentul universal citește contextul global și poate trimite task-uri pe <code>leaseweb</code>, laptopuri sau <code>findl</code>.
          </p>
          <form onSubmit={(e) => { e.preventDefault(); void submit(); }} className="relative flex flex-col rounded-md border border-edge bg-bg1">
            {slash.open && <SlashMenu items={slash.items} idx={slash.idx} onHover={slash.setIdx} onPick={slash.pick} />}
            <Textarea
              value={text}
              onChange={(e) => setText(e.target.value)}
              onKeyDown={(e) => {
                if (slash.onKeyDown(e)) return;
                if (e.key === "Enter" && !e.shiftKey) { e.preventDefault(); void submit(); }
              }}
              placeholder="Scrie un mesaj sau / pentru comenzi... (Enter trimite, Shift+Enter rând nou)"
              rows={4}
              autoFocus
              className="resize-none rounded-none border-0 bg-transparent p-3 font-sans text-sm focus-visible:ring-0"
            />
            <div className="flex items-center justify-end gap-1.5 border-t border-edge bg-bg0 px-2.5 py-2">
              <ModelSelectShadcn value={modelPick} onChange={setModelPick} size="sm" />
              <EffortSelectShadcn value={effort} onChange={setEffort} size="sm" />
              <Button type="submit" size="sm" disabled={busy || !text.trim()}>
                {busy ? "Se pornește…" : "Trimite ↑"}
              </Button>
            </div>
          </form>
          {error && <p role="alert" className="mt-2 text-err">{error}</p>}
        </div>
      </div>
    </section>
  );
}

export function HomePage({ home, projects, totalCount, projectScope, onProjectScope, card, missingCard, show, workspace, decisions, phone, stale, loaded, stage, onStage, picked, onPick, universalTrigger = 0, closeTrigger = 0, onSelect, onBack, onApprove, onOpenCode, onRefresh, onDecisions, onOpenWorktree }: {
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
  universalTrigger?: number;
  closeTrigger?: number;
  onSelect: (card: Card) => void;
  onBack: () => void;
  onApprove: (card: Card, wait: NeedsYou) => void;
  onOpenCode: (card: Card, sessions: CardSession[] | null, session?: CardSession | null) => void;
  onRefresh: () => void;
  onDecisions: () => void;
  onOpenWorktree: (tree: Worktree) => void;
}) {
  const [v2Cards, setV2Cards] = useState<V2CardRow[]>([]);
  const [v2Selected, setV2Selected] = useState<string | "new-universal" | null>(null);
  const [v2Detail, setV2Detail] = useState<V2CardDetail | null>(null);
  const [v2NodeId, setV2NodeId] = useState<string | null>(null);
  const layout = useHomeLayout();
  useEffect(() => { if (universalTrigger > 0) setV2Selected("new-universal"); }, [universalTrigger]);
  useEffect(() => { if (closeTrigger > 0) { setV2Selected(null); setV2NodeId(null); } }, [closeTrigger]);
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
  const [confirm, setConfirm] = useState<ConfirmTarget | null>(null);
  const dropV2 = useCallback((id: string) => {
    setV2Cards((old) => old.filter((c) => c.id !== id));
    setV2Selected((cur) => cur === id ? null : cur);
    setV2Detail((d) => d?.card.id === id ? null : d);
  }, []);
  const dropV2Nodes = useCallback((ids: string[]) => {
    setV2Detail((d) => d && { ...d, nodes: d.nodes.filter((n) => !ids.includes(n.id)), actions: d.actions.filter((a) => !ids.includes(a.node_id)) });
    setV2NodeId((cur) => cur && ids.includes(cur) ? null : cur);
  }, []);
  useV2Events(useCallback((event: V2Event) => {
    const data = event.data as { id?: string; ids?: string[] } | null;
    refreshV2();
    if (event.type === "card.deleted" && data?.id) { dropV2(data.id); return; }
    if (event.type === "node.deleted" && data?.ids) dropV2Nodes(data.ids);
    if (v2Selected && v2Selected !== "new-universal") getV2Card(v2Selected).then(setV2Detail).catch(() => undefined);
  }, [refreshV2, v2Selected, dropV2, dropV2Nodes]));
  useEffect(() => {
    const onClose = (e: Event) => {
      if (!v2Detail || v2Selected !== v2Detail.card.id) return;
      e.preventDefault();
      const c = v2Detail.card;
      setConfirm({
        what: c.project ? `feature #${c.number} «${c.title}»` : `chatul universal «${c.title}»`, primary: "archive",
        onArchive: async () => { await archiveV2Card(c.id); dropV2(c.id); },
        onDelete: async () => { await deleteV2Card(c.id); dropV2(c.id); },
      });
    };
    window.addEventListener(CLOSE_ACTIVE_EVENT, onClose);
    return () => window.removeEventListener(CLOSE_ACTIVE_EVENT, onClose);
  }, [v2Detail, v2Selected, dropV2]);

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
        onAction={(a) => setV2Detail((d) => d && { ...d, actions: [...d.actions, a] })}
        onRemoved={dropV2} onNodesRemoved={dropV2Nodes} />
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
      onRemoveV2={dropV2}
      enabled={workspace.projects}
      onOpenWorktree={onOpenWorktree}
    />
  );
  const dialog = <ConfirmDialog target={confirm} onClose={() => setConfirm(null)} />;
  const selectFeature = (id: string) => {
    setV2Selected(id);
    setV2NodeId(null);
    if (!phone && !layout.visible.includes("chat")) layout.toggle("chat");
  };
  const features = (className?: string) => (
    <FeaturesColumn cards={v2Cards} projectScope={projectScope} projects={workspace.projects} selected={v2Selected}
      onSelect={selectFeature} onCreated={(id) => { refreshV2(); selectFeature(id); }} onRemove={dropV2}
      onHide={phone ? undefined : () => layout.toggle("features")} className={className} />
  );
  if (phone) return (
    <div className="flex min-h-0 flex-1 flex-col font-mono text-[12.5px] leading-[1.35]">
      {pane ?? missing ?? <>{features("max-h-[45%] shrink-0 border-b")}{left}</>}
      {dialog}
    </div>
  );
  const columns: Record<HomeColumn, ReactNode> = {
    left,
    features: features("flex-1"),
    chat: pane ?? missing ?? <p className="flex-1 p-4 text-dim">Niciun card încă. Agenții le adaugă cu <code>nebula todo add</code>.</p>,
    right: <DecisionsRail card={card} cards={home.cards} decisions={decisions} workspace={workspace} onDecisions={onDecisions} onSelect={onSelect} />,
  };
  const shown = layout.visible;
  return (
    <div className="flex min-h-0 flex-1 flex-col font-mono text-[11.5px] leading-[1.35]">
      <ColumnBar layout={layout} />
      <div className="flex min-h-0 flex-1">
        {shown.map((col, i) => {
          const prev = shown[i - 1];
          return (
            <Fragment key={col}>
              {prev && (prev !== layout.fill
                ? <ResizeHandle col={prev} sign={1} layout={layout} />
                : <ResizeHandle col={col} sign={-1} layout={layout} />)}
              <div style={col === layout.fill ? undefined : { width: layout.width(col) }}
                className={cn("flex min-h-0 min-w-0 flex-col", col === layout.fill ? "flex-1" : "shrink-0")}>
                {col !== "features" && <ColumnHead col={col} onHide={() => layout.toggle(col)} canHide={shown.length > 1} />}
                {columns[col]}
              </div>
            </Fragment>
          );
        })}
      </div>
      {dialog}
    </div>
  );
}


type HomeLayoutApi = ReturnType<typeof useHomeLayout>;

function ColumnBar({ layout }: { layout: HomeLayoutApi }) {
  return (
    <div role="toolbar" aria-label="Coloane vizibile" className="flex h-[22px] shrink-0 items-center gap-0.5 border-b bg-bg1 px-1">
      {HOME_COLUMNS.map((col) => {
        const on = layout.visible.includes(col);
        const last = on && layout.visible.length === 1;
        return (
          <button key={col} type="button" aria-pressed={on} disabled={last} onClick={() => layout.toggle(col)}
            title={last ? "Cel puțin o coloană rămâne vizibilă" : on ? "Ascunde coloana" : "Arată coloana"}
            className={cn("inline-flex h-4 cursor-pointer items-center rounded-xs border px-1.5 text-[9.5px] outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:cursor-not-allowed",
              on ? "border-primary/50 bg-sel2 font-semibold text-foreground" : "border-transparent text-dim hover:bg-bg2 hover:text-foreground")}>
            {HOME_COLUMN_SPEC[col].label}
          </button>
        );
      })}
    </div>
  );
}

function ColumnHead({ col, onHide, canHide }: { col: HomeColumn; onHide: () => void; canHide: boolean }) {
  return (
    <div className="flex h-[18px] shrink-0 items-center border-b bg-bg1 pl-1.5 pr-0.5 text-[9px] tracking-[0.06em] text-dim uppercase select-none">
      <span className="flex-1 truncate">{HOME_COLUMN_SPEC[col].label}</span>
      {canHide && (
        <button type="button" onClick={onHide} aria-label={`Ascunde ${HOME_COLUMN_SPEC[col].label}`} title="Ascunde coloana"
          className="inline-flex size-4 cursor-pointer items-center justify-center rounded-xs outline-none hover:bg-bg2 hover:text-foreground focus-visible:ring-1 focus-visible:ring-ring">
          <XIcon aria-hidden className="size-3" />
        </button>
      )}
    </div>
  );
}

/** Drags the width of `col`; `sign` is -1 when `col` sits right of the handle, so dragging right shrinks it. */
function ResizeHandle({ col, sign, layout }: { col: HomeColumn; sign: 1 | -1; layout: HomeLayoutApi }) {
  const start = useRef<{ x: number; w: number } | null>(null);
  return (
    <div role="separator" aria-orientation="vertical" aria-label={`Redimensionează ${HOME_COLUMN_SPEC[col].label}`} title="Trage pentru a redimensiona · dublu-click resetează"
      onPointerDown={(e) => { e.preventDefault(); e.currentTarget.setPointerCapture(e.pointerId); start.current = { x: e.clientX, w: layout.width(col) }; }}
      onPointerMove={(e) => { if (start.current) layout.setWidth(col, start.current.w + sign * (e.clientX - start.current.x), false); }}
      onPointerUp={() => { if (start.current) { start.current = null; layout.persist(); } }}
      onPointerCancel={() => { start.current = null; layout.persist(); }}
      onDoubleClick={() => layout.resetWidth(col)}
      className="w-1 shrink-0 cursor-col-resize touch-none bg-border transition-colors select-none hover:bg-primary/40 active:bg-primary/60" />
  );
}
