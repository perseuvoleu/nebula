import test from "node:test";
import assert from "node:assert/strict";
import { type InboxItem, answer, openItems, overdue, replyProblem } from "./inbox.ts";

const item = (id: string, since = 1_000, kind: InboxItem["kind"] = "session"): InboxItem => ({ kind, id, since, title: id, project: "alpha", host: "h",
  agent: "claude", worktree: "main", card: null, ask: "?", selector: "alpha", approvable: true });

test("an answered item leaves at once and comes back when its session never moved on", () => {
  const items = [item("a"), item("b")];
  const answered = answer(new Map(), items[0], 50_000);
  assert.deepEqual(openItems(items, answered, 50_001).map((i) => i.id), ["b"]);
  assert.deepEqual(openItems(items, answered, 70_000).map((i) => i.id), ["a", "b"]);
});

test("a session that asks again shows at once, although its last question was just answered", () => {
  const answered = answer(new Map(), item("a"), 50_000);
  assert.deepEqual(openItems([item("a", 50_500)], answered, 50_600).map((i) => i.id), ["a"]);
});

test("only a blocked session with a known start becomes overdue, after 30 minutes", () => {
  assert.equal(overdue(item("a", 1_000), 1_000 + 30 * 60_000), true);
  assert.equal(overdue(item("a", 1_000), 30 * 60_000), false);
  assert.equal(overdue(item("a", 0), Date.now()), false);
  assert.equal(overdue(item("a", 1_000, "proposal"), Date.now()), false);
});

test("a reply is one line of at most 1000 bytes", () => {
  assert.equal(replyProblem("ș".repeat(500)), null);
  assert.match(replyProblem("ș".repeat(501))!, /prea lung/);
  assert.match(replyProblem("a\nb")!, /un singur rând/);
});
