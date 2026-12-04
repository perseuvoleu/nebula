import assert from "node:assert/strict";
import test from "node:test";
import type { LineageNode } from "./lineage.ts";
import { multiviewTree, visibleProjects } from "./multiview.ts";

function node(label: string, fields: Partial<LineageNode> = {}): LineageNode {
  return { key: label, id: label, label, type: "agent", host: "local", project: "nebula",
    status: "running", dot: "running", archived: false, children: [], ...fields };
}

test("worktrees connect sessions directly to their parent while retaining their checkout and host", () => {
  const worker = node("worker", { host: "findl" });
  const lead = node("lead", { children: [node("checkout", { type: "worktree", branch: "feature", children: [worker] })] });
  const sibling = node("second");
  const other = node("review", { project: "tools" });
  const tree = multiviewTree([node("main", { type: "worktree", children: [lead] }), sibling, other]);
  assert.deepEqual([...tree.keys()], ["nebula", "tools"]);
  assert.deepEqual(tree.get("nebula")?.map(root => root.node.id), ["lead", "second"]);
  assert.deepEqual(tree.get("nebula")?.[0].children, [
    { node: worker, worktree: "feature", breadcrumb: ["nebula", "lead", "worker"], children: [] },
  ]);
});

test("a spawned worker keeps its own branch when the lead runs on a different checkout", () => {
  const worker = node("worker", { branch: "review" });
  const lead = node("lead", { children: [worker] });
  const tree = multiviewTree([node("main", { type: "worktree", children: [lead] })]);
  assert.equal(tree.get("nebula")?.[0].children[0].worktree, "review");
});

test("selected projects share the canvas and an empty selection shows the whole fleet", () => {
  const tree = multiviewTree(["nebula", "tools", "web"].map(project => node(project, { project })));
  assert.deepEqual(visibleProjects(tree, new Set(["nebula", "web"])).map(([name]) => name), ["nebula", "web"]);
  assert.deepEqual(visibleProjects(tree, new Set()).map(([name]) => name), ["nebula", "tools", "web"]);
});
