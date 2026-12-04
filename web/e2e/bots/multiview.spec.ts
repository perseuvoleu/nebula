import fs from "node:fs";
import path from "node:path";
import { expect, type Page } from "@playwright/test";
import { login, readAgents, sends, test, writeAgents } from "../helpers";

const LAPTOP = path.resolve(__dirname, "../../../.scratch/bots-e2e/peers/laptop/state");
const CHAT = ["Repară redirect-ul de după login", "Am găsit cauza: redirect-ul pierdea parametrul next.", "Am reparat routerul și toate cele 42 de teste trec."];
const SCREEN = [
  "╭──────────────────────────────╮",
  "│ ✻ Welcome to Claude Code!    │",
  "╰──────────────────────────────╯",
  `> ${CHAT[0]}`,
  "",
  `⏺ ${CHAT[1]}`,
  "",
  "⏺ Bash(npm test)",
  "  ⎿  42 passed",
  "",
  `⏺ ${CHAT[2]}`,
  "",
  "╭──────────────────────────────╮",
  "│ >                            │",
  "╰──────────────────────────────╯",
  "  ⏵⏵ accept edits on (shift+tab to cycle)",
  "  Tip: Use /memory to edit your memory",
].join("\n");

const laptopSends = () => fs.existsSync(path.join(LAPTOP, "sends.log"))
  ? fs.readFileSync(path.join(LAPTOP, "sends.log"), "utf8").split("\n").filter(Boolean).map((l) => JSON.parse(l) as Record<string, string>) : [];

/** Three more projects with one orchestrator each, so the five fill a 3×2 grid and leave its sixth slot empty. */
function seedMoreProjects() {
  writeAgents([...readAgents(), ...["gamma", "delta", "epsilon"].map((project) => ({ id: `${project}-1`, name: `Lead ${project}`, kind: "claude",
    status: "running", project, worktree: "main", path: `/srv/${project}`, archived: false, session_id: null }))]);
}

test.beforeEach(() => {
  fs.writeFileSync(path.join(LAPTOP, "worktrees.json"), JSON.stringify([
    { id: "wt-lap", path: "/Users/e2e/alpha", branch: "main", is_main: true, project: "alpha", pinned: false, created_from: null }]));
  fs.writeFileSync(path.join(LAPTOP, "output.txt"), SCREEN);
});

test.afterAll(() => {
  for (const name of ["worktrees.json", "output.txt"]) fs.rmSync(path.join(LAPTOP, name), { force: true });
});

/** This host runs an older nebula that relays the laptop's session without naming the laptop, and cannot read it. */
function mirrorLaptopSessionHere() {
  writeAgents([...readAgents(), { id: "lap-1", name: "Review pe laptop", kind: "claude", status: "finished", project: "alpha",
    worktree: "main", path: "/Users/e2e/alpha", archived: false, session_id: null, read_error: 'no agent named "lap-1" in alpha' }]);
}

function serverErrors(page: Page) {
  const failed: string[] = [];
  page.on("response", (r) => { if (r.url().includes("/api/") && r.status() >= 500) failed.push(`${r.status()} ${r.url()}`); });
  return failed;
}

const card = (page: Page, name: RegExp) => page.locator(".mv-card", { hasText: name });
const ticker = (page: Page, name: RegExp) => page.locator(".mv-node", { has: card(page, name) }).locator("> .mv-ticker");

test("Multiview fills its grid, filters by host and project, rotates real chat under orchestrators and opens local and remote chats", async ({ page }) => {
  mirrorLaptopSessionHere();
  seedMoreProjects();
  const failed = serverErrors(page);
  await page.setViewportSize({ width: 1440, height: 900 });
  await login(page, "/multiview");
  await page.getByRole("button", { name: "Show finished" }).click();

  const grid = page.locator(".mv-grid");
  await expect(card(page, /Review pe laptop/)).toBeVisible();
  await expect(card(page, /Beta migration/)).toBeVisible();
  await expect(card(page, /Lead epsilon/)).toBeVisible();
  await expect(grid.locator(".mv-cell")).toHaveCount(5);
  const paint = await grid.evaluate((el) => {
    const box = el.getBoundingClientRect();
    const cells = Array.from(el.querySelectorAll(".mv-cell")).map((c) => ({ bg: getComputedStyle(c).backgroundColor, area: c.getBoundingClientRect().width * c.getBoundingClientRect().height }));
    const probe = document.createElement("i");
    probe.style.color = "var(--mv-edge)";
    el.append(probe);
    const edge = getComputedStyle(probe).color;
    probe.remove();
    return { grid: getComputedStyle(el).backgroundColor, edge, cells: cells.map((c) => c.bg), covered: cells.reduce((s, c) => s + c.area, 0) / (box.width * box.height) };
  });
  // Polled because a running view transition answers hit tests with the document root.
  const emptySlot = () => grid.evaluate((el) => {
    const box = el.getBoundingClientRect();
    const hit = document.elementFromPoint(box.left + box.width * 5 / 6, box.top + box.height * 3 / 4)!;
    return { isGrid: hit === el, bg: getComputedStyle(hit).backgroundColor };
  });
  expect(new Set(paint.cells)).toEqual(new Set([paint.grid]));
  expect(paint.covered).toBeGreaterThan(5 / 6 - 0.02);
  expect(paint.covered).toBeLessThan(5 / 6 + 0.02);
  await expect.poll(emptySlot).toEqual({ isGrid: true, bg: paint.grid });
  expect(paint.grid).not.toBe(paint.edge);
  const header = page.locator(".mv-root", { hasText: /^gamma$/ });
  await expect(header).toHaveAttribute("data-status", "running");
  expect(await header.evaluate((el) => { const s = getComputedStyle(el); return { bg: s.backgroundColor, ink: s.color, size: s.fontSize, weight: s.fontWeight }; }))
    .toEqual({ bg: "rgb(217, 155, 38)", ink: "rgb(11, 14, 20)", size: "14px", weight: "700" });
  await grid.screenshot({ path: test.info().outputPath("project-headers.png") });

  await expect(card(page, /Review pe laptop/).locator(".mv-host")).toHaveText("laptop");
  await expect(card(page, /A doua sesiune Pi/).locator(".mv-host")).not.toHaveText("laptop");
  const pills = page.locator(".mv-pills");
  await pills.getByRole("button", { name: "@laptop" }).click();
  await expect(card(page, /Review pe laptop/)).toBeVisible();
  await expect(card(page, /A doua sesiune Pi/)).toHaveCount(0);
  await pills.getByRole("button", { name: "All hosts" }).click();
  await pills.getByRole("button", { name: "beta", exact: true }).click();
  await expect(card(page, /Beta migration/)).toBeVisible();
  await expect(card(page, /A doua sesiune Pi/)).toHaveCount(0);
  await pills.getByRole("button", { name: "alpha", exact: true }).click();
  await expect(card(page, /A doua sesiune Pi/)).toBeVisible();
  await expect(card(page, /Beta migration/)).toBeVisible();
  await pills.getByRole("button", { name: "All", exact: true }).click();

  const laptopTicker = ticker(page, /Review pe laptop/);
  await expect(laptopTicker).toHaveAttribute("title", CHAT.join("\n"), { timeout: 25_000 });
  const first = await laptopTicker.textContent();
  expect(CHAT).toContain(first);
  await expect(laptopTicker).not.toHaveText(first!, { timeout: 6_000 });
  await laptopTicker.hover();
  const held = await laptopTicker.textContent();
  await page.waitForTimeout(4_500);
  await expect(laptopTicker).toHaveText(held!);
  await page.mouse.move(0, 0);

  await card(page, /Review pe laptop/).click();
  const pane = page.getByRole("complementary", { name: "Session conversation" });
  const userMessages = pane.getByRole("article", { name: "Your message" });
  const answers = pane.getByRole("article", { name: "Agent reply" });
  await expect(userMessages).toHaveText(CHAT[0]);
  await expect(answers.last()).toHaveText(CHAT[2]);
  const raw = pane.getByRole("button", { name: "Raw", exact: true });
  await raw.click();
  await expect(pane.getByLabel("Session screen")).toContainText("Bash(npm test)");
  await raw.click();
  await expect(pane.getByRole("alert")).toHaveCount(0);
  const before = laptopSends().length;
  await pane.getByRole("textbox", { name: "Message" }).fill("Trimite și un rezumat");
  let release!: () => void;
  const gate = new Promise<void>(resolve => { release = resolve; });
  await page.route("**/api/v1/agents/lap-1/send?*", async route => { await gate; await route.continue(); });
  await pane.getByRole("textbox", { name: "Message" }).press("Enter");
  try {
    await expect(userMessages.last()).toHaveText("Trimite și un rezumat");
  } finally { release(); }
  await expect.poll(() => laptopSends().slice(before)).toEqual([{ name: "lap-1", text: "Trimite și un rezumat" }]);
  await expect(pane.getByRole("alert")).toHaveCount(0);

  fs.writeFileSync(path.join(LAPTOP, "output.txt"), SCREEN + "\n> Trimite și un rezumat\n⏺ Rezumatul cerut.");
  await expect(answers.last()).toHaveText("Rezumatul cerut.");
  await expect(userMessages).toHaveText([CHAT[0], "Trimite și un rezumat"]);

  await card(page, /A doua sesiune Pi/).click();
  await expect(pane.locator('[data-role="assistant"]').last()).toContainText("A doua sesiune Pi lucrează la altceva");
  await expect(pane).not.toContainText("Session is no longer in the fleet");
  const local = sends().length;
  const composer = pane.getByLabel("Mesaj către agent");
  await composer.fill("Continuă cu testele");
  await composer.press("Enter");
  await expect.poll(() => sends().slice(local).filter((s) => "text" in s).map((s) => s.text)).toEqual(["Continuă cu testele"]);

  expect(failed).toEqual([]);
});

test("A new chat shows its first message at once and opens the spawned session's chat as soon as the spawn replies", async ({ page }) => {
  const failed = serverErrors(page);
  await page.setViewportSize({ width: 1440, height: 900 });
  await login(page, "/multiview");
  await page.locator(".mv-root", { hasText: /^alpha$/ }).click();
  const pane = page.getByRole("complementary", { name: "Session conversation" });
  const first = pane.getByRole("textbox", { name: "First message" });
  await first.fill("ce faci");
  let release!: () => void;
  const gate = new Promise<void>(resolve => { release = resolve; });
  await page.route("**/api/v1/spawn*", async route => { await gate; await route.continue(); });
  await first.press("Enter");
  try {
    await expect(pane.getByRole("article", { name: "Your message" })).toHaveText("ce faci");
    await expect(first).toHaveValue("");
    await expect(pane.getByRole("status")).toHaveText(/starting session/i);
  } finally { release(); }
  await expect(pane.getByRole("textbox", { name: "Message" })).toBeVisible();
  await expect(pane.getByRole("article", { name: "Your message" }).first()).toHaveText(/ce faci/);
  await expect(page.locator(".mv-card[aria-pressed=true]")).toHaveCount(1);
  await expect(page).toHaveURL(/session=/);
  expect(failed).toEqual([]);
});
