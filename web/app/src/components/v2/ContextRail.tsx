import { BotIcon } from "lucide-react";
import { Button } from "@/components/ui/button";
import type { CardDetail } from "@/lib/v2-api";
import { NodeStatusDot } from "./bits";

export function ContextRail({ detail, onSelect, onSpawn }: { detail: CardDetail; onSelect: (id: string) => void; onSpawn: (role: string) => void }) {
  const decisions = detail.nodes.filter((n) => n.kind === "decision");
  const tickets = detail.nodes.filter((n) => n.kind === "ticket");
  const done = tickets.filter((t) => t.status === "done").length;
  const list = (items: typeof decisions, empty: string) => items.length ? (
    <ul className="flex flex-col gap-0.5">
      {items.map((n) => (
        <li key={n.id}>
          <button type="button" onClick={() => onSelect(n.id)} className="flex w-full items-center gap-1.5 rounded-sm px-1.5 py-1 text-left text-ui hover:bg-bg2">
            <NodeStatusDot status={n.status} /><span className="truncate">{n.title}</span>
          </button>
        </li>
      ))}
    </ul>
  ) : <p className="px-1.5 text-meta text-muted-foreground">{empty}</p>;
  return (
    <aside aria-label="Context card" className="flex min-h-0 w-72 shrink-0 flex-col gap-4 overflow-y-auto border-l border-border bg-sidebar p-3">
      <section className="flex flex-col gap-1">
        <h2 className="text-meta font-semibold text-muted-foreground">Decizii ({decisions.length})</h2>
        {list(decisions, "Nicio decizie.")}
      </section>
      <section className="flex flex-col gap-1">
        <h2 className="text-meta font-semibold text-muted-foreground">Tickete ({done}/{tickets.length} gata)</h2>
        {list(tickets, "Niciun ticket.")}
      </section>
      <section className="flex flex-col gap-1.5">
        <h2 className="text-meta font-semibold text-muted-foreground">Agenți</h2>
        <Button type="button" size="sm" variant="hud" onClick={() => onSpawn("orchestrator")}><BotIcon />Orchestrator</Button>
        <Button type="button" size="sm" variant="outline" onClick={() => onSpawn("worker")}><BotIcon />Worker</Button>
      </section>
    </aside>
  );
}
