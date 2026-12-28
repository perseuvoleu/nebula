# nebula

A fast, low-memory terminal multiplexer for managing Claude Code agents across
projects and git worktrees. Think tmux ergonomics with a mission-control-style
agent manager — entirely inside your terminal.

```
┌ Projects ─┬ Worktrees ─┬ Sessions ────┬ Terminal ──────────────────────┐
│ ● nebula  │ ● main     │ PINNED       │ $ claude                       │
│ ○ herdr   │ ● feat/x   │ ● auth-bot   │ …live claude session…          │
│           │            │ ● refactor   │                                │
│           │            │ ● docs-fix   │                                │
│           │            │ LINKS        │                                │
│           │            │ ⇢ PR #42     │                                │
├───────────┴────────────┴──────────────┴────────────────────────────────┤
│ ⏻ connected │ n: agent  t: terminal  m: menu  ?: help                  │
└─────────────────────────────────────────────────────────────────────────┘
```

## Install

macOS or Linux — the same command installs and updates:

```
curl -fsSL https://raw.githubusercontent.com/perseuvoleu/nebula/main/install.sh | sh
```

Downloads the prebuilt binary for your platform from the latest GitHub release
into `~/.local/bin` (override with `NEBULA_INSTALL_DIR`), falling back to
`cargo install --git` when no release matches.

Once installed, `nebula upgrade` runs that same script for you — no need to
remember the URL. It refuses to clobber a local `cargo build` (pass `--force`
if you mean it). Upgrading while a daemon is running is safe: sessions keep
running on the old binary until you run `nebula refresh`, which restarts the
daemon, resumes the live agent sessions and leaves an open TUI running (turns
in progress and shell tabs end). `nebula upgrade --refresh` does both; `nebula
kill` stops everything instead.

## Getting started

You'll want at least one agent CLI on your `PATH` first — `claude`, `codex`,
or `cursor-agent`. nebula spawns them; it doesn't ship them.

**1. Add a repo.** nebula is project-first, and a project is just a git
checkout:

```
nebula add ~/code/my-app       # or, from inside the repo: nebula add .
```

**2. Open the TUI.** A bare `nebula` launches it and auto-starts the daemon:

```
nebula
```

You get four columns, left to right: **Projects → Worktrees → Sessions →
Terminal**. `Tab` / `Shift+Tab` (or `←` / `→`) move focus between columns,
`j` / `k` move the selection inside one, and `Enter` drills in. With no
projects yet you get the splash instead — press `n` to add one without
leaving the TUI.

**3. Choose where the agent runs.** Select your project, then a worktree. Every
project starts with one worktree: the checkout itself. Press `n` in the
Worktrees column to branch off into a real `git worktree` (created under
`<repo>/../<repo-name>-worktrees/<branch>`). That's the point of the column —
two agents in two worktrees edit two directories and never collide.

**4. Start the agent.** With a worktree selected, press `n` in the Sessions
column. A menu asks what to run — **Claude**, **Codex**, **Cursor**, or a
plain **Terminal (shell)**. `→` on Claude or Codex drills into model and
reasoning-effort submenus; `Enter` anywhere takes your configured defaults.
Name it or accept the default, and nebula spawns the CLI in that worktree and
drops you straight into it. Type your prompt as you normally would.

**5. Leave — it keeps running.** `Ctrl+q` gets you out of the terminal and back
to the panels. That's the key to remember: the agent doesn't care that you
stopped watching. Press `q` to quit nebula entirely and the daemon still owns
every PTY — come back with `nebula` an hour later and each session is where
you left it, scrollback replayed.

**6. Read the dots instead of the screens.** Once you're running more than one
agent you stop reading terminals and start reading the Sessions column: ●
yellow is mid-turn, ● green is done, ● red wants you (a permission prompt or
a question). Projects and worktrees roll their children up, so a red dot on a
collapsed project tells you where to look. Full table under
[Status dots](#status-dots).

**7. Let them name themselves.** Leave a new session on its default name and
the agent retitles it after your first prompt — `Fix Login Redirect` rather
than `agent-3`. Type a name yourself (or `r` to rename) and nebula never
touches it.

From there: `t` opens a shell in the selected worktree, `/` fuzzy-jumps to any
project, worktree or session by name, `w` switches workspaces when one project
list gets long, `s` opens settings, `?` lists every key, and `m` (or
right-click) opens a context menu for whatever's selected.

## Working a worktree

The panels aren't the only view. With a worktree selected, from any panel:

- **`g` — git diff.** Changed files down the left, the diff on the right, with
  a live fuzzy filter. It opens on the working tree (uncommitted changes vs
  HEAD); when the tree is clean and the work is already committed, it opens
  on everything since the branch the checkout was cut from. `Ctrl+g` picks
  something else to compare — the working tree against the branch's upstream
  or another branch, or any recent commit on its own (what that commit
  changed vs its parent). `Ctrl+r` marks a file reviewed ✓ and sinks it to the
  bottom — nebula-side bookkeeping only, no git state is touched. On the
  working tree every mark clears itself when HEAD moves or the file changes
  again; against a branch a mark survives new commits until the file's own
  diff changes, so what's left unticked is genuinely what you haven't read.
  When several of the project's local checkouts wait for review (uncommitted
  changes, or commits since the branch they were cut from), a line above the
  viewer says which one is on show (`review 2/5 ‹ fix-login › vs main`):
  `Ctrl+n` / `Ctrl+p` load the next / previous one into the same viewer, and
  `Ctrl+l` lists them all, the fully reviewed ones last.
- **`f` — find file.** Fuzzy finder over the worktree. `Enter` opens the file
  in an editor modal (vim by default; the `editor` setting or `NEBULA_EDITOR`
  picks another), `Ctrl+y` copies the path — ready to paste into an agent.
- **`F` — find in files.** `git grep` into the same modal; `Enter` opens the
  hit at its line.
- **`b` — file tree browser.** Tree on the left, syntax-highlighted preview on
  the right, and an always-live filter that narrows the tree to matching files
  and the directories holding them.
- **LINKS.** nebula finds the pull request open on the branch with `gh` and
  lists it in the Sessions panel's LINKS group, with a count of the comments
  that landed while you were away.
- **`p` — pin.** Pinned worktrees and agents sort to the top of their panel; a
  pinned agent is also spared by the idle reaper.

On a `(branch)` row — a branch no checkout holds — `g`, `f`, `F` and `b` read
the branch tip from git without checking it out. The diff compares the tip with
its base, with no working-tree side and no review marks; `Enter` in `f`, `F` or
`b` opens a read-only copy of the file. A `(branch)` row that belongs to a
remote twin refuses all four (`<branch> is a branch on <host> — open it there`).

## How it works

- **Detached daemon (tmux-style).** A background `nebula` daemon owns every
  PTY, so agents keep running when the TUI closes. The TUI is a client that
  attaches over a unix socket (`$XDG_RUNTIME_DIR/nebula/` or
  `/tmp/nebula-<uid>/`, mode 0700). Quit the TUI, relaunch later, and your
  sessions are still alive with scrollback replayed.
- **Projects → worktrees → sessions.** All work happens in the main checkout
  or a git worktree. Worktrees are real (`git worktree add/remove`), created
  under `<repo>/../<repo-name>-worktrees/<branch>`.
- **Agents boot `claude`, `codex`, or `cursor-agent`.** Creating an agent
  (`n`) first asks which CLI to run, then spawns it in the worktree. Restored
  agents resume with `claude --resume <session-id>` / `codex resume
  <session-id>` / `cursor-agent --resume <session-id>` (falling back to a
  fresh session when the old one is gone).
- **Status via agent-CLI hooks, not MCP.** At agent spawn, nebula merges
  managed hooks into the worktree's `.claude/settings.local.json` (Claude
  Code) or `.cursor/hooks.json` (Cursor CLI), and into `~/.codex/hooks.json`
  (Codex — codex records hook approvals against the hook file's path, so a
  per-worktree file would re-prompt forever; from its home, you approve
  nebula's hooks once at codex's "Hooks need review" prompt and every later
  worktree is silent). Groups are tagged `_nebulaManaged`, user
  hooks preserved, rebuilt each spawn. Each hook is a fail-soft curl to the
  daemon's loopback HTTP endpoint, authenticated with a per-boot bearer token
  injected into the agent's environment only.
- **…plus the progress bar, for the cancel no hook reports.** Escaping out of
  a turn fires no `Stop` and suppresses the idle notification that normally
  un-sticks one, so nebula also reads the CLI's terminal progress-bar escapes
  (OSC 9;4) straight off the PTY. That signal survives a cancel, and it stays
  busy while a permission prompt is open — so it can't green out an agent that
  is actually waiting on you.
- **Sessions title themselves.** Create a session with the default name and
  the agent renames it after your first prompt — a 3-4 word title describing
  the ask (e.g. `Fix Login Redirect`), via a new `nebula rename <title>`
  command the CLI runs in its own turn (no extra API calls, no MCP server).
  Claude Code and Codex get the instruction injected through the
  `UserPromptSubmit` hook response — as
  `hookSpecificOutput.additionalContext`, the one envelope both read (the
  daemon sends it only while the session is untitled); Cursor gets a
  managed `.cursor/rules/nebula-title.mdc` project rule instead, since its
  hooks can't inject context. Titling is
  one-shot and never clobbers a name you typed or set with `r` — a late
  agent attempt is politely declined. `nebula rename --force` overrides.
- **Everything persists in SQLite** (`~/.local/share/nebula/nebula.db` or the
  platform equivalent): projects, worktrees, agents (with kind + CLI session
  ids), workspaces, pins, and your last selection.
- **Sessions warm up, then get reaped.** The daemon can pre-spawn an agent CLI
  while you're still naming the session, so creating one lands on a booted
  screen instead of a booting shell. An existing session boots when you
  attach it. To bound what that costs, idle PTYs no
  client is attached to are killed after `session_idle_timeout` (5m by
  default), even on the worktree you're looking at — pinned agents, working
  agents, ones waiting on you, and terminals with a command running are all
  spared, and a reaped agent revives on the next attach with its conversation
  resumed. Turning `prewarm_agents` off drains the warm pool on the next sweep.
- **Stale sessions archive themselves.** An unpinned agent that has sat
  finished, fresh or disconnected longer than `auto_archive_after` (24h by
  default, `off` disables) is archived on the daemon's 30 s tick, which also
  ends its CLI. Pinned, working and waiting agents and any session a client
  is attached to are spared; `A` still shows archived rows.
- **Settings live in one JSON file** (`config.json`, beside the database), read
  fresh on each use by both the daemon and the TUI, so hand edits apply without
  a restart. `s` opens the settings overlay over the same file: color theme,
  animations, focused-panel tint, editor, default model and reasoning effort
  per agent CLI, the idle timeout, auto-archive, and whether new sessions
  stop to ask for a name.
- **Every panel key is rebindable.** The overlay's Hotkeys tab lists every
  action and what it answers to, and writes overrides into the same file
  (`"keybindings": {"git_diff": "ctrl+g, g"}`); an empty value unbinds. Because
  nebula is always a guest inside Terminal.app / Ghostty / tmux, the tab says
  at bind time when a chord probably won't survive the trip — `⌘` anything,
  `^⇧` without the kitty protocol, `^←` on stock macOS. `Ctrl+q` is the one
  exception to all of it: it unlocks a terminal no matter what you bind, since
  unbinding your way out would trap you in the session.

## Status dots

| Dot | Meaning |
|---|---|
| ● gray | fresh — agent never run |
| ● yellow | running — turn in progress (Stop is gated on active subagents) |
| ● green | finished — turn complete |
| ● red | needs feedback — permission prompt or question waiting on you |
| ● magenta | terminated — process died mid-run |
| ○ | disconnected — stopped while live: the daemon restarted, or primary switched branch |

Worktree and project rows roll up their children: red beats yellow beats green.

The **WORKTREES & BRANCHES** panel has **☑ Local** and **☑ Remote** filters,
checked by default. Click either to hide that host category's checkout/session
rows (also in the all-projects session list); check it again to show them.
Both may be unchecked. This is only a view filter: agents keep running, and
nothing is archived or deleted. The choices are saved across TUI restarts.

Beside them, **⎇ branch ▾** shows the primary checkout's branch. Click it (or
`co` in the ⌘K palette) for a fuzzy branch picker; the pick is checked out on
the primary. Switching is refused while primary has uncommitted changes to
tracked files, or an untracked file the branch would overwrite; other untracked
files stay where they are. It asks before stopping the sessions on it
(`--stop-busy` on the CLI). A session on primary that runs `nebula switch`
itself is not stopped: it moves along to the new branch.

A session remembers a branch: the one it was started on, updated when the
session itself moves (its process `cd`s into another checkout, or it switches
primary with `nebula switch`). While its process runs it is listed under the
checkout it runs in, with `⚠ expects <branch>` when that checkout has moved to
another branch. Once stopped it is listed under its branch: the checkout
holding it, else a `(branch)` row. So sessions stopped by a switch are listed
under the branch primary left, or under the branch they already recorded when
that differs (those showed `⚠ expects <branch>`), and attaching one from its
`(branch)` row moves primary there and resumes it.

The primary checkout always keeps the first row. After it come pinned
checkouts, then the other checkouts and `(branch)` rows by when their branch
was created, each nested under the branch it was cut from. A primary switch
changes that list: the branch primary left becomes a `(branch)` row, the one it
took stops being one, and rows cut from either branch re-nest to match.
Sessions sort differently: pinned agents first, then agents by last activity (a
working one stays on top), then shell tabs in the order they were opened.

## Keys

Defaults — every one of them is rebindable in Settings → Hotkeys (`s`).

| Context | Key | Action |
|---|---|---|
| Panels | `Tab`/`Shift+Tab`, `←/→`, `j/k` | move focus / selection |
| Panels | `Ctrl+→` | cross into the terminal pane without attaching (plain `→` stops at Sessions) |
| Panels | `Enter` | drill in; on a `(branch)` row: switch primary to that branch; on a session: attach (a session under a `(branch)` row switches primary first, then resumes) |
| Any panel | `/` | fuzzy jump across every project, worktree and session (`Ctrl+n/p` move, `Ctrl+o` opens the hit, `Ctrl+f` just lands the selection on it) |
| Any panel | `]` / `[` | select the next / previous session that needs you, across every project: those waiting on an answer first, then the running ones, each longest-in-that-state first, wrapping round; it previews without attaching. Project rows count them, e.g. `2▶ 1?` (2 running, 1 waiting) |
| Projects | `n` / `d` | add project / remove from list |
| Any panel | `o` | add ("open") a project — same prompt as `n`, from any focus |
| Add project | type + `Tab`, `↓↑` / `→` / `←` | browse for the repo: type to filter (bash-style Tab completion), arrows pick a directory, `→` steps in, `←` steps up, `Enter` adds the highlighted (or typed) path; `●` marks git repos |
| Projects | `Shift+J/K` | move project up / down the list (`Shift+↑/↓` too, but Terminal.app never sends those) |
| Projects | `-` | toggle a group divider below the project |
| Projects | `j/k` onto a divider, then `Enter`/`r` | edit the divider's label |
| Projects | `d` or `-` on a divider | delete the divider |
| Worktrees | `n` / `d` | new worktree / delete (typed confirm — deletes files) |
| New worktree | type a sentence, or `Enter` on the empty prompt | the branch name is slugified (`fix login redirect` → `fix-login-redirect`); empty takes a random `<adj>-<noun>-<verb>` |
| Worktrees / Sessions | `p` | pin / unpin — pinned rows sort to the top; pinned agents also skip the idle reaper |
| Sessions | `n` | new session (agent or shell terminal) |
| Sessions | `r`, `a`, `u`, `d`, `A` | rename, archive, unarchive, delete, toggle archived |
| Any panel | `Shift+D` | delete every row of the focused panel (confirm lists the casualties) |
| Any panel | `g` | git diff for the selected worktree (the uncommitted changes, or everything since the branch it was cut from when the tree is clean) or `(branch)` row (its tip against its base; no working-tree side and no review marks): filter, `↑↓` files, `Shift+↑↓`/`PgUp/PgDn`/`Ctrl+d/u` scroll, `Ctrl+g` picks what to compare (working tree, upstream, a commit), `Tab`/`Shift+Tab` step through the recent commits listed under the filter, `Ctrl+r` marks a file reviewed ✓ (on the working tree or against a branch), `Ctrl+n`/`Ctrl+p` step to the next/previous checkout that waits for review, `Ctrl+l` lists them |
| Any panel | `Shift+G` | open the selected repo's page on its git host — the `origin` remote (`git@github.com:o/r.git`, `ssh://`, `https://`) turned into a browsable URL, credentials stripped |
| Any panel | `f` / `F` / `b` | find file / find in files (`git grep`) / file tree browser, all scoped to the selected worktree or `(branch)` row (a remote twin's branch row refuses them) — `Enter` opens the file in an editor modal (at the matched line, for `F`; a read-only copy on a branch row); in `f` and `b`, `Ctrl+y` copies the path |
| Sessions | `Enter` on a link | open the pull request in the browser |
| Any panel | `t` | new shell terminal in the selected worktree's directory (Projects panel: the repo root) |
| Any panel | `w` | workspace switcher: `Enter` opens, `n`/`r`/`d` create/rename/delete (the open workspace shows bottom-left; `/` and the panels scope to it) |
| Any panel | `h` | ssh hosts: every `nebula ssh` destination, newest first. `Enter`/click reconnects (quits this TUI and execs a fresh `nebula ssh` — local sessions keep running), `a` types a new `user@host [dir]`, `d` removes |
| Any panel | `m` or right-click | context menu |
| Any panel | `z` | full-screen terminal: collapse the sidebars and lock input into the attached session |
| Any panel | `s` | settings overlay (theme, editor, agent defaults, timeouts) — its Hotkeys tab rebinds every key in this table |
| Any panel | `Shift+M` | memory usage: RAM per agent/terminal process tree, nebula itself, and the machine-wide share; `↑/↓` + `Enter` opens the selected session |
| Any panel | `Shift+N` | replay the startup splash (any key returns) |
| Any panel | `⌘X` | diagram viewer (Ghostty): the selected checkout's `.scratch/diagrams/`, newest first, rendered inside the TUI — `[` `]` switch, `/` search, `Ctrl+scroll` sends the diagram’s `+`/`−` zoom shortcuts, `Ctrl+R` reload, `Esc`/`⌘X` close; needs `node` + Playwright + Chrome at runtime |
| Any panel | `?` | help overlay |
| Any panel | `q` / `Ctrl+c` | quit the TUI (sessions keep running) |
| Terminal | anything | forwarded raw to the PTY |
| Terminal | `Ctrl+q` | back to panels (also expands sidebars) — `Ctrl+]`, `Ctrl+Esc` and `Ctrl+←` do the same, for terminals that eat one of them |
| Terminal | mouse wheel | scrollback (arrow keys on alt-screen apps) |
| Any typed field | `←→`/`⌥←→`, `Ctrl+a`/`Ctrl+e`, `⌥⌫`, `Ctrl+u`/`Ctrl+k` | every prompt, filter and query is the same line editor: move by character / word, jump to ends, delete word, kill line |

Mouse: left-click selects/attaches, right-click opens context menus,
double-click in the terminal selects a word, `⌥`-click opens the URL or
`file:line` under the cursor (browser / editor modal), and dragging a panel
border resizes it. Text selection: hold `Shift` while dragging (mouse capture
bypass — same as tmux).

## Commands

```
nebula                    # launch the TUI (auto-starts the daemon)
nebula add <dir>          # add a repo as a project, named after its root directory
nebula add <host>:<dir>   # add a checkout on another machine (an ssh destination); its
                          # sessions, shells and git all run there over ssh — see below
nebula add .              # same, for the repo you're in (bare `nebula <dir>` / `nebula .` also work)
nebula open [dir]         # the TUI landed on the project owning dir (what `ng` runs)
nebula open --session <id|name> [--project p[@host]] [--no-focus]  # land attached to that
                          # session (its workspace opened, its project unhidden): a running TUI
                          # takes it, its window comes forward, and once the pane holds the
                          # session's terminal it prints {"landed":"tui","tui_pid",…,"focused"};
                          # none running → starts here in a terminal, else exit 3; unknown,
                          # archived or ambiguous session or a failed attach → exit 1
nebula daemon             # run the daemon (normally auto-spawned)
nebula daemon --foreground  # daemon with logs to stderr, for debugging
nebula kill               # stop the daemon and all sessions cleanly
nebula refresh [--dry-run] [--no-resume]  # restart the daemon onto the installed binary and resume
                          # its live agent sessions; an open TUI reconnects by itself
nebula rename <title>     # title the current session (agents run this; --force to retitle)
nebula workspace add <name>     # create a workspace (a named project group)
nebula workspace open <name>    # open it — projects (and the TUI, live) scope to it
nebula workspace list           # list workspaces; * marks the open one
nebula workspace rename <a> <b> # rename a workspace
nebula workspace delete <name>  # delete an empty workspace
nebula ssh <host> [dir]   # open nebula on a remote machine over ssh (installs it there if
                          # missing); destinations are remembered for the TUI's `h` picker
nebula diagram new <slug> [--title ..] [--tag t].. [--decision]  # self-contained HTML diagram in
                          # .scratch/diagrams/ (prints its path); --decision = clickable option cards
nebula diagram list [query] [--json] | add <file.html> | rm <slug> | path | decisions <slug>
nebula diagram open [slug]  # show it in the running TUI's ⌘X viewer (default: the newest)
nebula hooks install <kind> [dir]  # install an agent CLI's status hooks (what a spawn does;
                          # remote spawns run it on the far host)
nebula remote <host> status    # nebula + daemon on the host, the sessions there, binary/skills drift
nebula remote <host> sessions  # every session on the host, archived included
nebula remote <host> watch     # the same, live
nebula remote <host> sync      # mirror skills (nebula-sync-skills) + ff-pull every remote checkout
nebula sync [--status|--to <host>|--from <host>|--dry-run|--rebase]   # one project: commits via origin, .env*, .scratch/, skills
nebula collect <branch-or-worktree> [--branch|--worktree] [--project <name>] [--dry-run]  # guarded remote handoff, JSON report
nebula remote <host> upgrade   # nebula upgrade on the host (its daemon keeps the old build until refresh)
nebula remote <host> refresh   # nebula refresh on the host — its live agent sessions resume
nebula remote <host> restart   # nebula kill on the host — ends every session there
nebula upgrade            # install the latest release (--force on a dev build, --refresh for the daemon too)
```

### Remote projects

`nebula add findl:~/app` (any `ssh` destination — an alias from `~/.ssh/config`
works) adds a checkout that lives on another machine. **The sessions live
there too**: the host's own nebula daemon owns the PTYs, and your daemon
mirrors them over one ssh connection per host (`ssh host nebula proxy`, which
also boots the host daemon when it isn't running). Close the laptop and the
agent keeps working; open it and the pane repaints from the live screen.
Status dots, auto-titles and `nebula rename` are the host daemon's own hooks,
so nothing is tunnelled.

What you see: one project row — the remote checkout is absorbed into the
local project of the same name (or stands on its own when there is none) —
with the host's worktrees, sessions and tabs under it wearing a pink `@findl`
badge. Matching branch names retain separate checkout rows (`@local` and `@findl`)
and host-specific session ownership. `nebula collect` brings committed remote work into a local
primary branch or separate worktree, preserving both checkouts and all remote sessions.
Use `nebula collect --help` for mode, owner, host, dry-run and timeout options.
Guarded collection requires compatible local and remote daemons (protocol 33); updating the
CLI alone does not update a running daemon. Plan restarts only when sessions can safely stop.
Every session picker offers the other side (`Run on findl ▸` in `n`,
flat `Claude on findl` … rows in ⌘T/⌘D), `--project name@host` picks the
remote twin on the command line, and `nebula remote <host> …` is the
host-side view: status, sessions, a live watch, skills + fast-forward sync of
every remote checkout, upgrade, restart.

The diff, branch and grep views run git on the host over ssh; `t` shells
land in the remote checkout. Local-only tools — the editor, file finder,
tree browser, `gh` — say so instead of opening a remote path. A dropped link
reconnects on its own; the host needs `nebula` and the agent CLIs (logged in)
installed, and `ControlMaster` in `~/.ssh/config` is welcome for the git
hops. Stopping *your* daemon never ends a remote session;
`nebula remote <host> restart` is what does.

`nebula agent list` adds `silent_minutes` to a running session whose screen has
not changed for 10 minutes (`NEBULA_SILENT_AFTER_MS` on the daemon), timers and
spinners aside; `nebula status` and the all-projects SESSIONS list show it too.
It is only a signal: a long quiet build looks the same as a hang, and nebula
does nothing about either. `nebula usage` shows what is left of the claude and
codex 5-hour and weekly quotas, and `nebula agent new` prints that line first.

Settings: `~/.local/share/nebula/config.json` (or the platform equivalent),
beside the database — hand-editable, and what the `s` overlay writes.

Logs: `~/.local/state/nebula/daemon.log` and `tui.log` (`NEBULA_LOG=debug` for
more). The daemon's moves to `daemon.log.1` … `.3` at 10 MB; a `daemon.log.old`
is one from before that limit, kept until you delete it. `NEBULA_EDITOR` overrides the configured editor. Overrides for
tests/parallel instances: `NEBULA_RUNTIME_DIR`, `NEBULA_DATA_DIR`,
`NEBULA_AGENT_CMD`, `NEBULA_INSTALL_URL`.

To simulate sleep on an isolated test daemon, create a regular file holding `0`,
set `NEBULA_TEST_WAKE_GAP_FILE` to its path and `NEBULA_WAKE_PROBE_ADDR` to a
local TCP host and port. After the boot heartbeat, write `300000` to the file
to simulate five minutes of sleep. The file holds cumulative extra sleep in
milliseconds. In this mode the daemon samples every 50 ms, confirms a wake after
200 ms awake and gives the probe five seconds; a path that is not a regular file
is ignored. Run `nebula status --json` against the same daemon to see the wake
pass and result.

## Building

```
cargo build --release     # → target/release/nebula (~4 MB)
cargo test                # unit + end-to-end suite (spawns real daemons/PTYs)
```

Workspace layout: `nebula-core` (shared protocol/entities), `nebula-daemon`
(PTYs, SQLite, hook receiver, status engine), `nebula-tui` (ratatui client),
`nebula` (the binary). `vendor/vt100` is a patched copy of the terminal
parser, wired in through `[patch.crates-io]`: rows scrolled out of a
top-anchored scroll region go to scrollback instead of being discarded, so
wheel-up over a codex session has something to show.

Releases: push a `v*` tag (`git tag v0.1.0 && git push --tags`) and CI builds
mac (arm/intel) and linux (x64/arm64, static musl) binaries and attaches them
to a GitHub release — which is what `install.sh` downloads.

## License

MIT — see [LICENSE](LICENSE).
