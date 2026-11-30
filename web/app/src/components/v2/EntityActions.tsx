import { useState } from "react";
import { ArchiveIcon, ArchiveRestoreIcon, Trash2Icon } from "lucide-react";
import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogTitle } from "@/components/ui/dialog";
import { cn } from "@/lib/utils";

export type ConfirmAction = "archive" | "delete";

export interface ConfirmTarget {
  /** What the dialog names, e.g. "feature #1 «Login»" or "sesiunea «fix-auth»". */
  what: string;
  primary: ConfirmAction;
  archived?: boolean;
  onArchive?: () => Promise<unknown>;
  onDelete?: () => Promise<unknown>;
}

const TITLE: Record<ConfirmAction, string> = { archive: "Arhivează", delete: "Șterge" };

export function ConfirmDialog({ target, onClose }: { target: ConfirmTarget | null; onClose: () => void }) {
  const [busy, setBusy] = useState<ConfirmAction | null>(null);
  const [error, setError] = useState<string | null>(null);
  const run = async (action: ConfirmAction) => {
    const fn = action === "archive" ? target?.onArchive : target?.onDelete;
    if (!fn || busy) return;
    setBusy(action); setError(null);
    try { await fn(); onClose(); } catch (e) { setError(e instanceof Error ? e.message : String(e)); } finally { setBusy(null); }
  };
  const primary = target && (target.primary === "archive" ? target.onArchive : target.onDelete) ? target.primary : target?.onDelete ? "delete" : "archive";
  const archiveLabel = target?.archived ? "Dezarhivează" : "Arhivează";
  const heading = target ? [target.onArchive && archiveLabel, target.onDelete && "Șterge"].filter(Boolean).join(" / ") : "";
  return (
    <Dialog open={target !== null} onOpenChange={(open) => { if (!open) { setError(null); onClose(); } }}>
      <DialogContent className="sm:max-w-md">
        <form className="flex flex-col gap-3" onSubmit={(e) => { e.preventDefault(); void run(primary); }}>
          <DialogTitle>{heading} {target?.what}?</DialogTitle>
          <DialogDescription>
            {target?.onDelete ? "Ștergerea e definitivă și scoate elementul din căutare." : "Elementul dispare din liste; îl poți dezarhiva oricând."}
          </DialogDescription>
          {error && <p role="alert" className="text-meta text-err">{error}</p>}
          <DialogFooter>
            <Button type="button" variant="ghost" onClick={onClose}>Anulează (Esc)</Button>
            {target?.onArchive && (
              <Button type={primary === "archive" ? "submit" : "button"} variant="outline" autoFocus={primary === "archive"} disabled={busy !== null}
                onClick={primary === "archive" ? undefined : () => void run("archive")}>
                <ArchiveIcon />{busy === "archive" ? "…" : archiveLabel}
              </Button>
            )}
            {target?.onDelete && (
              <Button type={primary === "delete" ? "submit" : "button"} variant="destructive" autoFocus={primary === "delete"} disabled={busy !== null}
                onClick={primary === "delete" ? undefined : () => void run("delete")}>
                <Trash2Icon />{busy === "delete" ? "…" : TITLE.delete}
              </Button>
            )}
          </DialogFooter>
        </form>
      </DialogContent>
    </Dialog>
  );
}

const iconCls = "inline-flex size-[18px] cursor-pointer items-center justify-center rounded-xs text-dim outline-none hover:bg-bg2 focus-visible:ring-1 focus-visible:ring-ring max-md:size-8";

/** Compact Archive + Delete icon pair; both open a ConfirmDialog naming `what`. */
export function EntityActions({ what, archived, onArchive, onDelete, className }: {
  what: string;
  archived?: boolean;
  onArchive?: () => Promise<unknown>;
  onDelete?: () => Promise<unknown>;
  className?: string;
}) {
  const [target, setTarget] = useState<ConfirmTarget | null>(null);
  const open = (primary: ConfirmAction) => setTarget({ what, primary, archived, onArchive, onDelete });
  return (
    <span className={cn("inline-flex shrink-0 items-center gap-0.5", className)} onClick={(e) => e.stopPropagation()}>
      {onArchive && (
        <button type="button" onClick={() => open("archive")} aria-label={`${archived ? "Dezarhivează" : "Arhivează"} ${what}`}
          title={archived ? "Dezarhivează" : "Arhivează"} className={cn(iconCls, "hover:text-warn")}>
          {archived ? <ArchiveRestoreIcon className="size-3" /> : <ArchiveIcon className="size-3" />}
        </button>
      )}
      {onDelete && (
        <button type="button" onClick={() => open("delete")} aria-label={`Șterge ${what}`} title="Șterge" className={cn(iconCls, "hover:text-err")}>
          <Trash2Icon className="size-3" />
        </button>
      )}
      <ConfirmDialog target={target} onClose={() => setTarget(null)} />
    </span>
  );
}

export const CLOSE_ACTIVE_EVENT = "nebula:close-active";

/** Dispatched on ⌥W/⌃W/⌘W; a view that owns the active entity calls preventDefault() and opens its own dialog. */
export function dispatchCloseActive(): boolean {
  return !window.dispatchEvent(new CustomEvent(CLOSE_ACTIVE_EVENT, { cancelable: true }));
}
