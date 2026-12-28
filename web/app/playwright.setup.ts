import { execFileSync } from "node:child_process";
import { chromium } from "@playwright/test";

/** What the fake lane's opt-in profiles (playwright.config.ts) need before the workers start; returns the teardown. */
export default async function setup() {
  if (process.env.E2E_FAST_POLL === "1") {
    // A child process, so the runner does not keep the bundler's memory for the whole run.
    execFileSync("node_modules/.bin/vite", ["build", "--config", "vite.fast-poll.config.ts", "--logLevel", "error", "--outDir", process.env.E2E_STATIC_DIR!],
      { cwd: import.meta.dirname, stdio: ["ignore", "ignore", "inherit"] });
  }
  if (process.env.E2E_LOW_RAM !== "1") return;
  const browser = await chromium.launchServer();
  // Workers reload playwright.config.ts with this set and connect instead of launching their own browser.
  process.env.E2E_BROWSER_WS = browser.wsEndpoint();
  return () => browser.close();
}
