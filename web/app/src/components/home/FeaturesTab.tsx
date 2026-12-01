import { useCallback, useEffect, useState } from "react";
import { PlusIcon } from "lucide-react";
import { StatusDot } from "@/components/ui/status-dot";
import { CardTreePane } from "@/components/v2/CardTreePane";
import { ContextRail } from "@/components/v2/ContextRail";
import { NewCardDialog, SpawnDialog, type SpawnTarget } from "@/components/v2/SpawnDialog";
import { CLOSE_ACTIVE_EVENT, ConfirmDialog, type ConfirmTarget } from "@/components/v2/EntityActions";
import { type CardDetail, type CardRow, type Stage, STAGES, archiveCard, deleteCard, describeV2Error, getCard, listCards } from "@/lib/v2-api";
import { type V2Event, useV2Events } from "@/lib/v2-sse";
import { cn } from "@/lib/utils";

const STAGE_LABEL: Record<Stage, string> = { backlog: "Backlog", next: "Next", doing: "Doing", review: "Review", done: "Done" };
const STAGE_LETTER: Record<Stage, string> = { backlog: "B", next: "N", doing: "D", review: "R", done: "✓" };
const STAGE_TEXT: Record<Stage, string> = { backlog: "text-backlog", next: "text-info", doing: "text-warn", review: "text-special", done: "text-ok" };

const rowCls = (selected: boolean) => cn(
  "flex h-[22px] w-full min-w-0 cursor-pointer items-center gap-[5px] border-l-2 px-1.5 text-left outline-none focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-inset max-md:h-10",
  selected ? "border-l-primary bg-sel2" : "border-l-transparent hover:bg-bg1",
);

export function FeaturesTab({ projectScope, projects }: { projectScope: string | null; projects: string[] }) {
  const [cards, setCards] = useState<CardRow[]>([]);
  const [selectedId, setSelectedId] = useState<string | null>(() => new URLSearchParams(window.location.search).get("card"));
  const [stage, setStage] = useState<Stage | null>(null);
  const [detail, setDetail] = useState<CardDetail | null>(null);
  const [nodeId, setNodeId] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [creating, setCreating] = useState(false);
  const [spawn, setSpawn] = useState<SpawnTarget | null>(null);
  const [confirm, setConfirm] = useState<ConfirmTarget | null>(null);

  const refresh = useCallback(() => {
    listCards({ has_decisions: true }).then((r) => {
      setCards(r.items);
      setError(null);
      setSelectedId((cur) => cur ?? r.items.find((c) => !c.archived_at)?.id ?? null);
    }).catch((e) => setError(describeV2Error(e)));
  }, []);

  useEffect(() => { refresh(); }, [refresh]);

  const loadDetail = useCallback((id: string) => {
    getCard(id).then((d) => {
      setDetail(d);
      setNodeId((cur) => cur && d.nodes.some((n) => n.id === cur) ? cur : d.nodes[0]?.id ?? null);
    }).catch((e) => setError(describeV2Error(e)));
  }, []);

  useEffect(() => {
    if (selectedId) loadDetail(selectedId);
    else setDetail(null);
  }, [selectedId, loadDetail]);

  const dropCard = useCallback((id: string) => {
    setCards((old) => old.filter((c) => c.id !== id));
    setSelectedId((cur) => cur === id ? null : cur);
    setDetail((d) => d?.card.id === id ? null : d);
    setNodeId(null);
  }, []);
  const dropNodes = useCallback((ids: string[]) => {
    setDetail((d) => d && { ...d, nodes: d.nodes.filter((n) => !ids.includes(n.id)), actions: d.actions.filter((a) => !ids.includes(a.node_id)) });
    setNodeId((cur) => cur && ids.includes(cur) ? null : cur);
  }, []);

  useV2Events(useCallback((event: V2Event) => {
    const data = event.data as { id?: string; ids?: string[] } | null;
    if (event.type === "card.deleted" && data?.id) { dropCard(data.id); refresh(); return; }
    if (event.type === "node.deleted" && data?.ids) dropNodes(data.ids);
    refresh();
    if (selectedId) loadDetail(selectedId);
  }, [refresh, loadDetail, selectedId, dropCard, dropNodes]));

  useEffect(() => {
    const onClose = (e: Event) => {
      if (!detail) return;
      e.preventDefault();
      const c = detail.card;
      setConfirm({
        what: `feature #${c.number} «${c.title}»`, primary: "archive", archived: c.archived_at !== null,
        onArchive: async () => { await archiveCard(c.id, c.archived_at !== null); dropCard(c.id); refresh(); },
        onDelete: async () => { await deleteCard(c.id); dropCard(c.id); refresh(); },
      });
    };
    window.addEventListener(CLOSE_ACTIVE_EVENT, onClose);
    return () => window.removeEventListener(CLOSE_ACTIVE_EVENT, onClose);
  }, [detail, dropCard, refresh]);

  const visible = cards.filter((c) => !c.archived_at && (!projectScope || c.project === projectScope));
  const shownStages = stage ? [stage] : STAGES;
  const byStage = (s: Stage) => visible.filter((c) => c.stage === s).sort((a, b) => b.updated_at - a.updated_at);

  return (
    <div className="flex min-h-0 flex-1 font-mono text-[11.5px] leading-[1.35]">
      <aside aria-label="Lista de features" className="flex min-h-0 w-[255px] shrink-0 flex-col border-r bg-bg0 max-md:w-full">
        <div className="flex h-[26px] shrink-0 items-center gap-1.5 border-b bg-bg1 px-2">
          <span className="text-primary">◆</span>
          <span className="text-[10px] font-semibold tracking-[0.06em] text-dim uppercase">Features</span>
          <span className="text-[10px] font-semibold text-muted-foreground tabular-nums">{visible.length}</span>
          <span className="flex-1" />
          <button type="button" onClick={() => setCreating(true)}
            className="inline-flex items-center gap-0.5 rounded-xs px-1.5 py-0.5 text-[10px] text-primary hover:bg-bg2">
            <PlusIcon className="size-3" />nou
          </button>
        </div>
        <div role="group" aria-label="Etape" className="grid shrink-0 grid-cols-5 border-b bg-bg1">
          {STAGES.map((s) => (
            <button key={s} type="button" aria-pressed={stage === s} onClick={() => setStage(stage === s ? null : s)}
              className={cn("flex h-[22px] items-center justify-center gap-[3px] border-b-2 text-[9.5px] outline-none",
                stage === s ? "border-primary bg-sel2 font-bold text-foreground" : "border-transparent text-dim hover:bg-bg2 hover:text-foreground")}>
              <span className={STAGE_TEXT[s]}>{STAGE_LETTER[s]}</span>
              <span className="tabular-nums">{byStage(s).length}</span>
            </button>
          ))}
        </div>
        {error && <p role="alert" className="border-b border-line-err bg-tint-need px-2 py-1 text-[10.5px] text-err">{error}</p>}
        <div className="min-h-0 flex-1 overflow-y-auto">
          {shownStages.map((s) => {
            const list = byStage(s);
            if (!list.length) return null;
            return (
              <section key={s} aria-label={STAGE_LABEL[s]}>
                <h2 className="flex items-center gap-[5px] px-1.5 pt-1.5 pb-0.5 text-[9.5px] tracking-[0.06em] text-dim uppercase select-none">
                  <span className={STAGE_TEXT[s]}>■ {STAGE_LABEL[s]}</span>
                  <span className="font-semibold text-muted-foreground tabular-nums">{list.length}</span>
                </h2>
                <ul>
                  {list.map((c) => (
                    <li key={c.id}>
                      <button type="button" onClick={() => setSelectedId(c.id)} aria-current={selectedId === c.id ? "true" : undefined} className={rowCls(selectedId === c.id)}>
                        <StatusDot dot={c.needs_count ? "needs" : c.running_count ? "running" : c.stage === "done" ? "done" : "off"} className="size-1.5" />
                        <span className="w-5 shrink-0 text-[9.5px] text-dim tabular-nums">#{c.number}</span>
                        <span className="min-w-0 flex-1 truncate text-foreground">{c.title}</span>
                        <span className="max-w-[68px] shrink-0 truncate text-[9.5px] text-dim">{c.project ?? "universal"}</span>
                        <span className="shrink-0 text-[9px] text-dim tabular-nums">{c.node_count}</span>
                      </button>
                    </li>
                  ))}
                </ul>
              </section>
            );
          })}
          {visible.length === 0 && !error && (
            <div className="p-3 text-[11px] text-muted-foreground">
              Niciun feature încă. Un agent îl creează automat la final de grill (<code>nh grill publish</code>) sau îl poți crea cu <strong>+ nou</strong>.
            </div>
          )}
        </div>
      </aside>

      <div className="flex min-h-0 min-w-0 flex-1 font-sans text-base leading-normal">
        {detail && selectedId ? (
          <>
            <CardTreePane
              detail={detail}
              selected={nodeId}
              onSelect={setNodeId}
              onCard={(c) => { setDetail((d) => d && { ...d, card: { ...d.card, ...c } }); refresh(); }}
              onNode={(n) => setDetail((d) => d && { ...d, nodes: d.nodes.some((x) => x.id === n.id) ? d.nodes.map((x) => x.id === n.id ? n : x) : [...d.nodes, n] })}
              onAction={(a) => setDetail((d) => d && { ...d, actions: [...d.actions, a] })}
              onRemoved={(id) => { dropCard(id); refresh(); }}
              onNodesRemoved={dropNodes}
            />
            <div className="hidden xl:flex">
              <ContextRail
                detail={detail}
                onSelect={setNodeId}
                onSpawn={(role) => setSpawn({ project: detail.card.project ?? projects[0] ?? "nebula", role, card: detail.card, parent: detail.nodes.find((n) => n.id === nodeId) ?? null })}
              />
            </div>
          </>
        ) : (
          <div className="flex flex-1 flex-col items-center justify-center gap-2 p-6 text-center font-mono text-[12px] text-muted-foreground">
            <p className="text-foreground">Selectează un feature sau creează unul nou</p>
            <p className="max-w-md text-[11px] text-dim">
              Fiecare feature păstrează arborele complet: rezumatul din grill, deciziile, planul multi-formă, ticketele, sesiunile și recap-urile HTML interactive din DB + R2.
            </p>
          </div>
        )}
      </div>

      <NewCardDialog open={creating} project={projectScope} projects={projects} onClose={() => setCreating(false)}
        onCreated={(c) => { setCreating(false); refresh(); setSelectedId(c.id); }} />
      <ConfirmDialog target={confirm} onClose={() => setConfirm(null)} />
      <SpawnDialog target={spawn} projects={projects} onClose={() => setSpawn(null)}
        onSpawned={(cId, nId) => { setSpawn(null); refresh(); setSelectedId(cId); setNodeId(nId); }} />
    </div>
  );
}
