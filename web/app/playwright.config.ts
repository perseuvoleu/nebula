import { createHash } from "node:crypto";
import path from "node:path";
import { defineConfig, devices } from "@playwright/test";

// Real gateway (web/server.py) on a loopback port, fake `nebula` CLI and synthetic Pi files.
// Workers reload this file without the main process's argv, so the lane travels in the environment.
const asked = (lane: string) => process.argv.some((arg, i, argv) => arg === `--project=${lane}` || (arg === "--project" && argv[i + 1] === lane));
process.env.NEBULA_E2E_LANE ??= asked("real") ? "real" : asked("bots") ? "bots" : "fake";
const real = process.env.NEBULA_E2E_LANE === "real";
// The bots lane puts the Bun server (/api/v1) in front of the fake lane's gateway.
const bots = process.env.NEBULA_E2E_LANE === "bots";
const checkout = path.resolve(import.meta.dirname, "../..");
process.env.REAL_NEBULA_STATE ??= `/tmp/nre-${createHash("sha1").update(checkout).digest("hex").slice(0, 8)}`;
process.env.REAL_NEBULA_BIN ??= path.join(checkout, "target/verify-nebula/debug/nebula");
const PORT = Number((real ? process.env.E2E_REAL_PORT : bots ? process.env.E2E_BOTS_PORT : process.env.E2E_FAKE_PORT) || (real ? 8791 : bots ? 8792 : 8790));
const scratch = real ? "../../.scratch/real-e2e" : "../../.scratch/mobile-chat-e2e";

export default defineConfig({
  testDir: "../e2e",
  outputDir: `${scratch}/results`,
  timeout: 60_000,
  expect: { timeout: 10_000 },
  fullyParallel: false,
  workers: 1,
  retries: 0,
  reporter: [["list"], ["../e2e/e2e-run-reporter.ts", { outputDir: `${scratch}/e2e-run`, title: real ? "web e2e, real lane" : "web e2e" }]],
  use: {
    baseURL: `http://127.0.0.1:${PORT}`,
    ...devices["Desktop Chrome"],
    locale: "ro-RO",
    trace: "retain-on-failure",
    screenshot: "on",
  },
  ...(real ? { projects: [{ name: "real", testDir: "../e2e/real" }] }
    : bots ? { projects: [{ name: "bots", testDir: "../e2e/bots" }] } : { testIgnore: ["**/real/**", "**/bots/**"] }),
  webServer: {
    command: real ? "python3 ../e2e/serve.py --real" : bots ? "python3 ../e2e/serve.py --bots" : `python3 ../e2e/serve.py`,
    url: `http://127.0.0.1:${PORT}/`,
    reuseExistingServer: false,
    timeout: 30_000,
    env: { E2E_PORT: String(PORT) },
    ...(real || bots ? { gracefulShutdown: { signal: "SIGTERM" as const, timeout: 10_000 } } : {}),
  },
});
