import { useContext, useState } from "react";
import { PlusIcon } from "lucide-react";
import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogDescription, DialogTitle } from "@/components/ui/dialog";
import { Pill } from "@/components/ui/pill";
import {
  type CardDetail, type Node, type NodeAction, type NodeKind, NODE_KINDS, type Stage, STAGES, archiveCard, createNode, deleteCard, describeV2Error, patchCard,
} from "@/lib/v2-api";
import { Field, Input, Select, TextArea } from "./bits";
import { EntityActions } from "./EntityActions";
import { NodeViewer } from "./NodeViewer";
import { TreeNavigator } from "./TreeNavigator";
import { LineageTree } from "@/components/LineageTree";
import { openLineageNode, WorkspaceContext } from "@/lib/lineage-live";
import { codeProject } from "@/lib/lineage";

export function CardTreePane({ detail, selected, onSelect, onCard, onNode, onAction, onRemoved, onNodesRemoved }: {
  detail: CardDetail;
  selected: string | null;
  onSelect: (id: string) => void;
  onCard: (card: CardDetail["card"]) => void;
  onNode: (node: Node) => void;
  onAction: (action: NodeAction) => void;
  /** The card was archived or deleted; the parent drops its selection. */
  onRemoved?: (cardId: string) => void;
  onNodesRemoved?: (ids: string[]) => void;
}) {
  const { card, nodes, actions } = detail;
  const workspace = useContext(WorkspaceContext);
  const [adding, setAdding] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const node = nodes.find((n) => n.id === selected) ?? null;
  const setStage = async (stage: Stage) => {
    setError(null);
    try { onCard(await patchCard(card.id, { stage })); } catch (e) { setError(describeV2Error(e)); }
  };
  return (
    <section aria-label={`Card #${card.number}`} className="flex min-h-0 min-w-0 flex-1 flex-col">
      <header className="flex flex-col gap-1.5 border-b border-border px-4 py-3">
        <div className="flex flex-wrap items-center gap-2">
          <span className="font-mono text-ui text-muted-foreground">#{card.number}</span>
          <h1 className="min-w-0 flex-1 text-[16px] font-semibold">{card.title}</h1>
          <Select aria-label="Etapă" value={card.stage} onChange={(e) => void setStage(e.target.value as Stage)} className="h-7 w-28">
            {STAGES.map((s) => <option key={s} value={s}>{s}</option>)}
          </Select>
          <Button type="button" size="sm" variant="outline" onClick={() => setAdding(true)}><PlusIcon />Nod</Button>
          <EntityActions what={`feature #${card.number} «${card.title}»`} archived={card.archived_at !== null}
            onArchive={async () => { const c = await archiveCard(card.id, card.archived_at !== null); onCard(c); if (c.archived_at) onRemoved?.(card.id); }}
            onDelete={async () => { await deleteCard(card.id); onRemoved?.(card.id); }} />
        </div>
        <div className="flex flex-wrap items-center gap-1.5">
          {card.project && <Pill tone="project">{card.project}</Pill>}
          {card.checkout?.branch && <Pill tone="branch">{card.checkout.branch}</Pill>}
          {card.checkout?.host && <Pill tone="remote">@{card.checkout.host}</Pill>}
        </div>
        {card.summary && <p className="text-ui text-muted-foreground">{card.summary}</p>}
        {error && <p role="alert" className="text-meta text-err">{error}</p>}
      </header>
      <div className="flex min-h-0 flex-1 flex-col overflow-y-auto lg:flex-row lg:overflow-hidden">
        <nav className="shrink-0 border-b border-border lg:w-80 lg:overflow-y-auto lg:border-r lg:border-b-0">
          <TreeNavigator nodes={nodes} selected={selected} onSelect={onSelect} />
          <LineageTree source={{ kind: "card", cardId: card.id }} contextProject={card.project} title="Agenți & subagenți" hideWhenEmpty
            className="border-t border-border" onOpen={(n) => (!codeProject(n, workspace) && n.home?.card_id === card.id ? onSelect(n.home.node_id) : openLineageNode(n, workspace))} />
        </nav>
        <div className="min-w-0 flex-1 lg:overflow-y-auto">
          {node ? (
            <NodeViewer key={node.id} card={card} node={node} nodes={nodes} actions={actions.filter((a) => a.node_id === node.id).sort((a, b) => a.created_at - b.created_at)}
              onSelect={onSelect} onAction={onAction} onNode={onNode} onDeleted={onNodesRemoved} />
          ) : <p className="p-4 text-ui text-muted-foreground">Alege un nod din arbore.</p>}
        </div>
      </div>
      <NewNodeDialog open={adding} cardId={card.id} parent={node} onClose={() => setAdding(false)} onCreated={(n) => { setAdding(false); onNode(n); onSelect(n.id); }} />
    </section>
  );
}

function NewNodeDialog({ open, cardId, parent, onClose, onCreated }: { open: boolean; cardId: string; parent: Node | null; onClose: () => void; onCreated: (n: Node) => void }) {
  const [kind, setKind] = useState<NodeKind>("ticket");
  const [title, setTitle] = useState("");
  const [summary, setSummary] = useState("");
  const [body, setBody] = useState("");
  const [under, setUnder] = useState(true);
  const [error, setError] = useState<string | null>(null);
  const submit = async () => {
    setError(null);
    try {
      onCreated(await createNode(cardId, { kind, title, status: "todo", ...(summary.trim() ? { summary } : {}), ...(body.trim() ? { body_md: body } : {}), ...(under && parent ? { parent_id: parent.id } : {}) }));
      setTitle(""); setSummary(""); setBody("");
    } catch (e) { setError(describeV2Error(e)); }
  };
  return (
    <Dialog open={open} onOpenChange={(o) => { if (!o) onClose(); }}>
      <DialogContent className="sm:max-w-md">
        <form className="flex flex-col gap-3" onSubmit={(e) => { e.preventDefault(); if (title.trim()) void submit(); }}>
          <DialogTitle>Nod nou</DialogTitle>
          <DialogDescription>{parent ? `Selectat: „${parent.title}”` : "La rădăcina cardului."}</DialogDescription>
          <Field label="Tip"><Select value={kind} onChange={(e) => setKind(e.target.value as NodeKind)}>{NODE_KINDS.map((k) => <option key={k} value={k}>{k}</option>)}</Select></Field>
          <Field label="Titlu"><Input value={title} onChange={(e) => setTitle(e.target.value)} required autoFocus /></Field>
          <Field label="Rezumat"><Input value={summary} onChange={(e) => setSummary(e.target.value)} /></Field>
          <Field label="Corp (markdown)"><TextArea value={body} onChange={(e) => setBody(e.target.value)} /></Field>
          {parent && <label className="flex items-center gap-2 text-ui"><input type="checkbox" checked={under} onChange={(e) => setUnder(e.target.checked)} />Copil al nodului selectat</label>}
          {error && <p role="alert" className="text-meta text-err">{error}</p>}
          <Button type="submit" disabled={!title.trim()}>Adaugă</Button>
        </form>
      </DialogContent>
    </Dialog>
  );
}
