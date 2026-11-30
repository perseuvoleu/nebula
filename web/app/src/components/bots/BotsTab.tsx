import { useCallback, useEffect, useState } from "react";
import { ArrowLeftIcon, PencilIcon, PlayIcon, PlusIcon } from "lucide-react";
import { Button } from "@/components/ui/button";
import { Pill } from "@/components/ui/pill";
import { StatusDot } from "@/components/ui/status-dot";
import { ConversationView } from "@/components/ConversationView";
import { CLOSE_ACTIVE_EVENT, ConfirmDialog, type ConfirmTarget, EntityActions } from "@/components/v2/EntityActions";
import { when } from "@/components/v2/bits";
import { useConversation } from "@/lib/conversation";
import {
  type Automation, type Bot, type BotDetail, NOTIFY_LABEL, type Run, type RunStatus, archiveBot, botAvatar, botProject, deleteAutomation, deleteBot,
  getBot, listBots, patchAutomation, runAutomation, scheduleLabel, sendBotChat,
} from "@/lib/bots";
import type { Dot } from "@/lib/status";
import { BOT_TABS, type BotTab } from "@/lib/route";
import { cn } from "@/lib/utils";
import { deleteMemory, describeV2Error } from "@/lib/v2-api";
import { type V2Event, useV2Events } from "@/lib/v2-sse";
import { AutomationDialog } from "./AutomationDialog";
import { BotDialog } from "./BotDialog";
import { BrowserView } from "./BrowserView";

const RUN_DOT: Record<RunStatus, Dot> = { running: "running", ok: "done", failed: "needs" };
const RUN_LABEL: Record<RunStatus, string> = { running: "rulează", ok: "ok", failed: "eșuat" };
const TAB_LABEL: Record<BotTab, string> = { chat: "Chat", automations: "Automatizări", runs: "Rulări", memory: "Memorie", browser: "Browser" };
const BOT_EVENT = /^(bot|automation|run|memory)\./;

const rowCls = (selected: boolean) => cn(
  "flex w-full min-w-0 cursor-pointer items-center gap-2 border-l-2 px-2 py-1.5 text-left outline-none focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-inset",
  selected ? "border-l-primary bg-sel2" : "border-l-transparent hover:bg-bg1",
);

function Avatar({ bot, size = "size-7" }: { bot: Bot; size?: string }) {
  return <img src={botAvatar(bot)} alt="" className={cn("shrink-0 rounded-sm border border-edge bg-bg1", size)} />;
}

export function BotsTab({ botId, botTab, phone, onOpen }: {
  botId: string | null;
  botTab: BotTab;
  phone: boolean;
  onOpen: (botId: string | null, tab?: BotTab) => void;
}) {
  const [bots, setBots] = useState<Bot[]>([]);
  const [lastRun, setLastRun] = useState<Record<string, Run | undefined>>({});
  const [detail, setDetail] = useState<BotDetail | null>(null);
  const [loaded, setLoaded] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [creating, setCreating] = useState(false);
  const [confirm, setConfirm] = useState<ConfirmTarget | null>(null);

  const refresh = useCallback(() => {
    listBots().then(async (r) => {
      const live = r.items.filter((b) => !b.archived_at);
      setBots(live);
      setLoaded(true);
      setError(null);
      const details = await Promise.allSettled(live.map((b) => getBot(b.id)));
      setLastRun(Object.fromEntries(details.flatMap((d) => d.status === "fulfilled" ? [[d.value.bot.id, d.value.runs[0]]] : [])));
    }).catch((e) => { setLoaded(true); setError(describeV2Error(e)); });
  }, []);
  const load = useCallback((id: string) => {
    getBot(id).then((d) => { setDetail(d); setLastRun((cur) => ({ ...cur, [id]: d.runs[0] })); }).catch((e) => setError(describeV2Error(e)));
  }, []);
  useEffect(() => { refresh(); }, [refresh]);
  useEffect(() => { if (botId) load(botId); }, [botId, load]);
  useV2Events(useCallback((event: V2Event) => {
    if (!BOT_EVENT.test(event.type)) return;
    const data = event.data as { id?: string } | null;
    if (event.type === "bot.deleted" && data?.id === botId) onOpen(null);
    refresh();
    if (botId) load(botId);
  }, [refresh, load, botId, onOpen]));

  const removeTarget = useCallback((bot: Bot): ConfirmTarget => ({
    what: `botul «${bot.name}»`, primary: "archive",
    onArchive: async () => { await archiveBot(bot.id); onOpen(null); refresh(); },
    onDelete: async () => { await deleteBot(bot.id); onOpen(null); refresh(); },
  }), [onOpen, refresh]);
  useEffect(() => {
    const onClose = (e: Event) => {
      if (!detail || detail.bot.id !== botId) return;
      e.preventDefault();
      setConfirm(removeTarget(detail.bot));
    };
    window.addEventListener(CLOSE_ACTIVE_EVENT, onClose);
    return () => window.removeEventListener(CLOSE_ACTIVE_EVENT, onClose);
  }, [detail, botId, removeTarget]);

  const current = detail && detail.bot.id === botId ? detail : null;
  const list = (
    <aside aria-label="Boți" className="flex min-h-0 w-[270px] shrink-0 flex-col border-r bg-bg0 max-md:w-full max-md:flex-1 max-md:border-r-0">
      <div className="flex h-[26px] shrink-0 items-center gap-1.5 border-b bg-bg1 px-2">
        <span className="text-primary">◉</span>
        <span className="text-[10px] font-semibold tracking-[0.06em] text-dim uppercase">Boți</span>
        <span className="text-[10px] font-semibold text-muted-foreground tabular-nums">{bots.length}</span>
        <span className="flex-1" />
        <button type="button" onClick={() => setCreating(true)} className="inline-flex items-center gap-0.5 rounded-xs px-1.5 py-0.5 text-[10px] text-primary outline-none hover:bg-bg2 focus-visible:ring-1 focus-visible:ring-ring">
          <PlusIcon className="size-3" />Bot
        </button>
      </div>
      {error && <p role="alert" className="border-b border-line-err bg-tint-need px-2 py-1 text-[10.5px] text-err">{error}</p>}
      <ul className="min-h-0 flex-1 overflow-y-auto">
        {bots.map((b) => {
          const run = lastRun[b.id];
          return (
            <li key={b.id} className="group flex items-center pr-1">
              <button type="button" onClick={() => onOpen(b.id)} aria-current={botId === b.id ? "true" : undefined} className={rowCls(botId === b.id)}>
                <Avatar bot={b} />
                <span className="flex min-w-0 flex-1 flex-col">
                  <span className="truncate font-semibold text-foreground">{b.name}</span>
                  <span className="truncate text-[10.5px] text-dim">{b.job}</span>
                </span>
                {run ? (
                  <span className="inline-flex shrink-0 items-center gap-1 text-[10px] text-dim" title={`Ultima rulare: ${RUN_LABEL[run.status]} · ${when(run.started_at)}`}>
                    <StatusDot dot={RUN_DOT[run.status]} label={null} className="size-1.5" />{RUN_LABEL[run.status]}
                  </span>
                ) : <span className="shrink-0 text-[10px] text-dim">—</span>}
              </button>
            </li>
          );
        })}
      </ul>
      {loaded && bots.length === 0 && !error && (
        <div className="flex flex-col items-start gap-2 p-3 text-ui text-muted-foreground">
          <p>Niciun bot încă. Un bot are job-ul lui, un chat permanent și automatizări programate.</p>
          <Button type="button" size="sm" onClick={() => setCreating(true)}><PlusIcon />Bot nou</Button>
        </div>
      )}
    </aside>
  );
  const page = current ? (
    <BotPage key={current.bot.id} detail={current} tab={botTab} onTab={(t) => onOpen(current.bot.id, t)} onBack={phone ? () => onOpen(null) : undefined}
      onChanged={() => load(current.bot.id)} remove={removeTarget(current.bot)} />
  ) : botId ? <p aria-busy="true" className="p-4 text-dim">Se încarcă…</p> : (
    <p className="p-4 text-dim">Alege un bot din listă sau creează unul.</p>
  );

  return (
    <div className="flex min-h-0 flex-1 font-mono text-[11.5px] leading-[1.35]">
      {phone ? (botId ? page : list) : <>{list}<div className="flex min-h-0 min-w-0 flex-1 flex-col">{page}</div></>}
      <BotDialog open={creating} onOpenChange={setCreating} onCreated={(bot) => { setCreating(false); refresh(); onOpen(bot.id); }} />
      <ConfirmDialog target={confirm} onClose={() => setConfirm(null)} />
    </div>
  );
}

function BotPage({ detail, tab, onTab, onBack, onChanged, remove }: {
  detail: BotDetail;
  tab: BotTab;
  onTab: (tab: BotTab) => void;
  onBack?: () => void;
  onChanged: () => void;
  remove: ConfirmTarget;
}) {
  const { bot } = detail;
  return (
    <section aria-label={`Bot ${bot.name}`} className="flex min-h-0 min-w-0 flex-1 flex-col">
      <header className="flex shrink-0 flex-wrap items-center gap-2 border-b px-3 py-2">
        {onBack && (
          <button type="button" onClick={onBack} aria-label="Înapoi" className="-ml-1 inline-flex size-8 items-center justify-center rounded-xs outline-none focus-visible:ring-2 focus-visible:ring-ring">
            <ArrowLeftIcon aria-hidden className="size-4" />
          </button>
        )}
        <Avatar bot={bot} size="size-9" />
        <div className="flex min-w-0 flex-1 flex-col">
          <h1 className="truncate font-sans text-[15px] font-semibold">{bot.name}</h1>
          <p className="truncate text-[10.5px] text-dim">{bot.job}</p>
        </div>
        <Pill tone="branch">{bot.kind}{bot.model ? ` · ${bot.model}` : ""}{bot.effort ? ` · ${bot.effort}` : ""}</Pill>
        {bot.projects.map((p) => <Pill key={p} tone="project">{p}</Pill>)}
        <EntityActions what={remove.what} onArchive={remove.onArchive} onDelete={remove.onDelete} />
      </header>
      <div role="tablist" aria-label="Secțiuni bot" className="flex h-[26px] shrink-0 items-center gap-0.5 overflow-x-auto border-b bg-bg1 px-1 max-md:h-10">
        {BOT_TABS.map((t) => (
          <button key={t} type="button" role="tab" aria-selected={tab === t} onClick={() => onTab(t)}
            className={cn("inline-flex h-full shrink-0 items-center gap-1 border-b-2 px-2 text-[10.5px] font-semibold outline-none focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-inset",
              tab === t ? "border-primary text-foreground" : "border-transparent text-dim hover:text-foreground")}>
            {TAB_LABEL[t]}
            {t === "automations" && <span className="text-[9.5px] text-muted-foreground tabular-nums">{detail.automations.length}</span>}
            {t === "memory" && <span className="text-[9.5px] text-muted-foreground tabular-nums">{detail.memories.length}</span>}
          </button>
        ))}
      </div>
      <div role="tabpanel" aria-label={TAB_LABEL[tab]} className="flex min-h-0 flex-1 flex-col overflow-y-auto">
        {tab === "chat" && <BotChat bot={bot} onStarted={onChanged} />}
        {tab === "automations" && <Automations botId={bot.id} automations={detail.automations} onChanged={onChanged} onRuns={() => onTab("runs")} />}
        {tab === "runs" && <Runs bot={bot} runs={detail.runs} automations={detail.automations} />}
        {tab === "memory" && <Memories detail={detail} onChanged={onChanged} />}
        {tab === "browser" && <BrowserView botId={bot.id} />}
      </div>
    </section>
  );
}

function BotChat({ bot, onStarted }: { bot: Bot; onStarted: () => void }) {
  const project = botProject(bot);
  const { state, controller } = useConversation(bot.chat_session_id ? project : null, bot.chat_session_id);
  if (bot.chat_session_id) {
    return (
      <div className="flex min-h-0 flex-1 flex-col font-sans text-base leading-normal">
        {state && controller && (
          <ConversationView key={`${project}/${bot.chat_session_id}`} project={project} row={null} state={state} controller={controller} chrome={null}
            deliver={(text) => sendBotChat(bot.id, text)} />
        )}
      </div>
    );
  }
  return <FirstMessage bot={bot} onStarted={onStarted} />;
}

/** A bot whose chat session is gone: the first message restarts it server-side. */
function FirstMessage({ bot, onStarted }: { bot: Bot; onStarted: () => void }) {
  const [text, setText] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const send = async () => {
    setBusy(true); setError(null);
    try { await sendBotChat(bot.id, text); setText(""); onStarted(); }
    catch (e) { setError(e instanceof Error ? e.message : String(e)); }
    finally { setBusy(false); }
  };
  return (
    <form className="m-auto flex w-full max-w-xl flex-col gap-2 p-4" onSubmit={(e) => { e.preventDefault(); if (text.trim() && !busy) void send(); }}>
      <p className="text-muted-foreground">{bot.name} nu are încă o sesiune de chat. Primul mesaj o pornește.</p>
      <textarea value={text} onChange={(e) => setText(e.target.value)} aria-label={`Mesaj către ${bot.name}`} placeholder={`Scrie-i lui ${bot.name}…`}
        className="field min-h-20 w-full resize-y px-2 py-1.5 text-ui" />
      {error && <p role="alert" className="text-meta text-err">{error}</p>}
      <Button type="submit" size="sm" className="self-end" disabled={busy || !text.trim()}>{busy ? "Se pornește…" : "Trimite ↑"}</Button>
    </form>
  );
}

function Automations({ botId, automations, onChanged, onRuns }: { botId: string; automations: Automation[]; onChanged: () => void; onRuns: () => void }) {
  const [editing, setEditing] = useState<Automation | "new" | null>(null);
  const [note, setNote] = useState<string | null>(null);
  const act = async (fn: () => Promise<unknown>, ok?: string) => {
    setNote(null);
    try { await fn(); if (ok) setNote(ok); onChanged(); } catch (e) { setNote(describeV2Error(e)); }
  };
  const target = editing === "new" ? null : editing;
  return (
    <div className="flex flex-col gap-2 p-3">
      <div className="flex items-center gap-2">
        <Button type="button" size="sm" onClick={() => setEditing("new")}><PlusIcon />Automatizare</Button>
        {note && <span role="status" className="text-meta text-muted-foreground">{note}</span>}
      </div>
      {automations.length === 0 ? <p className="text-dim">Nicio automatizare. Adaugă un prompt și un program (ex.: zilnic la 09:00).</p> : (
        <ul className="flex flex-col divide-y rounded-sm border">
          {automations.map((a) => (
            <li key={a.id} className={cn("flex flex-wrap items-center gap-2 px-2 py-1.5", !a.enabled && "opacity-60")}>
              <label className="inline-flex items-center" title={a.enabled ? "Activă" : "Oprită"}>
                <input type="checkbox" checked={a.enabled} aria-label={`${a.enabled ? "Oprește" : "Pornește"} «${a.title}»`}
                  onChange={(e) => void act(() => patchAutomation(a.id, { enabled: e.target.checked }))} />
              </label>
              <div className="flex min-w-0 flex-1 flex-col">
                <span className="truncate font-semibold text-foreground">{a.title}</span>
                <span className="truncate text-[10.5px] text-dim">
                  {scheduleLabel(a.schedule)} · notificare {NOTIFY_LABEL[a.notify]}
                  {a.enabled && a.next_run_at ? ` · următoarea ${when(a.next_run_at)}` : ""}
                  {a.last_run_at ? ` · ultima ${when(a.last_run_at)}` : ""}
                </span>
              </div>
              <Button type="button" size="xs" variant="outline" onClick={() => void act(async () => { await runAutomation(a.id); onRuns(); }, "Pornit")}><PlayIcon />Rulează acum</Button>
              <Button type="button" size="icon-xs" variant="ghost" aria-label={`Editează «${a.title}»`} onClick={() => setEditing(a)}><PencilIcon /></Button>
              <EntityActions what={`automatizarea «${a.title}»`} onDelete={async () => { await deleteAutomation(a.id); onChanged(); }} />
            </li>
          ))}
        </ul>
      )}
      <AutomationDialog key={target?.id ?? "new"} botId={botId} automation={target} open={editing !== null}
        onOpenChange={(o) => { if (!o) setEditing(null); }} onSaved={() => { setEditing(null); onChanged(); }} />
    </div>
  );
}

function Runs({ bot, runs, automations }: { bot: Bot; runs: Run[]; automations: Automation[] }) {
  const title = (r: Run) => automations.find((a) => a.id === r.automation_id)?.title ?? (r.automation_id ? "automatizare ștearsă" : "manual");
  if (runs.length === 0) return <p className="p-3 text-dim">Nicio rulare încă.</p>;
  return (
    <ul className="flex flex-col divide-y">
      {runs.map((r) => (
        <li key={r.id} className="flex flex-col gap-0.5 px-3 py-1.5">
          <div className="flex items-center gap-2">
            <StatusDot dot={RUN_DOT[r.status]} label={RUN_LABEL[r.status]} className="size-1.5" />
            <span className="font-semibold text-foreground">{title(r)}</span>
            <span className="text-[10.5px] text-dim">{RUN_LABEL[r.status]} · {when(r.started_at)}{r.finished_at ? ` · ${Math.max(1, Math.round((r.finished_at - r.started_at) / 60000))} min` : ""}</span>
            {r.notify && <Pill tone="next">notificat</Pill>}
            <span className="flex-1" />
            {r.session_id && <a href={`/p/${encodeURIComponent(botProject(bot))}/s/${encodeURIComponent(r.session_id)}`} className="text-[10.5px] text-primary hover:underline">sesiunea ↗</a>}
          </div>
          {r.summary && <p className="text-ui whitespace-pre-wrap text-muted-foreground">{r.summary}</p>}
        </li>
      ))}
    </ul>
  );
}

function Memories({ detail, onChanged }: { detail: BotDetail; onChanged: () => void }) {
  const items = detail.memories.filter((m) => m.status === "active");
  if (items.length === 0) return <p className="p-3 text-dim">Botul nu a salvat nimic încă. Scrie cu <code>nh mem add --bot {detail.bot.slug}</code>.</p>;
  return (
    <ul className="flex flex-col divide-y">
      {items.map((m) => (
        <li key={m.id} className="group flex items-start gap-2 px-3 py-1.5">
          <Pill tone="neutral" className="mt-px">{m.kind}</Pill>
          <div className="flex min-w-0 flex-1 flex-col">
            <span className="font-semibold text-foreground">{m.title}</span>
            {m.body && <span className="text-ui whitespace-pre-wrap text-muted-foreground">{m.body}</span>}
          </div>
          <span className="shrink-0 text-[10px] text-dim">{when(m.updated_at)}</span>
          <EntityActions what={`memoria «${m.title}»`} onDelete={async () => { await deleteMemory(m.id); onChanged(); }} />
        </li>
      ))}
    </ul>
  );
}
