import { createHash } from "node:crypto";
import os from "node:os";
import path from "node:path";
import { defineConfig, devices } from "@playwright/test";

// Real gateway (web/server.py) on a loopback port, fake `nebula` CLI and synthetic Pi files.
// Workers reload this file without the main process's argv, so the lane travels in the environment.
const asked = process.argv.some((arg, i, argv) => arg === "--project=real" || (arg === "--project" && argv[i + 1] === "real"));
process.env.NEBULA_E2E_LANE ??= asked ? "real" : "fake";
const real = process.env.NEBULA_E2E_LANE === "real";
const checkout = path.resolve(import.meta.dirname, "../..");
const tag = createHash("sha1").update(checkout).digest("hex").slice(0, 8);
process.env.REAL_NEBULA_STATE ??= `/tmp/nre-${tag}`;
// The fake lane's state and gateway logs live under a directory per checkout and run (helpers.ts).
process.env.NEBULA_E2E_RUN ??= `${tag}-${process.pid}`;
process.env.REAL_NEBULA_BIN ??= path.join(checkout, "target/verify-nebula/debug/nebula");
// Run output is per checkout: a bootstrapped worktree links .scratch/ entries to the primary's, and the daemon publishes no path through a symlink.
const scratch = real ? "../../.e2e/web-real" : "../../.e2e/web";

export default defineConfig({
  testDir: "../e2e",
  outputDir: `${scratch}/results`,
  timeout: 60_000,
  expect: { timeout: 10_000 },
  // The fake lane starts one gateway per worker (helpers.ts); the real lane shares one daemon.
  fullyParallel: !real,
  workers: real ? 1 : Math.max(1, Math.floor(os.availableParallelism() * 2 / 3)),
  retries: 0,
  reporter: [["list"], ["../e2e/e2e-run-reporter.ts", { outputDir: `${scratch}/e2e-run`, title: real ? "web e2e, real lane" : "web e2e" }]],
  use: {
    // The webServer's wait line sets E2E_REAL_PORT before the workers start and reload this file.
    ...(real && process.env.E2E_REAL_PORT ? { baseURL: `http://127.0.0.1:${process.env.E2E_REAL_PORT}` } : {}),
    ...devices["Desktop Chrome"],
    locale: "ro-RO",
    trace: "retain-on-failure",
    screenshot: "on",
  },
  ...(real ? { projects: [{ name: "real", testDir: "../e2e/real" }] } : { testIgnore: "**/real/**" }),
  ...(real ? { webServer: {
    command: "python3 ../e2e/serve.py --real",
    // serve.py binds a free port per run (each fake-lane worker's gateway does too, helpers.ts), so checkouts run side by side.
    wait: { stdout: /listening on 127\.0\.0\.1:(?<E2E_REAL_PORT>\d+)/ },
    reuseExistingServer: false,
    timeout: 30_000,
    env: { E2E_PORT: process.env.E2E_REAL_PORT || "0" },
    gracefulShutdown: { signal: "SIGTERM" as const, timeout: 10_000 },
  } } : {}),
});
