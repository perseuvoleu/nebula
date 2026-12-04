import { type ReactNode, useEffect, useRef, useState } from "react";
import { Maximize2Icon, Minimize2Icon } from "lucide-react";
import type { HomeProject } from "@/lib/home";
import { type Tab } from "@/lib/route";
import { cn } from "@/lib/utils";
import { Dialog, DialogContent, DialogTitle } from "@/components/ui/dialog";
import { StatusDot } from "@/components/ui/status-dot";
import { UsageNavbar } from "@/components/UsageNavbar";

const TABS: { tab: Tab; label: string; key: string; href: string }[] = [
  { tab: "home", label: "⌂ HOME", key: "1", href: "/" },
  { tab: "features", label: "◆ FEATURES", key: "2", href: "/features" },
  { tab: "term", label: ">_ TERM", key: "3", href: "/term" },
  { tab: "code", label: "CODE", key: "4", href: "/code" },
  { tab: "multiview", label: "MULTIVIEW", key: "m", href: "/multiview" },
  { tab: "rag", label: "RAG", key: "5", href: "/rag" },
  { tab: "decisions", label: "DECISIONS", key: "6", href: "/decisions" },
  { tab: "bots", label: "◉ BOTS", key: "8", href: "/bots" },
  { tab: "notifications", label: "NOTIF", key: "9", href: "/notifications" },
];

const CHIP: Record<Tab, { label: string; className: string }> = {
  home: { label: "HOME", className: "bg-primary" },
  features: { label: "FEATURES", className: "bg-warn" },
  term: { label: "TERM", className: "bg-info" },
  code: { label: "CODE", className: "bg-ok" },
  multiview: { label: "MULTIVIEW", className: "bg-info" },
  rag: { label: "RAG", className: "bg-info" },
  decisions: { label: "DECISIONS", className: "bg-special" },
  bots: { label: "BOTS", className: "bg-primary" },
  notifications: { label: "NOTIF", className: "bg-warn" },
};

const plain = (e: React.MouseEvent) => e.button === 0 && !e.metaKey && !e.ctrlKey && !e.shiftKey && !e.altKey;

function ProjectScopePicker({ counts, totalCount, projectScope, projects, onProjectScope }: {
  counts: { all: number; needs: number; working: number };
  totalCount: number;
  projectScope: string | null;
  projects: HomeProject[];
  onProjectScope: (project: string | null) => void;
}) {
  const [open, setOpen] = useState(false);
  const [pos, setPos] = useState<{ top: number; left: number }>({ top: 28, left: 8 });
  const triggerRef = useRef<HTMLButtonElement>(null);
  const menuRef = useRef<HTMLDivElement>(null);

  useEffect(() => {
    if (!open) return;
    const onPointerDown = (e: PointerEvent) => {
      const target = e.target as Node | null;
      if (triggerRef.current?.contains(target) || menuRef.current?.contains(target)) return;
      setOpen(false);
    };
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        e.preventDefault();
        setOpen(false);
        triggerRef.current?.focus();
      }
    };
    document.addEventListener("pointerdown", onPointerDown);
    document.addEventListener("keydown", onKeyDown);
    return () => {
      document.removeEventListener("pointerdown", onPointerDown);
      document.removeEventListener("keydown", onKeyDown);
    };
  }, [open]);

  const toggle = () => {
    if (!open && triggerRef.current) {
      const rect = triggerRef.current.getBoundingClientRect();
      setPos({ top: rect.bottom + 2, left: Math.max(8, Math.min(rect.left, window.innerWidth - 228)) });
    }
    setOpen((was) => !was);
  };

  const pick = (next: string | null) => {
    onProjectScope(next);
    setOpen(false);
  };

  return (
    <div className="inline-flex shrink-0 items-center gap-0.5">
      <button
        ref={triggerRef}
        type="button"
        onClick={toggle}
        aria-haspopup="menu"
        aria-expanded={open}
        aria-label="Filtru proiect"
        className={cn(
          "inline-flex shrink-0 items-center gap-1 rounded-xs bg-bg1 px-1.5 py-px text-[10.5px] outline-none hover:bg-bg2 hover:text-foreground focus-visible:ring-2 focus-visible:ring-ring",
          projectScope ? "border border-primary/50 text-primary" : "text-muted-foreground",
        )}
      >
        <span>{projectScope ? `@${projectScope}` : "all"}</span>
        <span className="tabular-nums">{counts.all}</span>
        <span aria-hidden className="text-[9px] text-dim">▾</span>
      </button>
      {projectScope && (
        <button
          type="button"
          onClick={() => onProjectScope(null)}
          aria-label="Resetează filtrul de proiect"
          title="Toate proiectele (0)"
          className="inline-flex size-4 shrink-0 items-center justify-center rounded-xs text-[11px] text-dim outline-none hover:bg-bg2 hover:text-foreground focus-visible:ring-2 focus-visible:ring-ring"
        >
          ×
        </button>
      )}
      {open && (
        <div
          ref={menuRef}
          role="menu"
          aria-label="Proiecte"
          style={{ top: pos.top, left: pos.left }}
          className="fixed z-50 max-h-[60dvh] w-[220px] overflow-y-auto rounded-xs border bg-bg0 py-1 font-mono text-[11px] shadow-md"
        >
          <button
            type="button"
            role="menuitemradio"
            aria-checked={projectScope === null}
            onClick={() => pick(null)}
            className={cn(
              "flex h-6 w-full items-center gap-1.5 px-2 text-left outline-none focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-inset",
              projectScope === null ? "bg-sel2 font-semibold text-foreground" : "text-muted-foreground hover:bg-bg1 hover:text-foreground",
            )}
          >
            <span className="min-w-0 flex-1 truncate">All projects</span>
            <span className="shrink-0 text-[10px] text-dim tabular-nums">{totalCount}</span>
          </button>
          {projects.map((p) => {
            const dot = p.needs > 0 ? "needs" : p.working > 0 ? "running" : "off";
            return (
              <button
                key={p.name}
                type="button"
                role="menuitemradio"
                aria-checked={projectScope === p.name}
                onClick={() => pick(p.name)}
                className={cn(
                  "flex h-6 w-full items-center gap-1.5 px-2 text-left outline-none focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-inset",
                  projectScope === p.name ? "bg-sel2 font-semibold text-foreground" : "text-foreground hover:bg-bg1",
                )}
              >
                <StatusDot dot={dot} label={null} className="size-1.5" />
                <span className="min-w-0 flex-1 truncate">{p.name}</span>
                <span className="shrink-0 text-[10px] text-dim tabular-nums">{p.cards}</span>
              </button>
            );
          })}
        </div>
      )}
    </div>
  );
}

function FullscreenLockButton() {
  const [fs, setFs] = useState(false);
  const [locked, setLocked] = useState(false);
  useEffect(() => {
    const onChange = () => {
      const active = Boolean(document.fullscreenElement);
      setFs(active);
      const kb = (navigator as Navigator & { keyboard?: { lock?: (keys?: string[]) => Promise<void>; unlock?: () => void } }).keyboard;
      if (active && kb?.lock) {
        kb.lock().then(() => setLocked(true)).catch(() => setLocked(false));
      } else {
        kb?.unlock?.();
        setLocked(false);
      }
    };
    document.addEventListener("fullscreenchange", onChange);
    return () => document.removeEventListener("fullscreenchange", onChange);
  }, []);
  const toggle = () => {
    if (document.fullscreenElement) {
      document.exitFullscreen().catch(() => undefined);
    } else {
      document.documentElement.requestFullscreen?.().catch(() => undefined);
    }
  };
  return (
    <button type="button" onClick={toggle}
      title={fs ? `Ieși din Fullscreen (${locked ? "Keyboard Lock activ" : "fără Keyboard Lock"})` : "Fullscreen + Keyboard Lock (activează ⌘W / ⌘T / ⌘K în aplicație)"}
      aria-label={fs ? "Ieși din Fullscreen" : "Fullscreen cu Keyboard Lock"}
      className={cn("inline-flex h-5 shrink-0 items-center gap-1 rounded-xs px-1 outline-none hover:bg-bg2 hover:text-foreground focus-visible:ring-2 focus-visible:ring-ring",
        fs ? "bg-sel2 text-primary" : "text-dim")}>
      {fs ? <Minimize2Icon className="size-3" /> : <Maximize2Icon className="size-3" />}
      {locked && <span className="font-mono text-[9px]">LOCK</span>}
    </button>
  );
}

export function TabBar({ tab, onKanban = false, counts, totalCount, projectScope, projects, onProjectScope, onTab, onBoard, onHelp, unread = null }: {
  tab: Tab;
  unread?: number | null;
  onKanban?: boolean;
  counts: { all: number; needs: number; working: number } | null;
  totalCount: number;
  projectScope: string | null;
  projects: HomeProject[];
  onProjectScope: (project: string | null) => void;
  onTab: (tab: Tab) => void;
  onBoard: () => void;
  onHelp: () => void;
}) {
  return (
    <header className="flex h-[26px] shrink-0 items-center gap-2 overflow-x-auto border-b bg-bg0 px-2 font-mono text-[11px] whitespace-nowrap">
      <nav aria-label="Taburi" className="flex shrink-0 items-center gap-0.5">
        {TABS.map((t) => {
          const active = !onKanban && tab === t.tab;
          return (
            <a key={t.tab} href={t.href} aria-current={active ? "page" : undefined} aria-keyshortcuts={t.key}
              onClick={(e) => { if (plain(e)) { e.preventDefault(); onTab(t.tab); } }}
              className={cn("inline-flex items-center gap-1 rounded-xs px-2 py-0.5 tracking-[0.04em] outline-none select-none focus-visible:ring-2 focus-visible:ring-ring",
                active ? "bg-sel2 font-bold text-foreground" : "text-dim hover:bg-bg2 hover:text-foreground")}>
              <span>{t.label}</span>
              {t.tab === "notifications" && unread ? (
                <span aria-label={`${unread} necitite`} className="min-w-[14px] rounded-full bg-err px-1 text-center text-[9px] leading-[14px] font-bold text-bg0 tabular-nums">{unread > 99 ? "99+" : unread}</span>
              ) : null}
              <span className={cn("text-[9px]", active ? "text-primary" : "text-dim")}>{t.key}</span>
            </a>
          );
        })}
        <a href="/board" aria-current={onKanban ? "page" : undefined} aria-keyshortcuts="7 b"
          onClick={(e) => { if (plain(e)) { e.preventDefault(); onBoard(); } }}
          className={cn("inline-flex items-center gap-1 rounded-xs px-2 py-0.5 tracking-[0.04em] outline-none select-none focus-visible:ring-2 focus-visible:ring-ring",
            onKanban ? "bg-sel2 font-bold text-foreground" : "text-dim hover:bg-bg2 hover:text-foreground")}>
          <span>BOARD</span><span className={cn("text-[9px]", onKanban ? "text-primary" : "text-dim")}>7</span>
        </a>
      </nav>
      {counts && (
        <>
          <span aria-hidden className="text-dim">│</span>
          <ProjectScopePicker counts={counts} totalCount={totalCount} projectScope={projectScope} projects={projects} onProjectScope={onProjectScope} />
          <span className="shrink-0 text-err" aria-label={`${counts.needs} te așteaptă`}>● <span className="tabular-nums">{counts.needs}</span></span>
          <span className="shrink-0 text-warn" aria-label={`${counts.working} în lucru`}>● <span className="tabular-nums">{counts.working}</span></span>
        </>
      )}
      <span className="flex-1" />
      <UsageNavbar compact />
      <FullscreenLockButton />
      <button type="button" onClick={onHelp} aria-label="Taste" aria-keyshortcuts="?"
        className="shrink-0 rounded-xs px-1.5 py-px text-[10px] text-dim outline-none hover:bg-bg2 hover:text-foreground focus-visible:ring-2 focus-visible:ring-ring">?</button>
    </header>
  );
}

export function Kbd({ children }: { children: ReactNode }) {
  return <kbd className="rounded-xs bg-bg2 px-[3px] font-mono text-[9.5px] text-foreground">{children}</kbd>;
}

export function ModeLine({ tab, hints, right }: { tab: Tab; hints: [string, string][]; right?: ReactNode }) {
  const chip = CHIP[tab];
  return (
    <footer className="hidden h-[22px] shrink-0 items-center gap-[7px] overflow-hidden border-t bg-bg1 pr-2 font-mono text-[10.5px] whitespace-nowrap text-dim md:flex">
      <span className={cn("inline-flex h-full shrink-0 items-center px-2 text-[10px] font-bold tracking-[0.05em] text-bg0", chip.className)}>{chip.label}</span>
      {hints.map(([key, label]) => (
        <span key={key} className="inline-flex shrink-0 items-center gap-[3px] px-0.5"><Kbd>{key}</Kbd><span>{label}</span></span>
      ))}
      <span className="ml-auto inline-flex shrink-0 items-center gap-[5px] text-[10px] text-muted-foreground">{right}</span>
    </footer>
  );
}

const KEYS: [string, [string, string][]][] = [
  ["Global", [["1 / 2 / 3 / 4 / 5 / 6", "HOME / FEATURES / TERM / CODE / RAG / DECISIONS"], ["8 / 9 / m", "BOTS / NOTIFICĂRI / MULTIVIEW"], ["c", "HOME ↔ CODE"], ["0", "toate proiectele (reset filtru)"], ["b", "kanban (/board)"], ["⌘K", "Popout Chat peste orice pagină"], ["⌘P", "Command Palette"], ["?", "tastele acestea"]]],
  ["HOME", [["j / k  ↑ / ↓", "cardul următor / anterior"], ["i", "răspunde direct sesiunii"], ["Enter", "deschide sesiunea cardului în CODE"], ["a", "aprobă sesiunea care așteaptă"], ["v", "primul artefact al cardului"]]],
];

export function KeysHelp({ open, onOpenChange }: { open: boolean; onOpenChange: (open: boolean) => void }) {
  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent className="gap-3 font-mono sm:max-w-[560px]" aria-describedby={undefined}>
        <DialogTitle className="text-[11.5px] font-bold text-primary">? Taste</DialogTitle>
        {KEYS.map(([group, rows]) => (
          <section key={group} className="flex flex-col gap-1.5">
            <h3 className="text-[10px] text-dim uppercase">{group}</h3>
            <dl className="grid grid-cols-[110px_1fr] gap-x-2.5 gap-y-1 text-[10.5px] text-muted-foreground">
              {rows.map(([key, what]) => (
                <div key={key} className="contents"><dt><kbd className="rounded-xs border bg-bg2 px-[5px] text-foreground">{key}</kbd></dt><dd>{what}</dd></div>
              ))}
            </dl>
          </section>
        ))}
      </DialogContent>
    </Dialog>
  );
}
