import { existsSync } from "node:fs";

/** Adds a project to the legacy gateway's allowlist; returns the actions it took. */
export type Allowlist = (project: string) => Promise<string[]>;

const listed = (value: string) => value.split(",").map((s) => s.trim()).filter(Boolean);

const restartLegacy = async () =>
  (await Bun.spawn(["systemctl", "--user", "restart", "nebula-web-legacy.service"], { stdout: "pipe", stderr: "pipe" }).exited) === 0;

/** The legacy gateway on :8766 serves /api/conversation only for projects in NEBULA_WEB_PROJECTS. */
export function legacyAllowlist(
  envPath = `${process.env.HOME ?? ""}/.config/nebula-web.env`,
  restart: () => Promise<boolean> = restartLegacy,
): Allowlist {
  return async (project) => {
    if (!existsSync(envPath)) return [];
    const text = await Bun.file(envPath).text();
    const m = text.match(/^NEBULA_WEB_PROJECTS=(.*)$/m);
    if (!m) return [];
    const list = listed(m[1]);
    if (list.includes(project)) return [];
    list.push(project);
    await Bun.write(envPath, text.replace(/^NEBULA_WEB_PROJECTS=.*$/m, `NEBULA_WEB_PROJECTS=${list.join(",")}`));
    return (await restart()) ? ["nebula-web.env", "restarted-legacy"] : ["nebula-web.env"];
  };
}

/** The projects the legacy gateway enables, read fresh so a project added by `legacyAllowlist` counts at once. */
export function legacyProjects(envPath = `${process.env.HOME ?? ""}/.config/nebula-web.env`): () => Promise<string[]> {
  return async () => {
    const m = existsSync(envPath) ? (await Bun.file(envPath).text()).match(/^NEBULA_WEB_PROJECTS=(.*)$/m) : null;
    return listed(m?.[1] ?? process.env.NEBULA_WEB_PROJECTS ?? "");
  };
}
