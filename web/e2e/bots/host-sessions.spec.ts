import fs from "node:fs";
import path from "node:path";
import { expect, type Page } from "@playwright/test";
import { login, readAgents, test, writeAgents } from "../helpers";

const PEERS = path.resolve(__dirname, "../../../.scratch/bots-e2e/peers");

function sshCalls(): Array<{ host: string; command: string }> {
  return fs.readFileSync(path.join(PEERS, "ssh.log"), "utf8").split("\n").filter(Boolean).map((l) => JSON.parse(l));
}

function patchLocal(id: string, patch: Record<string, unknown>) {
  const rows = readAgents();
  Object.assign(rows.find((r) => r.id === id)!, patch);
  writeAgents(rows);
}

async function open(page: Page, name: RegExp) {
  await login(page, "/p/alpha");
  await page.getByRole("button", { name }).click();
  return page.getByLabel("Output de terminal", { exact: true });
}

test("a session this host runs is listed once although the laptop mirrors it", async ({ page }) => {
  await login(page, "/p/alpha");
  await expect(page.getByRole("button", { name: /Review pe laptop/ })).toBeVisible();
  await expect(page.getByRole("button", { name: /Claude pe feature/ })).toHaveCount(1);
  await expect(page.getByRole("button", { name: /Claude pe feature/ })).not.toContainText("@laptop");
});

test("a dead local session shows its saved last screen, read here rather than over ssh", async ({ page }) => {
  patchLocal("claude-1", { status: "finished", alive: false });
  const before = sshCalls().length;
  const output = await open(page, /Claude pe feature/);
  await expect(output).toContainText("[nebula] session not running — last screen saved when it stopped:");
  await expect(output).not.toContainText("Se încarcă outputul…");
  expect(sshCalls().slice(before).filter((c) => !c.command.includes("'agent' 'list'"))).toEqual([]);
});

test("an output read that fails shows the error and stops loading", async ({ page }) => {
  patchLocal("pi-3", { read_error: "the PTY snapshot is gone" });
  const output = await open(page, /Pi fără identitate/);
  await expect(output.getByRole("alert")).toContainText("the PTY snapshot is gone");
  await expect(output).not.toContainText("Se încarcă outputul…");
});

test("a laptop session shows the laptop's model, and choosing another one is refused there", async ({ page }) => {
  await open(page, /Review pe laptop/);
  const chip = page.getByRole("combobox", { name: "Model" });
  await expect(chip).toHaveText("opus");
  await chip.click();
  await page.getByRole("option", { name: "sonnet", exact: true }).click();
  await expect(page.getByRole("alert")).toContainText("modelul se schimbă pe laptop");
  await expect(chip).toHaveText("opus");
  expect(sshCalls().filter((c) => c.command.includes("'restart'"))).toEqual([]);
});

test("a session on a host that cannot report its model shows no chip and no error", async ({ page }) => {
  const asked = page.waitForResponse((r) => r.url().includes("/api/sessions/model") && r.url().includes("box-1"));
  const output = await open(page, /Migrare pe oldbox/);
  await expect(output).toContainText("terminal snapshot for box-1");
  const reply = await asked;
  expect(reply.status()).toBe(200);
  expect(await reply.json()).toMatchObject({ model_choices: [], unavailable: expect.stringMatching(/\S/) });
  await expect(page.getByRole("combobox", { name: "Model" })).toHaveCount(0);
  await expect(page.getByRole("alert")).toHaveCount(0);
});
