import type { SessionAt } from "./board.ts";

/** One thing that waits on the user, as GET /api/inbox lists it: blocked sessions first, the longest wait on top. */
export interface InboxItem {
  kind: "session" | "proposal";
  id: string;
  title: string;
  project: string | null;
  host: SessionAt["host"];
  /** Epoch ms; with the id it names this one wait. 0 when the daemon never stamped it. */
  since: number;
  agent: string | null;
  worktree: string | null;
  card: { id: string; ref: string; title: string } | null;
  ask: string | null;
  /** The gateway project that reaches the session; null when it can only be opened elsewhere. */
  selector: string | null;
  approvable: boolean;
}

export interface Inbox {
  items: InboxItem[];
  hidden: number;
  /** The board could not be read, so proposals and other hosts' sessions are missing. */
  partial: boolean;
}

/** From this wait on, the age is shown as overdue; the first push reminder goes out at the same age (server.py REMIND_AFTER). */
const OVERDUE_MS = 30 * 60_000;
/** How long an answered item stays hidden while its session has not moved on yet; still there after that, it comes back. */
const SETTLE_MS = 20_000;

/** What `agent send` types as one line; the gateway refuses more. */
const REPLY_BYTES = 1000;

export const waitKey = (item: Pick<InboxItem, "id" | "since">): string => `${item.id}@${item.since}`;

export const overdue = (item: InboxItem, now: number): boolean => item.kind === "session" && item.since > 0 && now - item.since >= OVERDUE_MS;

export type Answered = ReadonlyMap<string, number>;

export const answer = (answered: Answered, item: InboxItem, now: number): Answered => new Map(answered).set(waitKey(item), now);

/** The items still to answer: an answered one is left out until it had time to leave the feed by itself. */
export const openItems = (items: InboxItem[], answered: Answered, now: number): InboxItem[] =>
  items.filter((item) => now - (answered.get(waitKey(item)) ?? -Infinity) >= SETTLE_MS);

/** Why this reply cannot be sent, or null. */
export function replyProblem(text: string): string | null {
  if (/[\r\n]/.test(text)) return "Scrie răspunsul pe un singur rând.";
  if (new TextEncoder().encode(text).length > REPLY_BYTES) return "Răspunsul este prea lung; deschide sesiunea.";
  return null;
}
