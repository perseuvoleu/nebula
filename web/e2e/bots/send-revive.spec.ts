import { expect } from "@playwright/test";
import { login, readAgents, sends, test, writeAgents } from "../helpers";

function patch(id: string, fields: Record<string, unknown>) {
  const rows = readAgents();
  Object.assign(rows.find((r) => r.id === id)!, fields);
  writeAgents(rows);
}

test.afterEach(() => patch("pi-1", { status: "finished", alive: true }));

test("a message typed into a session whose PTY is gone revives it and is delivered", async ({ page }) => {
  patch("pi-1", { status: "finished", alive: false });
  await login(page, "/p/alpha/s/pi-1");
  const before = sends().length;
  const sent = page.waitForResponse((r) => r.url().endsWith("/api/send"));
  const composer = page.getByLabel("Mesaj către agent");
  await composer.fill("Mai rulează o dată testele");
  await composer.press("Enter");
  expect((await sent).status()).toBe(200);
  await expect(page.locator("article[data-role=user]", { hasText: "Mai rulează o dată testele" })).toHaveCount(1, { timeout: 15_000 });
  await expect(page.getByText("Cererea a eșuat")).toHaveCount(0);
  await expect(page.locator("article[data-attempt=failed]")).toHaveCount(0);
  const log = sends().slice(before);
  expect(log.filter((s) => s.restart)).toEqual([expect.objectContaining({ restart: "pi-1" })]);
  expect(log.filter((s) => "text" in s).map((s) => s.text)).toEqual(["Mai rulează o dată testele"]);
});
