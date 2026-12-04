// Mounted with key={project/session} by the shell, so draft/terminal state resets per session without effects.
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { ArrowLeftIcon, ExternalLinkIcon, RefreshCwIcon, TerminalIcon } from "lucide-react";
import { useStickToBottomContext } from "use-stick-to-bottom";
import { Conversation, ConversationContent, ConversationScrollButton } from "@/components/ai-elements/conversation";
import { Button } from "@/components/ui/button";
import { Select, SelectContent, SelectGroup, SelectItem, SelectLabel, SelectSeparator, SelectTrigger, SelectValue } from "@/components/ui/select";
import { api, describeError } from "@/lib/api";
import type { Attempt, ConversationController, ConversationState } from "@/lib/conversation";
import { draftKey, getDraft, setDraft } from "@/lib/drafts";
import { echoWatch } from "@/lib/echo";
import { livePreview } from "@/lib/live-preview";
import { formatTime, kindLabel, sessionDot, statusLabel } from "@/lib/status";
import { StatusDot } from "@/components/ui/status-dot";
import { BranchTag } from "@/components/ui/tags";
import type { ModelRow, SessionRow } from "@/lib/types";
import { Composer } from "./Composer";
import { MessageItem } from "./MessageItem";
import { TerminalKeys } from "./TerminalKeys";
import { TerminalView } from "./TerminalView";
import { sessionKey } from "@/lib/session-list";
import { SessionTabs } from "./SessionTabs";

const ATTEMPT_LABEL: Record<Attempt["state"], string> = {
  sending: "Se trimite…",
  accepted: "Acceptat de Nebula · așteaptă confirmarea în istoric",
  uncertain: "Livrare incertă",
  failed: "Trimiterea a eșuat",
};

function PendingAttempt({ attempt, onDismiss, onRetry, snapshotOnly = false }: { attempt: Attempt; onDismiss: () => void; onRetry: () => void; snapshotOnly?: boolean }) {
  return (
    <article className="flex flex-col items-end gap-1" data-attempt={attempt.state} aria-live="polite">
      <div className="max-w-[min(85%,72ch)] rounded-lg rounded-br-sm border border-dashed border-line-info bg-sel2 px-4 py-2.5 text-[15px] leading-relaxed whitespace-pre-wrap break-words text-foreground">
        {attempt.text}
      </div>
      <div className="flex flex-wrap items-center justify-end gap-2 px-1 text-[11px] text-muted-foreground">
        <span>{snapshotOnly && attempt.state === "accepted" ? "Trimis către sesiune · din acest browser" : ATTEMPT_LABEL[attempt.state]}{attempt.error ? ` · ${attempt.error}` : ""}</span>
        {snapshotOnly && attempt.state === "accepted" && <Button type="button" size="xs" variant="ghost" onClick={onDismiss}>Ascunde</Button>}
        {(attempt.state === "uncertain" || attempt.state === "failed") && (
          <>
            {attempt.state === "uncertain" && <span>Verifică istoricul înainte de a retrimite.</span>}
            <Button type="button" size="xs" variant="outline" onClick={onRetry}>Retrimite</Button>
            <Button type="button" size="xs" variant="ghost" onClick={onDismiss}>Renunță</Button>
          </>
        )}
      </div>
    </article>
  );
}

/** Prepends older history while keeping the reader's position anchored to the same message. */
function LoadOlder({ controller, loading }: { controller: ConversationController; loading: boolean }) {
  const { scrollRef } = useStickToBottomContext();
  const sentinel = useRef<HTMLDivElement>(null);
  const inFlight = useRef(false);
  const load = useCallback(async () => {
    if (inFlight.current) return;
    inFlight.current = true;
    const element = scrollRef.current;
    const before = element ? element.scrollHeight - element.scrollTop : 0;
    await controller.loadOlder();
    requestAnimationFrame(() => {
      if (element) element.scrollTop = element.scrollHeight - before;
      inFlight.current = false;
    });
  }, [controller, scrollRef]);
  useEffect(() => {
    const observer = new IntersectionObserver(entries => {
      if (entries.some(entry => entry.isIntersecting)) void load();
    }, { root: scrollRef.current, rootMargin: "80px 0px 0px 0px" });
    if (sentinel.current) observer.observe(sentinel.current);
    return () => observer.disconnect();
  }, [load, scrollRef]);
  return (
    <div ref={sentinel} className="flex justify-center">
      <Button type="button" variant="outline" size="sm" onClick={() => void load()} disabled={loading}>
        {loading ? "Se încarcă…" : "Încarcă mesaje mai vechi"}
      </Button>
    </div>
  );
}

function JumpToLatest({ generation }: { generation: number }) {
  const { scrollToBottom } = useStickToBottomContext();
  useEffect(() => { void scrollToBottom({ animation: "instant" }); }, [generation, scrollToBottom]);
  return <ConversationScrollButton aria-label="Sari la ultimul mesaj" className="h-10 gap-1.5 px-4 text-sm shadow-none">Mesaje noi</ConversationScrollButton>;
}

function ConnectionLine({ state }: { state: ConversationState }) {
  const session = state.session;
  const working = session?.status === "running";
  let text: string;
  if (state.connection === "offline") text = "Fără conexiune · conținutul poate fi vechi; agentul continuă pe server";
  else if (state.connection === "stale") text = `Reconectare… ${state.error ?? ""}`.trim();
  else if (working) text = state.capabilities?.liveText ? "Agentul scrie…" : "Agentul lucrează";
  else text = `Sincronizat ${formatTime(state.lastSync)}`;
  return (
    <p role="status" aria-live="polite" className="flex min-h-7 items-center gap-2 px-4 font-mono text-[11px] text-muted-foreground">
      {working && state.connection === "live" && <span aria-hidden className="inline-block size-[7px] animate-pulse rounded-full bg-warn" />}
      <span className="truncate">{text}</span>
    </p>
  );
}

const PREVIEW_MS = 1000;

function LivePreview({ project, session }: { project: string; session: string }) {
  const [screen, setScreen] = useState<string | null>(null);
  useEffect(() => {
    const abort = new AbortController();
    let timer = 0;
    const read = () => {
      const next = () => { if (!abort.signal.aborted) timer = window.setTimeout(read, PREVIEW_MS); };
      if (document.hidden) return next();
      api<{ output: string }>("output", { project, id: session }, undefined, { signal: abort.signal })
        .then((data) => setScreen(data.output), () => {}).finally(next);
    };
    read();
    return () => { abort.abort(); clearTimeout(timer); };
  }, [project, session]);
  const preview = useMemo(() => (screen === null ? null : livePreview(screen)), [screen]);
  if (!preview || (!preview.text && !preview.activity)) return null;
  return (
    <article className="flex flex-col gap-1" data-role="preview" aria-label="Previzualizare live">
      {preview.text && (
        <pre className="max-w-[72ch] font-mono text-[13px] leading-[1.45] whitespace-pre-wrap break-words text-muted-foreground">{preview.text}</pre>
      )}
      <p className="flex min-h-6 min-w-0 items-center gap-2 font-mono text-[11px] text-muted-foreground">
        <span aria-hidden className="inline-block size-[7px] shrink-0 animate-pulse rounded-full bg-warn" />
        <span className="shrink-0">previzualizare</span>
        {preview.activity && <span className="truncate">· {preview.activity}</span>}
      </p>
    </article>
  );
}

const modelRow = (row: ModelRow): ModelRow => ({ ...row, model_choices: row.model_choices ?? [], effort_choices: row.effort_choices ?? [] });

const CROSS_PROVIDERS: { group: string; kind: string; items: [string, string][] }[] = [
  { group: "Claude", kind: "claude", items: [["default", "Claude (implicit)"], ["claude-opus-5-5", "Claude Opus 5.5"], ["claude-sonnet-5-5", "Claude Sonnet 5.5"], ["claude-haiku-5-5", "Claude Haiku 5.5"], ["claude-fable-5-2", "Claude Fable 5.2"]] },
  { group: "Codex", kind: "codex", items: [["default", "Codex (implicit)"], ["gpt-6.2-astra", "Codex GPT-6.2 Astra"], ["gpt-6-luna", "Codex GPT-6 Luna"]] },
  { group: "Antigravity / Gemini", kind: "antigravity", items: [["gemini-4-neon-medium", "Gemini 4 Neon (Medium)"], ["gemini-4-neon-high", "Gemini 4 Neon (High)"], ["default", "Antigravity (implicit)"]] },
  { group: "Pi", kind: "pi", items: [["default", "Pi (implicit)"]] },
];

function ModelSelect({ project, session, kind, running, inline = false, onSwitchProvider }: {
  project: string; session: string; kind: string; running: boolean; inline?: boolean;
  onSwitchProvider?: (kind: string, model: string, effort: string) => Promise<void>;
}) {
  const [row, setRow] = useState<ModelRow | null>(null);
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState<string | null>(null);
  useEffect(() => {
    const abort = new AbortController();
    api<ModelRow>("sessions/model", { project, id: session }, undefined, { signal: abort.signal }).then((r) => setRow(modelRow(r)), () => {});
    return () => abort.abort();
  }, [project, session]);
  if (!row || (row.model_choices.length === 0 && row.effort_choices.length === 0)) return null;
  const change = async (patch: { model: string } | { effort: string }) => {
    if ("model" in patch && patch.model.startsWith("switch:")) {
      const [, kind, model] = patch.model.split(":");
      if (!onSwitchProvider) return;
      setSaving(true);
      setError(null);
      try {
        await onSwitchProvider(kind, model, row.effort ?? "default");
      } catch (failure) {
        setError(describeError(failure));
      } finally {
        setSaving(false);
      }
      return;
    }
    setSaving(true);
    setError(null);
    try {
      setRow(modelRow(await api<ModelRow>("sessions/model", {}, { project, id: session, ...patch }, { timeoutMs: 40000 })));
    } catch (failure) {
      setError(describeError(failure));
    } finally {
      setSaving(false);
    }
  };
  const title = running ? "se poate schimba când termină" : undefined;
  const otherProviders = onSwitchProvider ? CROSS_PROVIDERS.filter((p) => p.kind !== kind) : [];
  return (
    <div className={inline ? "flex min-w-0 items-center gap-1.5 font-mono text-[11px] text-muted-foreground" : "flex min-w-0 basis-full items-center justify-end gap-1.5 font-mono text-[11px] text-muted-foreground"}>
      {row.model_choices.length > 0 && (
        <Select value={row.model ?? "default"} disabled={running || saving} onValueChange={(v) => void change({ model: v })}>
          <SelectTrigger size="sm" aria-label="Model" title={title} className="max-w-44">
            <SelectValue />
          </SelectTrigger>
          <SelectContent align="end">
            <SelectGroup>
              <SelectLabel>Sesiune curentă ({kind})</SelectLabel>
              {row.model_choices.map((m) => (
                <SelectItem key={m} value={m}>{m === "default" ? "model implicit" : m}</SelectItem>
              ))}
            </SelectGroup>
            {otherProviders.map((g) => (
              <SelectGroup key={g.kind}>
                <SelectSeparator />
                <SelectLabel>Sesiune nouă · {g.group}</SelectLabel>
                {g.items.map(([id, label]) => (
                  <SelectItem key={`${g.kind}:${id}`} value={`switch:${g.kind}:${id}`}>{label}</SelectItem>
                ))}
              </SelectGroup>
            ))}
          </SelectContent>
        </Select>
      )}
      {row.effort_choices.length > 0 && (
        <Select value={row.effort ?? "default"} disabled={running || saving} onValueChange={(v) => void change({ effort: v })}>
          <SelectTrigger size="sm" aria-label="Efort" title={title} className="max-w-36">
            <SelectValue />
          </SelectTrigger>
          <SelectContent align="end">
            {row.effort_choices.map((m) => (
              <SelectItem key={m} value={m}>{m === "default" ? "efort implicit" : `efort ${m}`}</SelectItem>
            ))}
          </SelectContent>
        </Select>
      )}
      {saving && <span role="status">Pornește…</span>}
      {error && <span role="alert" className="min-w-0 truncate text-err">{error}</span>}
    </div>
  );
}

/** Header and session tabs, as CODE shows them; HOME's card pane passes none. */
type Chrome = {
  /** Running preview published for this session’s project, or null when unavailable. */
  previewUrl: string | null;
  onBack: () => void;
  showBack: boolean;
  sessions: SessionRow[];
  unseen: Set<string>;
  /** Label tabs with their source project in the aggregate view. */
  showProjects: boolean;
  onSelect: (row: SessionRow) => void;
};

export function ConversationView({ project, row, state, controller, chrome, onSwitchProvider, deliver, onSent, structuredOnly = false }: {
  project: string;
  row: SessionRow | null;
  state: ConversationState;
  controller: ConversationController;
  chrome: Chrome | null;
  /** Keep Multiview on structured messages while its caller handles screen-only sessions. */
  structuredOnly?: boolean;
  onSwitchProvider?: (kind: string, model: string, effort: string) => Promise<void>;
  deliver?: (text: string) => Promise<unknown>;
  onSent?: () => void;
}) {
  const session = state.session ?? row;
  const sessionId = controller.sessionId;
  const key = draftKey(project, sessionId);
  const [draft, setDraftState] = useState(() => getDraft(key));
  const [terminal, setTerminal] = useState(false);
  const structured = state.phase === "ready";
  const failed = state.phase === "error" || state.phase === "archived";
  const showTerminal = !structuredOnly && (terminal || state.phase === "unsupported");
  const sending = state.attempts.some((a) => a.state === "sending");

  const onDraft = (value: string) => { setDraftState(value); setDraft(key, value); };
  const send = async (text: string) => {
    onDraft("");
    const attempt = await controller.send(text, deliver);
    if (attempt.state === "failed" && !getDraft(key)) onDraft(text);
    else onSent?.();
  };
  // Terminal output echoes what was typed, so a delivered bubble would only sit below newer output.
  const [delivered] = useState(echoWatch);
  useEffect(() => {
    for (const id of delivered(state.attempts)) controller.dismissAttempt(id);
  }, [state.attempts, delivered, controller]);
  const dismissDelivered = useCallback((output: string, widened: boolean) => {
    for (const id of delivered(state.attempts, output, widened)) controller.dismissAttempt(id);
  }, [state.attempts, delivered, controller]);
  const retry = (attempt: Attempt) => { controller.dismissAttempt(attempt.id); void send(attempt.text); };

  const title = state.name || session?.name || "Sesiune";
  const list = useMemo(() => state.messages.map((m) => (
    <MessageItem key={m.id} message={m} project={project} session={sessionId} />
  )), [state.messages, project, sessionId]);

  return (
    <section id="conversation-panel" role={chrome ? "tabpanel" : undefined} className="flex min-h-0 min-w-0 flex-1 flex-col" aria-label={`Conversație: ${title}`}>
      {chrome && (<>
      <header className="flex min-h-14 items-center gap-2 border-b bg-bg0 px-2 sm:px-4">
        {chrome.showBack && (
          <Button type="button" variant="ghost" size="icon-lg" aria-label="Înapoi la sesiuni" onClick={chrome.onBack} className="size-11">
            <ArrowLeftIcon aria-hidden className="size-5" />
          </Button>
        )}
        <div className="min-w-0 flex-1">
          <h1 className={`truncate text-[15px] font-semibold leading-tight ${session?.status === "running" ? "session-working" : ""}`}>{title}</h1>
          {session && (
            <p className="mt-0.5 flex min-w-0 items-center gap-1.5 text-[11px] text-muted-foreground">
              <StatusDot dot={sessionDot(session.status)} label={null} />
              <span>{kindLabel(session.kind)}</span>
              <BranchTag branch={session.worktree} />
              <span>{statusLabel(session.status)}</span>
              {showTerminal && <span title={state.capabilities?.reason ?? "Output brut al sesiunii, nu istoric de chat"}> · Terminal</span>}
            </p>
          )}
        </div>
        {chrome.previewUrl && (
          <Button variant="outline" size="icon-lg" className="size-11"
            render={<a href={chrome.previewUrl} target="_blank" rel="noopener noreferrer" aria-label="Deschide preview-ul sesiunii" title={chrome.previewUrl} />}>
            <ExternalLinkIcon aria-hidden className="size-5" />
          </Button>
        )}
        {!structuredOnly && state.capabilities?.structured && (
          <Button type="button" variant={terminal ? "secondary" : "ghost"} size="icon-lg" aria-pressed={terminal}
            aria-label={terminal ? "Arată conversația" : "Arată terminalul"} onClick={() => setTerminal((v) => !v)} className="size-11">
            <TerminalIcon aria-hidden className="size-5" />
          </Button>
        )}
      </header>
      <SessionTabs sessions={chrome.sessions} selected={sessionKey({ project, id: sessionId })} showProjects={chrome.showProjects} unseen={chrome.unseen} onSelect={chrome.onSelect} />
      </>)}

      {state.phase === "loading" && (
        <div className="flex-1 space-y-4 px-4 py-6" aria-busy="true" aria-label="Se încarcă conversația">
          <div className="ml-auto h-10 w-2/3 animate-pulse rounded-2xl bg-muted/60" />
          <div className="h-24 w-full max-w-[72ch] animate-pulse rounded-lg bg-muted/40" />
          <div className="ml-auto h-10 w-1/2 animate-pulse rounded-lg bg-muted/60" />
        </div>
      )}

      {failed && (
        <div className="flex flex-1 flex-col items-center justify-center gap-3 px-6 text-center">
          <p role="alert" className="text-sm">{state.error}</p>
          <Button type="button" variant="outline" onClick={() => void controller.load()}><RefreshCwIcon aria-hidden /> Reîncearcă</Button>
        </div>
      )}

      {state.phase === "unsupported" && session?.kind === "pi" && (
        <p role="status" className="border-b border-border px-4 py-2 text-xs text-muted-foreground">
          Conversație structurată indisponibilă: {state.capabilities?.reason}
        </p>
      )}

      {showTerminal && state.phase !== "loading" && !failed && (
        <TerminalView project={project} session={sessionId} revealKey={state.attempts.length} onOutput={dismissDelivered}>
          {state.attempts.length > 0 && (
            <div className="mt-3 space-y-3 border-t border-border pt-3" aria-label="Mesaje trimise din acest browser">
              {state.attempts.map(attempt => <PendingAttempt key={attempt.id} attempt={attempt} snapshotOnly
                onDismiss={() => controller.dismissAttempt(attempt.id)} onRetry={() => retry(attempt)} />)}
            </div>
          )}
        </TerminalView>
      )}

      {structured && !showTerminal && (
        <Conversation className="min-h-0 flex-1" initial="instant" resize="instant">
          <ConversationContent className="mx-auto w-full max-w-[86ch] gap-5 px-4 py-4 sm:px-6">
            {state.hasMore && <LoadOlder controller={controller} loading={state.loadingOlder} />}
            {state.messages.length === 0 && state.attempts.length === 0 && (
              <p className="py-10 text-center text-sm text-muted-foreground">Sesiunea nu are încă mesaje persistate. Istoricul apare după primul răspuns.</p>
            )}
            {list}
            {state.attempts.map((attempt) => (
              <PendingAttempt key={attempt.id} attempt={attempt} onDismiss={() => controller.dismissAttempt(attempt.id)} onRetry={() => retry(attempt)} />
            ))}
            {!structuredOnly && session?.status === "running" && <LivePreview project={project} session={sessionId} />}
          </ConversationContent>
          <JumpToLatest generation={state.generation} />
        </Conversation>
      )}

      {state.phase !== "loading" && !failed && (
        <>
          <ConnectionLine state={state} />
          {state.capabilities?.terminal && (
            <TerminalKeys project={project} session={sessionId}
              right={<ModelSelect project={project} session={sessionId} kind={session?.kind ?? "claude"} running={session?.status === "running"} inline onSwitchProvider={onSwitchProvider} />} />
          )}
          <Composer draft={draft} onDraft={onDraft} onSend={(text) => void send(text)} busy={sending}
            disabled={!state.capabilities?.send || state.connection === "offline"} autoFocus={chrome !== null && !chrome.showBack}
            accessory={state.capabilities?.terminal ? undefined : <ModelSelect project={project} session={sessionId} kind={session?.kind ?? "claude"} running={session?.status === "running"} onSwitchProvider={onSwitchProvider} />} />
        </>
      )}
    </section>
  );
}
