import { type FormEvent, useId, useState } from "react";
import { CheckIcon, ChevronRightIcon, EyeOffIcon, ReplyIcon, SendIcon, XIcon } from "lucide-react";
import { compactAge } from "@/lib/activity-age";
import { api, describeError } from "@/lib/api";
import { cardSlug } from "@/lib/board";
import { type Inbox, type InboxItem, overdue, replyProblem, waitKey } from "@/lib/inbox";
import { kindLabel } from "@/lib/status";
import { Button } from "@/components/ui/button";
import { Pill } from "@/components/ui/pill";
import { ProjectTag } from "@/components/ui/tags";

type Action = "approve" | "reply" | "dismiss" | "restore";

const resolve = (item: InboxItem, action: Action, text?: string) =>
  api<{ ok: true }>("inbox/resolve", {}, { id: item.id, since: item.since, action, ...(text === undefined ? {} : { text }) });

const DONE: Record<InboxItem["kind"], Record<Exclude<Action, "restore">, string>> = {
  session: { approve: "Aprobat", reply: "Răspuns trimis", dismiss: "Ascuns până la următoarea întrebare" },
  proposal: { approve: "Card acceptat", reply: "", dismiss: "Card respins" },
};

const TOUCH = "min-h-11 px-3 text-sm";

function InboxCard({ item, now, onDone }: { item: InboxItem; now: number; onDone: (item: InboxItem, action: Exclude<Action, "restore">) => void }) {
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [reply, setReply] = useState<string | null>(null);
  const titleId = useId();
  const session = item.kind === "session";
  const problem = reply === null ? null : replyProblem(reply);
  const act = async (action: Exclude<Action, "restore">, text?: string) => {
    setBusy(true); setError(null);
    try {
      await resolve(item, action, text);
      onDone(item, action);
    } catch (failure) {
      setError(describeError(failure));
      setBusy(false);
    }
  };
  const send = (e: FormEvent) => { e.preventDefault(); if (reply?.trim() && !problem) void act("reply", reply); };
  const href = item.selector ? `/p/${encodeURIComponent(item.selector)}/s/${encodeURIComponent(item.id)}` : item.card ? `/c/${encodeURIComponent(cardSlug(item.card.ref))}` : null;
  const late = overdue(item, now);
  return (
    <li>
      <article aria-labelledby={titleId} className={`flex flex-col gap-2 rounded-md border bg-bg1 p-3 ${session ? "border-l-[3px] border-l-err" : "border-dashed border-line-warn"}`}>
        <div className="flex min-w-0 items-center gap-1.5">
          <Pill tone={session ? "needs" : "proposed"}>{session ? "Așteaptă răspuns" : "Propunere"}</Pill>
          <ProjectTag project={item.project} />
          {item.agent && <span className="truncate text-xs text-muted-foreground">{kindLabel(item.agent)}</span>}
          {session && !item.selector && <Pill tone="remote" className="truncate">@{item.host}</Pill>}
          <span className={`ml-auto shrink-0 font-mono text-xs tabular-nums ${late ? "font-bold text-err" : "text-muted-foreground"}`}>
            {compactAge(item.since, now)}{late && <span className="sr-only"> întârziat</span>}
          </span>
        </div>
        <h2 id={titleId} className="text-[15px] leading-snug font-semibold break-words">
          {href ? <a href={href} className="-my-1 flex min-h-11 items-center gap-1 rounded-sm outline-none hover:underline focus-visible:ring-2 focus-visible:ring-ring"><span className="min-w-0 break-words">{item.title}</span><ChevronRightIcon aria-hidden className="size-4 shrink-0 text-dim" /></a> : item.title}
        </h2>
        {session && item.card && <p className="truncate text-xs text-muted-foreground"><span className="font-mono">{item.card.ref}</span> {item.card.title}</p>}
        {item.ask && <pre aria-label="Întrebarea agentului" tabIndex={0} className="max-h-48 overflow-y-auto rounded-sm border bg-bg0 px-2.5 py-2 font-mono text-xs leading-relaxed break-words whitespace-pre-wrap">{item.ask}</pre>}
        {session && !item.approvable && (
          <p className="text-xs text-muted-foreground">{item.selector ? "Nu am putut citi întrebarea. Deschide sesiunea ca să aprobi." : `Sesiunea rulează pe ${item.host}. Răspunde-i de pe card.`}</p>
        )}
        {error && <p role="alert" className="text-sm text-err">{error}</p>}
        {reply !== null && (
          <form onSubmit={send} className="flex flex-col gap-1.5">
            <div className="flex gap-2">
              <input value={reply} onChange={(e) => setReply(e.target.value)} autoFocus disabled={busy} aria-label={`Răspuns pentru ${item.title}`}
                enterKeyHint="send" placeholder="Răspunsul tău" className="field h-11 min-w-0 flex-1 px-3 text-base" />
              <Button type="submit" disabled={busy || !reply.trim() || !!problem} aria-label="Trimite răspunsul" className="size-11"><SendIcon aria-hidden /></Button>
            </div>
            {problem && <p role="alert" className="text-xs text-err">{problem}</p>}
          </form>
        )}
        <div className="flex flex-wrap gap-2">
          {item.approvable && <Button type="button" variant="ok" disabled={busy} onClick={() => void act("approve")} className={`${TOUCH} flex-1`}><CheckIcon aria-hidden />{session ? "Aprobă" : "Acceptă"}</Button>}
          {item.selector && <Button type="button" variant="outline" disabled={busy} aria-expanded={reply !== null} onClick={() => setReply(reply === null ? "" : null)} className={`${TOUCH} flex-1`}><ReplyIcon aria-hidden />Răspunde</Button>}
          <Button type="button" variant="ghost" disabled={busy} onClick={() => void act("dismiss")} className={TOUCH}>{session ? <EyeOffIcon aria-hidden /> : <XIcon aria-hidden />}{session ? "Ascunde" : "Respinge"}</Button>
        </div>
      </article>
    </li>
  );
}

export function InboxPage({ inbox, items, now, stale, onAnswered, onRestored }: {
  inbox: Inbox | null;
  /** The items still open here, in the gateway's order. */
  items: InboxItem[];
  /** When the list was read, which the ages count to. */
  now: number;
  stale: boolean;
  onAnswered: (item: InboxItem) => void;
  onRestored: (item: InboxItem) => void;
}) {
  const [last, setLast] = useState<{ item: InboxItem; text: string; undo: boolean } | null>(null);
  const done = (item: InboxItem, action: Exclude<Action, "restore">) => {
    setLast({ item, text: `${DONE[item.kind][action]}: ${item.title}`, undo: item.kind === "session" && action === "dismiss" });
    onAnswered(item);
  };
  const undo = async (item: InboxItem) => {
    try {
      await resolve(item, "restore");
      setLast(null);
      onRestored(item);
    } catch (failure) {
      setLast({ item, text: describeError(failure), undo: true });
    }
  };
  const empty = !stale && !inbox?.partial;
  return (
    <section aria-labelledby="inbox-title" className="flex min-h-0 flex-1 flex-col">
      <header className="flex min-h-12 shrink-0 items-center gap-2 border-b px-3.5">
        <h1 id="inbox-title" className="text-[15px] font-semibold">Decizii în așteptare</h1>
        {inbox && <span className="font-mono text-sm text-muted-foreground tabular-nums">{items.length}</span>}
        {!!inbox?.hidden && <span className="ml-auto text-xs text-muted-foreground">{inbox.hidden === 1 ? "1 ascunsă" : `${inbox.hidden} ascunse`}</span>}
      </header>
      {last && (
        <div role="status" className="flex min-h-11 shrink-0 items-center gap-2 border-b bg-bg1 pl-3.5 text-sm">
          <span className="min-w-0 flex-1 truncate">{last.text}</span>
          {last.undo && <Button type="button" variant="link" className="min-h-11 px-3 text-sm" onClick={() => void undo(last.item)}>Anulează</Button>}
        </div>
      )}
      {stale && <p role="alert" className="shrink-0 border-b px-3.5 py-2 text-sm">Lista nu a putut fi citită. Se reîncearcă.</p>}
      {inbox?.partial && !stale && <p role="alert" className="shrink-0 border-b px-3.5 py-2 text-sm">Boardul nu răspunde. Lipsesc propunerile și sesiunile de pe alte mașini.</p>}
      <div className="min-h-0 flex-1 overflow-y-auto px-3.5 py-3 pb-[max(0.75rem,env(safe-area-inset-bottom))]">
        {!inbox && !stale && <p aria-busy="true" className="py-10 text-center text-sm text-muted-foreground">Se încarcă…</p>}
        {inbox && items.length === 0 && empty && <p className="py-10 text-center text-sm text-muted-foreground">Niciun agent nu te așteaptă.</p>}
        <ul className="mx-auto flex max-w-2xl flex-col gap-3">
          {items.map((item) => <InboxCard key={waitKey(item)} item={item} now={now} onDone={done} />)}
        </ul>
      </div>
    </section>
  );
}
