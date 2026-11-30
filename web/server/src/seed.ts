import { DB_PATH, openDb, Store } from "./db";
import { createStorage, mintGrant, newGrantSecret } from "./r2";

const store = new Store(openDb());
const storage = createStorage();
const secret = process.env.NH_GRANT_SECRET ?? store.setting("grant_secret", newGrantSecret);
const agent = (name: string) => ({ kind: "agent" as const, name });

store.upsertProject({ name: "nebula", repo_url: "https://github.com/perseuvoleu/nebula", default_host: "leaseweb" });
store.upsertProject({ name: "vela", default_host: "local" });

const RECAP = `<!doctype html>
<html><head><meta charset="utf-8"><title>Web v2 recap</title>
<style>
  body { font: 15px/1.5 system-ui, sans-serif; margin: 24px; color: #1d1d1f; }
  .opt { border: 1px solid #d0d0d5; border-radius: 10px; padding: 12px 14px; margin: 8px 0; }
  button { font: inherit; padding: 6px 12px; border-radius: 8px; border: 1px solid #888; background: #fff; cursor: pointer; margin-right: 6px; }
  #ack { color: #2a7a2a; margin-top: 12px; min-height: 1.5em; }
</style></head>
<body>
  <h1>Web v2 backend recap</h1>
  <p>The server stores cards as trees in <code>home.db</code> and serves artifacts from R2 or local disk.</p>
  <h2>Pick the search engine</h2>
  <div class="opt"><b>FTS5 only</b> — zero deps, ships today.
    <button data-action="decision" data-title="Search: FTS5 only" data-why="Zero deps, ships today; vectors later.">Choose</button></div>
  <div class="opt"><b>FTS5 + sqlite-vec</b> — better recall, needs an embedder.
    <button data-action="decision" data-title="Search: FTS5 + sqlite-vec" data-why="Recall over speed of delivery.">Choose</button></div>
  <h2>Follow-ups</h2>
  <button data-action="ticket" data-title="Push notifications via web-push">Add ticket: push</button>
  <button data-action="approve">Approve recap</button>
  <div id="ack"></div>
<script>
  document.querySelectorAll("button[data-action]").forEach((b) => b.addEventListener("click", () => {
    const d = b.dataset;
    window.parent.postMessage({ type: "nebula:action", protocol: "nebula-artifact-v1", action: d.action,
      label: b.textContent, payload: { title: d.title, why: d.why } }, "*");
  }));
  window.addEventListener("message", (e) => {
    if (e.data && e.data.type === "nebula:ack") document.getElementById("ack").textContent = e.data.ok ? "Saved ✓" : "Failed";
  });
</script></body></html>`;

if (store.listCards({ includeArchived: true }).length) {
  console.log(`${DB_PATH} already has cards; seed skipped`);
  process.exit(0);
}

const web = store.createCard({ project: "nebula", title: "Nebula Web v2 — agent-first home", stage: "doing",
  summary: "Cards as trees: plans, tickets, decisions and live sessions in one place.",
  checkout: { host: "leaseweb", branch: "web-v2", path: "/srv/nebula" }, created_by: agent("claude") });
const plan = store.createNode(web.id, { kind: "plan", title: "Plan: three parallel workers", status: "done",
  summary: "Server, CLI and UI build against one contract.", created_by: agent("claude"),
  body_md: "## Slices\n1. Backend Hono + home.db\n2. `nh` CLI\n3. React UI\n\nAll three share `@nebula/shared`." });
store.createNode(web.id, { parent_id: plan.id, kind: "ticket", title: "T1: Backend Hono + home.db", status: "done",
  summary: "All /api/v1 endpoints, FTS5 search, SSE events.", created_by: agent("worker-1") });
const t2 = store.createNode(web.id, { parent_id: plan.id, kind: "ticket", title: "T2: nh CLI", status: "running",
  summary: "Agents read context and write nodes from the terminal.", created_by: agent("worker-2") });
store.createNode(web.id, { parent_id: t2.id, kind: "session", title: "worker-2 · claude", status: "running",
  session_host: "leaseweb", session_id: "01M00000000000000000000000", created_by: agent("worker-2") });
store.createNode(web.id, { parent_id: plan.id, kind: "ticket", title: "T3: React UI", status: "needs",
  summary: "Needs a call on the tree layout.", created_by: agent("worker-3") });
const decision = store.createNode(web.id, { parent_id: plan.id, kind: "decision", title: "SQLite WAL as the single store",
  status: "done", summary: "One file, WAL, FTS5 built in; Postgres is overkill for one user.", created_by: agent("claude") });
store.createMemory({ kind: "decision", scope: "project", project: "nebula", title: "SQLite WAL as the single store",
  body: "One file, WAL, FTS5 built in; Postgres is overkill for one user.", pinned: true, source_node_id: decision.id });

const recap = store.createNode(web.id, { kind: "recap", title: "Recap: backend MVP", status: "review",
  summary: "Interactive: pick the search engine, add follow-up tickets.", created_by: agent("worker-1") });
const prefix = `artifacts/${recap.id}/`;
await storage.put(prefix + "index.html", new Blob([RECAP], { type: "text/html" }));
store.patchNode(recap.id, { r2_prefix: prefix, artifact_url: `/a/${mintGrant(secret, recap.id)}/${recap.id}/index.html` });

const vela = store.createCard({ project: "vela", title: "Quiz: timed rounds", stage: "next",
  summary: "Add a per-round timer and score decay.", created_by: { kind: "user", name: "perseu" } });
const vplan = store.createNode(vela.id, { kind: "plan", title: "Plan: timer + decay", status: "review",
  summary: "Server-side deadline, client countdown, linear decay.", body_md: "- deadline on the round row\n- countdown hook\n- score = base × remaining/total" });
store.createNode(vela.id, { parent_id: vplan.id, kind: "ticket", title: "Round deadline column", status: "todo" });
store.createNode(vela.id, { parent_id: vplan.id, kind: "ticket", title: "Countdown component", status: "todo" });
store.createNode(vela.id, { kind: "note", title: "Ask: should late answers score zero?", status: "needs" });

store.createMemory({ kind: "preference", scope: "global", title: "Be concise", body: "Short answers and commit messages, complete sentences.", pinned: true });
store.createMemory({ kind: "procedure", scope: "project", project: "vela", title: "Push only to feature/quiz",
  body: "Check the branch is level with origin and findl before pushing." });

console.log(`seeded ${DB_PATH}: cards #${web.number} and #${vela.number}, storage=${storage.remote ? "r2" : "disk"}`);
