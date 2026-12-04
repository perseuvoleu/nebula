import assert from "node:assert/strict";
import test from "node:test";
import type { LineageNode } from "./lineage.ts";
import { fleetHosts, hostTag, multiviewTree, visibleProjects } from "./multiview.ts";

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
  const none = new Set<string>();
  assert.deepEqual(visibleProjects(tree, { projects: new Set(["nebula", "web"]), hosts: none }).map(([name]) => name), ["nebula", "web"]);
  assert.deepEqual(visibleProjects(tree, { projects: none, hosts: none }).map(([name]) => name), ["nebula", "tools", "web"]);
});

test("the host filter combines with the project filter and keeps sessions from the server and the laptops", () => {
  const tree = multiviewTree([
    node("serve", { host: "leaseweb" }), node("laptop", { host: "gaitanarus-macbook-pro" }),
    node("other", { host: "apples-macbook-pro" }), node("bills", { project: "facturi", host: "gaitanarus-macbook-pro" }),
  ]);
  assert.deepEqual(fleetHosts(tree), ["apples-macbook-pro", "gaitanarus-macbook-pro", "leaseweb"]);
  const shown = (projects: string[], hosts: string[]) => visibleProjects(tree, { projects: new Set(projects), hosts: new Set(hosts) })
    .map(([name, roots]) => [name, roots.map(root => root.node.id)]);
  assert.deepEqual(shown([], ["leaseweb", "gaitanarus-macbook-pro"]), [["nebula", ["serve", "laptop"]], ["facturi", ["bills"]]]);
  assert.deepEqual(shown(["nebula"], ["gaitanarus-macbook-pro"]), [["nebula", ["laptop"]]]);
  assert.deepEqual(shown(["facturi"], ["apples-macbook-pro"]), []);
});

test("a host tag drops the laptop model suffix", () => {
  assert.equal(hostTag("gaitanarus-macbook-pro"), "gaitanarus");
  assert.equal(hostTag("apples-MacBook-Air.local"), "apples");
  assert.equal(hostTag("leaseweb"), "leaseweb");
});

test("a deleted session disappears at once and its workers move up to its parent", () => {
  const worker = node("worker");
  const lead = node("lead", { children: [node("sub", { children: [worker] })] });
  const tree = multiviewTree([lead, node("gone", { children: [node("orphan")] })], new Set(["sub", "gone"]));
  assert.deepEqual(tree.get("nebula")?.map(root => root.node.id), ["lead", "orphan"]);
  assert.deepEqual(tree.get("nebula")?.[0].children.map(child => child.node.id), ["worker"]);
});
