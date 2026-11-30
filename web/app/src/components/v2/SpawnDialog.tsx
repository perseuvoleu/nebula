import { useState } from "react";
import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogDescription, DialogTitle } from "@/components/ui/dialog";
import { type Card, type Node, type Stage, STAGES, createCard, describeV2Error, spawnAgent } from "@/lib/v2-api";
import { Field, Input, Select, TextArea } from "./bits";
import { HostOptions } from "../HostOptions";
import { useHosts } from "@/lib/use-hosts";

export interface SpawnTarget { project: string; role: string; card?: Card | null; parent?: Node | null }

export function SpawnDialog({ target, projects, onClose, onSpawned }: {
  target: SpawnTarget | null;
  projects: string[];
  onClose: () => void;
  onSpawned: (cardId: string, nodeId: string) => void;
}) {
  return (
    <Dialog open={target !== null} onOpenChange={(open) => { if (!open) onClose(); }}>
      <DialogContent className="sm:max-w-lg">
        {target && <SpawnForm key={`${target.project}/${target.role}/${target.card?.id}`} target={target} projects={projects} onSpawned={onSpawned} />}
      </DialogContent>
    </Dialog>
  );
}

function SpawnForm({ target, projects, onSpawned }: { target: SpawnTarget; projects: string[]; onSpawned: (cardId: string, nodeId: string) => void }) {
  const [project, setProject] = useState(target.project);
  const [role, setRole] = useState(target.role);
  const [title, setTitle] = useState("");
  const [prompt, setPrompt] = useState("");
  const [model, setModel] = useState("");
  const [effort, setEffort] = useState("");
  const [host, setHost] = useState("");
  const [worktree, setWorktree] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const hosts = useHosts();
  const submit = async () => {
    setBusy(true); setError(null);
    try {
      const result = await spawnAgent({
        project, role, prompt, worktree,
        ...(target.card ? { card_id: target.card.id } : {}),
        ...(target.parent ? { parent_node_id: target.parent.id } : {}),
        ...(title.trim() ? { title } : {}), ...(model ? { model } : {}), ...(effort ? { effort } : {}), ...(host.trim() ? { host } : {}),
      });
      onSpawned(result.card.id, result.node.id);
    } catch (e) { setError(describeV2Error(e)); } finally { setBusy(false); }
  };
  const names = projects.includes(project) ? projects : [project, ...projects];
  return (
    <form className="flex flex-col gap-3" onSubmit={(e) => { e.preventDefault(); if (prompt.trim()) void submit(); }}>
      <DialogTitle>Pornește agent</DialogTitle>
      <DialogDescription>
        {target.card ? `Pe cardul #${target.card.number}${target.parent ? ` sub „${target.parent.title}”` : ""}.` : "Creează un card nou pentru sesiune."}
      </DialogDescription>
      <div className="grid grid-cols-2 gap-2">
        <Field label="Proiect">
          <Select value={project} onChange={(e) => setProject(e.target.value)}>{names.map((p) => <option key={p} value={p}>{p}</option>)}</Select>
        </Field>
        <Field label="Rol">
          <Select value={role} onChange={(e) => setRole(e.target.value)}>
            {["orchestrator", "worker", "home", "reviewer"].map((r) => <option key={r} value={r}>{r}</option>)}
          </Select>
        </Field>
        <Field label="Model"><Select value={model} onChange={(e) => setModel(e.target.value)}>{["", "opus", "sonnet", "haiku", "fable"].map((m) => <option key={m} value={m}>{m || "implicit"}</option>)}</Select></Field>
        <Field label="Effort"><Select value={effort} onChange={(e) => setEffort(e.target.value)}>{["", "low", "medium", "high", "xhigh", "max"].map((m) => <option key={m} value={m}>{m || "implicit"}</option>)}</Select></Field>
        <Field label="Host"><Select value={host} onChange={(e) => setHost(e.target.value)}><HostOptions hosts={hosts} /></Select></Field>
        <label className="flex items-end gap-2 pb-1.5 text-ui"><input type="checkbox" checked={worktree} onChange={(e) => setWorktree(e.target.checked)} />Worktree nou</label>
      </div>
      <Field label="Titlu"><Input value={title} onChange={(e) => setTitle(e.target.value)} placeholder="opțional" /></Field>
      <Field label="Prompt"><TextArea value={prompt} onChange={(e) => setPrompt(e.target.value)} required className="min-h-28" /></Field>
      {error && <p role="alert" className="text-meta text-err">{error}</p>}
      <Button type="submit" disabled={busy || !prompt.trim()}>{busy ? "Pornește…" : "Pornește"}</Button>
    </form>
  );
}

export function NewCardDialog({ open, project, projects, onClose, onCreated }: {
  open: boolean;
  project: string | null;
  projects: string[];
  onClose: () => void;
  onCreated: (card: Card) => void;
}) {
  const [title, setTitle] = useState("");
  const [summary, setSummary] = useState("");
  const [target, setTarget] = useState(project ?? "");
  const [stage, setStage] = useState<Stage>("next");
  const [error, setError] = useState<string | null>(null);
  const submit = async () => {
    setError(null);
    try {
      onCreated(await createCard({ title, stage, ...(summary.trim() ? { summary } : {}), ...(target ? { project: target } : {}) }));
      setTitle(""); setSummary("");
    } catch (e) { setError(describeV2Error(e)); }
  };
  return (
    <Dialog open={open} onOpenChange={(o) => { if (!o) onClose(); }}>
      <DialogContent className="sm:max-w-md">
        <form className="flex flex-col gap-3" onSubmit={(e) => { e.preventDefault(); if (title.trim()) void submit(); }}>
          <DialogTitle>Card nou</DialogTitle>
          <DialogDescription>Rădăcina unui arbore de planuri, tickete, decizii și sesiuni.</DialogDescription>
          <Field label="Titlu"><Input value={title} onChange={(e) => setTitle(e.target.value)} required autoFocus /></Field>
          <Field label="Rezumat"><TextArea value={summary} onChange={(e) => setSummary(e.target.value)} /></Field>
          <div className="grid grid-cols-2 gap-2">
            <Field label="Proiect">
              <Select value={target} onChange={(e) => setTarget(e.target.value)}>
                <option value="">fără proiect</option>
                {projects.map((p) => <option key={p} value={p}>{p}</option>)}
              </Select>
            </Field>
            <Field label="Etapă">
              <Select value={stage} onChange={(e) => setStage(e.target.value as Stage)}>{STAGES.map((s) => <option key={s} value={s}>{s}</option>)}</Select>
            </Field>
          </div>
          {error && <p role="alert" className="text-meta text-err">{error}</p>}
          <Button type="submit" disabled={!title.trim()}>Creează</Button>
        </form>
      </DialogContent>
    </Dialog>
  );
}
