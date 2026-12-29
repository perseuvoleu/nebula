import fs from "node:fs";
import path from "node:path";
import { expect, type Page } from "@playwright/test";
import { test, STATE, afterPolls, changeBoard, login, noHorizontalOverflow, POLL_MS, readAgents, sends, setBehaviour, shot, soon, writeAgents } from "./helpers";

const PHONE = { width: 390, height: 844 };
const MINUTE = 60_000;

const items = (page: Page) => page.getByRole("region", { name: "Decizii în așteptare" }).getByRole("article");
const card = (page: Page, title: string) => page.getByRole("article", { name: title });

/** Two waiting sessions in two projects, the newer one listed first in the fake's state, and one proposed card. */
function seed() {
  const now = Date.now();
  const rows = readAgents();
  Object.assign(rows.find((a) => a.id === "claude-1")!, { status: "needs_feedback", status_changed_at: now - 4 * MINUTE,
    ask: "Bash command\n  pnpm install\nDo you want to proceed?\n❯ 1. Yes\n  2. No" });
  Object.assign(rows.find((a) => a.id === "pi-b")!, { status: "needs_feedback", status_changed_at: now - 185 * MINUTE,
    ask: `Rulez migrarea? ${"tabel_foarte_lung_".repeat(12)}` });
  writeAgents(rows);
  changeBoard((board) => {
    board.cards.push({ ...board.cards[0], id: "01JD0000000000000000000040", number: 40, ref: "#40@leaseweb", title: "Curăță cache-ul de build",
      stage: "backlog", project: "nebula", proposed: true, archived: false, created_at: now - 600 * MINUTE });
  });
}

async function open(page: Page) {
  seed();
  await page.setViewportSize(PHONE);
  await login(page, "/inbox");
  await expect(items(page)).toHaveCount(3);
}

test("phone: one feed across projects, the longest wait first, proposals last, with the question and touch-sized actions", async ({ page }) => {
  await open(page);
  await expect(items(page).getByRole("heading")).toHaveText(["Beta migration", "Claude pe feature", "Curăță cache-ul de build"]);
  await expect(card(page, "Beta migration")).toContainText("3h întârziat");
  await expect(card(page, "Claude pe feature").getByLabel("Întrebarea agentului")).toContainText("Do you want to proceed?");
  await expect(card(page, "Claude pe feature")).not.toContainText("întârziat");
  await expect(page.getByRole("navigation", { name: "Taburi" }).getByRole("link", { name: /INBOX 3/ })).toHaveAttribute("aria-current", "page");
  for (const button of await items(page).getByRole("button").all()) expect((await button.boundingBox())!.height).toBeGreaterThanOrEqual(44);
  await noHorizontalOverflow(page);
  await shot(page, "inbox-390");
  await page.setViewportSize({ width: 320, height: 568 });
  await noHorizontalOverflow(page);
});

test("approve presses the key once in the session shown and the item leaves the feed", async ({ page }) => {
  await open(page);
  await card(page, "Claude pe feature").getByRole("button", { name: "Aprobă" }).click();
  await expect(items(page)).toHaveCount(2);
  await expect(page.getByRole("status")).toContainText("Aprobat: Claude pe feature");
  expect(sends()).toEqual([{ approve: "claude-1" }]);
});

test("a reply goes to that session, and one that fails keeps the text and says so", async ({ page }) => {
  await open(page);
  const beta = card(page, "Beta migration");
  await beta.getByRole("button", { name: "Răspunde" }).click();
  await beta.getByLabel("Răspuns pentru Beta migration").fill("Da, dar fă backup întâi");
  setBehaviour("fail");
  await beta.getByRole("button", { name: "Trimite răspunsul" }).click();
  await expect(beta.getByRole("alert")).toBeVisible();
  await expect(beta.getByLabel("Răspuns pentru Beta migration")).toHaveValue("Da, dar fă backup întâi");
  setBehaviour("ok");
  await beta.getByRole("button", { name: "Trimite răspunsul" }).click();
  await expect(items(page)).toHaveCount(2);
  expect(sends().at(-1)).toEqual({ name: "pi-b", text: "Da, dar fă backup întâi" });
});

test("a dismissed wait sends nothing, survives a reload, can be undone and returns with the next question", async ({ page }) => {
  await open(page);
  await card(page, "Beta migration").getByRole("button", { name: "Ascunde" }).click();
  await expect(items(page)).toHaveCount(2);
  await page.getByRole("button", { name: "Anulează" }).click();
  await expect(items(page)).toHaveCount(3);
  await card(page, "Beta migration").getByRole("button", { name: "Ascunde" }).click();
  await expect(page.getByText("1 ascunsă")).toBeVisible();
  await page.clock.install();
  await login(page, "/inbox");
  await expect(items(page)).toHaveCount(2);
  const rows = readAgents();
  rows.find((a) => a.id === "pi-b")!.status_changed_at = Date.now();
  writeAgents(rows);
  await afterPolls(page, POLL_MS.inbox, () => expect(items(page)).toHaveCount(3, soon));
  expect(sends()).toEqual([]);
});

test("proposals are accepted or rejected on the board", async ({ page }) => {
  await open(page);
  await card(page, "Curăță cache-ul de build").getByRole("button", { name: "Acceptă" }).click();
  await expect(items(page)).toHaveCount(2);
  const board = JSON.parse(fs.readFileSync(path.join(STATE, "board.json"), "utf8"));
  expect(board.cards.find((c: { number: number }) => c.number === 40).proposed).toBe(false);
});

test("a session whose question could not be read, or that moved on meanwhile, is never approved", async ({ page }) => {
  await open(page);
  const rows = readAgents();
  delete rows.find((a) => a.id === "pi-b")!.ask;
  rows.find((a) => a.id === "claude-1")!.status_changed_at = Date.now();
  writeAgents(rows);
  await card(page, "Claude pe feature").getByRole("button", { name: "Aprobă" }).click();
  await expect(card(page, "Beta migration").getByRole("button", { name: "Aprobă" })).toHaveCount(0);
  await expect(card(page, "Beta migration").getByRole("link", { name: "Beta migration" })).toHaveAttribute("href", "/p/beta/s/pi-b");
  expect(sends()).toEqual([]);
});

test("an empty inbox says so, and a failed read is not shown as empty", async ({ page }) => {
  await page.setViewportSize(PHONE);
  await page.route("**/api/inbox", (route) => route.fulfill({ status: 502, json: { error: "x" } }));
  await login(page, "/inbox");
  await expect(page.getByRole("alert")).toContainText("Lista nu a putut fi citită");
  await expect(page.getByText("Niciun agent nu te așteaptă.")).toHaveCount(0);
  await page.unroute("**/api/inbox");
  await expect(page.getByText("Niciun agent nu te așteaptă.")).toBeVisible({ timeout: 15_000 });
});
