import { useEffect, useState } from "react";
import { type HostItem, listHosts } from "@/lib/v2-api";

export function useHosts(enabled = true): HostItem[] {
  const [hosts, setHosts] = useState<HostItem[]>([]);
  useEffect(() => {
    if (!enabled) return;
    let live = true;
    listHosts().then((r) => { if (live) setHosts(r.items); }, () => {});
    return () => { live = false; };
  }, [enabled]);
  return hosts;
}

/** This machine is the empty value, so a request without a host keeps its old meaning. */
export function HostOptions({ hosts }: { hosts: HostItem[] }) {
  if (hosts.length === 0) return <option value="">local</option>;
  return <>{hosts.map((h) => <option key={h.name} value={h.local ? "" : h.name} disabled={!h.online}>{h.label}{h.online ? "" : " · offline"}</option>)}</>;
}
