import { useEffect, useRef, useState } from "react";
import { RefreshCwIcon, TerminalIcon } from "lucide-react";
import { listHosts, type HostItem } from "@/lib/v2-api";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Button } from "@/components/ui/button";
import { StatusDot } from "@/components/ui/status-dot";
import { useXterm } from "./useXterm";

export function TerminalTab() {
  const [hosts, setHosts] = useState<HostItem[]>([{ name: "leaseweb", label: "leaseweb (local)", ssh: null, online: true, local: true }]);
  const [host, setHost] = useState("leaseweb");
  const [nonce, setNonce] = useState(0);
  const containerRef = useRef<HTMLDivElement>(null);

  useEffect(() => {
    listHosts().then((r) => {
      if (r.items.length > 0) setHosts(r.items);
    }).catch(() => undefined);
  }, []);

  const status = useXterm(containerRef, { host }, nonce);

  return (
    <section aria-label="Terminal nativ" className="flex min-h-0 flex-1 flex-col bg-bg0">
      <div className="flex h-9 shrink-0 items-center gap-2 border-b bg-bg1 px-2.5 font-mono text-[11px]">
        <TerminalIcon className="size-3.5 text-primary" />
        <span className="font-semibold text-foreground">Terminal</span>
        <Select value={host} onValueChange={setHost}>
          <SelectTrigger size="sm" aria-label="Mașină" className="max-w-60">
            <SelectValue />
          </SelectTrigger>
          <SelectContent>
            {hosts.map((h) => (
              <SelectItem key={h.name} value={h.name}>
                {h.online ? "● " : "○ "}{h.label}
              </SelectItem>
            ))}
          </SelectContent>
        </Select>
        <span className="inline-flex items-center gap-1 text-[10px] text-muted-foreground">
          <StatusDot dot={status === "open" ? "done" : status === "connecting" ? "running" : "needs"} label={null} className="size-1.5" />
          {status === "open" ? "conectat" : status === "connecting" ? "se conectează…" : "deconectat"}
        </span>
        <span className="flex-1" />
        <Button type="button" size="sm" variant="outline" onClick={() => setNonce((n) => n + 1)} className="h-6 px-2 text-[10.5px]">
          <RefreshCwIcon className="size-3" />Reconectează
        </Button>
      </div>
      <div ref={containerRef} className="min-h-0 flex-1 overflow-hidden p-1.5" />
    </section>
  );
}
