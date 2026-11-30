import type { ComponentProps } from "react";
import { Pill, type PillTone } from "@/components/ui/pill";
import { StatusDot } from "@/components/ui/status-dot";
import type { Dot } from "@/lib/status";
import { cn } from "@/lib/utils";
import type { NodeKind, Stage } from "@/lib/v2-api";

export const KIND_TONE: Record<NodeKind, PillTone> = {
  plan: "next", ticket: "doing", decision: "review", session: "remote", recap: "artifact",
  diagram: "artifact", prototype: "artifact", e2e: "done", note: "neutral", link: "branch",
};

export const STAGE_TONE: Record<Stage, PillTone> = { backlog: "backlog", next: "next", doing: "doing", review: "review", done: "done" };

const STATUS_DOT: Record<string, Dot> = { needs: "needs", failed: "needs", running: "running", doing: "running", done: "done", review: "queued", todo: "off" };

export function KindBadge({ kind }: { kind: NodeKind }) {
  return <Pill tone={KIND_TONE[kind] ?? "neutral"} className="font-mono text-tag uppercase">{kind}</Pill>;
}

export function NodeStatusDot({ status, className }: { status: string; className?: string }) {
  return <StatusDot dot={STATUS_DOT[status] ?? "off"} label={status} className={className} />;
}

export function Field({ label, className, children }: { label: string; className?: string; children: React.ReactNode }) {
  return (
    <label className={cn("flex flex-col gap-1 text-meta text-muted-foreground", className)}>
      {label}
      {children}
    </label>
  );
}

export function Input(props: ComponentProps<"input">) {
  return <input {...props} className={cn("field h-8 px-2 text-ui text-foreground", props.className)} />;
}

export function TextArea(props: ComponentProps<"textarea">) {
  return <textarea {...props} className={cn("field min-h-20 px-2 py-1.5 text-ui text-foreground", props.className)} />;
}

export function Select(props: ComponentProps<"select">) {
  return <select {...props} className={cn("field h-8 px-2 text-ui text-foreground", props.className)} />;
}

export const when = (ms: number): string => new Date(ms).toLocaleString("ro-RO", { dateStyle: "short", timeStyle: "short" });
