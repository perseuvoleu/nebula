import { useEffect, useState } from "react";
import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogTitle } from "@/components/ui/dialog";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Field, Input, TextArea } from "@/components/v2/bits";
import { BOT_DEFAULTS, BOT_KINDS, BOT_MODELS, type Bot, type BotKind, EFFORTS, createBot } from "@/lib/bots";
import { describeV2Error, listProjects } from "@/lib/v2-api";

const DEFAULT = "default";

export function BotDialog({ open, onOpenChange, onCreated }: { open: boolean; onOpenChange: (open: boolean) => void; onCreated: (bot: Bot) => void }) {
  const [name, setName] = useState("");
  const [job, setJob] = useState("");
  const [instructions, setInstructions] = useState("");
  const [kind, setKind] = useState<BotKind>(BOT_DEFAULTS.kind);
  const [model, setModel] = useState(BOT_DEFAULTS.model);
  const [effort, setEffort] = useState(BOT_DEFAULTS.effort);
  const [projects, setProjects] = useState<string[]>([]);
  const [known, setKnown] = useState<string[] | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    if (!open || known) return;
    listProjects().then((r) => setKnown(r.items.map((p) => p.name).sort())).catch(() => setKnown([]));
  }, [open, known]);

  const pickKind = (next: string) => {
    const k = next as BotKind;
    setKind(k);
    setModel(k === BOT_DEFAULTS.kind ? BOT_DEFAULTS.model : DEFAULT);
  };
  const toggleProject = (p: string) => setProjects((cur) => cur.includes(p) ? cur.filter((x) => x !== p) : [...cur, p]);
  const reset = () => { setName(""); setJob(""); setInstructions(""); setKind(BOT_DEFAULTS.kind); setModel(BOT_DEFAULTS.model); setEffort(BOT_DEFAULTS.effort); setProjects([]); setError(null); };

  const submit = async () => {
    if (busy) return;
    setBusy(true); setError(null);
    try {
      const { bot } = await createBot({
        name: name.trim(), job: job.trim(), instructions, kind, projects,
        ...(model !== DEFAULT ? { model } : {}), ...(effort !== DEFAULT ? { effort } : {}),
      });
      reset();
      onCreated(bot);
    } catch (e) { setError(describeV2Error(e)); } finally { setBusy(false); }
  };

  return (
    <Dialog open={open} onOpenChange={(o) => { if (!o) setError(null); onOpenChange(o); }}>
      <DialogContent className="max-h-[90dvh] overflow-y-auto sm:max-w-lg">
        <form className="flex flex-col gap-3" onSubmit={(e) => { e.preventDefault(); if (name.trim() && job.trim()) void submit(); }}>
          <DialogTitle>Bot nou</DialogTitle>
          <DialogDescription>Primește un workspace propriu, un chat permanent și poate rula automatizări.</DialogDescription>
          <Field label="Nume"><Input value={name} onChange={(e) => setName(e.target.value)} required autoFocus placeholder="Ex.: Scout" /></Field>
          <Field label="Job"><Input value={job} onChange={(e) => setJob(e.target.value)} required placeholder="Ce face, într-o frază" /></Field>
          <Field label="Instrucțiuni"><TextArea value={instructions} onChange={(e) => setInstructions(e.target.value)} placeholder="Reguli, ton, ce să verifice…" /></Field>
          <div className="grid grid-cols-3 gap-2">
            <Field label="Agent">
              <Select value={kind} onValueChange={pickKind}>
                <SelectTrigger size="sm" aria-label="Agent" className="w-full"><SelectValue /></SelectTrigger>
                <SelectContent>{BOT_KINDS.map((k) => <SelectItem key={k} value={k}>{k}</SelectItem>)}</SelectContent>
              </Select>
            </Field>
            <Field label="Model">
              <Select value={model} onValueChange={setModel}>
                <SelectTrigger size="sm" aria-label="Model" className="w-full"><SelectValue /></SelectTrigger>
                <SelectContent>
                  <SelectItem value={DEFAULT}>implicit</SelectItem>
                  {BOT_MODELS[kind].map((m) => <SelectItem key={m} value={m}>{m}</SelectItem>)}
                </SelectContent>
              </Select>
            </Field>
            <Field label="Efort">
              <Select value={effort} onValueChange={setEffort}>
                <SelectTrigger size="sm" aria-label="Efort" className="w-full"><SelectValue /></SelectTrigger>
                <SelectContent>
                  <SelectItem value={DEFAULT}>implicit</SelectItem>
                  {EFFORTS.map((e) => <SelectItem key={e} value={e}>{e}</SelectItem>)}
                </SelectContent>
              </Select>
            </Field>
          </div>
          <fieldset className="flex flex-col gap-1 text-meta text-muted-foreground">
            <legend className="mb-1">Proiecte la care are acces {projects.length > 0 && <span className="text-foreground">({projects.length})</span>}</legend>
            <div className="max-h-36 overflow-y-auto rounded-sm border border-edge bg-bg1 p-1">
              {known === null ? <p className="px-1 py-0.5">Se încarcă…</p> : known.length === 0 ? <p className="px-1 py-0.5">Niciun proiect.</p> : known.map((p) => (
                <label key={p} className="flex cursor-pointer items-center gap-2 rounded-xs px-1 py-0.5 font-mono text-[11.5px] text-foreground hover:bg-bg2">
                  <input type="checkbox" checked={projects.includes(p)} onChange={() => toggleProject(p)} />{p}
                </label>
              ))}
            </div>
          </fieldset>
          {error && <p role="alert" className="text-meta text-err">{error}</p>}
          <DialogFooter>
            <Button type="button" variant="ghost" onClick={() => onOpenChange(false)}>Anulează</Button>
            <Button type="submit" disabled={busy || !name.trim() || !job.trim()}>{busy ? "Se creează…" : "Creează bot"}</Button>
          </DialogFooter>
        </form>
      </DialogContent>
    </Dialog>
  );
}
