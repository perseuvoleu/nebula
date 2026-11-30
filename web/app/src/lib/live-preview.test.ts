import test from "node:test";
import assert from "node:assert/strict";
import { livePreview } from "./live-preview.ts";

const claudeScreen = `✻ Cooked for 21s · done 7:45 PM

❯ ok                                                                                                                   

⏺ Write(~/Projects/nebula-worktrees/agent-home-21/.scratch/home-model-switch/issues/04-live-preview-bubble.md)
  ⎿  Wrote 23 lines to
     ~/Projects/nebula-worktrees/agent-home-21/.scratch/home-model-switch/issues/04-live-preview-bubble.md
       1 # 04 — Live preview bubble from the terminal screen
       2 
       3 Status: open
       4 Tier: full
       5 Blocked by: 03
       6 Source: user 2026-11-30 (Q7 = A): chat shows nothing until a message completes; wants streaming-like UX
         .
       7 
       8 ## What
       9 While a session is \`running\`, ConversationView (CODE and HOME, same component) shows one extra last bub
     … +15 lines (~2 KB) 

  Ran 2 shell commands 

⏺ Am pornit worker-ul „Live Preview 04” pentru bula live și i-am cerut să ruleze doar testele care țin de schimbare, cu
  o țintă de vreo 30 de minute. Aștept să termine.

⏺ Running sleep 55
  ⎿  $ sleep 55 (13s)

✻ Thundering… (Wait for ticket 04 worker · 29s · ↓ 1.7k tokens)
  ⎿  Tip: Use /permissions to pre-approve and pre-deny bash, edit, and MCP tools

───────────────────────────────────────────────────────────────────────────────────────────────────────────────────────
❯ faza e ca agentul as
───────────────────────────────────────────────────────────────────────────────────────────────────────────────────────
  -- INSERT -- ⏵⏵ bypass permissions on · 1 background task`;

test("a running Claude screen yields the answer since the last prompt, without the input box, footer, tip or spinner", () => {
  const preview = livePreview(claudeScreen);
  assert.equal(preview.activity, "Thundering… (Wait for ticket 04 worker · 29s · ↓ 1.7k tokens)");
  const lines = preview.text.split("\n");
  assert.equal(lines[0], "Write(~/Projects/nebula-worktrees/agent-home-21/.scratch/home-model-switch/issues/04-live-preview-bubble.md)");
  assert.equal(lines.at(-1), "  ⎿  $ sleep 55 (13s)");
  assert.ok(lines.includes("Am pornit worker-ul „Live Preview 04” pentru bula live și i-am cerut să ruleze doar testele care țin de schimbare, cu"));
  for (const chrome of ["❯", "INSERT", "bypass permissions", "Tip:", "───", "Thundering", "Cooked for"]) {
    assert.ok(!preview.text.includes(chrome), `preview still shows ${chrome}`);
  }
});

test("an idle screen has no activity line", () => {
  const preview = livePreview("⏺ Gata, testele trec.\n\n✻ Cooked for 2m 3s\n\n" + "─".repeat(40) + "\n❯ \n" + "─".repeat(40) + "\n  ⏵⏵ bypass permissions on");
  assert.equal(preview.activity, null);
  assert.equal(preview.text, "Gata, testele trec.");
});

test("a screen without Claude chrome is shown as its raw tail", () => {
  assert.deepEqual(livePreview("pi> build\ncompiling 3/9\n"), { activity: null, text: "pi> build\ncompiling 3/9" });
});
