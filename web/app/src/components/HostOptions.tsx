import type { HostItem } from "@/lib/v2-api";

/** This machine is the empty value, so a request without a host keeps its old meaning. */
export function HostOptions({ hosts }: { hosts: HostItem[] }) {
  if (hosts.length === 0) return <option value="">local</option>;
  return <>{hosts.map((h) => <option key={h.name} value={h.local ? "" : h.name} disabled={!h.online}>{h.label}{h.online ? "" : " · offline"}</option>)}</>;
}
