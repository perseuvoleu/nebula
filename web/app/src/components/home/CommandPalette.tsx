import { useEffect, useMemo, useRef, useState } from "react";
import { Dialog, DialogContent, DialogTitle } from "@/components/ui/dialog";
import { StatusDot } from "@/components/ui/status-dot";
import type { Card } from "@/lib/board";
import type { HomeProject } from "@/lib/home";
import { cn } from "@/lib/utils";

export interface PaletteItem {
  id: string;
  group: "Acțiuni" | "Navigare" | "Proiecte" | "Carduri";
  label: string;
  meta?: string;
  dot?: "needs" | "running" | "done" | "off";
  run: () => void;
}

export function CommandPalette({ open, onOpenChange, projects, cards, onOpenPopout, onNewUniversal, onNewCardChat, onTab, onBoard, onProject, onCard }: {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  projects: HomeProject[];
  cards: Card[];
  onOpenPopout?: () => void;
  onNewUniversal: () => void;
  onNewCardChat: (() => void) | null;
  onTab: (tab: "home" | "features" | "term" | "code" | "rag" | "decisions") => void;
  onBoard: () => void;
  onProject: (project: string | null) => void;
  onCard: (card: Card) => void;
}) {
  const [query, setQuery] = useState("");
  const [idx, setIdx] = useState(0);
  const inputRef = useRef<HTMLInputElement>(null);

  useEffect(() => {
    if (open) {
      setQuery("");
      setIdx(0);
      setTimeout(() => inputRef.current?.focus(), 20);
    }
  }, [open]);

  const items = useMemo<PaletteItem[]>(() => {
    const out: PaletteItem[] = [
      ...(onOpenPopout ? [{ id: "act-popout", group: "Acțiuni" as const, label: "Chat popout (Universal / proiect)", meta: "c", run: onOpenPopout }] : []),
      { id: "act-universal", group: "Acțiuni", label: "+ Chat universal nou (Home Agent)", meta: "⌥N", run: onNewUniversal },
      ...(onNewCardChat ? [{ id: "act-card-chat", group: "Acțiuni" as const, label: "+ Chat nou pe cardul curent", meta: "⌥T / ⌘T", run: onNewCardChat }] : []),
      { id: "nav-home", group: "Navigare", label: "⌂ HOME", meta: "1", run: () => onTab("home") },
      { id: "nav-features", group: "Navigare", label: "◆ FEATURES (Arbori & Recaps)", meta: "2", run: () => onTab("features") },
      { id: "nav-term", group: "Navigare", label: ">_ TERM (Terminal nativ pe server/laptop)", meta: "3", run: () => onTab("term") },
      { id: "nav-code", group: "Navigare", label: "CODE (Sesiuni & Terminal)", meta: "4", run: () => onTab("code") },
      { id: "nav-rag", group: "Navigare", label: "RAG & Memorie (Căutare globală)", meta: "5", run: () => onTab("rag") },
      { id: "nav-decisions", group: "Navigare", label: "DECISIONS", meta: "6", run: () => onTab("decisions") },
      { id: "nav-board", group: "Navigare", label: "BOARD (Kanban)", meta: "7 / b", run: onBoard },
      { id: "proj-all", group: "Proiecte", label: "Toate proiectele", meta: "0", run: () => onProject(null) },
      ...projects.map((p): PaletteItem => ({
        id: `proj-${p.name}`,
        group: "Proiecte",
        label: `@${p.name}`,
        meta: `${p.cards} carduri`,
        dot: p.needs > 0 ? "needs" : p.working > 0 ? "running" : "off",
        run: () => onProject(p.name),
      })),
      ...cards.filter((c) => !c.archived).map((c): PaletteItem => ({
        id: `card-${c.id}`,
        group: "Carduri",
        label: `#${c.number} ${c.title}`,
        meta: [c.project ? `@${c.project}` : "universal", c.stage].join(" · "),
        dot: c.stage === "done" ? "done" : c.stage === "doing" ? "running" : "off",
        run: () => onCard(c),
      })),
    ];
    const q = query.trim().toLowerCase();
    if (!q) return out;
    const words = q.split(/\s+/);
    return out.filter((it) => {
      const hay = `${it.group} ${it.label} ${it.meta ?? ""}`.toLowerCase();
      return words.every((w) => hay.includes(w));
    });
  }, [projects, cards, query, onOpenPopout, onNewUniversal, onNewCardChat, onTab, onBoard, onProject, onCard]);

  const safeIdx = Math.min(idx, Math.max(0, items.length - 1));

  const choose = (item: PaletteItem | undefined) => {
    if (!item) return;
    onOpenChange(false);
    item.run();
  };

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent showCloseButton={false} aria-describedby={undefined}
        className="top-[18%] translate-y-0 gap-0 overflow-hidden border-edge-hover bg-bg1 p-0 font-mono text-[11.5px] sm:max-w-lg">
        <DialogTitle className="sr-only">Command Palette</DialogTitle>
        <div className="flex items-center gap-2 border-b border-edge bg-bg0 px-3 py-2">
          <span className="text-primary">⌘K</span>
          <input
            ref={inputRef}
            type="text"
            value={query}
            onChange={(e) => { setQuery(e.target.value); setIdx(0); }}
            onKeyDown={(e) => {
              if (e.key === "ArrowDown" || (e.ctrlKey && e.key === "n")) {
                e.preventDefault();
                setIdx((i) => Math.min(items.length - 1, i + 1));
              } else if (e.key === "ArrowUp" || (e.ctrlKey && e.key === "p")) {
                e.preventDefault();
                setIdx((i) => Math.max(0, i - 1));
              } else if (e.key === "Enter") {
                e.preventDefault();
                choose(items[safeIdx]);
              }
            }}
            placeholder="Caută proiect, card, pagină sau acțiune…"
            className="min-w-0 flex-1 bg-transparent text-[12px] text-foreground outline-none placeholder:text-dim"
          />
          <kbd className="rounded-xs bg-bg2 px-1.5 py-0.5 text-[9.5px] text-dim">Esc</kbd>
        </div>
        <ul className="max-h-80 overflow-y-auto p-1.5" role="listbox">
          {items.length === 0 ? (
            <li className="px-3 py-6 text-center text-dim">Niciun rezultat pentru „{query}”.</li>
          ) : items.map((item, i) => {
            const showGroup = i === 0 || items[i - 1].group !== item.group;
            return (
              <li key={item.id}>
                {showGroup && (
                  <div className="px-2 pt-1.5 pb-0.5 text-[9.5px] font-semibold tracking-[0.06em] text-dim uppercase">
                    {item.group}
                  </div>
                )}
                <button
                  type="button"
                  role="option"
                  aria-selected={i === safeIdx}
                  onMouseEnter={() => setIdx(i)}
                  onClick={() => choose(item)}
                  className={cn(
                    "flex w-full cursor-pointer items-center gap-2 rounded-xs px-2 py-1.5 text-left outline-none",
                    i === safeIdx ? "bg-sel2 text-foreground" : "text-muted-foreground hover:bg-bg2 hover:text-foreground",
                  )}
                >
                  {item.dot && <StatusDot dot={item.dot} label={null} className="size-1.5" />}
                  <span className="min-w-0 flex-1 truncate">{item.label}</span>
                  {item.meta && <span className="shrink-0 text-[10px] text-dim">{item.meta}</span>}
                </button>
              </li>
            );
          })}
        </ul>
      </DialogContent>
    </Dialog>
  );
}
