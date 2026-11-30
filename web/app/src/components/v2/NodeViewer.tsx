import { useState } from "react";
import { BrainIcon, CheckIcon, SendIcon } from "lucide-react";
import { Button } from "@/components/ui/button";
import { Pill } from "@/components/ui/pill";
import { Markdown } from "@/components/Markdown";
import { cn } from "@/lib/utils";
import {
  type Card, type Node, type NodeAction, type NodeStatus, approveSession, deleteNode, describeV2Error, patchNode, postNodeAction, sendToSession,
} from "@/lib/v2-api";
import { HtmlBridgeFrame } from "./HtmlBridgeFrame";
import { KindBadge, NodeStatusDot, TextArea, when } from "./bits";
import { EntityActions } from "./EntityActions";

export interface NodeViewProps {
  card: Card;
  node: Node;
  nodes: Node[];
  onSelect: (id: string) => void;
  onAction: (action: NodeAction) => void;
  onNode: (node: Node) => void;
}

const TICKET_STATUSES: NodeStatus[] = ["todo", "doing", "review", "done"];

function Tabs<T extends string>({ value, options, onChange }: { value: T; options: [T, string][]; onChange: (v: T) => void }) {
  return (
    <div role="tablist" className="inline-flex rounded-sm border border-edge bg-bg1 p-0.5">
      {options.map(([key, label]) => (
        <button key={key} type="button" role="tab" aria-selected={value === key} onClick={() => onChange(key)}
          className={cn("rounded-xs px-2 py-0.5 text-meta", value === key ? "bg-sel2 text-foreground" : "text-muted-foreground hover:text-foreground")}>
          {label}
        </button>
      ))}
    </div>
  );
}

const Json = ({ value }: { value: unknown }) => (
  <pre className="max-h-[60dvh] overflow-auto rounded-md border border-border bg-bg0 p-3 font-mono text-[12px] leading-relaxed">{JSON.stringify(value, null, 2)}</pre>
);

const Body = ({ node }: { node: Node }) => node.body_md ? <Markdown text={node.body_md} /> : <p className="text-ui text-muted-foreground">{node.summary || "Fără conținut."}</p>;

function Frame({ node, onAction, onSelect }: NodeViewProps) {
  return node.artifact_url
    ? <HtmlBridgeFrame nodeId={node.id} src={node.artifact_url} title={node.title} onAction={onAction} onNav={onSelect} />
    : <Body node={node} />;
}

function PlanView(props: NodeViewProps) {
  const { node } = props;
  const [tab, setTab] = useState<"md" | "json" | "html">(node.artifact_url ? "html" : "md");
  const options: ["md" | "json" | "html", string][] = [["md", "Markdown"], ["json", "Structurat"]];
  if (node.artifact_url) options.push(["html", "HTML interactiv"]);
  return (
    <div className="flex flex-col gap-2">
      <Tabs value={tab} options={options} onChange={setTab} />
      {tab === "md" && <Body node={node} />}
      {tab === "json" && <Json value={node.data_json ?? {}} />}
      {tab === "html" && <Frame {...props} />}
    </div>
  );
}

function ChildList({ node, nodes, onSelect }: NodeViewProps) {
  const kids = nodes.filter((n) => n.parent_id === node.id).sort((a, b) => a.seq - b.seq);
  if (!kids.length) return null;
  return (
    <ul className="flex flex-col gap-1">
      {kids.map((k) => (
        <li key={k.id}>
          <button type="button" onClick={() => onSelect(k.id)} className="flex w-full items-center gap-1.5 rounded-sm border border-border bg-bg1 px-2 py-1.5 text-left text-ui hover:bg-bg2">
            <NodeStatusDot status={k.status} /><KindBadge kind={k.kind} /><span className="truncate">{k.title}</span>
          </button>
        </li>
      ))}
    </ul>
  );
}

function TicketView(props: NodeViewProps) {
  const { node, onNode } = props;
  const [error, setError] = useState<string | null>(null);
  const setStatus = async (status: NodeStatus) => {
    setError(null);
    try { onNode(await patchNode(node.id, { status })); } catch (e) { setError(describeV2Error(e)); }
  };
  return (
    <div className="flex flex-col gap-3">
      <div role="radiogroup" aria-label="Status ticket" className="flex flex-wrap gap-1">
        {TICKET_STATUSES.map((s) => (
          <Button key={s} type="button" size="sm" variant={node.status === s ? "secondary" : "outline"} role="radio" aria-checked={node.status === s} onClick={() => void setStatus(s)}>{s}</Button>
        ))}
      </div>
      {error && <p role="alert" className="text-meta text-err">{error}</p>}
      <Body node={node} />
      <ChildList {...props} />
    </div>
  );
}

function DecisionView({ node }: NodeViewProps) {
  const memory = node.data_json?.memory_id;
  return (
    <div className="rounded-md border border-special/40 bg-tint-special p-3">
      <div className="mb-2 flex items-center gap-2">
        <span className="text-ui font-semibold text-special">Decizie</span>
        {memory ? <Pill tone="review"><BrainIcon className="size-3" />memorie</Pill> : null}
      </div>
      <p className="mb-2 text-[14px] font-medium">{node.title}</p>
      <Body node={node} />
    </div>
  );
}

function SessionView({ card, node }: NodeViewProps) {
  const [text, setText] = useState("");
  const [note, setNote] = useState<string | null>(null);
  const id = node.session_id;
  const model = typeof node.data_json?.model === "string" && node.data_json.model ? node.data_json.model : "model implicit";
  const effort = typeof node.data_json?.effort === "string" && node.data_json.effort ? node.data_json.effort : null;
  const run = async (fn: () => Promise<unknown>, ok: string) => {
    setNote(null);
    try { await fn(); setNote(ok); } catch (e) { setNote(describeV2Error(e)); }
  };
  return (
    <div className="flex flex-col gap-3">
      <div className="flex flex-wrap items-center gap-2 text-ui">
        <NodeStatusDot status={node.status} /><span>{node.status}</span>
        <Pill tone="branch">{model}{effort ? ` · ${effort}` : ""}</Pill>
        {id && <Pill tone="remote">{node.session_host ? `@${node.session_host} · ` : ""}{id}</Pill>}
      </div>
      <Body node={node} />
      {id ? (
        <form className="flex flex-col gap-2" onSubmit={(e) => { e.preventDefault(); if (text.trim()) void run(() => sendToSession(id, { text, project: card.project }), "Trimis").then(() => setText("")); }}>
          <TextArea value={text} onChange={(e) => setText(e.target.value)} placeholder="Mesaj către agent…" aria-label="Mesaj către agent" />
          <div className="flex gap-2">
            <Button type="submit" size="sm" disabled={!text.trim()}><SendIcon />Trimite</Button>
            <Button type="button" size="sm" variant="ok" onClick={() => void run(() => approveSession(id, card.project), "Aprobat")}><CheckIcon />Aprobă</Button>
            {note && <span role="status" className="self-center text-meta text-muted-foreground">{note}</span>}
          </div>
        </form>
      ) : <p className="text-meta text-muted-foreground">Sesiunea nu are încă un id.</p>}
    </div>
  );
}

function LinkView({ node }: NodeViewProps) {
  const url = typeof node.data_json?.url === "string" ? node.data_json.url : node.artifact_url;
  return (
    <div className="flex flex-col gap-2">
      {url && /^(https?:\/\/|\/)/.test(url) && <a href={url} target="_blank" rel="noopener noreferrer" className="break-all text-ui text-primary underline">{url}</a>}
      <Body node={node} />
    </div>
  );
}

function FallbackView({ node }: NodeViewProps) {
  return (
    <div className="flex flex-col gap-2">
      <Body node={node} />
      {node.data_json && Object.keys(node.data_json).length > 0 && <Json value={node.data_json} />}
    </div>
  );
}

const RENDERERS: Record<string, (props: NodeViewProps) => React.ReactNode> = {
  plan: PlanView,
  ticket: TicketView,
  decision: DecisionView,
  recap: Frame,
  diagram: Frame,
  prototype: Frame,
  session: SessionView,
  link: LinkView,
  e2e: FallbackView,
  note: FallbackView,
};

function ActionFeed({ node, actions, onAction }: { node: Node; actions: NodeAction[]; onAction: (a: NodeAction) => void }) {
  const [text, setText] = useState("");
  const [error, setError] = useState<string | null>(null);
  const comment = async () => {
    setError(null);
    try { onAction((await postNodeAction(node.id, { type: "comment", payload: { text } })).action); setText(""); }
    catch (e) { setError(describeV2Error(e)); }
  };
  return (
    <section aria-label="Acțiuni" className="flex flex-col gap-2 border-t border-border pt-3">
      <h3 className="text-meta font-semibold text-muted-foreground">Acțiuni ({actions.length})</h3>
      <ul className="flex flex-col gap-1">
        {actions.map((a) => (
          <li key={a.id} className="flex items-baseline gap-2 text-ui">
            <Pill tone={a.type === "approve" ? "done" : a.type === "reject" ? "needs" : "neutral"}>{a.type}</Pill>
            <span className="min-w-0 flex-1 truncate">{String(a.payload.text ?? a.payload.label ?? (Object.keys(a.payload).length ? JSON.stringify(a.payload) : ""))}</span>
            <span className="shrink-0 font-mono text-tag text-muted-foreground">{a.actor} · {when(a.created_at)}</span>
          </li>
        ))}
      </ul>
      <form className="flex gap-2" onSubmit={(e) => { e.preventDefault(); if (text.trim()) void comment(); }}>
        <input value={text} onChange={(e) => setText(e.target.value)} placeholder="Comentariu…" aria-label="Comentariu" className="field h-8 min-w-0 flex-1 px-2 text-ui" />
        <Button type="submit" size="sm" variant="outline" disabled={!text.trim()}>Comentează</Button>
      </form>
      {error && <p role="alert" className="text-meta text-err">{error}</p>}
    </section>
  );
}

export function NodeViewer(props: NodeViewProps & { actions: NodeAction[]; onDeleted?: (ids: string[]) => void }) {
  const { node, nodes, actions, onAction, onDeleted } = props;
  const [view, setView] = useState<"human" | "agent">("human");
  const Renderer = RENDERERS[node.kind] ?? FallbackView;
  const outline = { node, children: nodes.filter((n) => n.parent_id === node.id).map(({ id, kind, status, title, summary }) => ({ id, kind, status, title, summary })) };
  return (
    <article className="flex min-w-0 flex-col gap-3 p-3">
      <header className="flex flex-wrap items-center gap-2">
        <KindBadge kind={node.kind} />
        <NodeStatusDot status={node.status} />
        <h2 className="min-w-0 flex-1 text-[15px] font-semibold">{node.title}</h2>
        <Tabs value={view} options={[["human", "Human"], ["agent", "Agent JSON"]]} onChange={setView} />
        <EntityActions what={`nodul ${node.kind} «${node.title}»`} onDelete={async () => onDeleted?.((await deleteNode(node.id)).deleted)} />
      </header>
      {node.summary && view === "human" && <p className="text-ui text-muted-foreground">{node.summary}</p>}
      {view === "agent" ? <Json value={outline} /> : <Renderer {...props} />}
      <ActionFeed node={node} actions={actions} onAction={onAction} />
    </article>
  );
}
