import fs from "node:fs";
import path from "node:path";
import { expect, test, type Page } from "@playwright/test";
import { login, readAgents, sends, STATE, TOKEN, writeAgents } from "../helpers";

test.describe.configure({ mode: "serial" });

const auth = { Authorization: `Bearer ${TOKEN}` };
const SID = "eeeeeeee-5555-4555-8555-eeeeeeeeeeee";
let bot: { id: string; name: string; project: string; chat_session_id: string };

function chatSession(patch: Record<string, unknown>) {
  const rows = readAgents();
  const row = rows.find((r) => r.id === bot.chat_session_id)!;
  Object.assign(row, patch);
  writeAgents(rows);
  return row;
}

function transcript(cwd: string, entries: Array<[role: "user" | "assistant", text: string]>) {
  const dir = path.join(STATE, "claude", "projects", fs.realpathSync(cwd).replace(/[^a-zA-Z0-9]/g, "-"));
  fs.mkdirSync(dir, { recursive: true });
  fs.writeFileSync(path.join(dir, `${SID}.jsonl`), entries.map(([role, text], n) => JSON.stringify({
    type: role, uuid: `seed-${n}`, sessionId: SID, cwd, timestamp: "2026-12-01T09:00:00Z",
    message: { role, content: role === "user" ? text : [{ type: "text", text }] },
  }) + "\n").join(""));
}

async function openBot(page: Page, tab = "") {
  await login(page, `/bots/${bot.id}${tab}`);
  await expect(page.getByRole("region", { name: `Bot ${bot.name}` })).toBeVisible();
}

test.beforeAll(async ({ request }) => {
  const res = await request.post("/api/v1/bots", { headers: auth, data: { name: "Scout", job: "urmărește prețuri", instructions: "fii scurt" } });
  expect(res.ok()).toBe(true);
  bot = (await res.json()).bot;
  expect(bot.chat_session_id).toBeTruthy();
  const row = chatSession({ session_id: SID, status: "finished" });
  transcript(row.path, [["user", "Salut, Scout"], ["assistant", "Salut! Urmăresc prețurile."]]);
  const auto = await request.post(`/api/v1/bots/${bot.id}/automations`, { headers: auth,
    data: { title: "Verificare zilnică", prompt: "verifică prețurile", schedule: "0 9 * * *" } });
  expect(auto.ok()).toBe(true);
  const { automation } = await auto.json();
  expect((await request.post(`/api/v1/automations/${automation.id}/run`, { headers: auth, data: {} })).ok()).toBe(true);
  expect((await request.post("/api/v1/memories", { headers: auth,
    data: { kind: "preference", scope: "bot", bot: "scout", title: "Zboruri ieftine", body: "doar sub 100 EUR" } })).ok()).toBe(true);
});

test("the BOTS list renders and a bot opens on Chat with its conversation, read under the project the server names", async ({ page, request }) => {
  const [listed] = (await (await request.get("/api/v1/bots", { headers: auth })).json()).items;
  expect(listed.project).toBe("scout");
  const conversation = page.waitForRequest((r) => /\/api\/conversation\?/.test(r.url()));
  await login(page, "/bots");
  await page.getByRole("complementary", { name: "Boți" }).getByRole("button", { name: /Scout/ }).click();
  await expect(page).toHaveURL(new RegExp(`/bots/${bot.id}$`));
  await expect(page.getByRole("tab", { name: "Chat" })).toHaveAttribute("aria-selected", "true");
  expect(new URL((await conversation).url()).searchParams.get("project")).toBe(listed.project);
  await expect(page.getByRole("log")).toContainText("Urmăresc prețurile");
  await expect(page.getByText("Project is not enabled")).toHaveCount(0);
});

test("a message to a bot whose chat session has no live PTY revives the session and lands in the conversation", async ({ page }) => {
  chatSession({ status: "finished", alive: false });
  await openBot(page);
  await expect(page.getByRole("log")).toContainText("Urmăresc prețurile");
  const sent = page.waitForResponse((r) => r.url().endsWith(`/api/v1/bots/${bot.id}/chat`));
  await page.getByLabel("Mesaj către agent").fill("Cât costă zborul spre Roma?");
  await page.getByRole("button", { name: "Trimite", exact: true }).click();
  expect((await sent).status()).toBe(200);
  await expect(page.getByRole("log")).toContainText("Am primit: Cât costă zborul spre Roma?");
  expect(sends().filter((s) => s.restart)).toEqual([expect.objectContaining({ restart: bot.chat_session_id })]);
  expect(sends().filter((s) => "text" in s && s.name === bot.chat_session_id).map((s) => s.text)).toEqual(["Cât costă zborul spre Roma?"]);
});

test("the Automatizări, Rulări and Memorie tabs load the bot's automation, run and memory", async ({ page }) => {
  await openBot(page);
  const panel = page.getByRole("tabpanel");
  await page.getByRole("tab", { name: /Automatizări/ }).click();
  await expect(panel).toContainText("Verificare zilnică");
  await page.getByRole("tab", { name: /Rulări/ }).click();
  await expect(panel).toContainText("Verificare zilnică");
  await expect(panel).toContainText("rulează");
  await page.getByRole("tab", { name: /Memorie/ }).click();
  await expect(panel).toContainText("Zboruri ieftine");
  await expect(page.getByRole("alert")).toHaveCount(0);
});
