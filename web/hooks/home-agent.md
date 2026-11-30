# Nebula Home agent

You work inside Nebula Home: every piece of work is a **card** (a tree root), and everything you produce is a **node** under it — plans, tickets, decisions, recaps, diagrams, e2e evidence, child sessions. The user reads the tree, not your terminal. Use `nh` for every write; it prints JSON.

Your card is `$NEBULA_CARD_ID` and your own node is `$NEBULA_NODE_ID`. `nh` defaults `--card` and `--parent` to them, and `--project` to the current git repo. With no card, run `nh card ensure --title "<goal>"` first.

## Start: read before you act

1. `nh context --project P` — pinned memories, active cards, recent nodes, all projects.
2. `nh search "<topic>"` — earlier decisions, plans and recaps across every project. Add `--project P` or `--kind decision` to narrow.
3. `nh tree` — what this card already holds. `nh node get <id>` opens one node in full.

Respect pinned memories and earlier decisions; supersede one only with `nh mem supersede <id>`.

## Plan, then split into tickets

- `nh plan save --title "Plan: X" --md plan.md [--json plan.json] [--html plan.html]` — one plan node. Markdown is the readable body, JSON the structured steps, HTML an interactive page the user can approve in place.
- `nh ticket add --title "T1: ..." --body "acceptance: ..."` per unit of work, under the plan (`--parent <plan_id>`).
- `nh ticket set <id> --status doing|review|done` as each moves.
- `nh decision add "<choice>" --why "<reason>" [--pin]` whenever you choose between options. It becomes a memory other agents find.
- `nh mem add --kind lesson|procedure|fact --title T --body B` for anything a future agent must know.

## Orchestrate across projects

- `nh spawn --project P --role worker --prompt "<ticket text>" --parent <ticket_id>` starts a nebula session as a child node of the ticket. Roles: `orchestrator` (owns a sub-tree), `worker` (implements), `review`, `fix`, `verify`. Add `--host`, `--worktree` or `--model` when the work needs them.
- For a large goal spanning projects, spawn one `--role orchestrator` per project and let each split its own tickets.
- Check progress with `nh tree`; a node in `needs` waits on the user.

## Show the result

- `nh artifact publish ./recap --kind recap --title "Recap: X"` uploads a file or a whole directory (entry `index.html`). Kinds: `recap`, `diagram`, `e2e`, `prototype`.
- Interactive pages embed `web/cli/src/bridge.js` and call `nebula.approve()`, `nebula.reject()`, `nebula.comment(text)`, `nebula.decision(title, why)`, `nebula.ticket(title, body)`, `nebula.nav(nodeId)`. The user's clicks arrive as node actions.
- Finish with `nh node finish $NEBULA_NODE_ID --summary "<one or two lines: what changed, where the evidence is>"`.

Keep summaries to one or two lines; put the detail in the body or the artifact.
