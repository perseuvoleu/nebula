import { useEffect, useRef } from "react";
import { ExternalLinkIcon } from "lucide-react";
import { Button } from "@/components/ui/button";
import { ACTION_TYPES, type ActionType, type NodeAction, postNodeAction } from "@/lib/v2-api";

const PROTOCOL = "nebula-artifact-v1";

type BridgeMessage =
  | { type: "nebula:action"; protocol: typeof PROTOCOL; action: ActionType; label?: string; payload?: Record<string, unknown> }
  | { type: "nebula:nav"; protocol: typeof PROTOCOL; nodeId: string };

function readMessage(data: unknown): BridgeMessage | null {
  if (!data || typeof data !== "object") return null;
  const m = data as Record<string, unknown>;
  if (m.protocol !== PROTOCOL) return null;
  if (m.type === "nebula:action" && ACTION_TYPES.includes(m.action as ActionType)) return m as BridgeMessage;
  if (m.type === "nebula:nav" && typeof m.nodeId === "string") return m as BridgeMessage;
  return null;
}

/** A sandboxed artifact wired to the nebula-artifact-v1 postMessage bridge; only messages from this iframe's own window count. */
export function HtmlBridgeFrame({ nodeId, src, title, onAction, onNav }: {
  nodeId: string;
  src: string;
  title: string;
  onAction: (action: NodeAction) => void;
  onNav: (nodeId: string) => void;
}) {
  const frame = useRef<HTMLIFrameElement>(null);
  const latest = useRef({ onAction, onNav });
  useEffect(() => { latest.current = { onAction, onNav }; });
  useEffect(() => {
    const onMessage = async (event: MessageEvent) => {
      const source = frame.current?.contentWindow;
      if (!source || event.source !== source) return;
      const message = readMessage(event.data);
      if (!message) return;
      if (message.type === "nebula:nav") { latest.current.onNav(message.nodeId); return; }
      try {
        const { action } = await postNodeAction(nodeId, {
          type: message.action,
          payload: { ...(message.payload ?? {}), ...(message.label ? { label: message.label } : {}), via: "html" },
        });
        latest.current.onAction(action);
        source.postMessage({ type: "nebula:ack", protocol: PROTOCOL, ok: true, actionId: action.id }, "*");
      } catch (failure) {
        source.postMessage({ type: "nebula:ack", protocol: PROTOCOL, ok: false, error: failure instanceof Error ? failure.message : "failed" }, "*");
      }
    };
    window.addEventListener("message", onMessage);
    return () => window.removeEventListener("message", onMessage);
  }, [nodeId]);
  return (
    <div className="overflow-hidden rounded-md border border-border bg-bg0">
      <div className="flex items-center gap-2 border-b border-border bg-bg2 px-2 py-1 text-meta text-muted-foreground">
        <span className="font-mono">HTML interactiv · {PROTOCOL}</span>
        <span className="flex-1" />
        <Button variant="ghost" size="icon-xs" render={<a href={src} target="_blank" rel="noopener noreferrer" aria-label="Deschide separat" />}>
          <ExternalLinkIcon />
        </Button>
      </div>
      <iframe ref={frame} src={src} title={title} sandbox="allow-scripts" referrerPolicy="no-referrer" className="block h-[60dvh] min-h-80 w-full bg-background" />
    </div>
  );
}
