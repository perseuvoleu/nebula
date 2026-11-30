import { useState } from "react";
import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogTitle } from "@/components/ui/dialog";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Field, Input, TextArea } from "@/components/v2/bits";
import { type Automation, NOTIFY_LABEL, type Notify, SCHEDULE_PRESETS, createAutomation, patchAutomation, presetOf, validCron } from "@/lib/bots";
import { describeV2Error } from "@/lib/v2-api";

const CUSTOM = "custom";

/** Add (automation null) or edit an automation; mount with a key per target so the form resets. */
export function AutomationDialog({ botId, automation, open, onOpenChange, onSaved }: {
  botId: string;
  automation: Automation | null;
  open: boolean;
  onOpenChange: (open: boolean) => void;
  onSaved: (automation: Automation) => void;
}) {
  const [title, setTitle] = useState(automation?.title ?? "");
  const [prompt, setPrompt] = useState(automation?.prompt ?? "");
  const [schedule, setSchedule] = useState(automation?.schedule ?? SCHEDULE_PRESETS[0].cron);
  const [notify, setNotify] = useState<Notify>(automation?.notify ?? "relevant");
  const [enabled, setEnabled] = useState(automation?.enabled ?? true);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const preset = SCHEDULE_PRESETS.find((p) => p.label === presetOf(schedule))?.cron ?? CUSTOM;
  const cronOk = validCron(schedule);

  const submit = async () => {
    if (busy) return;
    setBusy(true); setError(null);
    const body = { title: title.trim(), prompt, schedule: schedule.trim().split(/\s+/).join(" "), notify, enabled };
    try {
      const saved = automation ? await patchAutomation(automation.id, body) : await createAutomation(botId, body);
      onSaved(saved.automation);
    } catch (e) { setError(describeV2Error(e)); } finally { setBusy(false); }
  };

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent className="max-h-[90dvh] overflow-y-auto sm:max-w-lg">
        <form className="flex flex-col gap-3" onSubmit={(e) => { e.preventDefault(); if (title.trim() && prompt.trim() && cronOk) void submit(); }}>
          <DialogTitle>{automation ? "Editează automatizarea" : "Automatizare nouă"}</DialogTitle>
          <DialogDescription>Fiecare rulare pornește o sesiune nouă a botului cu acest prompt. Ora e a serverului (Europe/Bucharest).</DialogDescription>
          <Field label="Titlu"><Input value={title} onChange={(e) => setTitle(e.target.value)} required autoFocus placeholder="Ex.: Raport dimineață" /></Field>
          <Field label="Prompt"><TextArea value={prompt} onChange={(e) => setPrompt(e.target.value)} required placeholder="Ce face botul la fiecare rulare" /></Field>
          <div className="grid grid-cols-2 gap-2">
            <Field label="Program">
              <Select value={preset} onValueChange={(v) => { if (v !== CUSTOM) setSchedule(v); }}>
                <SelectTrigger size="sm" aria-label="Program" className="w-full"><SelectValue /></SelectTrigger>
                <SelectContent>
                  {SCHEDULE_PRESETS.map((p) => <SelectItem key={p.cron} value={p.cron}>{p.label}</SelectItem>)}
                  <SelectItem value={CUSTOM}>Cron personalizat</SelectItem>
                </SelectContent>
              </Select>
            </Field>
            <Field label="Cron (min oră zi lună zi-săpt.)">
              <Input value={schedule} onChange={(e) => setSchedule(e.target.value)} aria-invalid={!cronOk} className="font-mono" spellCheck={false} />
            </Field>
          </div>
          {!cronOk && <p className="text-meta text-err">Cron-ul are nevoie de exact 5 câmpuri.</p>}
          <div className="grid grid-cols-2 items-end gap-2">
            <Field label="Notificare">
              <Select value={notify} onValueChange={(v) => setNotify(v as Notify)}>
                <SelectTrigger size="sm" aria-label="Notificare" className="w-full"><SelectValue /></SelectTrigger>
                <SelectContent>{(Object.keys(NOTIFY_LABEL) as Notify[]).map((n) => <SelectItem key={n} value={n}>{NOTIFY_LABEL[n]}</SelectItem>)}</SelectContent>
              </Select>
            </Field>
            <label className="flex h-7 items-center gap-2 text-ui">
              <input type="checkbox" checked={enabled} onChange={(e) => setEnabled(e.target.checked)} />Activă
            </label>
          </div>
          {error && <p role="alert" className="text-meta text-err">{error}</p>}
          <DialogFooter>
            <Button type="button" variant="ghost" onClick={() => onOpenChange(false)}>Anulează</Button>
            <Button type="submit" disabled={busy || !title.trim() || !prompt.trim() || !cronOk}>{busy ? "Se salvează…" : "Salvează"}</Button>
          </DialogFooter>
        </form>
      </DialogContent>
    </Dialog>
  );
}
