// Local mirror of the Bots + Notifications contract (.scratch/web-v2/bots-contract.md) until web/shared exports it.
import { ApiError } from "@/lib/api";
import { type Memory, V2Error, v1 } from "@/lib/v2-api";

export { SCHEDULE_PRESETS, presetOf, scheduleLabel, validCron } from "@/lib/schedule";

export type BotKind = "claude" | "codex" | "antigravity";
export const BOT_KINDS: BotKind[] = ["claude", "codex", "antigravity"];
export const BOT_DEFAULTS = { kind: "claude" as BotKind, model: "claude-sonnet-5-5", effort: "medium" };
export const BOT_MODELS: Record<BotKind, string[]> = {
  claude: ["claude-sonnet-5-5", "claude-opus-5-5", "claude-haiku-5-5", "claude-fable-5-2"],
  codex: ["gpt-6.2-astra", "gpt-6-luna"],
  antigravity: ["gemini-4-neon-medium", "gemini-4-neon-high"],
};
export const EFFORTS = ["low", "medium", "high", "xhigh", "max"];

export interface Bot {
  id: string;
  slug: string;
  name: string;
  avatar_url: string | null;
  job: string;
  instructions: string;
  kind: BotKind;
  model: string | null;
  effort: string | null;
  projects: string[];
  chat_session_id: string | null;
  workspace_path: string;
  archived_at: number | null;
  created_at: number;
  updated_at: number;
}

export type Notify = "always" | "relevant" | "never";
export const NOTIFY_LABEL: Record<Notify, string> = { always: "mereu", relevant: "doar relevant", never: "niciodată" };

export interface Automation {
  id: string;
  bot_id: string;
  title: string;
  prompt: string;
  schedule: string;
  notify: Notify;
  enabled: boolean;
  next_run_at: number | null;
  last_run_at: number | null;
  created_at: number;
  updated_at: number;
}

export type RunStatus = "running" | "ok" | "failed";
export interface Run {
  id: string;
  bot_id: string;
  automation_id: string | null;
  session_id: string | null;
  status: RunStatus;
  summary: string;
  notify: boolean;
  started_at: number;
  finished_at: number | null;
}

export interface AppNotification {
  id: string;
  kind: "run.ok" | "run.failed" | "bot";
  bot_id: string | null;
  run_id: string | null;
  title: string;
  body: string;
  link: string | null;
  read_at: number | null;
  created_at: number;
}

export interface BotDetail { bot: Bot; automations: Automation[]; runs: Run[]; memories: Memory[] }

export interface BotInput { name: string; job: string; instructions: string; kind?: BotKind; model?: string; effort?: string; projects?: string[]; avatar_url?: string }
export interface AutomationInput { title: string; prompt: string; schedule: string; notify?: Notify; enabled?: boolean }

const id = (value: string) => encodeURIComponent(value);

export const listBots = () => v1<{ items: Bot[] }>("GET", "bots");
export const createBot = (body: BotInput) => v1<{ bot: Bot }>("POST", "bots", {}, body);
export const getBot = (botId: string) => v1<BotDetail>("GET", `bots/${id(botId)}`);
export const patchBot = (botId: string, body: Partial<BotInput>) => v1<{ bot: Bot }>("PATCH", `bots/${id(botId)}`, {}, body);
export const archiveBot = (botId: string) => v1<unknown>("POST", `bots/${id(botId)}/archive`, {}, {});
export const deleteBot = (botId: string) => v1<unknown>("DELETE", `bots/${id(botId)}`);
export const createAutomation = (botId: string, body: AutomationInput) => v1<{ automation: Automation }>("POST", `bots/${id(botId)}/automations`, {}, body);
export const patchAutomation = (autoId: string, body: Partial<AutomationInput>) => v1<{ automation: Automation }>("PATCH", `automations/${id(autoId)}`, {}, body);
export const deleteAutomation = (autoId: string) => v1<unknown>("DELETE", `automations/${id(autoId)}`);
export const runAutomation = (autoId: string) => v1<{ run: Run }>("POST", `automations/${id(autoId)}/run`, {}, {});
export const listNotifications = (unread = false) => v1<{ items: AppNotification[]; unread: number }>("GET", "notifications", unread ? { unread: 1 } : {});
export const unreadCount = () => v1<{ unread: number }>("GET", "notifications/unread-count");
export const readNotification = (nId: string) => v1<unknown>("POST", `notifications/${id(nId)}/read`, {}, {});
export const readAllNotifications = () => v1<unknown>("POST", "notifications/read-all", {}, {});
export const pushVapid = () => v1<{ publicKey: string }>("GET", "push/vapid");
export const pushSubscribe = (body: { endpoint: string; keys: unknown }) => v1<unknown>("POST", "push/subscribe", {}, body);

/** Sends to the bot's chat session; errors become ApiError so the chat view shows their message. */
export async function sendBotChat(botId: string, text: string): Promise<void> {
  try {
    await v1<{ ok: boolean }>("POST", `bots/${id(botId)}/chat`, {}, { text });
  } catch (e) {
    throw e instanceof V2Error ? new ApiError(e.message, e.status) : e;
  }
}

/** The nebula project a bot's sessions live in. */
export const botProject = (bot: Pick<Bot, "slug">): string => `bot-${bot.slug}`;

export const botAvatar = (bot: Pick<Bot, "slug" | "avatar_url">): string =>
  bot.avatar_url || `https://api.dicebear.com/9.x/bottts-neutral/svg?seed=${encodeURIComponent(bot.slug)}`;
