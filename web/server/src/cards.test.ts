import { expect, test } from "bun:test";
import { openDb, Store } from "./db";

test("the decisions-only card list keeps a card with a decision and drops one without", () => {
  const store = new Store(openDb(":memory:"));
  const decided = store.createCard({ title: "decided" });
  store.createNode(decided.id, { kind: "decision", title: "use bun" });
  store.createNode(decided.id, { kind: "note", title: "context" });
  const undecided = store.createCard({ title: "undecided" });
  store.createNode(undecided.id, { kind: "plan", title: "plan" });

  const listed = store.listCards({ hasDecisions: true });
  expect(listed.map((c) => [c.title, c.decision_count])).toEqual([["decided", 1]]);
  expect(store.listCards({}).map((c) => c.title).sort()).toEqual(["decided", "undecided"]);
});
