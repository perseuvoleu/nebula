import test from "node:test";
import assert from "node:assert/strict";
import { codeProject, lineageRows, splitProject, type LineageNode } from "./lineage.ts";

const n = (label: string, over: Partial<LineageNode> = {}, children: LineageNode[] = []): LineageNode => ({
  key: label, type: "agent", id: label, host: "leaseweb", project: "nebula", label, status: "running", dot: "running", archived: false, children, ...over,
});

const draw = (roots: LineageNode[], archived = false) => lineageRows(roots, archived).map((r) => r.prefix + r.node.label);

test("rows carry the TUI connectors: ├─ for a sibling below, └─ for the last, │ while an ancestor has more", () => {
  const roots = [n("main", { type: "worktree" }, [n("lead", {}, [n("worker"), n("review")]), n("feat-x", { type: "worktree" }, [n("deep")])])];
  assert.deepEqual(draw(roots), ["main", "├─ lead", "│  ├─ worker", "│  └─ review", "└─ feat-x", "   └─ deep"]);
});

test("archived agents and everything under them stay hidden until shown, and the last visible sibling closes with └─", () => {
  const roots = [n("main", { type: "worktree" }, [n("live"), n("old", { archived: true }, [n("old child")])])];
  assert.deepEqual(draw(roots), ["main", "└─ live"]);
  assert.deepEqual(draw(roots, true), ["main", "├─ live", "└─ old", "   └─ old child"]);
});

test("a node opens in CODE only under a project key the gateway serves", () => {
  const ws = { projects: ["nebula", "vela@findl"], host: "leaseweb" };
  assert.equal(codeProject({ project: "nebula", host: "leaseweb" }, ws), "nebula");
  assert.equal(codeProject({ project: "nebula", host: "local" }, ws), "nebula");
  assert.equal(codeProject({ project: "vela", host: "findl" }, ws), "vela@findl");
  assert.equal(codeProject({ project: "vela", host: "laptop" }, ws), null);
  assert.equal(codeProject({ project: "nebula", host: "laptop" }, ws), "nebula", "the bare project lists its peers' sessions too");
  assert.deepEqual(splitProject("vela@findl"), { project: "vela", host: "findl" });
  assert.deepEqual(splitProject("nebula"), { project: "nebula" });
});
