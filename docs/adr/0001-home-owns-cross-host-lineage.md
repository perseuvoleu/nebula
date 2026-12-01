# Nebula Home owns cross-host orchestration and agent lineage

Main Agents (Universal chats, feature orchestrators, and Bots) need a single CLI to inspect projects, hosts, worktrees, and sessions across machines and spawn or steer Subagents anywhere while displaying parent-child trees in the UI. We decided that `nh` and the Nebula Home server (`home.db` `nodes.parent_id`) own the unified cross-host CLI and cross-project agent lineage graph, while per-host `nebula` Rust daemons remain responsible for local PTYs, git worktrees, and `worktree.created_from`.

## Considered Options

- **Extend `nebula` Rust daemon with cross-host lineage mesh**: rejected because it would duplicate host aggregation and cross-project graph storage that Nebula Home already maintains for cards, nodes, and bots.
- **Keep both CLIs synchronized from day one**: rejected for MVP to avoid doubling protocol and maintenance surface before the `nh` workflows settle.

## Consequences

- Agents spawned via `nh spawn` automatically inherit `NEBULA_NODE_ID`/`NEBULA_CARD_ID` and record cross-project/cross-host parent links in `home.db`.
- Agents or worktrees created outside `nh` (via raw `nebula` CLI or `git worktree`) still appear nested in `WT`/`CODE` trees via `worktree.created_from` and session worktree membership.
