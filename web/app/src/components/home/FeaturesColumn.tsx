import { useState } from "react";
import { PlusIcon, XIcon } from "lucide-react";
import { StatusDot } from "@/components/ui/status-dot";
import { NewCardDialog } from "@/components/v2/SpawnDialog";
import { EntityActions } from "@/components/v2/EntityActions";
import { STAGE_LABEL, STAGES, type Stage } from "@/lib/board";
import { STAGE_LETTER, STAGE_TEXT } from "@/lib/home";
import { type CardRow, archiveCard, deleteCard } from "@/lib/v2-api";
import { cn } from "@/lib/utils";

const rowCls = (selected: boolean) => cn(
  "flex h-[21px] w-full min-w-0 cursor-pointer items-center gap-[5px] border-l-2 px-1.5 text-left outline-none focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-inset max-md:h-11",
  selected ? "border-l-primary bg-sel2" : "border-l-transparent hover:bg-bg1",
);

export function FeaturesColumn({ cards, projectScope, projects, selected, onSelect, onCreated, onRemove, onHide, className, style }: {
  cards: CardRow[];
  projectScope: string | null;
  projects: string[];
  selected: string | null;
  onSelect: (id: string) => void;
  onCreated: (id: string) => void;
  onRemove: (id: string) => void;
  onHide?: () => void;
  className?: string;
  style?: React.CSSProperties;
}) {
  const [stage, setStage] = useState<Stage | null>(null);
  const [creating, setCreating] = useState(false);
  const features = cards.filter((c) => !c.archived_at && c.project !== null && (!projectScope || c.project === projectScope));
  const byStage = (s: Stage) => features.filter((c) => c.stage === s).sort((a, b) => b.updated_at - a.updated_at);
  return (
    <aside aria-label="Features" style={style} className={cn("flex min-h-0 min-w-0 flex-col bg-bg0", className)}>
      <div className="flex h-[22px] shrink-0 items-center gap-1.5 border-b bg-bg1 px-1.5 max-md:h-9">
        <span className="text-info">◈</span>
        <span className="text-[9.5px] tracking-[0.06em] text-dim uppercase select-none">Features</span>
        <span className="text-[9.5px] font-semibold text-muted-foreground tabular-nums">{features.length}</span>
        <span className="flex-1" />
        <button type="button" onClick={() => setCreating(true)}
          className="inline-flex cursor-pointer items-center gap-0.5 rounded-xs px-1 text-[9.5px] text-primary outline-none hover:bg-bg2 focus-visible:ring-1 focus-visible:ring-ring">
          <PlusIcon aria-hidden className="size-3" />nou
        </button>
        {onHide && (
          <button type="button" onClick={onHide} aria-label="Ascunde Features" title="Ascunde coloana"
            className="inline-flex size-4 cursor-pointer items-center justify-center rounded-xs text-dim outline-none hover:bg-bg2 hover:text-foreground focus-visible:ring-1 focus-visible:ring-ring">
            <XIcon aria-hidden className="size-3" />
          </button>
        )}
      </div>
      <div role="group" aria-label="Etape features" className="grid shrink-0 grid-cols-5 border-b bg-bg1">
        {STAGES.map((s) => (
          <button key={s} type="button" aria-pressed={stage === s} aria-label={`${STAGE_LABEL[s]} ${byStage(s).length}`} onClick={() => setStage(stage === s ? null : s)}
            className={cn("flex h-[22px] cursor-pointer items-center justify-center gap-[3px] border-b-2 text-[9.5px] outline-none focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-inset max-md:h-9",
              stage === s ? "border-primary bg-sel2 font-bold text-foreground" : "border-transparent text-dim hover:bg-bg2 hover:text-foreground")}>
            <span className={STAGE_TEXT[s]}>{STAGE_LETTER[s]}</span><span className="tabular-nums">{byStage(s).length}</span>
          </button>
        ))}
      </div>
      <div className="min-h-0 flex-1 overflow-y-auto">
        {(stage ? [stage] : STAGES).map((s) => {
          const list = byStage(s);
          if (!list.length) return null;
          return (
            <section key={s} aria-label={STAGE_LABEL[s]}>
              <h2 className="flex items-center gap-[5px] px-1.5 pt-1 pb-0.5 text-[9.5px] tracking-[0.06em] text-dim uppercase select-none">
                <span className={STAGE_TEXT[s]}>■ {STAGE_LABEL[s]}</span><span className="font-semibold text-muted-foreground tabular-nums">{list.length}</span>
              </h2>
              <ul>
                {list.map((c) => (
                  <li key={c.id} className="group flex items-center pr-1">
                    <button type="button" onClick={() => onSelect(c.id)} aria-current={selected === c.id ? "true" : undefined} className={rowCls(selected === c.id)}>
                      <StatusDot dot={c.needs_count ? "needs" : c.running_count ? "running" : c.stage === "done" ? "done" : "off"} className="size-1.5" />
                      <span className="w-5 shrink-0 text-[9.5px] text-dim tabular-nums">#{c.number}</span>
                      <span className="min-w-0 flex-1 truncate text-foreground">{c.title}</span>
                      <span className="max-w-[68px] shrink-0 truncate text-[9.5px] text-dim">{c.project}</span>
                      <span className="shrink-0 text-[9px] text-dim tabular-nums">{c.node_count}</span>
                    </button>
                    <EntityActions what={`feature #${c.number} «${c.title}»`} className="opacity-0 group-hover:opacity-100 group-focus-within:opacity-100 max-md:opacity-100"
                      onArchive={async () => { await archiveCard(c.id); onRemove(c.id); }}
                      onDelete={async () => { await deleteCard(c.id); onRemove(c.id); }} />
                  </li>
                ))}
              </ul>
            </section>
          );
        })}
        {features.length === 0 && <p className="p-2 text-[10.5px] text-dim">Niciun feature. Creează unul cu <strong>+ nou</strong>.</p>}
      </div>
      <NewCardDialog open={creating} project={projectScope} projects={projects} onClose={() => setCreating(false)}
        onCreated={(c) => { setCreating(false); onCreated(c.id); }} />
    </aside>
  );
}
