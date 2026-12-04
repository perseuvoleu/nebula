import { z } from "zod";

const json = z.record(z.string(), z.unknown());

export const Stage = z.enum(["backlog", "next", "doing", "review", "done"]);
export const NodeKind = z.enum(["session", "plan", "ticket", "decision", "recap", "diagram", "e2e", "note", "link", "prototype"]);
export const NodeStatus = z.enum(["todo", "doing", "running", "needs", "review", "done", "failed"]);
export const ActionType = z.enum(["approve", "reject", "comment", "decision", "ticket", "select"]);
export const MemoryKind = z.enum(["fact", "decision", "preference", "procedure", "lesson"]);
export const MemoryScope = z.enum(["global", "project", "bot"]);
export const MemoryStatus = z.enum(["active", "superseded", "deleted"]);

export const Actor = z.object({ kind: z.enum(["user", "agent"]), name: z.string() });
export const Checkout = z.object({ host: z.string().optional(), branch: z.string().optional(), path: z.string().optional() });

export const Project = z.object({
  id: z.string(),
  name: z.string(),
  repo_url: z.string().nullable(),
  default_host: z.string().nullable(),
  meta_json: json,
  updated_at: z.number(),
});

export const Card = z.object({
  id: z.string(),
  number: z.number(),
  project: z.string().nullable(),
  title: z.string(),
  summary: z.string(),
  stage: Stage,
  checkout: Checkout.nullable(),
  created_by: Actor,
  created_at: z.number(),
  updated_at: z.number(),
  archived_at: z.number().nullable(),
});
export const CardWithCounts = Card.extend({ node_count: z.number(), needs_count: z.number(), running_count: z.number(), decision_count: z.number() });

export const Node = z.object({
  id: z.string(),
  card_id: z.string(),
  parent_id: z.string().nullable(),
  seq: z.number(),
  kind: NodeKind,
  title: z.string(),
  summary: z.string(),
  status: NodeStatus,
  body_md: z.string().nullable(),
  data_json: json,
  r2_prefix: z.string().nullable(),
  artifact_url: z.string().nullable(),
  session_host: z.string().nullable(),
  session_id: z.string().nullable(),
  created_by: Actor,
  created_at: z.number(),
  updated_at: z.number(),
});

export const OutlineItem = Node.pick({
  id: true, parent_id: true, seq: true, kind: true, status: true, title: true, summary: true,
  artifact_url: true, session_host: true, session_id: true,
});

export const NodeAction = z.object({
  id: z.string(),
  node_id: z.string(),
  card_id: z.string(),
  actor: z.string(),
  type: ActionType,
  payload: json,
  created_at: z.number(),
});

export const Memory = z.object({
  id: z.string(),
  kind: MemoryKind,
  scope: MemoryScope,
  project: z.string().nullable(),
  title: z.string(),
  body: z.string(),
  pinned: z.boolean(),
  status: MemoryStatus,
  superseded_by: z.string().nullable(),
  source_node_id: z.string().nullable(),
  bot: z.string().nullable(),
  created_at: z.number(),
  updated_at: z.number(),
});

export const BotKind = z.enum(["claude", "codex", "antigravity"]);
export const NotifyMode = z.enum(["always", "relevant", "never"]);
export const RunStatus = z.enum(["running", "ok", "failed"]);
export const NotificationKind = z.enum(["run.ok", "run.failed", "bot"]);

export const Bot = z.object({
  id: z.string(),
  slug: z.string(),
  name: z.string(),
  avatar_url: z.string().nullable(),
  job: z.string(),
  instructions: z.string(),
  kind: BotKind,
  model: z.string().nullable(),
  effort: z.string().nullable(),
  projects: z.array(z.string()),
  chat_session_id: z.string().nullable(),
  workspace_path: z.string(),
  project: z.string(),
  archived_at: z.number().nullable(),
  created_at: z.number(),
  updated_at: z.number(),
});

export const Automation = z.object({
  id: z.string(),
  bot_id: z.string(),
  title: z.string(),
  prompt: z.string(),
  schedule: z.string(),
  notify: NotifyMode,
  enabled: z.boolean(),
  next_run_at: z.number().nullable(),
  last_run_at: z.number().nullable(),
  created_at: z.number(),
  updated_at: z.number(),
});

export const Run = z.object({
  id: z.string(),
  bot_id: z.string(),
  automation_id: z.string().nullable(),
  session_id: z.string().nullable(),
  status: RunStatus,
  summary: z.string(),
  notify: z.boolean(),
  started_at: z.number(),
  finished_at: z.number().nullable(),
});

export const Notification = z.object({
  id: z.string(),
  kind: NotificationKind,
  bot_id: z.string().nullable(),
  run_id: z.string().nullable(),
  title: z.string(),
  body: z.string(),
  link: z.string().nullable(),
  read_at: z.number().nullable(),
  created_at: z.number(),
});

export const SearchResult = z.object({
  owner_type: z.enum(["card", "node", "memory"]),
  owner_id: z.string(),
  card_id: z.string().nullable().optional(),
  project: z.string().nullable(),
  title: z.string(),
  snippet: z.string(),
  score: z.number(),
  created_at: z.number(),
});

export const SseEventType = z.enum(["card.upsert", "card.deleted", "node.upsert", "node.deleted", "action.created", "memory.upsert", "memory.deleted",
  "bot.upsert", "bot.deleted", "automation.upsert", "automation.deleted", "run.upsert", "notification.created", "notification.read", "ping"]);
export const SseEvent = z.object({ seq: z.number(), type: SseEventType, data: z.unknown() });

export const ArtifactBridgeMessage = z.discriminatedUnion("type", [
  z.object({
    type: z.literal("nebula:action"),
    protocol: z.literal("nebula-artifact-v1"),
    action: ActionType,
    label: z.string().optional(),
    payload: json.default({}),
  }),
  z.object({ type: z.literal("nebula:nav"), protocol: z.literal("nebula-artifact-v1"), nodeId: z.string() }),
  z.object({ type: z.literal("nebula:ack"), ok: z.boolean(), actionId: z.string().optional() }),
]);

export const ProjectCreate = z.object({
  name: z.string().min(1), repo_url: z.string().optional(), default_host: z.string().optional(), meta_json: json.optional(),
});
export const CardCreate = z.object({
  id: z.string().optional(), project: z.string().optional(), title: z.string().min(1), summary: z.string().optional(),
  stage: Stage.optional(), checkout: Checkout.optional(), created_by: Actor.optional(),
});
export const CardEnsure = z.object({
  card_id: z.string().optional(), project: z.string().optional(), title: z.string().min(1),
  checkout: Checkout.optional(), created_by: Actor.optional(),
});
export const CardPatch = z.object({
  title: z.string().optional(), summary: z.string().optional(), stage: Stage.optional(),
  project: z.string().nullable().optional(), archived_at: z.number().nullable().optional(),
});
export const NodeCreate = z.object({
  id: z.string().optional(), parent_id: z.string().nullable().optional(), kind: NodeKind, title: z.string().min(1),
  summary: z.string().optional(), status: NodeStatus.optional(), body_md: z.string().optional(), data_json: json.optional(),
  session_host: z.string().optional(), session_id: z.string().optional(), created_by: Actor.optional(),
});
export const NodePatch = z.object({
  title: z.string().optional(), summary: z.string().optional(), status: NodeStatus.optional(),
  body_md: z.string().nullable().optional(), data_json: json.optional(),
});
export const ActionCreate = z.object({
  id: z.string().optional(), actor: z.string().optional(), type: ActionType, payload: json.default({}),
});
export const PlanCreate = z.object({
  id: z.string().optional(), parent_id: z.string().nullable().optional(), title: z.string().min(1), summary: z.string().optional(),
  body_md: z.string().optional(), data_json: json.optional(), html_r2_prefix: z.string().optional(), entry: z.string().optional(),
});
export const DecisionCreate = z.object({
  id: z.string().optional(), parent_id: z.string().nullable().optional(), title: z.string().min(1), why: z.string(),
  project: z.string().optional(), pinned: z.boolean().optional(),
});
export const MemoryCreate = z.object({
  id: z.string().optional(), kind: MemoryKind, scope: MemoryScope, project: z.string().optional(), title: z.string().min(1),
  body: z.string(), pinned: z.boolean().optional(), source_node_id: z.string().optional(), bot: z.string().optional(),
}).refine((m) => (m.scope === "bot") === !!m.bot, { message: "scope bot needs bot, and bot needs scope bot", path: ["bot"] });
export const BotCreate = z.object({
  name: z.string().trim().min(1), job: z.string().default(""), instructions: z.string().default(""), kind: BotKind.optional(),
  model: z.string().nullable().optional(), effort: z.string().nullable().optional(), projects: z.array(z.string()).optional(),
  avatar_url: z.string().nullable().optional(),
});
export const BotPatch = z.object({
  name: z.string().trim().min(1).optional(), job: z.string().optional(), instructions: z.string().optional(), kind: BotKind.optional(),
  model: z.string().nullable().optional(), effort: z.string().nullable().optional(), projects: z.array(z.string()).optional(),
  avatar_url: z.string().nullable().optional(),
});
export const BotChat = z.object({ text: z.string().min(1) });
export const AutomationCreate = z.object({
  title: z.string().trim().min(1), prompt: z.string().min(1), schedule: z.string().trim().min(1), notify: NotifyMode.optional(),
  enabled: z.boolean().optional(),
});
export const AutomationPatch = z.object({
  title: z.string().trim().min(1).optional(), prompt: z.string().min(1).optional(), schedule: z.string().trim().min(1).optional(),
  notify: NotifyMode.optional(), enabled: z.boolean().optional(),
});
export const RunDone = z.object({ summary: z.string(), notify: z.boolean(), ok: z.boolean().default(true) });
export const NotificationCreate = z.object({
  title: z.string().min(1), body: z.string().default(""), bot: z.string().optional(), link: z.string().optional(),
});
export const PushSubscribe = z.object({ endpoint: z.string().url(), keys: z.object({ p256dh: z.string(), auth: z.string() }) });
export const MemorySupersede = z.object({ title: z.string().min(1), body: z.string(), kind: MemoryKind.optional() });
export const SpawnRequest = z.object({
  card_id: z.string().optional(), parent_node_id: z.string().optional(), project: z.string().nullable().optional(), role: z.string().min(1),
  kind: z.string().optional(), model: z.string().optional(), effort: z.string().optional(), host: z.string().optional(),
  worktree: z.string().optional(), prompt: z.string().optional(), title: z.string().optional(),
  new_worktree: z.string().optional(), from: z.string().optional(), parent_session_id: z.string().optional(),
});
export const TerminalCreate = z.object({ project: z.string().min(1), host: z.string().optional(), name: z.string().max(80).optional() });
export const WorktreeCreate = z.object({ project: z.string().min(1), host: z.string().optional(), branch: z.string().min(1), from: z.string().optional() });
export const AgentWait = z.object({ agents: z.array(z.string().min(1)).min(1), project: z.string().optional(), host: z.string().optional(),
  timeout: z.number().int().positive().max(3600).optional(), any: z.boolean().optional() });
export const SessionSend = z.object({ text: z.string().min(1), project: z.string().optional() });
export const SessionApprove = z.object({ project: z.string().optional() });

export type Stage = z.infer<typeof Stage>;
export type NodeKind = z.infer<typeof NodeKind>;
export type NodeStatus = z.infer<typeof NodeStatus>;
export type ActionType = z.infer<typeof ActionType>;
export type Actor = z.infer<typeof Actor>;
export type Checkout = z.infer<typeof Checkout>;
export type Project = z.infer<typeof Project>;
export type Card = z.infer<typeof Card>;
export type CardWithCounts = z.infer<typeof CardWithCounts>;
export type Node = z.infer<typeof Node>;
export type OutlineItem = z.infer<typeof OutlineItem>;
export type NodeAction = z.infer<typeof NodeAction>;
export type Memory = z.infer<typeof Memory>;
export type SearchResult = z.infer<typeof SearchResult>;
export type BotKind = z.infer<typeof BotKind>;
export type NotifyMode = z.infer<typeof NotifyMode>;
export type RunStatus = z.infer<typeof RunStatus>;
export type NotificationKind = z.infer<typeof NotificationKind>;
export type Bot = z.infer<typeof Bot>;
export type Automation = z.infer<typeof Automation>;
export type Run = z.infer<typeof Run>;
export type Notification = z.infer<typeof Notification>;
export type SseEventType = z.infer<typeof SseEventType>;
export type SseEvent = z.infer<typeof SseEvent>;
export type ArtifactBridgeMessage = z.infer<typeof ArtifactBridgeMessage>;

const CROCKFORD = "0123456789ABCDEFGHJKMNPQRSTVWXYZ";

export function ulid(now = Date.now()): string {
  let time = "";
  for (let t = now, i = 0; i < 10; i++, t = Math.floor(t / 32)) time = CROCKFORD[t % 32] + time;
  const bytes = globalThis.crypto.getRandomValues(new Uint8Array(16));
  let rand = "";
  for (const b of bytes) rand += CROCKFORD[b % 32];
  return time + rand;
}
