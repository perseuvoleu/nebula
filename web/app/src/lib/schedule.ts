// Automation schedules: 5-field cron in the server's timezone (Europe/Bucharest).
export const SCHEDULE_PRESETS: { label: string; cron: string }[] = [
  { label: "Zilnic 09:00", cron: "0 9 * * *" },
  { label: "Din oră în oră", cron: "0 * * * *" },
  { label: "Zile lucrătoare 09:00", cron: "0 9 * * 1-5" },
  { label: "Săptămânal, luni 09:00", cron: "0 9 * * 1" },
];

/** The preset a cron expression matches, ignoring spacing; null for a custom expression. */
export function presetOf(cron: string): string | null {
  const norm = cron.trim().split(/\s+/).join(" ");
  return SCHEDULE_PRESETS.find((p) => p.cron === norm)?.label ?? null;
}

/** A five-field cron expression; the server validates the values. */
export const validCron = (cron: string): boolean => cron.trim().split(/\s+/).length === 5;

/** Human label for a schedule: the preset name, or the raw expression. */
export const scheduleLabel = (cron: string): string => presetOf(cron) ?? cron.trim();
