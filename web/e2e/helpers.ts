import fs from "node:fs";
import path from "node:path";
import { spawn } from "node:child_process";
import { expect, test as base, type Page } from "@playwright/test";

export const TOKEN = "e2e-synthetic-token-not-a-secret-0123456789";
const SCRATCH = path.resolve(__dirname, "../../.e2e/web");
// One gateway and state dir per parallel worker, so workers never share the fake host.
const WORKER = Number(process.env.TEST_PARALLEL_INDEX ?? 0);
// A directory per run (playwright.config.ts sets NEBULA_E2E_RUN), so concurrent runs never meet.
const RUN = path.join(SCRATCH, "runs", process.env.NEBULA_E2E_RUN ?? "local");
export const STATE = path.join(RUN, `state-${WORKER}`);
/** The gateway's first seed (serve.py), copied back over STATE before every test. */
const SEED = `${STATE}.seed`;
const GATEWAY_LOG = path.join(RUN, `gateway-${WORKER}.log`);
export const SHOTS = path.join(SCRATCH, "screenshots");

// Every scenario gets a fresh external-agent state; browser contexts alone do
// not isolate transcript appends, renames or sends persisted by the fake CLI.
export const test = base.extend<object, { gateway: string }>({
  gateway: [async ({}, use) => {
    fs.mkdirSync(RUN, { recursive: true });
    const log = fs.openSync(GATEWAY_LOG, "w");
    // E2E_PORT=0: serve.py binds a free port itself and announces it, so no other process can answer for this worker.
    const server = spawn("python3", ["serve.py"], { cwd: __dirname, stdio: ["ignore", "pipe", log],
      env: { ...process.env, E2E_PORT: "0", E2E_STATE: STATE } });
    fs.closeSync(log);
    const orphan = () => server.kill("SIGKILL");
    process.once("exit", orphan);
    const exited = new Promise<void>((resolve) => { server.once("exit", () => resolve()); server.once("error", () => resolve()); });
    let startup: ReturnType<typeof setTimeout> | undefined;
    let started = false;
    try {
      const url = await new Promise<string>((resolve, reject) => {
        let out = "";
        server.stdout.on("data", (chunk: Buffer) => {
          fs.appendFileSync(GATEWAY_LOG, chunk);
          out += chunk;
          const listening = out.match(/listening on (127\.0\.0\.1:\d+)/);
          if (listening) resolve(`http://${listening[1]}`);
        });
        server.once("exit", (code) => reject(new Error(`gateway exited (${code}) before listening; see ${GATEWAY_LOG}`)));
        server.once("error", reject);
        startup = setTimeout(() => reject(new Error(`gateway did not listen within 30 s; see ${GATEWAY_LOG}`)), 30_000); // bar-ok: bounds a child's startup; the listening line is the condition
      });
      started = true;
      fs.cpSync(STATE, SEED, { recursive: true });
      await use(url);
    } finally {
      clearTimeout(startup);
      process.removeListener("exit", orphan);
      if (server.pid !== undefined && server.exitCode === null && server.signalCode === null) {
        server.kill("SIGTERM");
        const stuck = setTimeout(() => server.kill("SIGKILL"), 5_000); // bar-ok: escalation deadline for a child that ignores SIGTERM
        await exited;
        clearTimeout(stuck);
      }
      for (const dir of [STATE, SEED]) fs.rmSync(dir, { recursive: true, force: true });
      if (started) fs.rmSync(GATEWAY_LOG, { force: true });
      try { fs.rmdirSync(RUN); } catch { /* other workers of this run still hold files here */ }
    }
  }, { scope: "worker", auto: true }],
  baseURL: async ({ gateway }, use) => use(gateway),
  page: async ({ page }, use) => {
    // Retried: a request the previous test left in flight can still write here.
    fs.rmSync(STATE, { recursive: true, force: true, maxRetries: 5 });
    fs.cpSync(SEED, STATE, { recursive: true });
    await use(page);
  },
});

/** Opens `url` signed in. The fake lane skips the login form, which reconnect.spec.ts and the logout tests cover; the real lane uses it. */
export async function login(page: Page, url = "/code") {
  if (process.env.NEBULA_E2E_LANE === "real") {
    await page.goto(url);
    await page.getByLabel("Token de acces").fill(TOKEN);
    await page.getByRole("button", { name: "Conectare" }).click();
  } else {
    // The app keeps its token in sessionStorage, which storageState does not carry. Only this navigation gets it, so a logout stays logged out.
    const signIn = await page.addInitScript((token) => { if (window === window.top) sessionStorage.setItem("nebula-token", token); }, TOKEN);
    await page.goto(url);
    await signIn.dispose();
  }
  await expect(page.getByLabel("Token de acces")).toHaveCount(0);
  if (/\/s\//.test(url)) await expect(page.getByLabel("Mesaj către agent")).toBeVisible();
  else if (/^\/(code|p\/|\?view=all)/.test(url)) await expect(page.getByRole("combobox", { name: "Proiect", exact: true })).toBeVisible();
  else if (!url.startsWith("/board")) await expect(page.getByRole("navigation", { name: "Taburi" })).toBeVisible();
}

export function readAgents(): Array<Record<string, unknown> & { id: string; name: string; status: string; path: string; session_id: string | null }> {
  return JSON.parse(fs.readFileSync(path.join(STATE, "agents.json"), "utf8"));
}

export function writeAgents(rows: unknown): void {
  fs.writeFileSync(path.join(STATE, "agents.json"), JSON.stringify(rows, null, 1));
}

export function sends(): Array<Record<string, string>> {
  return fs.readFileSync(path.join(STATE, "sends.log"), "utf8").split("\n").filter(Boolean).map((l) => JSON.parse(l));
}

export function setBehaviour(value: "ok" | "fail" | "hang" | "silent"): void {
  fs.writeFileSync(path.join(STATE, "behaviour"), value);
}

function sessionFile(agentId: string): string {
  const agent = readAgents().find((a) => a.id === agentId)!;
  const dir = path.join(STATE, "pi", "sessions", `--${agent.path.replace(/^\//, "").replace(/[/\\:]/g, "-")}--`);
  return fs.readdirSync(dir).filter((f) => f.endsWith(`_${agent.session_id}.jsonl`)).map((f) => path.join(dir, f))[0];
}

/** Simulate the host agent persisting an entry (what Pi does when a message completes). */
export function appendEntry(agentId: string, message: Record<string, unknown>, id = Math.random().toString(16).slice(2, 10), parentId?: string): void {
  const file = sessionFile(agentId);
  const lines = fs.readFileSync(file, "utf8").split("\n").filter(Boolean).map((l) => JSON.parse(l));
  const parent = parentId ?? (lines.length > 1 ? lines[lines.length - 1].id : null);
  fs.appendFileSync(file, JSON.stringify({ type: "message", id, parentId: parent, timestamp: new Date().toISOString(), message }) + "\n");
}

export const assistantText = (text: string) => ({ role: "assistant", content: [{ type: "text", text }], api: "x", provider: "p", model: "m", usage: {}, stopReason: "stop", timestamp: Date.now() });
export const userText = (text: string) => ({ role: "user", content: text, timestamp: Date.now() });

export function setStatus(agentId: string, status: string): void {
  const rows = readAgents();
  rows.find((a) => a.id === agentId)!.status = status;
  writeAgents(rows);
}

const POLL_SCALE = Number(process.env.E2E_POLL_SCALE ?? 1);
/** The app's poll intervals (App.tsx, useBoard.ts, conversation.ts, TerminalView.tsx), scaled as the bundle under test is (vite.fast-poll.config.ts). */
export const POLL_MS = { sessions: 5000 * POLL_SCALE, board: 3000 * POLL_SCALE, inbox: 5000 * POLL_SCALE, conversation: 2500 * POLL_SCALE, terminal: 2500 * POLL_SCALE };
/** For an assertion inside afterPolls: fail fast so the next interval runs. */
export const soon = { timeout: 1_000 };

/** With page.clock installed, run one poll interval at a time until `check` passes, instead of waiting real time for a poll.
 *  At most `polls` intervals, so a much slower poll still fails; it fails with the check's last error. */
export async function afterPolls(page: Page, interval: number, check: () => Promise<void>, polls = 4) {
  for (let poll = 1; ; poll++) {
    await page.clock.runFor(interval);
    try {
      await check();
      return;
    } catch (error) {
      if (poll >= polls) throw error;
    }
  }
}

export async function noHorizontalOverflow(page: Page) {
  const overflow = await page.evaluate(() => ({
    doc: document.documentElement.scrollWidth - window.innerWidth,
    body: document.body.scrollWidth - window.innerWidth,
  }));
  expect(overflow.doc, "document must not scroll horizontally").toBeLessThanOrEqual(0);
  expect(overflow.body, "body must not scroll horizontally").toBeLessThanOrEqual(0);
}

type BoardHost = { host: string; writers: number; writer_slots: number | null; checkouts: unknown[]; needs_you: number; stale: boolean };

export type BoardState = { version: number; cards: Record<string, unknown>[]; decisions: Record<string, unknown>[]; hosts: BoardHost[];
  away: { finished: { id: unknown; at: number }[]; needs_you: Record<string, unknown>[] };
  details: Record<string, { sessions: Record<string, unknown>[]; artifacts: Record<string, unknown>[]; log: unknown[] }> };

function readBoardState(): BoardState {
  return JSON.parse(fs.readFileSync(path.join(STATE, "board.json"), "utf8"));
}

/** fake_nebula.py's board_lock: without it, a change here and a CLI write at the same moment lose one of the two. */
function withBoardLock(work: () => void): void {
  const lock = path.join(STATE, "board.lock");
  const deadline = Date.now() + 5_000;
  for (;;) {
    try {
      fs.closeSync(fs.openSync(lock, "wx"));
      break;
    } catch (error) {
      if ((error as NodeJS.ErrnoException).code !== "EEXIST" || Date.now() > deadline) throw error;
      Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 1);
    }
  }
  try { work(); } finally { fs.rmSync(lock, { force: true }); }
}

/** Change the fake host's board the way a daemon write does: one version bump per change. */
export function changeBoard(change: (board: BoardState) => void): void {
  withBoardLock(() => {
    const board = readBoardState();
    change(board);
    board.version += 1;
    const temporary = path.join(STATE, ".board.json.helper");
    fs.writeFileSync(temporary, JSON.stringify(board));
    fs.renameSync(temporary, path.join(STATE, "board.json"));
  });
}

/** Store an artifact's files where the gateway serves them (NEBULA_WEB_ARTIFACTS/<id>/). */
export function storeArtifact(id: string, files: Record<string, string | Buffer>): void {
  for (const [name, bytes] of Object.entries(files)) {
    const file = path.join(STATE, "artifacts", id, name);
    fs.mkdirSync(path.dirname(file), { recursive: true });
    fs.writeFileSync(file, bytes);
  }
}

export async function shot(page: Page, name: string) {
  fs.mkdirSync(SHOTS, { recursive: true });
  await page.screenshot({ path: path.join(SHOTS, `${name}.png`), fullPage: false });
}
