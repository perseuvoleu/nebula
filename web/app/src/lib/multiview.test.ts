import assert from "node:assert/strict";
import test from "node:test";
import type { HomeLink, LineageNode } from "./lineage.ts";
import {
  screenTurns, chatTransport, draftHost, mergeSpawned, spawnedSession, findSelected, fleetHosts, gridShape, hostTag, landDraft, linkChips, multiviewTree, orchestratorInfo, placeAt, readLayout, resetLayout,
  projectStatus, rollup, visibleProjects, type Draft, type MultiviewSession, chatPhase, pollDelay, ScreenCache, BURST_MS, mergeTurns, keepSent, type ChatTurn,
} from "./multiview.ts";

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

const done = (label: string, fields: Partial<LineageNode> = {}) => node(label, { status: "finished", dot: "done", ...fields });
const roots = (items: LineageNode[], filter: Partial<Parameters<typeof visibleProjects>[1]> = {}) =>
  visibleProjects(multiviewTree(items), { projects: new Set(), hosts: new Set(), ...filter }).flatMap(([, rs]) => rs);
const shape = (sessions: MultiviewSession[]): unknown[] => sessions.map(s => s.children.length ? [s.node.id, shape(s.children)] : s.node.id);

test("a lead's pill counts running and finished workers across its whole subtree", () => {
  const lead = node("lead", { children: [node("w1"), done("w2"), node("w3", { status: "waiting", dot: "needs", children: [done("w4")] })] });
  assert.deepEqual(rollup(multiviewTree([lead]).get("nebula")![0]), { running: 1, done: 2, total: 4 });
  assert.deepEqual(rollup(multiviewTree([node("solo")]).get("nebula")![0]), { running: 0, done: 0, total: 0 });
});

test("finished standalone sessions hide unless asked for, and a finished subtree stays as one summary node", () => {
  const items = [done("old"), done("batch", { children: [done("a"), done("b")] }), node("live")];
  assert.deepEqual(shape(roots(items, { showFinished: false })), [["batch", ["a", "b"]], "live"]);
  assert.deepEqual(rollup(roots(items, { showFinished: false })[0]), { running: 0, done: 2, total: 2 });
  assert.deepEqual(shape(roots(items, { showFinished: true })), ["old", ["batch", ["a", "b"]], "live"]);
});

test("a session kept on this page stays visible after its turn finishes, with the ancestors that connect it", () => {
  const items = [done("fresh"), done("old"), node("lead", { status: "idle", dot: "off", children: [done("answered")] })];
  const keepIds = new Set(["fresh", "answered"]);
  assert.deepEqual(shape(roots(items, { showFinished: false, keepIds })), ["fresh", ["lead", ["answered"]]]);
  assert.deepEqual(shape(roots(items, { needsMe: true, keepIds })), ["fresh", ["lead", ["answered"]]]);
  assert.deepEqual(shape(roots(items, { showFinished: false })), [["lead", ["answered"]]]);
  assert.deepEqual(shape(roots(items, { needsMe: true })), []);
});

test("needs me keeps only waiting and running sessions with the ancestors that connect them", () => {
  const items = [
    node("lead", { status: "idle", dot: "off", children: [done("w1"), node("w2", { status: "idle", dot: "off", children: [node("w3", { status: "waiting", dot: "needs" })] })] }),
    node("quiet", { status: "idle", dot: "off" }),
    node("busy", { children: [node("calm", { status: "idle", dot: "off" })] }),
    node("elsewhere", { project: "tools", status: "idle", dot: "off" }),
  ];
  assert.deepEqual(shape(roots(items, { needsMe: true })), [["lead", [["w2", ["w3"]]]], "busy"]);
  assert.deepEqual(visibleProjects(multiviewTree(items), { projects: new Set(), hosts: new Set(), needsMe: true }).map(([name]) => name), ["nebula"]);
});

test("Home link chips count each kind once, finished tickets apart, and skip empty kinds", () => {
  const link = (kind: HomeLink["kind"], status = "todo"): HomeLink => ({ id: kind + status, card_id: "c", kind, title: kind, summary: "", status, artifact_url: null });
  assert.deepEqual(linkChips([link("ticket", "done"), link("recap", "review"), link("ticket"), link("decision", "done"), link("ticket", "done")]), [
    { kind: "recap", count: 1, done: 0 }, { kind: "ticket", count: 3, done: 2 }, { kind: "decision", count: 1, done: 1 },
  ]);
  assert.deepEqual(linkChips(undefined), []);
});

test("saved positions survive new elements, and a reset clears one project or all", () => {
  let layout = readLayout(JSON.stringify({ nebula: { a: { x: 10, y: 20 }, bad: { x: "1" } }, junk: 3 }));
  assert.deepEqual(layout, { nebula: { a: { x: 10, y: 20 } } });
  layout = placeAt(placeAt(layout, "tools", "@tools", { x: 5, y: 6 }), "nebula", "b", { x: 1, y: 2 });
  assert.deepEqual(layout.nebula, { a: { x: 10, y: 20 }, b: { x: 1, y: 2 } });
  assert.equal(layout.nebula.fresh, undefined);
  assert.deepEqual(resetLayout(layout, "nebula"), { tools: { "@tools": { x: 5, y: 6 } } });
  assert.deepEqual(resetLayout(layout), {});
  assert.deepEqual(readLayout("not json"), {});
});

test("the canvas splits into one equal cell per shown project", () => {
  const cells = (n: number) => { const { cols, rows } = gridShape(n); return `${cols}x${rows}`; };
  assert.deepEqual([0, 1, 2, 3, 4, 5, 7, 9, 10].map(cells), ["1x1", "1x1", "2x1", "3x1", "2x2", "3x2", "3x3", "3x3", "4x3"]);
});

const workspace = { host: "leaseweb", projects: ["nebula", "vela@findl"] };

test("a session on another host reads and replies through the fleet agents API even when the gateway knows its project", () => {
  assert.deepEqual(chatTransport(node("r", { host: "findl", project: "vela" }), workspace), { kind: "fleet" });
  assert.deepEqual(chatTransport(node("r", { host: "gaitanarus-macbook-pro" }), workspace), { kind: "fleet" });
});

test("a gateway-local session uses the conversation API until the gateway loses it or refuses replies", () => {
  const local = node("l", { host: "leaseweb" });
  assert.deepEqual(chatTransport(local, workspace), { kind: "gateway", project: "nebula" });
  assert.deepEqual(chatTransport(node("l", { host: "local" }), workspace), { kind: "gateway", project: "nebula" });
  assert.deepEqual(chatTransport(local, workspace, { phase: "loading", capabilities: null }), { kind: "gateway", project: "nebula" });
  assert.deepEqual(chatTransport(local, workspace, { phase: "error", capabilities: null }), { kind: "fleet" });
  assert.deepEqual(chatTransport(local, workspace, { phase: "unsupported", capabilities: { send: false } }), { kind: "fleet" });
  assert.deepEqual(chatTransport(local, workspace, { phase: "unsupported", capabilities: { send: true } }), { kind: "fleet" });
  assert.deepEqual(chatTransport(node("l", { host: "leaseweb", project: "unknown" }), workspace), { kind: "fleet" });
  assert.deepEqual(chatTransport(local, null), { kind: "fleet" });
});

test("an orchestrator's info row rotates its latest chat messages, else names who waits and who runs", () => {
  const workers = () => [node("asks", { status: "waiting", dot: "needs" }), node("busy"), done("w1"), done("w2")];
  const chatty = node("lead", { kind: "claude", branch: "feat", chat: ["Fixed the redirect.", "All 42 tests pass."], children: workers() });
  assert.deepEqual(orchestratorInfo(multiviewTree([chatty]).get("nebula")![0]), ["Fixed the redirect.", "All 42 tests pass."]);
  const quiet = node("lead", { kind: "claude", branch: "feat", children: workers() });
  assert.deepEqual(orchestratorInfo(multiviewTree([quiet]).get("nebula")![0]), ["Needs input: asks", "Running: busy"]);
  const finished = node("solo", { kind: "codex", status: "finished", dot: "done", children: [done("a"), done("b")] });
  assert.deepEqual(orchestratorInfo(multiviewTree([finished]).get("nebula")![0]), []);
  const many = node("lead", { children: [node("x"), node("y"), node("z")] });
  assert.deepEqual(orchestratorInfo(multiviewTree([many]).get("nebula")![0]), ["Running: x +2"]);
});

test("a project-label draft targets the filtered host, else the shown orchestrators' host, else the gateway", () => {
  const roots = multiviewTree([node("a", { host: "findl" }), node("b", { host: "laptop" })]).get("nebula")!;
  assert.equal(draftHost(roots, new Set(["laptop"]), "leaseweb"), "laptop");
  assert.equal(draftHost(roots, new Set(["zeta", "findl"]), "leaseweb"), "findl");
  assert.equal(draftHost([], new Set(["zeta"]), "leaseweb"), "zeta");
  assert.equal(draftHost(roots, new Set(), "leaseweb"), "findl");
  assert.equal(draftHost([], new Set(), "leaseweb"), "leaseweb");
});

test("an open session stays selected when a later poll moves it to its real host", () => {
  const tree = multiviewTree([node("lead", { host: "findl", children: [node("w", { host: "findl" })] }), node("lead", { host: "laptop", project: "tools" })]);
  const pick = (sel: { session: string; host: string; project: string }) => { const s = findSelected(tree, sel); return s && s.node.host + "/" + s.node.project; };
  assert.equal(pick({ session: "lead", host: "laptop", project: "tools" }), "laptop/tools");
  assert.equal(pick({ session: "lead", host: "leaseweb", project: "nebula" }), "findl/nebula");
  assert.equal(pick({ session: "w", host: "leaseweb", project: "other" }), "findl/nebula");
  assert.equal(pick({ session: "gone", host: "findl", project: "nebula" }), undefined);
});

test("a late spawn reply lands only on the draft that sent it", () => {
  const first: Draft = { id: "draft:1", project: "nebula", host: "local", parent: null, kind: "claude" };
  const second: Draft = { ...first, id: "draft:2" };
  assert.deepEqual(landDraft(first, "draft:1", "01S"), { ...first, sessionId: "01S" });
  assert.equal(landDraft(second, "draft:1", "01S"), second);
  assert.equal(landDraft(null, "draft:1", "01S"), null);
});

test("Claude turns retain Markdown and omit tool output and the empty composer", () => {
  const screen = ["❯ Show the code", "⏺ Read(main.ts)", "  ⎿  Read 12 lines",
    "\x1b[32m⏺ Use `run()`:\x1b[0m", "  ```ts", "  if (ok) {", "    run();", "  }", "  ```", "╭─────╮", "│ >   │", "╰─────╯",
    "  ⏵⏵ accept edits on (shift+tab to cycle)", "Tip: Try /memory"].join("\n");
  assert.deepEqual(screenTurns(screen, "claude"), [
    { role: "user", text: "Show the code" },
    { role: "assistant", text: "Use `run()`:\n```ts\nif (ok) {\n  run();\n}\n```" },
  ]);
});

test("Codex keeps the conversation above its prompt suggestion and context meter", () => {
  const screen = ["│ >_ OpenAI Codex │", "› Explain the change", "• Explored", "  └ Read router.ts", "─ Worked for 15s ─────────", "• It preserves `next`.",
    "", "› Summarize recent commits", "", "  gpt-5-codex · 61% context left · ~/code", "-- INSERT --"].join("\n");
  assert.deepEqual(screenTurns(screen, "codex"), [
    { role: "user", text: "Explain the change" }, { role: "assistant", text: "It preserves `next`." },
  ]);
});

test("Antigravity separates unmarked replies from thought, command and promotion rows", () => {
  const screen = ["Antigravity CLI", "────────", "> Ready?", "", "○ Thought for 3.8s (Checking.)",
    "● Ran (nebula status) (ctrl+o to expand)", "", "  Yes.", "", " ┃ Introducing Gemini 4 Neon",
    " ┃ esc to dismiss", "────────", "> Auto mode: edits & safe commands auto-approved (shift+tab to cycle)",
    "────────", "? for shortcuts"].join("\n");
  assert.deepEqual(screenTurns(screen, "antigravity"), [
    { role: "user", text: "Ready?" }, { role: "assistant", text: "Yes." },
  ]);
});

test("an Antigravity trust screen has no conversation yet", () => {
  const screen = ["Do you trust the contents of this project?", "> Yes, I trust this folder", "  No, exit",
    "  ↑/↓ Navigate · enter Confirm", "auto · Gemini 4 Neon · medium"].join("\n");
  assert.deepEqual(screenTurns(screen, "antigravity"), []);
});

test("Claude's ghost suggestion inside the bottom composer box is not a sent message", () => {
  const screen = ["❯ Add the dependency", "", "⏺ Should I install it?", "", "──────────", "❯ install it", "──────────",
    "  -- INSERT -- ⏵⏵ bypass permissions on (shift+tab to cycle)"].join("\n");
  assert.deepEqual(screenTurns(screen, "claude"), [
    { role: "user", text: "Add the dependency" }, { role: "assistant", text: "Should I install it?" },
  ]);
});

test("Claude's banner, effort spinner and turn duration stay out of chat", () => {
  const screen = [" ▐▛███▜▌   Claude Code v2.1.333", "▝▜█████▛▘  Opus 4.5 · Claude Max", "  ▘▘ ▝▝    ~/Projects/nebula", "",
    "❯ Go", "", "⏺ Done.", "", "Churning… ◐ medium · /effort", "Cogitated for 5s · done 1:43 PM", "✻ Baked for 9m 23s · done 4:19 PM"].join("\n");
  assert.deepEqual(screenTurns(screen, "claude"), [{ role: "user", text: "Go" }, { role: "assistant", text: "Done." }]);
});

test("a fresh Codex suggestion above the shortcut hint stays out of chat", () => {
  assert.deepEqual(screenTurns("› Ask Codex to do anything\n\n  ? for shortcuts", "codex"), []);
});

test("Codex table borders, its empty composer hint and its model status bar stay out of chat", () => {
  const screen = ["› Hi", "• Hello.", "┬────────────┬──────┼────┴", "  Ask Codex to do anything", "GPT-6.2-Astra high · ~/Projects/asiguraris"].join("\n");
  assert.deepEqual(screenTurns(screen, "codex"), [{ role: "user", text: "Hi" }, { role: "assistant", text: "Hello." }]);
});

test("status, spinner and tool lines after a sent prompt never join the user's message", () => {
  const claude = ["❯ fix the login", "  and the redirect", "", "  Searching 4 files", "Read 3 files", "· Working… (3s)", "⠋ Running npm test",
    "✽ Churning… (5s · esc to interrupt)", "Edited src/a.ts (+2 -1)", "⏺ Fixed both."].join("\n");
  assert.deepEqual(screenTurns(claude, "claude"), [
    { role: "user", text: "fix the login\nand the redirect" }, { role: "assistant", text: "Fixed both." },
  ]);
  const codex = ["› run the tests", "Ran pnpm test", "Thinking", "Made 2 edits", "• All green."].join("\n");
  assert.deepEqual(screenTurns(codex, "codex"), [{ role: "user", text: "run the tests" }, { role: "assistant", text: "All green." }]);
});

const u = (text: string): ChatTurn => ({ role: "user", text });
const a = (text: string): ChatTurn => ({ role: "assistant", text });

test("the transcript keeps turns that scrolled off the screen and survives an empty redraw", () => {
  const seen = [u("first"), a("one"), u("second"), a("two")];
  assert.deepEqual(mergeTurns(seen, [u("second"), a("two and more"), u("third")]),
    [u("first"), a("one"), u("second"), a("two and more"), u("third")]);
  assert.deepEqual(mergeTurns(seen, []), seen);
  assert.deepEqual(mergeTurns(seen, [u("first"), a("one")]), seen);
  assert.deepEqual(mergeTurns([u("ok"), a("x")], [u("ok"), a("x"), u("ok"), a("y")]), [u("ok"), a("x"), u("ok"), a("y")]);
});

test("a recorded user message is never replaced by a version with status lines appended", () => {
  assert.deepEqual(mergeTurns([u("deploy it")], [u("deploy it\nThinking…"), a("Deployed.")]), [u("deploy it"), a("Deployed.")]);
});

test("a message sent from the chat stays in the transcript after the screen stops showing its prompt", () => {
  const sent = keepSent([u("hi"), a("hello")], "ship  it");
  assert.deepEqual(keepSent(sent, "ship it"), sent);
  assert.deepEqual(mergeTurns(sent, [a("Shipped.")]), [u("hi"), a("hello"), u("ship  it"), a("Shipped.")]);
  assert.deepEqual(keepSent([u("plan:"), a("ok")], "plan:\n\nstep two"), [u("plan:\n\nstep two"), a("ok")]);
});

test("a project header takes the most urgent status anywhere in its tree", () => {
  const project = (...items: LineageNode[]) => multiviewTree(items).get("nebula")!;
  assert.equal(projectStatus(project(node("lead", { status: "done", dot: "done", children: [node("worker", { status: "waiting", dot: "needs" })] }))), "needs");
  assert.equal(projectStatus(project(node("a", { status: "done", dot: "done" }), node("b"))), "running");
  assert.equal(projectStatus(project(node("a", { status: "done", dot: "done" }), node("b", { status: "idle", dot: "off" }))), "done");
  assert.equal(projectStatus(project(node("a", { status: "idle", dot: "queued" }))), "idle");
  assert.equal(projectStatus([]), "idle");
});

const lead: LineageNode = { key: "agent:mac:01L", type: "agent", id: "01L", host: "mac", project: "nebula", label: "Lead", status: "running",
  dot: "running", archived: false, kind: "claude", children: [] };

test("a just-spawned orchestrator is a running session in its project before the lineage poll lists it", () => {
  const draft: Draft = { id: "draft:1", project: "nebula", host: "mac", parent: null, kind: "codex" };
  const spawned = spawnedSession(draft, { id: "01NEW", host: "mac" }, "ce faci\nmai departe");
  const tree = multiviewTree(mergeSpawned([lead], [spawned]));
  const roots = tree.get("nebula")!.map(s => s.node);
  assert.deepEqual(roots.map(n => [n.id, n.label, n.status, n.kind]), [["01L", "Lead", "running", "claude"], ["01NEW", "ce faci", "running", "codex"]]);
  assert.equal(spawned.prompt, "ce faci\nmai departe");
});

test("a just-spawned worker hangs under its lead, and the lineage node replaces it under the same key once listed", () => {
  const draft: Draft = { id: "draft:2", project: "nebula", host: "mac", parent: lead, kind: "claude" };
  const spawned = spawnedSession(draft, { id: "01W", name: "agent-7" }, "fix it");
  const optimistic = multiviewTree(mergeSpawned([lead], [spawned])).get("nebula")![0].children.map(s => s.node);
  assert.deepEqual(optimistic.map(n => [n.key, n.label]), [["agent:mac:01W", "agent-7"]]);
  const listed: LineageNode = { ...lead, children: [{ ...lead, key: "agent:mac:01W", id: "01W", label: "Fix Login Redirect", children: [] }] };
  const merged = multiviewTree(mergeSpawned([listed], [spawned])).get("nebula")![0].children.map(s => [s.node.key, s.node.label]);
  assert.deepEqual(merged, [["agent:mac:01W", "Fix Login Redirect"]]);
});

const phaseOf = (over: Partial<Parameters<typeof chatPhase>[0]> = {}) => chatPhase({ status: "done", activity: null, sending: false, sentAt: 0,
  now: 100_000, lastRole: "assistant", starting: false, failures: 0, offline: false, loaded: true, ...over }).kind;

test("the chat shows a live loader from the moment a reply is sent until the agent answers", () => {
  assert.equal(phaseOf({ sending: true }), "thinking");
  assert.equal(phaseOf({ sentAt: 95_000, lastRole: "user" }), "thinking");
  assert.equal(phaseOf({ sentAt: 95_000, lastRole: "assistant" }), "done");
  assert.equal(phaseOf({ sentAt: 100_000 - BURST_MS - 1, lastRole: "user" }), "done");
  assert.equal(phaseOf({ status: "running" }), "thinking");
  assert.deepEqual(chatPhase({ status: "running", activity: "Reading files…", sending: false, sentAt: 0, now: 0, lastRole: "assistant",
    starting: false, failures: 0, offline: false, loaded: true }), { kind: "running", activity: "Reading files…" });
});

test("the chat phase puts a lost host and failing reads before the agent's own state", () => {
  assert.equal(phaseOf({ status: "needs" }), "needs");
  assert.equal(phaseOf({ status: "needs", sending: true }), "thinking");
  assert.equal(phaseOf({ status: "running", failures: 1 }), "reconnecting");
  assert.equal(phaseOf({ status: "running", failures: 3 }), "error");
  assert.equal(phaseOf({ failures: 3, offline: true }), "offline");
  assert.equal(phaseOf({ starting: true, status: "running", loaded: false }), "starting");
  assert.equal(phaseOf({ loaded: false, status: "running" }), "updating");
  assert.equal(phaseOf({ status: "idle" }), "idle");
});

test("the chat polls fast right after a send, slower while running, slowest when idle, and not at all when hidden", () => {
  const at = { now: 1000, burstUntil: 0, hidden: false };
  assert.ok(pollDelay({ ...at, burstUntil: 5000, status: "done" })! <= 650);
  assert.equal(pollDelay({ ...at, status: "running" }), 1500);
  assert.equal(pollDelay({ ...at, status: "done" }), 3500);
  assert.equal(pollDelay({ ...at, hidden: true, burstUntil: 5000, status: "running" }), null);
});

test("the screen cache keeps the 30 sessions opened or hovered most recently", () => {
  const cache = new ScreenCache(30);
  for (let i = 0; i < 31; i++) cache.set("s" + i, "screen " + i);
  assert.equal(cache.get("s0"), undefined);
  cache.get("s1");
  cache.set("s31", "screen 31");
  assert.equal(cache.get("s1")?.screen, "screen 1");
  assert.equal(cache.get("s2"), undefined);
});
