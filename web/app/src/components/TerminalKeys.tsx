import { useRef, useState, type ReactNode } from "react";
import { api, describeError } from "@/lib/api";
import { Button } from "./ui/button";

const KEYS = [["Up", "↑"], ["Down", "↓"], ["Left", "←"], ["Right", "→"], ["Enter", "⏎"], ["Escape", "Esc"], ["Tab", "Tab"]] as const;

/** Raw PTY keys, pinned above the composer in chat and terminal mode alike. */
export function TerminalKeys({ project, session, right }: { project: string; session: string; right?: ReactNode }) {
  const [keyState, setKeyState] = useState<string | null>(null);
  const [keyError, setKeyError] = useState<string | null>(null);
  const [sending, setSending] = useState(false);
  const keyBusy = useRef(false);
  const sendKey = async (key: string) => {
    if (keyBusy.current) return;
    keyBusy.current = true; setSending(true); setKeyError(null); setKeyState(`Se trimite ${key}…`);
    try {
      await api("key", {}, { project, id: session, key });
      setKeyState(`${key}: livrat către PTY`);
    } catch (failure) { setKeyState(null); setKeyError(describeError(failure)); }
    finally { keyBusy.current = false; setSending(false); }
  };
  return (
    <div className="flex shrink-0 flex-wrap items-center gap-1 border-t bg-bg0 px-2 py-1" role="group" aria-label="Taste terminal">
      {KEYS.map(([key, glyph]) =>
        <Button key={key} type="button" variant="outline" size="sm" className="min-h-8 min-w-8 shrink-0 px-2 font-mono" aria-label={key} title={key} disabled={sending} onClick={() => void sendKey(key)}>{glyph}</Button>)}
      {keyState && <p role="status" className="min-w-0 truncate px-1 text-xs text-muted-foreground">{keyState}</p>}
      {keyError && <p role="alert" className="min-w-0 truncate px-1 text-xs" title={keyError}>{keyError}</p>}
      {right && <div className="ml-auto flex shrink-0 items-center gap-1.5">{right}</div>}
    </div>
  );
}
