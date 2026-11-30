import { useEffect, useState } from "react";
import { PinIcon, SearchIcon } from "lucide-react";
import { Button } from "@/components/ui/button";
import { Pill } from "@/components/ui/pill";
import { type Memory, type MemoryKind, type SearchHit, createMemory, deleteMemory, describeV2Error, listMemories, searchAll } from "@/lib/v2-api";
import { Field, Input, Select, TextArea, when } from "./bits";
import { EntityActions } from "./EntityActions";

const MEMORY_KINDS: MemoryKind[] = ["fact", "decision", "preference", "procedure", "lesson"];

export function SearchMemoryView({ query, onQuery, project, memoryVersion, onOpen }: {
  query: string;
  onQuery: (q: string) => void;
  project: string | null;
  memoryVersion: number;
  onOpen: (cardId: string, nodeId: string | null) => void;
}) {
  const [draft, setDraft] = useState(query);
  const [hits, setHits] = useState<SearchHit[] | null>(null);
  const [memories, setMemories] = useState<Memory[]>([]);
  const [error, setError] = useState<string | null>(null);
  useEffect(() => { setDraft(query); }, [query]);
  useEffect(() => {
    if (!query.trim()) { setHits(null); return; }
    let live = true;
    searchAll({ q: query, project, limit: 30 }).then((r) => { if (live) setHits(r.items); }).catch((e) => { if (live) setError(describeV2Error(e)); });
    return () => { live = false; };
  }, [query, project]);
  useEffect(() => {
    let live = true;
    listMemories({ project }).then((r) => { if (live) setMemories(r.items.filter((m) => m.status === "active")); }).catch((e) => { if (live) setError(describeV2Error(e)); });
    return () => { live = false; };
  }, [project, memoryVersion]);
  const sorted = [...memories].sort((a, b) => Number(b.pinned) - Number(a.pinned) || b.updated_at - a.updated_at);
  return (
    <section aria-label="Căutare și memorie" className="flex min-h-0 flex-1 flex-col overflow-y-auto">
      <form className="flex gap-2 border-b border-border p-3" onSubmit={(e) => { e.preventDefault(); onQuery(draft); }}>
        <input value={draft} onChange={(e) => setDraft(e.target.value)} placeholder="Caută în carduri, noduri și memorii…" aria-label="Căutare" className="field h-9 min-w-0 flex-1 px-3 text-ui" />
        <Button type="submit" size="lg"><SearchIcon />Caută</Button>
      </form>
      {error && <p role="alert" className="px-3 pt-2 text-meta text-err">{error}</p>}
      <div className="grid gap-4 p-3 lg:grid-cols-2">
        <div className="flex flex-col gap-2">
          <h2 className="text-meta font-semibold text-muted-foreground">Rezultate{hits ? ` (${hits.length})` : ""}</h2>
          {hits === null ? <p className="text-ui text-muted-foreground">Scrie o căutare.</p> : hits.length === 0 ? <p className="text-ui text-muted-foreground">Nimic găsit.</p> : (
            <ul className="flex flex-col gap-1.5">
              {hits.map((h) => (
                <li key={`${h.owner_type}:${h.owner_id}`}>
                  <button type="button" disabled={!h.card_id} onClick={() => h.card_id && onOpen(h.card_id, h.owner_type === "node" ? h.owner_id : null)}
                    className="flex w-full flex-col gap-1 rounded-md border border-border bg-bg1 p-2 text-left hover:bg-bg2 disabled:cursor-default">
                    <span className="flex items-center gap-1.5 text-ui font-medium">
                      <Pill>{h.owner_type}</Pill>{h.project && <Pill tone="project">{h.project}</Pill>}<span className="truncate">{h.title}</span>
                    </span>
                    <span className="line-clamp-2 text-meta text-muted-foreground">{h.snippet}</span>
                  </button>
                </li>
              ))}
            </ul>
          )}
        </div>
        <div className="flex flex-col gap-2">
          <h2 className="text-meta font-semibold text-muted-foreground">Memorii {project ? `· ${project}` : "· toate"} ({sorted.length})</h2>
          <AddMemory project={project} onAdded={(m) => setMemories((old) => [m, ...old.filter((o) => o.id !== m.id)])} />
          <ul className="flex flex-col gap-1.5">
            {sorted.map((m) => (
              <li key={m.id} className="rounded-md border border-border bg-bg1 p-2">
                <p className="flex items-center gap-1.5 text-ui font-medium">
                  {m.pinned && <PinIcon aria-label="fixată" className="size-3 text-warn" />}
                  <Pill tone="review">{m.kind}</Pill>{m.project && <Pill tone="project">{m.project}</Pill>}<span className="min-w-0 flex-1 truncate">{m.title}</span>
                  <EntityActions what={`${m.kind === "decision" ? "decizia" : "memoria"} «${m.title}»`}
                    onDelete={async () => { await deleteMemory(m.id); setMemories((old) => old.filter((o) => o.id !== m.id)); setHits((h) => h && h.filter((x) => x.owner_id !== m.id)); }} />
                </p>
                <p className="mt-1 text-meta whitespace-pre-wrap text-muted-foreground">{m.body}</p>
                <p className="mt-1 font-mono text-tag text-dim">{when(m.updated_at)}</p>
              </li>
            ))}
          </ul>
        </div>
      </div>
    </section>
  );
}

function AddMemory({ project, onAdded }: { project: string | null; onAdded: (m: Memory) => void }) {
  const [open, setOpen] = useState(false);
  const [kind, setKind] = useState<MemoryKind>("fact");
  const [title, setTitle] = useState("");
  const [body, setBody] = useState("");
  const [pinned, setPinned] = useState(true);
  const [error, setError] = useState<string | null>(null);
  if (!open) return <Button type="button" size="sm" variant="outline" className="self-start" onClick={() => setOpen(true)}>+ Memorie</Button>;
  const submit = async () => {
    setError(null);
    try {
      onAdded(await createMemory({ kind, title, body, pinned, scope: project ? "project" : "global", ...(project ? { project } : {}) }));
      setTitle(""); setBody(""); setOpen(false);
    } catch (e) { setError(describeV2Error(e)); }
  };
  return (
    <form className="flex flex-col gap-2 rounded-md border border-border p-2" onSubmit={(e) => { e.preventDefault(); if (title.trim() && body.trim()) void submit(); }}>
      <div className="grid grid-cols-[8rem_1fr] gap-2">
        <Field label="Tip"><Select value={kind} onChange={(e) => setKind(e.target.value as MemoryKind)}>{MEMORY_KINDS.map((k) => <option key={k} value={k}>{k}</option>)}</Select></Field>
        <Field label="Titlu"><Input value={title} onChange={(e) => setTitle(e.target.value)} required autoFocus /></Field>
      </div>
      <Field label="De ce / conținut"><TextArea value={body} onChange={(e) => setBody(e.target.value)} required /></Field>
      <label className="flex items-center gap-2 text-ui"><input type="checkbox" checked={pinned} onChange={(e) => setPinned(e.target.checked)} />Fixată ({project ? `proiect ${project}` : "globală"})</label>
      {error && <p role="alert" className="text-meta text-err">{error}</p>}
      <div className="flex gap-2">
        <Button type="submit" size="sm" disabled={!title.trim() || !body.trim()}>Salvează</Button>
        <Button type="button" size="sm" variant="ghost" onClick={() => setOpen(false)}>Renunță</Button>
      </div>
    </form>
  );
}
