import { useEffect, useMemo, useState } from "react";
import { listSkills, type SkillItem } from "@/lib/v2-api";
import { cn } from "@/lib/utils";

let cachedSkills: SkillItem[] | null = null;
let inflight: Promise<SkillItem[]> | null = null;

function loadSkills(): Promise<SkillItem[]> {
  if (cachedSkills) return Promise.resolve(cachedSkills);
  if (!inflight) {
    inflight = listSkills().then((r) => {
      cachedSkills = r.items;
      return r.items;
    }).catch(() => []).finally(() => { inflight = null; });
  }
  return inflight;
}

/** Extracts an active `/prefix` token at the end of `text` (at start or after whitespace). */
export function activeSlashQuery(text: string): { query: string; start: number } | null {
  const m = /(?:^|\s)\/([a-zA-Z0-9_-]*)$/.exec(text);
  if (!m) return null;
  const slashAt = text.lastIndexOf("/");
  return { query: m[1].toLowerCase(), start: slashAt };
}

export function useSlashAutocomplete(text: string, onReplace: (next: string) => void) {
  const [skills, setSkills] = useState<SkillItem[]>(() => cachedSkills ?? []);
  const [idx, setIdx] = useState(0);
  const [dismissedAt, setDismissedAt] = useState<number | null>(null);

  useEffect(() => {
    if (!cachedSkills) void loadSkills().then(setSkills);
  }, []);

  const match = useMemo(() => activeSlashQuery(text), [text]);
  const open = match !== null && dismissedAt !== match.start;

  const items = useMemo(() => {
    if (!open || !match) return [];
    const q = match.query;
    const filtered = q
      ? skills.filter((s) => s.name.toLowerCase().includes(q) || s.description.toLowerCase().includes(q))
      : skills;
    return filtered.slice(0, 12);
  }, [open, match, skills]);

  useEffect(() => { setIdx(0); }, [match?.query, match?.start]);
  useEffect(() => { if (!match) setDismissedAt(null); }, [match]);

  const safeIdx = Math.min(idx, Math.max(0, items.length - 1));

  const pick = (item: SkillItem) => {
    if (!match) return;
    const next = text.slice(0, match.start) + `/${item.name} `;
    onReplace(next);
  };

  const onKeyDown = (e: React.KeyboardEvent): boolean => {
    if (!open || items.length === 0) return false;
    if (e.key === "ArrowDown") { e.preventDefault(); setIdx((i) => (i + 1) % items.length); return true; }
    if (e.key === "ArrowUp") { e.preventDefault(); setIdx((i) => (i - 1 + items.length) % items.length); return true; }
    if (e.key === "Tab" || (e.key === "Enter" && !e.shiftKey)) {
      e.preventDefault();
      pick(items[safeIdx]);
      return true;
    }
    if (e.key === "Escape") {
      e.preventDefault();
      if (match) setDismissedAt(match.start);
      return true;
    }
    return false;
  };

  return { open: open && items.length > 0, items, idx: safeIdx, setIdx, pick, onKeyDown };
}

export function SlashMenu({ items, idx, onHover, onPick }: {
  items: SkillItem[];
  idx: number;
  onHover: (i: number) => void;
  onPick: (item: SkillItem) => void;
}) {
  return (
    <div role="listbox" aria-label="Comenzi și skill-uri"
      className="absolute right-0 bottom-full left-0 z-40 mb-1 max-h-64 overflow-y-auto rounded-md border border-edge-hover bg-bg1 p-1 font-mono text-[11px] shadow-modal">
      <div className="flex items-center justify-between px-2 py-1 text-[9.5px] tracking-[0.06em] text-dim uppercase">
        <span>Comenzi &amp; Skill-uri ({items.length})</span>
        <span>↑↓ · Tab/Enter</span>
      </div>
      <ul>
        {items.map((item, i) => (
          <li key={item.name}>
            <button
              type="button"
              role="option"
              aria-selected={i === idx}
              onMouseDown={(e) => { e.preventDefault(); onPick(item); }}
              onMouseEnter={() => onHover(i)}
              className={cn(
                "flex w-full cursor-pointer items-baseline gap-2 rounded-xs px-2 py-1 text-left outline-none",
                i === idx ? "bg-sel2 text-foreground" : "text-muted-foreground hover:bg-bg2 hover:text-foreground",
              )}
            >
              <span className="shrink-0 font-semibold text-primary">/{item.name}</span>
              <span className="min-w-0 flex-1 truncate text-[10.5px] text-dim">{item.description}</span>
            </button>
          </li>
        ))}
      </ul>
    </div>
  );
}
