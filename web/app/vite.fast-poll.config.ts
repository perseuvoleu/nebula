import path from "node:path";
import { mergeConfig } from "vite";
import base from "./vite.config.ts";

// The bundle for E2E_FAST_POLL=1 (playwright.config.ts): the app with its poll intervals multiplied by E2E_POLL_SCALE.
// Rewritten at build time so the shipped source carries no test switch. An interval that moved fails the build.
const scale = Number(process.env.E2E_POLL_SCALE);
if (!(scale > 0)) throw new Error("E2E_POLL_SCALE must be a positive number");

const INTERVALS: Record<string, RegExp> = {
  "src/App.tsx": /(SESSIONS_POLL_MS = )(\d+)/g,
  "src/lib/useBoard.ts": /(BOARD_POLL_MS = )(\d+)/g,
  "src/lib/useInbox.ts": /(INBOX_POLL_MS = )(\d+)/g,
  "src/lib/conversation.ts": /(POLL_(?:IDLE|ACTIVE)_MS = )(\d+)/g,
  "src/components/TerminalView.tsx": /(setTimeout\(tick, )(\d+)/g,
  "src/components/home/HomePage.tsx": /(setRefreshTick\(\(n\) => n \+ 1\), )(\d+)/g,
};
const pending = new Set(Object.keys(INTERVALS));

export default mergeConfig(base, {
  plugins: [{
    name: "fast-poll",
    enforce: "pre",
    transform(code: string, id: string) {
      const file = path.relative(import.meta.dirname, id.split("?")[0]);
      if (!INTERVALS[file]) return;
      return code.replace(INTERVALS[file], (_match, head: string, ms: string) => { pending.delete(file); return head + Number(ms) * scale; });
    },
    buildEnd(error?: Error) {
      if (!error && pending.size > 0) throw new Error(`No poll interval found in ${[...pending].join(", ")}`);
    },
  }],
});
