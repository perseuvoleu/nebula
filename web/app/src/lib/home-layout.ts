import { useCallback, useState } from "react";

export const HOME_COLUMNS = ["left", "features", "chat", "right"] as const;
export type HomeColumn = (typeof HOME_COLUMNS)[number];

export const HOME_COLUMN_SPEC: Record<HomeColumn, { label: string; def: number; min: number; max: number }> = {
  left: { label: "Board", def: 230, min: 160, max: 460 },
  features: { label: "Features", def: 240, min: 170, max: 480 },
  chat: { label: "Chat", def: 480, min: 280, max: 1600 },
  right: { label: "Decizii", def: 220, min: 160, max: 460 },
};

const STORAGE_KEY = "nebula-home-layout-v1";

interface HomeLayout { widths: Partial<Record<HomeColumn, number>>; hidden: HomeColumn[] }

const clamp = (col: HomeColumn, w: number) => Math.round(Math.min(HOME_COLUMN_SPEC[col].max, Math.max(HOME_COLUMN_SPEC[col].min, w)));

function load(): HomeLayout {
  try {
    const raw = JSON.parse(localStorage.getItem(STORAGE_KEY) ?? "null") as Partial<HomeLayout> | null;
    const hidden = (raw?.hidden ?? []).filter((c): c is HomeColumn => (HOME_COLUMNS as readonly string[]).includes(c));
    return { widths: raw?.widths ?? {}, hidden: hidden.length < HOME_COLUMNS.length ? hidden : [] };
  } catch {
    return { widths: {}, hidden: [] };
  }
}

function save(layout: HomeLayout) {
  try { localStorage.setItem(STORAGE_KEY, JSON.stringify(layout)); } catch { /* storage is optional */ }
}

/** Column widths and visibility for the desktop HOME; at least one column always stays visible. */
export function useHomeLayout() {
  const [layout, setLayout] = useState<HomeLayout>(load);
  const update = useCallback((fn: (l: HomeLayout) => HomeLayout, persist = true) => {
    setLayout((l) => { const next = fn(l); if (persist) save(next); return next; });
  }, []);
  const visible = HOME_COLUMNS.filter((c) => !layout.hidden.includes(c));
  const fill: HomeColumn = visible.includes("chat") ? "chat" : visible[visible.length - 1] ?? "chat";
  return {
    visible,
    fill,
    width: (col: HomeColumn) => layout.widths[col] ?? HOME_COLUMN_SPEC[col].def,
    setWidth: (col: HomeColumn, w: number, persist = true) => update((l) => ({ ...l, widths: { ...l.widths, [col]: clamp(col, w) } }), persist),
    resetWidth: (col: HomeColumn) => update((l) => { const widths = { ...l.widths }; delete widths[col]; return { ...l, widths }; }),
    toggle: (col: HomeColumn) => update((l) => {
      if (l.hidden.includes(col)) return { ...l, hidden: l.hidden.filter((c) => c !== col) };
      if (HOME_COLUMNS.length - l.hidden.length <= 1) return l;
      return { ...l, hidden: [...l.hidden, col] };
    }),
    persist: () => update((l) => l),
  };
}
