import { expect } from "@playwright/test";
import { login, sends, test, TOKEN } from "../helpers";

test("WT draws each project's worktrees as the TUI tree, peers' agents badged @host, and opens a checkout in CODE", async ({ page }) => {
  await page.setViewportSize({ width: 1440, height: 900 });
  await login(page, "/");
  await page.getByRole("tab", { name: "WT" }).click();
  const tree = page.getByRole("region", { name: "Worktree-uri & agenți" });
  await expect(tree).toContainText("alpha");
  await expect(tree).toContainText("beta");
  const feature = tree.getByRole("treeitem").filter({ hasText: "feature/homepage" });
  await expect(feature.first()).toContainText("(wt)");
  await expect(feature.first()).toContainText("from main");
  await expect(feature.first()).toContainText("└─");
  await expect(tree.getByRole("treeitem").filter({ hasText: "Review pe laptop" })).toContainText("@laptop");
  await feature.first().getByRole("button").first().click();
  await expect(page).toHaveURL(/\/p\/alpha\?wt=%2Fsrv%2Falpha-wt$/);
  await expect(page.getByRole("combobox", { name: "Branch / worktree", exact: true })).toHaveValue("/srv/alpha-wt");
  await page.getByRole("button", { name: "Arbore worktree-uri & agenți" }).click();
  const code = page.getByRole("region", { name: "Arbore" });
  await expect(code.getByRole("treeitem").filter({ hasText: "feature/homepage" })).toContainText("from main");
  await code.getByRole("treeitem").filter({ hasText: "Review pe laptop" }).getByRole("button").click();
  await expect(page).toHaveURL(/\/p\/alpha\/s\/lap-1$/);
});

test("⌘K floats the Popout Chat over the page, ⌘P is the palette, and a new universal chat opens in HOME", async ({ page }) => {
  await page.setViewportSize({ width: 1440, height: 900 });
  await login(page, "/decisions");
  await page.keyboard.press("ControlOrMeta+k");
  const popout = page.getByRole("dialog", { name: "Popout Chat" });
  await expect(popout).toBeVisible();
  await expect(popout.getByRole("combobox", { name: "Context" })).toHaveValue("new-universal");
  await page.keyboard.press("ControlOrMeta+p");
  await expect(page.getByRole("dialog", { name: "Command Palette" })).toBeVisible();
  await expect(popout).toHaveCount(0);
  await page.keyboard.press("Escape");

  await page.keyboard.press("ControlOrMeta+k");
  await popout.getByRole("textbox", { name: "Mesaj" }).fill("Ce rulează acum?");
  await popout.getByRole("textbox", { name: "Mesaj" }).press("Enter");
  await expect(popout.getByLabel("Ecranul sesiunii")).toContainText("terminal snapshot for new-", { timeout: 15_000 });
  expect(sends().some((s) => s.new !== undefined && String(s.text).endsWith("Ce rulează acum?"))).toBe(true);
  await expect(page).toHaveURL(/\/decisions$/);

  await popout.getByRole("button", { name: "Open in HOME" }).click();
  await expect(popout).toHaveCount(0);
  await expect(page).toHaveURL(/\/$/);
  await expect(page.getByRole("region", { name: /^Card #\d+$/ })).toContainText("Ce rulează acum?");
});

test("a subagent spawned on another project hangs under its parent chat with an @project badge and opens in CODE", async ({ page, request }) => {
  await page.setViewportSize({ width: 1440, height: 900 });
  const auth = { Authorization: `Bearer ${TOKEN}` };
  const parent = await (await request.post("/api/v1/spawn", { headers: auth, data: { role: "home", project: null, prompt: "Coordonează release-ul" } })).json();
  const child = await request.post("/api/v1/spawn", { headers: auth, data: { role: "worker", project: "beta", prompt: "Rulează testele beta", parent_node_id: parent.node.id } });
  expect(child.status()).toBe(200);

  await login(page, "/");
  await page.getByRole("region", { name: "Chaturi universale" }).getByRole("button", { name: /^Lucrează Coordonează release-ul/ }).click();
  const agents = page.getByRole("region", { name: "Agenți & subagenți" });
  const row = agents.getByRole("treeitem").filter({ hasText: "Rulează testele beta" });
  await expect(row).toContainText("@beta");
  await expect(row).toContainText("└─");
  await row.getByRole("button").click();
  await expect(page).toHaveURL(new RegExp(`/p/beta/s/${(await child.json()).session.id}$`));
});
