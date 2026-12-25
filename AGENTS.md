# Nebula

Rust workspace: `nebula` (CLI + e2e tests), `nebula-tui`, `nebula-daemon`, `nebula-core`,
`nebula-rag` (`nebula rag`, see docs/specs/rag.md), vendored `vt100`. `make install` builds and
installs the release binary; the daemon side of a change needs `nebula kill` (stops ALL sessions)
before it takes effect — TUI-only changes just need a new `ng`.

## Ghostty pane engine

A pane has one VT engine (`PaneEngine`, `crates/nebula-tui/src/pane_engine.rs`),
which parses its output, draws it and answers for its links, selections and
mouse modes: Ghostty's (`libghostty-vt`, wrapped in
`crates/nebula-tui/src/ghostty_pane.rs`). It is a default cargo feature, so
**building nebula needs zig 0.15.2** (`brew install zig@0.15`; the Makefile
puts the unlinked keg on PATH, CI installs it via `mlugg/setup-zig`). The
first build git-clones the ghostty sources, so it is slow and needs network.

Escape hatches, both of which fall back to vt100 + tui-term: `NEBULA_GHOSTTY=0`
at runtime, and `make build-novt` / `--no-default-features` at build time
(what `install.sh` uses when zig is missing).

A Ghostty pane creates no vt100 parser. vt100 and tui-term stay for that
fallback, for the editor modal (`vim_term.rs`) and, vt100 alone, for the daemon
(`pty/render.rs`).

## What runs where

A question about running sessions covers every project and every machine:
`nebula agent list --all --active` for this machine (without `--all` it lists only the caller's
project; without `--active` it includes every archived session),
then `nebula remote <host> sessions` for each host in the remote-projects Hosts table. Status
`finished` means the turn ended and the session still waits for input; `alive` says whether its
process runs.

## Skills

They live in `.agents/skills/`, the project directory Codex and Pi read; `.claude/skills/` holds a relative link to each, because Claude reads only that directory. A new skill follows the same shape. Open one only when its trigger matches:

- `.agents/skills/release/SKILL.md` — trigger: "release", "ship it", a new version, or questions
  about the release process.
- `.agents/skills/remote-projects/SKILL.md` — trigger: "remote", "pe server", leaseweb / findl /
  `@host`, `nebula remote`, sessions or checkouts on another machine, remote rows missing, the
  other laptop. Its Hosts table lists the four machines (leaseweb, findl until 2027-01-02, two
  laptops); nebula goes on no other server unless the user names it.
- `.agents/skills/sync-skills/SKILL.md` — trigger: "sync skills", updating skills on the server /
  leaseweb / findl, `nss`, or a remote agent missing a skill.
- `.agents/skills/hybrid-work/SKILL.md` — trigger: "remote worker", "findl worker", "handoff",
  "continuă pe server", "adu ce a făcut agentul de pe findl", sync between machines, the
  `[nebula] This project has a twin on <host>` prompt line, or a `nebula sync` refusal.
- `.agents/skills/verify-nebula/SKILL.md` — trigger: proving a daemon, CLI or TUI change works
  before reporting it done, or driving `ng` / the sidebar from a script. Runs its own daemon beside
  the user's, so a check needs no `nebula kill` or `make install`.
- `.agents/skills/diagram/SKILL.md` — trigger: any diagram request, or a choice the user should
  make by clicking an option. `nebula diagram new` → edit the HTML in `.scratch/diagrams/` →
  `nebula diagram open` (⌘X viewer).
