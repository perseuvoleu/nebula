import type { ComponentProps } from "react";
import { Input as ShadcnInput } from "@/components/ui/input";
import { Textarea as ShadcnTextarea } from "@/components/ui/textarea";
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

export function Input(props: ComponentProps<typeof ShadcnInput>) {
  return <ShadcnInput {...props} />;
}

export function TextArea(props: ComponentProps<typeof ShadcnTextarea>) {
  return <ShadcnTextarea {...props} className={cn("min-h-20", props.className)} />;
}

export function Select(props: ComponentProps<"select">) {
  return <select {...props} className={cn("field h-8 cursor-pointer px-2 text-ui text-foreground hover:border-edge-hover", props.className)} />;
}

export const when = (ms: number): string => new Date(ms).toLocaleString("ro-RO", { dateStyle: "short", timeStyle: "short" });
