import { Cron } from "croner";
import type { Store } from "./db";
import type { Bots } from "./bots";

export const SCHEDULE_TZ = "Europe/Bucharest";
export const TICK_MS = 30_000;

/** Next fire time strictly after `from` for a 5-field cron in Europe/Bucharest, or null when the pattern never fires. */
export function nextRunAt(schedule: string, from: number): number | null {
  return new Cron(schedule, { timezone: SCHEDULE_TZ, paused: true }).nextRun(new Date(from))?.getTime() ?? null;
}

/** An error message for a schedule that is not a valid 5-field cron, else null. */
export function scheduleError(schedule: string): string | null {
  if (schedule.trim().split(/\s+/).length !== 5) return "schedule must be a 5-field cron (min hour day month weekday)";
  try { nextRunAt(schedule, Date.now()); return null; } catch (err) { return (err as Error).message; }
}

export class Scheduler {
  private busy = false;
  private timer: ReturnType<typeof setInterval> | null = null;

  constructor(private store: Store, private bots: Bots) {}

  /** Starts every due automation once, moving its next_run_at forward first so an overlapping tick cannot fire it twice. */
  async tick(now = Date.now()): Promise<void> {
    if (this.busy) return;
    this.busy = true;
    try {
      const starts = this.store.dueAutomations(now).map((a) => {
        this.store.patchAutomation(a.id, { next_run_at: safeNext(a.schedule, now) });
        return this.bots.startRun(a, now).catch((err) => console.error("automation run", a.id, err));
      });
      await Promise.all(starts);
      await this.bots.sweepRuns(now);
    } finally {
      this.busy = false;
    }
  }

  start(): void {
    for (const bot of this.store.listBots()) {
      for (const a of this.store.listAutomations(bot.id)) {
        if (a.enabled && a.next_run_at === null) this.store.patchAutomation(a.id, { next_run_at: safeNext(a.schedule, Date.now()) });
      }
    }
    this.timer = setInterval(() => { this.tick().catch((err) => console.error("scheduler tick", err)); }, TICK_MS);
  }

  stop(): void {
    if (this.timer) clearInterval(this.timer);
    this.timer = null;
  }
}

function safeNext(schedule: string, from: number): number | null {
  try { return nextRunAt(schedule, from); } catch { return null; }
}
