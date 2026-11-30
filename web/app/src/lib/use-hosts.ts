import { useEffect, useState } from "react";
import { type HostItem, listHosts } from "./v2-api";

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
