#![allow(
    clippy::disallowed_methods,
    reason = "clippy.toml bans sleeps and wall clock in integration tests only; product code waits and times by design"
)]

mod host;
mod preview;
mod ssh;
mod upgrade;

use anyhow::{Context, Result};
use clap::{ArgMatches, Args, FromArgMatches, Parser, Subcommand};
use nebula_core::board::{Role, Stage};

#[derive(Parser)]
#[command(
    name = "nebula",
    version = concat!(env!("CARGO_PKG_VERSION"), " (", env!("NEBULA_BUILD_ID"), ")"),
    about = "Terminal multiplexer for Claude Code agents"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
    /// Directory to add as a project — shorthand for `nebula add <dir>`.
    /// (A directory whose name collides with a subcommand needs the long
    /// form or a `./` prefix.)
    dir: Option<String>,
}

/// `T`'s arguments, built only once the parser enters its subcommand: most
/// of a short command's run time went into describing the others. `T` carries
/// no doc comment of its own: being applied last, it would replace the
/// variant's in the help.
struct Deferred<T>(T);

impl<T: FromArgMatches> FromArgMatches for Deferred<T> {
    fn from_arg_matches(matches: &ArgMatches) -> Result<Self, clap::Error> {
        T::from_arg_matches(matches).map(Self)
    }
    fn from_arg_matches_mut(matches: &mut ArgMatches) -> Result<Self, clap::Error> {
        T::from_arg_matches_mut(matches).map(Self)
    }
    fn update_from_arg_matches(&mut self, matches: &ArgMatches) -> Result<(), clap::Error> {
        self.0.update_from_arg_matches(matches)
    }
}

impl<T: Args> Args for Deferred<T> {
    fn augment_args(cmd: clap::Command) -> clap::Command {
        cmd.defer(T::augment_args)
    }
    fn augment_args_for_update(cmd: clap::Command) -> clap::Command {
        cmd.defer(T::augment_args_for_update)
    }
}

impl<T: Subcommand> Subcommand for Deferred<T> {
    fn augment_subcommands(cmd: clap::Command) -> clap::Command {
        cmd.defer(T::augment_subcommands)
    }
    fn augment_subcommands_for_update(cmd: clap::Command) -> clap::Command {
        cmd.defer(T::augment_subcommands_for_update)
    }
    fn has_subcommand(name: &str) -> bool {
        T::has_subcommand(name)
    }
}

#[derive(Subcommand)]
enum Command {
    /// Show orchestration checkpoints observed by the local daemon.
    Status {
        /// Print the complete cached report as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Show what is left of this machine's claude and codex account quotas:
    /// the 5-hour window and the week. `agent new` prints the same line on
    /// stderr before it spawns.
    Usage {
        #[arg(long)]
        json: bool,
    },
    /// Manage private previews on this host without contacting the daemon.
    Preview(Deferred<preview::Args>),
    /// Add a directory as a project, named after the repo's root directory
    /// (`nebula add .` for the current one; bare `nebula <dir>` works too).
    Add {
        /// Path to a git repository (default: the current directory).
        #[arg(default_value = ".")]
        path: String,
    },
    /// Open the TUI landed straight on the project owning a directory
    /// (default: the current one) — the repo is added as a project first
    /// when nebula doesn't know it yet. The `ng` launcher uses this.
    ///
    /// With --session it lands attached to that session instead, opening
    /// its workspace and unhiding its project when needed. A running TUI
    /// takes the attach, its window comes to the front, and once the pane
    /// holds the session's terminal the command prints
    /// {"landed":"tui","tui_pid",id,name,project,host,focused} (host null
    /// when local). With no TUI running it starts one here when run in a
    /// terminal, else exits 3. An unknown, archived or ambiguous session,
    /// or an attach that fails, exits 1.
    Open {
        /// Directory to land on (default: the current directory).
        #[arg(default_value = ".", conflicts_with = "session")]
        path: String,
        /// Session to attach: its id or its name, as `nebula agent list
        /// --all` prints them (remote @host sessions included).
        #[arg(long, value_name = "ID|NAME")]
        session: Option<String>,
        /// Look the --session name up in this project only, `name@host`
        /// for a remote one (default: every project).
        #[arg(long, requires = "session")]
        project: Option<String>,
        /// Leave the window where it is (the attach still happens).
        /// Focusing goes through System Events, so the calling app needs
        /// macOS Automation permission for it.
        #[arg(long, requires = "session")]
        no_focus: bool,
        /// Run this open on HOST over ssh (BatchMode) and print its object;
        /// an unreachable HOST exits 3, a HOST with no TUI running 5. This
        /// machine's own name opens here.
        #[arg(long, value_name = "HOST", requires = "session")]
        on: Option<String>,
        /// Print the landed object as JSON (what --session prints anyway).
        #[arg(long, requires = "session")]
        json: bool,
    },
    /// Run the daemon process (normally auto-spawned by the TUI).
    Daemon {
        /// Stay attached to the terminal instead of logging to file.
        #[arg(long)]
        foreground: bool,
    },
    /// Ask a running daemon to shut down cleanly (stops every session).
    Kill,
    /// Restart the daemon onto this binary and resume its live agent
    /// sessions; a running TUI reconnects by itself. Shell tabs and turns in
    /// progress end. Run inside a session, it waits up to 30s for that
    /// session's turn to end.
    Refresh {
        /// Print what would be resumed and skipped, and change nothing.
        #[arg(long)]
        dry_run: bool,
        /// Restart the daemon without resuming any session.
        #[arg(long)]
        no_resume: bool,
    },
    /// The detached half of `refresh`, which outlives the daemon it stops.
    #[command(hide = true, name = "_refresh-handoff")]
    RefreshHandoff {
        #[arg(long)]
        after_turn: Option<String>,
        #[arg(long)]
        no_resume: bool,
    },
    /// Title this session (run from inside a nebula agent session; agents
    /// use it to auto-title on the first prompt).
    Rename {
        /// The new title; multiple words need no quotes.
        #[arg(required = true, num_args = 1..)]
        title: Vec<String>,
        /// Replace an existing title instead of only filling in a missing one.
        #[arg(long)]
        force: bool,
    },
    /// Manage workspaces — named project groups; one is open at a time and
    /// the TUI scopes its project list (and `/` search) to it.
    Workspace {
        #[command(subcommand)]
        command: Deferred<WorkspaceCommand>,
    },
    /// Create worktrees from the command line — the orchestration surface
    /// agents use from inside their sessions (any shell works too).
    Worktree {
        #[command(subcommand)]
        command: Deferred<WorktreeCommand>,
    },
    /// Move this shell onto a branch. A branch lives where the project
    /// is: it is checked out in the primary checkout (created first like
    /// `git checkout -b`, from the branch this shell is on) and the shell
    /// `cd`s there. `--worktree` gives it its own directory instead, for
    /// parallel work. A branch that already has a checkout is entered
    /// as-is. Inside a nebula terminal the `cd` is typed into the tab.
    Switch {
        /// Local branch name (created when missing).
        branch: String,
        /// Base for a new branch (default: the branch checked out here).
        #[arg(long)]
        from: Option<String>,
        /// Give the branch its own worktree directory (`(wt)` row) instead
        /// of checking it out in the primary.
        #[arg(long)]
        worktree: bool,
        /// Project name (default: the project owning this shell or cwd).
        #[arg(long)]
        project: Option<String>,
        /// Stop other sessions on primary. Another session's writer claim still
        /// blocks the switch. Warm agent PTYs are always stopped on a switch.
        #[arg(long)]
        stop_busy: bool,
    },
    /// Spawn and inspect agent sessions from the command line — how a
    /// session delegates work to and manages its workers.
    Agent {
        #[command(subcommand)]
        command: Deferred<AgentCommand>,
    },
    /// The sessions and worktrees as JSON Lines: a snapshot line of
    /// `agent list` and `worktree list` rows, then with --follow agent,
    /// worktree, status and removed lines as they change, and a ping every
    /// 15 s. Every line has a `type`; readers must ignore types they do not
    /// know, since new ones join this stream. With --follow it exits 0 when
    /// stdin closes, nonzero when the daemon connection drops.
    Events {
        /// Keep streaming after the snapshot line.
        #[arg(long)]
        follow: bool,
        /// Project name (default: the calling session's project).
        #[arg(long)]
        project: Option<String>,
        /// Every project, not just one.
        #[arg(long)]
        all: bool,
        /// Leave archived sessions out; archiving one prints `removed`.
        #[arg(long)]
        active: bool,
        /// Accepted for symmetry with the board verbs; the output is JSON anyway.
        #[arg(long)]
        json: bool,
    },
    /// Diagrams for this checkout: self-contained HTML pages in
    /// `.scratch/diagrams/`, shown inside the TUI with ⌘X. Agents create
    /// them with `new`, edit the file, then `open` it for the user.
    Diagram {
        #[command(subcommand)]
        command: Deferred<DiagramCommand>,
    },
    /// Cards on the board: add, move and work them (--json for agents).
    /// A daemon without a `board` key refuses every card verb.
    Todo {
        #[command(subcommand)]
        command: Option<Deferred<TodoCommand>>,
    },
    /// Publish what a session produced (recap, e2e run, diagram, ticket,
    /// prototype, link): copied into this daemon's data dir, so it outlives
    /// the worktree, and linked to the caller's card, session and checkout.
    Artifact {
        #[command(subcommand)]
        command: Deferred<ArtifactCommand>,
    },
    /// Record why a choice was made, on the caller's card: an artifact of
    /// kind decision that the board host also copies to RAG.
    Decision {
        #[command(subcommand)]
        command: Deferred<DecisionCommand>,
    },
    /// Everything that waits on the user, in one list: sessions in
    /// needs_feedback, the longest wait first, each with the end of its
    /// screen, then the cards agents proposed.
    Inbox {
        /// Only these projects (repeat for more; default: every project).
        #[arg(long)]
        project: Vec<String>,
        /// This daemon's sessions only; the board is not read.
        #[arg(long)]
        no_board: bool,
        #[arg(long)]
        json: bool,
    },
    /// Programs this session started, registered to end when it is
    /// archived: each stop's command runs then, newest first, in the folder
    /// it was registered from. A keep outlives a session that finished.
    Stops {
        #[command(subcommand)]
        command: Deferred<StopsCommand>,
    },
    /// Install an agent CLI's nebula status hooks into a checkout — what
    /// the daemon does before every spawn; run on the far host by a remote
    /// session's ssh spawn, where this daemon's installer can't reach.
    Hooks {
        #[command(subcommand)]
        command: Deferred<HooksCommand>,
    },
    /// The host-side view of remote projects: what runs on a server, its
    /// nebula, orphaned agent processes; sync skills and checkouts; upgrade.
    Remote {
        /// ssh destination, or comma-separated hosts for `sync` (an alias from ~/.ssh/config works).
        host: String,
        #[command(subcommand)]
        command: Deferred<RemoteCommand>,
    },
    /// Knowledge base for agents: notes, shared know-how and every app's
    /// markdown docs, searched semantically. Lives on leaseweb; elsewhere this
    /// runs `ssh leaseweb nebula rag …`.
    Rag(Deferred<nebula_rag::cli::RagArgs>),
    /// Collect a settled remote checkout through origin, preserving both
    /// checkouts and all sessions. Prints JSON on success, dry-run, and refusal.
    Collect {
        /// Remote branch, checkout id, directory name, absolute path, or primary.
        selector: String,
        /// Collect into the local primary checkout (refuses shared/dirty primary).
        #[arg(long, conflicts_with = "worktree")]
        branch: bool,
        /// Collect into a separate local worktree. Without a mode flag, infer
        /// primary vs worktree from the remote source checkout.
        #[arg(long)]
        worktree: bool,
        /// Local project name or id (default: calling session, then cwd).
        #[arg(long)]
        project: Option<String>,
        /// Configured twin host; inferred when exactly one twin exists.
        #[arg(long)]
        host: Option<String>,
        /// Sole owning remote agent id or name. Multiple live owners refuse.
        #[arg(long)]
        agent: Option<String>,
        /// Inspect without prompts, fetches, or filesystem changes.
        #[arg(long)]
        dry_run: bool,
        /// Seconds to wait for a new handoff turn (busy agents refuse immediately).
        #[arg(long, default_value_t = 600)]
        timeout: u64,
    },
    /// Bring this project's checkout and its twin on a host in step: report
    /// both sides, move commits the safe way through origin, carry `.env*`
    /// (laptop → host, existing kept), `.scratch/` (both ways, newer wins,
    /// nothing deleted) and skills. Refuses, naming the reason and the fix,
    /// whenever moving would lose work. Inside a session the project is the
    /// caller's; outside, the checkout holding the cwd, else --project.
    Sync {
        /// Only send: this checkout → the host (refuses when the host is
        /// ahead).
        #[arg(long, value_name = "HOST", conflicts_with = "from")]
        to: Option<String>,
        /// Only collect: the host → this checkout (refuses when this side
        /// is ahead; sends no `.env*` or skills).
        #[arg(long, value_name = "HOST")]
        from: Option<String>,
        /// Print both sides' state and the plan as JSON, change nothing
        /// (exit 0 even with the host unreachable).
        #[arg(long)]
        status: bool,
        /// Print the plan, change nothing.
        #[arg(long)]
        dry_run: bool,
        /// Diverged branches: rebase this checkout onto the host's commits
        /// (never the reverse). Never the default.
        #[arg(long)]
        rebase: bool,
        /// Overwrite `.env` files the host already has with the local ones.
        #[arg(long)]
        force_env: bool,
        /// Skip the skills mirror (nebula-sync-skills).
        #[arg(long)]
        no_skills: bool,
        /// Project name when run outside any checkout.
        #[arg(long)]
        project: Option<String>,
        /// Which local checkout of the project: a branch name, a directory
        /// name, or "root"/"primary" (default: the calling session's, else
        /// the one holding the cwd). Only its twin checkout of the same
        /// branch is touched on the host.
        #[arg(long)]
        worktree: Option<String>,
    },
    /// This host's checkouts against their upstream.
    Checkout {
        #[command(subcommand)]
        command: Deferred<CheckoutCommand>,
    },
    /// Enrol machines into the fleet and list the Nebula Home host registry.
    Host(Deferred<host::Args>),
    /// Open nebula on a remote host over ssh (installs it there if missing).
    Ssh {
        /// ssh destination, passed verbatim (e.g. user@server).
        host: String,
        /// Remote directory to start in (default: remote $HOME).
        path: Option<String>,
    },
    /// Install the latest published nebula over this one.
    Upgrade {
        /// Upgrade even when running from a local cargo build.
        #[arg(long)]
        force: bool,
        /// Then run the installed build's `nebula refresh`, so a daemon with
        /// live sessions moves to it too. Without this it keeps the old build.
        #[arg(long)]
        refresh: bool,
    },
    /// Phase-2 debug client: raw passthrough to a scratch session (Ctrl+\ detaches).
    #[command(hide = true, name = "_raw-attach")]
    RawAttach {
        #[arg(default_value = "0")]
        name: String,
    },
    /// Installer hook: print the cutover note only when a live daemon is on
    /// a different build than this binary (see `make install` / install.sh).
    #[command(hide = true, name = "_stale-daemon-note")]
    StaleDaemonNote,
    /// Print the running daemon's build id (`nebula --version`'s sha); exits
    /// 1 when no daemon runs or it predates build ids. `remote status` reads it.
    #[command(hide = true, name = "_daemon-build")]
    DaemonBuild,
    /// Pipe stdin/stdout to this machine's daemon socket — what a remote
    /// nebula runs over ssh to reach the daemon here.
    #[command(hide = true)]
    Proxy {
        /// Fail when no daemon is running instead of starting one.
        #[arg(long)]
        connect_only: bool,
    },
}

#[derive(Subcommand)]
enum CheckoutCommand {
    /// Fast-forward every registered checkout that is idle (no live or
    /// working session), clean (no tracked changes) and on a branch with an
    /// upstream: `git fetch`, then `git merge --ff-only @{u}`. Refused rows
    /// name their reason and stay untouched; exits non-zero only when the
    /// daemon is unreachable.
    Ff {
        /// Only checkouts whose origin is this URL (ssh/https/.git forms
        /// match each other) or whose project has this name.
        #[arg(long)]
        repo: Option<String>,
        /// Also the perseu-stack checkout (config `skills_repo`, default
        /// ~/Projects/perseu-stack, then ~/perseu-stack), running its link
        /// and install steps after it moves.
        #[arg(long)]
        skills: bool,
        /// Print {"host","results":[...]} as JSON.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum WorktreeCommand {
    /// List worktrees as JSON (branch, path, sessions living on each).
    List {
        /// Project name, or `name@host` for a remote project (default: the
        /// calling session's project).
        #[arg(long)]
        project: Option<String>,
        /// Every project, not just one.
        #[arg(long)]
        all: bool,
    },
    /// Create a worktree in a project ("fix login flow" → fix-login-flow).
    /// Inside a nebula session the project is the caller's own; outside,
    /// pass --project.
    New {
        /// Worktree/branch name; spaces become hyphens.
        #[arg(required = true, num_args = 1..)]
        name: Vec<String>,
        /// Base branch or commit to branch from (default: the primary
        /// checkout's HEAD).
        #[arg(long)]
        from: Option<String>,
        /// Project name, or `name@host` for a remote project (default: the
        /// calling session's project).
        #[arg(long)]
        project: Option<String>,
    },
    /// Delete a worktree through the daemon so the checkout and nebula's
    /// row go together (raw `git worktree remove` leaves a ghost row).
    /// Sessions living on it are killed.
    Delete {
        /// Branch or directory name of the worktree.
        name: String,
        /// Remove even with uncommitted changes.
        #[arg(long)]
        force: bool,
        /// Project name, or `name@host` for a remote project (default: the
        /// calling session's project).
        #[arg(long)]
        project: Option<String>,
    },
    /// Remove only a clean, merged, session-free worktree by ID. Deletes its
    /// branch only when the branch tip is an ancestor of the base; a squash-
    /// or patch-id-merged branch is kept. Prints a verdict per criterion:
    /// files (ignored links, env
    /// copies and setup output such as node_modules/dist pass; other
    /// ignored files are user data), base (created_from, else git config
    /// `nebula.base`, else the remote default branch, else main/master;
    /// never fetches), merged (ancestor, patch-id or squash tree) and
    /// sessions.
    DeleteSafe {
        id: String,
        branch: String,
        path: std::path::PathBuf,
        /// Print the verdicts and change nothing.
        #[arg(long)]
        check: bool,
        /// Delete archived sessions and exited terminals with the checkout;
        /// live or unarchived sessions still refuse.
        #[arg(long)]
        with_archived: bool,
        #[arg(long)]
        project: Option<String>,
    },
    /// Remove every unpinned linked checkout that passes delete-safe
    /// --with-archived and has been idle past the grace, with its branch
    /// when the base contains it. The daemon runs the same sweep every
    /// 15 minutes (`NEBULA_AUTO_SWEEP_WORKTREES=0` turns that off).
    Sweep {
        /// Print what would go and why the rest stays; change nothing.
        #[arg(long)]
        dry_run: bool,
        /// Minutes since the last session status change or checkout change.
        #[arg(long, default_value_t = 10)]
        grace_minutes: u64,
        /// Project name (default: the calling session's project).
        #[arg(long, conflicts_with = "all")]
        project: Option<String>,
        /// Sweep every local project.
        #[arg(long)]
        all: bool,
    },
    /// Drop rows whose checkout directory and git worktree entry are both
    /// gone. A row with a live or unarchived session is never dropped.
    Prune {
        /// List the ghost rows and change nothing.
        #[arg(long)]
        check: bool,
        /// Delete archived sessions and exited terminals with their row.
        #[arg(long)]
        with_archived: bool,
        /// Project name (default: the calling session's project).
        #[arg(long)]
        project: Option<String>,
    },
    /// Deliberately switch primary. Refused while other sessions run there
    /// (unless `--stop-busy`), another session holds the writer claim,
    /// primary has uncommitted changes, an untracked
    /// file the branch would overwrite, or the branch already has a checkout;
    /// use that checkout instead.
    Checkout {
        /// Local branch name.
        branch: String,
        /// Project name, or `name@host` for a remote project (default: the
        /// calling session's project).
        #[arg(long)]
        project: Option<String>,
        /// Stop other sessions on primary. Another session's writer claim still
        /// blocks the switch. Warm agent PTYs are always stopped on a switch.
        #[arg(long)]
        stop_busy: bool,
    },
}

#[derive(Subcommand)]
enum AgentCommand {
    /// Spawn an agent session on a worktree (--worktree <branch>).
    /// `--prompt` hands it its first task.
    New {
        /// Worktree to spawn in: a branch name, a directory name, or
        /// "root"/"primary" for the primary checkout.
        #[arg(long)]
        worktree: Option<String>,
        /// Project name, or `name@host` for a remote project (default: the
        /// calling session's project).
        #[arg(long)]
        project: Option<String>,
        /// claude | codex | cursor | pi | antigravity.
        #[arg(long, default_value = "claude")]
        kind: String,
        /// Model the CLI launches with (default: the CLI's own; antigravity:
        /// gemini-4-neon-medium).
        #[arg(long)]
        model: Option<String>,
        /// Reasoning effort the CLI launches with (default: the CLI's own).
        #[arg(long)]
        effort: Option<String>,
        /// Session name; multiple words need no quotes (default: derived
        /// from --prompt, else generated; the session then titles itself).
        #[arg(long, num_args = 1..)]
        name: Option<Vec<String>>,
        /// Initial task, submitted as the CLI's first prompt.
        #[arg(long)]
        prompt: Option<String>,
        /// Mark the session as the checkout's one writer. While another
        /// unarchived session holds that mark (live PTY, or running,
        /// needs_feedback, finished or disconnected), wait for it to exit or
        /// be archived, then spawn; exit 2 if it still holds the mark after
        /// --writer-wait.
        #[arg(long)]
        writer: bool,
        /// Seconds --writer waits for the current writer; 0 refuses at once.
        #[arg(long, default_value_t = 600)]
        writer_wait: u64,
        /// Spawn as the writer alongside a live one, after the user approved
        /// two writers on the checkout; implies --writer.
        #[arg(long)]
        force_writer: bool,
        /// Launch claude with Code Mode off (`CLAUDE_CODE_EXPERIMENTAL_CODE_MODE=0`)
        /// on every spawn and resume, e.g. for Claude in Chrome or computer
        /// use; other kinds ignore it.
        #[arg(long)]
        no_code_mode: bool,
        /// The board card the session works on (#12, 12 or a ULID); a card
        /// the board does not have refuses before anything spawns.
        #[arg(long, value_name = "REF", conflicts_with = "no_card")]
        card: Option<String>,
        /// Link the session to no card.
        #[arg(long)]
        no_card: bool,
        /// worker, review, fix, verify or research.
        #[arg(long, value_parser = parse_role)]
        role: Option<Role>,
        /// The `todo run` dispatch this spawn fulfils; a repeat answers with
        /// the session that dispatch already started.
        #[arg(long, value_name = "ID")]
        dispatch: Option<String>,
        /// Spawn once per project and id. A retry returns the first session and
        /// ignores changed arguments, including worktree, kind, and writer.
        #[arg(long, value_name = "ID", value_parser = parse_client_request_id, conflicts_with = "dispatch")]
        client_request_id: Option<String>,
        /// Accepted for symmetry with the board verbs; the output is JSON anyway.
        #[arg(long)]
        json: bool,
    },
    /// Block until workers settle out of running (finished, needs_feedback,
    /// terminated…), then print the settled ones as JSON — `agent list`'s
    /// row shape. No names means every unarchived worker of the project.
    ///
    /// Exit codes: 0 the workers settled (with --any, at least one);
    /// 1 timed out or failed; 3 a submitted Enter reached the calling
    /// session (`agent send` from any host or version, the TUI, the web app),
    /// which ends the wait early so the session reads the queued message —
    /// stdout then lists only the workers already settled. Exit 3 needs the daemon on the
    /// session's host to be this build or newer; an older one never ends a
    /// wait early.
    Wait {
        /// Session names to wait on (as shown in the panels).
        names: Vec<String>,
        /// Return as soon as the first named worker settles.
        #[arg(long, requires = "names")]
        any: bool,
        /// Give up after this many seconds (nonzero exit).
        #[arg(long, default_value_t = 600)]
        timeout: u64,
        /// Project name, or `name@host` for a remote project (default: the
        /// calling session's project).
        #[arg(long)]
        project: Option<String>,
    },
    /// List agent sessions as JSON (name, kind, status, worktree, path).
    List {
        /// Project name, or `name@host` for a remote project (default: the
        /// calling session's project).
        #[arg(long)]
        project: Option<String>,
        /// Every project, not just one.
        #[arg(long)]
        all: bool,
        /// Leave archived sessions out.
        #[arg(long)]
        active: bool,
        /// Only sessions on this worktree (branch, directory name, or
        /// "root"/"primary" for the primary checkout).
        #[arg(long)]
        worktree: Option<String>,
    },
    /// One session's full JSON row (status, model, path, timestamps).
    Show {
        /// Session name (as shown in the panels).
        name: String,
        /// Project name, or `name@host` for a remote project (default: the
        /// calling session's project).
        #[arg(long)]
        project: Option<String>,
    },
    /// Print a worker's screen — scrollback tail included — as plain text.
    /// Rendered by the daemon; nothing is attached, resized, or respawned.
    Read {
        /// Session name (as shown in the panels).
        name: String,
        /// Keep only the last N lines (default: everything retained).
        #[arg(long)]
        lines: Option<usize>,
        /// Project name, or `name@host` for a remote project (default: the
        /// calling session's project).
        #[arg(long)]
        project: Option<String>,
    },
    /// A session's conversation as JSON, read from its agent CLI's own
    /// transcript on this machine (claude, codex, pi): user prompts,
    /// assistant prose and tool calls, oldest first. Needs no live PTY.
    History {
        /// Session name or id.
        name: String,
        /// Project name (default: the calling session's project).
        #[arg(long)]
        project: Option<String>,
        /// The `cursor` of the previous page; this page starts after it.
        #[arg(long)]
        after: Option<String>,
        /// Items per page (at most 500).
        #[arg(long, default_value_t = nebula_tui::agent_history::DEFAULT_LIMIT)]
        limit: usize,
    },
    /// Type a follow-up prompt into a running worker and submit it — the
    /// steering half of delegation (`new --prompt` only covers the first task).
    /// Never types into an input it reads as holding other text, and presses
    /// Enter once. An input box it cannot read still gets the message and one
    /// Enter, reported unconfirmed unless the CLI shows it took it; the daemon
    /// cannot see text already in such a box, which is then submitted with the
    /// message. Keys a user typed in the last ~300 ms, or that the CLI echoes
    /// later than that, may not be seen yet. Once typing starts, a user key
    /// stops any further write and leaves nothing to resubmit, reported
    /// unconfirmed, but an Enter already pressed may have reached the CLI and
    /// submitted the message. Exit codes: 0 sent, 1 failed, 2 refused
    /// before sending, 3 unconfirmed, 4 input busy, 5 nothing pending, 6 the
    /// session moved on (--expected-status-at); stderr
    /// starts with the same words.
    Send {
        /// Session name (as shown in the panels).
        name: String,
        /// The prompt; multiple words need no quotes. Up to 1,000 bytes on
        /// one line: longer or multi-line text is refused (exit 2), since a
        /// worker reads it as a pasted quote — write it to a file and use `--file`.
        #[arg(required_unless_present = "file", num_args = 1..)]
        text: Vec<String>,
        /// Send `Read <absolute path> and act on it.` instead of text; the
        /// file must exist and be a regular file. With a `name@host`
        /// project, give the file's absolute path on that host; it is sent
        /// as given.
        #[arg(long, conflicts_with = "text")]
        file: Option<std::path::PathBuf>,
        /// Send long or multi-line text as one bracketed paste anyway — for a
        /// shell tab or a CLI that treats a paste as input.
        #[arg(long)]
        paste: bool,
        /// After an unconfirmed send: press Enter on this exact message while
        /// the input still shows it unchanged; never types.
        #[arg(long)]
        resubmit: bool,
        /// Send only while the session still waits (needs_feedback) with this
        /// status_changed_at; else exit 6 with nothing sent.
        #[arg(long)]
        expected_status_at: Option<i64>,
        /// Project name, or `name@host` for a remote project (default: the
        /// calling session's project).
        #[arg(long)]
        project: Option<String>,
    },
    /// Send one terminal key to a session, without submitting a prompt.
    Key {
        /// Session id or name; a name several sessions share is refused.
        name: String,
        #[arg(value_parser = ["Up", "Down", "Left", "Right", "Enter", "Escape", "Tab"])]
        key: String,
        #[arg(long)]
        project: Option<String>,
    },
    /// Press the approval key in a waiting session, only while its status is
    /// still the one stamped --expected-status-at (else exit 6).
    Approve {
        /// Session id, as `nebula inbox` and `agent list` print it.
        id: String,
        /// The session's status_changed_at.
        #[arg(long)]
        expected_status_at: i64,
    },
    /// Delete exactly this agent ID, never resolve a mutable session name.
    DeleteId {
        id: String,
        #[arg(long)]
        project: Option<String>,
    },
    /// Kill a worker's PTY but keep its row (the TUI's ARCHIVED group).
    Archive {
        /// Session name (as shown in the panels).
        name: String,
        /// Project name, or `name@host` for a remote project (default: the
        /// calling session's project).
        #[arg(long)]
        project: Option<String>,
    },
    /// Bring an archived session back (its PTY respawns on next attach).
    Unarchive {
        /// Session name (as shown in the panels).
        name: String,
        /// Project name, or `name@host` for a remote project (default: the
        /// calling session's project).
        #[arg(long)]
        project: Option<String>,
    },
    /// Kill a worker's PTY and remove its row entirely.
    Delete {
        /// Session name (as shown in the panels).
        name: String,
        /// Project name, or `name@host` for a remote project (default: the
        /// calling session's project).
        #[arg(long)]
        project: Option<String>,
    },
    /// Respawn a worker's CLI, resuming its stored session when one exists.
    Restart {
        /// Session name (as shown in the panels).
        name: String,
        /// Project name, or `name@host` for a remote project (default: the
        /// calling session's project).
        #[arg(long)]
        project: Option<String>,
    },
}

#[derive(Subcommand)]
enum DiagramCommand {
    /// Write a new diagram from the template and print its absolute path.
    /// Inside a nebula session the diagram records that session as its
    /// owner (decision pages report back to it).
    New {
        /// File name without `.html`: lowercase letters, digits, hyphens.
        slug: String,
        /// Page title — what the viewer lists and searches (default: the slug).
        #[arg(long)]
        title: Option<String>,
        /// Tag for search; repeatable.
        #[arg(long = "tag")]
        tags: Vec<String>,
        /// Decision page: option cards whose "choose" button reports the
        /// choice back to the owning session.
        #[arg(long)]
        decision: bool,
        /// Overwrite an existing diagram of the same slug.
        #[arg(long)]
        force: bool,
    },
    /// Validate an existing HTML file (is HTML, has a <title>; warns on
    /// network references) and copy it into the folder.
    Add {
        file: std::path::PathBuf,
        /// Slug to store it under (default: derived from the file name).
        #[arg(long)]
        slug: Option<String>,
        /// Overwrite an existing diagram of the same slug.
        #[arg(long)]
        force: bool,
    },
    /// List diagrams, newest first; a query fuzzy-matches slug, title, tags.
    List {
        query: Option<String>,
        /// Print a JSON array (slug, title, tags, session, path, mtime_ms).
        #[arg(long)]
        json: bool,
    },
    /// Ask the running TUI to show a diagram (default: the newest) — the
    /// same viewer ⌘X opens.
    Open { slug: Option<String> },
    /// Delete a diagram (and its decisions log).
    Rm { slug: String },
    /// Print the diagrams folder of this checkout.
    Path,
    /// Print the choices the user made on a decision page, oldest first.
    Decisions {
        slug: String,
        /// Print a JSON array of `{ts, slug, id, choice, label, note}`.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum TodoCommand {
    /// Add a card to the board (default project: the caller's own).
    Add {
        /// The card's title; multiple words need no quotes.
        #[arg(required = true, num_args = 1..)]
        title: Vec<String>,
        /// Project name.
        #[arg(long, conflicts_with = "home")]
        project: Option<String>,
        /// A home card, in no project.
        #[arg(long)]
        home: bool,
        #[arg(long, default_value = "backlog", value_parser = parse_stage)]
        stage: Stage,
        /// Propose it: it waits in the proposal tray until accepted.
        #[arg(long)]
        propose: bool,
        /// The card's ULID, so a rerun of the same add creates nothing twice.
        #[arg(long)]
        id: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Change a card's title or project.
    Edit {
        card: String,
        #[arg(long)]
        title: Option<String>,
        #[arg(long, conflicts_with = "home")]
        project: Option<String>,
        /// Make it a home card.
        #[arg(long)]
        home: bool,
        #[command(flatten)]
        scope: WriteScopeArgs,
        #[arg(long)]
        json: bool,
    },
    /// Move a card: backlog, next, doing, review or done. Exits 6 when
    /// --expect is set and the card has left that stage.
    Move {
        card: String,
        #[arg(value_parser = parse_stage)]
        stage: Stage,
        #[arg(long, value_parser = parse_stage)]
        expect: Option<Stage>,
        #[command(flatten)]
        scope: WriteScopeArgs,
        #[arg(long)]
        json: bool,
    },
    /// Archive a card; its number stays reserved.
    Archive {
        card: String,
        #[command(flatten)]
        scope: WriteScopeArgs,
        #[arg(long)]
        json: bool,
    },
    /// Accept a proposed card onto the board.
    Accept {
        card: String,
        #[command(flatten)]
        scope: WriteScopeArgs,
        #[arg(long)]
        json: bool,
    },
    /// Dismiss a proposed card (archives it).
    Dismiss {
        card: String,
        #[command(flatten)]
        scope: WriteScopeArgs,
        #[arg(long)]
        json: bool,
    },
    /// Append to a card's log, as the caller.
    Note {
        card: String,
        /// The note; multiple words need no quotes.
        #[arg(required = true, num_args = 1..)]
        text: Vec<String>,
        /// The note's ULID, so a rerun adds nothing twice.
        #[arg(long)]
        id: Option<String>,
        #[command(flatten)]
        scope: WriteScopeArgs,
        #[arg(long)]
        json: bool,
    },
    /// Mark a card blocked by another; self-blocks and cycles exit 6.
    Block {
        card: String,
        #[arg(long)]
        by: String,
        #[command(flatten)]
        scope: WriteScopeArgs,
        #[arg(long)]
        json: bool,
    },
    /// Remove a block.
    Unblock {
        card: String,
        #[arg(long)]
        by: String,
        #[command(flatten)]
        scope: WriteScopeArgs,
        #[arg(long)]
        json: bool,
    },
    /// List cards (default: the caller's project, else every card).
    List {
        #[command(flatten)]
        scope: ScopeArgs,
        #[arg(long, value_parser = parse_stage)]
        stage: Option<Stage>,
        /// Archived cards too.
        #[arg(long)]
        archived: bool,
        /// Continue from a previous reply's `next`.
        #[arg(long)]
        page: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// One card with its sessions, artifacts and log. Exits 5 when no card
    /// in scope has that ref.
    Show {
        card: String,
        #[command(flatten)]
        scope: ScopeArgs,
        #[arg(long)]
        json: bool,
    },
    /// The board: cards, hosts and the away digest. With --since it answers
    /// {"version","unchanged":true} when nothing changed.
    Board {
        #[command(flatten)]
        scope: ScopeArgs,
        /// A `version` from an earlier reply.
        #[arg(long)]
        since: Option<String>,
        /// Epoch ms of the viewer's last visit, for the away digest.
        #[arg(long)]
        away_since: Option<i64>,
        /// Continue from a previous reply's `next`; exits 6 once the board
        /// has changed since that page.
        #[arg(long)]
        page: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Start a session on a card: refused (exit 6) for an archived, blocked
    /// or home card, or when the checkout's writer is taken. A rerun with
    /// the same --dispatch answers with the session it already started.
    Run {
        card: String,
        #[arg(long, value_parser = parse_role)]
        role: Role,
        /// claude | codex | cursor | pi | antigravity.
        #[arg(long, value_parser = parse_kind)]
        kind: nebula_core::AgentKind,
        /// The host to run on.
        #[arg(long, default_value = "leaseweb")]
        host: String,
        /// `new` for a fresh worktree, or a branch.
        #[arg(long)]
        worktree: String,
        /// The dispatch's ULID, so a rerun spawns nothing twice.
        #[arg(long)]
        dispatch: Option<String>,
        /// Set on the hop to the target host, which then never forwards again.
        #[arg(long, hide = true)]
        forwarded: bool,
        /// With --parent-id, the spawning session on the host that forwarded the run.
        #[arg(long, hide = true, requires = "parent_id")]
        parent_host: Option<String>,
        #[arg(long, hide = true, requires = "parent_host")]
        parent_id: Option<String>,
        #[command(flatten)]
        scope: WriteScopeArgs,
        #[arg(long)]
        json: bool,
    },
    /// Answer a card's waiting session with its approval key, only while its
    /// status is still the one stamped --expected-status-at (else exit 6).
    Approve {
        card: String,
        #[arg(long)]
        session: String,
        /// The session's status_changed_at, as `todo show` printed it.
        #[arg(long)]
        expected_status_at: i64,
        #[command(flatten)]
        scope: WriteScopeArgs,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum ArtifactCommand {
    /// Publish a file, a directory or a URL. A directory of a recap,
    /// diagram or prototype opens at its index.html; an e2e-run needs a
    /// valid result.json naming only files it holds. Symlinks, special
    /// files and trees over 64 MiB are refused, and nothing is stored.
    Add {
        /// A path, or an http(s) URL (published as kind link).
        source: String,
        /// recap, e2e-run, diagram, ticket or prototype (required for a path).
        #[arg(long)]
        kind: Option<String>,
        /// Default: the file or directory name, or the URL.
        #[arg(long)]
        title: Option<String>,
        /// Link this card instead of the caller's (#12, 12 or a ULID).
        #[arg(long, conflicts_with = "no_card")]
        card: Option<String>,
        /// Link no card, even inside a carded session.
        #[arg(long)]
        no_card: bool,
        /// Its project when no card is linked (default: the caller's).
        #[arg(long, conflicts_with = "card")]
        project: Option<String>,
        /// The artifact's ULID, so a rerun stores and publishes nothing twice.
        #[arg(long)]
        id: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// List published artifacts (default: the caller's project, else all).
    List {
        #[command(flatten)]
        scope: ScopeArgs,
        /// Only this card's.
        #[arg(long)]
        card: Option<String>,
        #[arg(long)]
        kind: Option<String>,
        /// Continue from a previous reply's `next`.
        #[arg(long)]
        page: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// One artifact, removed ones included (with removed_at). Exits 5 when
    /// there is none.
    Show {
        id: String,
        #[arg(long)]
        json: bool,
    },
    /// Open it here, or print the command that opens it on the host that
    /// stores it.
    Open { id: String },
    /// Hide it from lists; `show` still reports it, and the bytes stay.
    Rm {
        id: String,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum DecisionCommand {
    /// Record a decision, linked to the caller's card, session and checkout.
    Add {
        /// What was decided.
        what: String,
        /// Why.
        #[arg(long)]
        why: Option<String>,
        /// Link this card instead of the caller's (#12, 12 or a ULID).
        #[arg(long, conflicts_with = "project")]
        card: Option<String>,
        /// Record it on this project with no card.
        #[arg(long)]
        project: Option<String>,
        /// Record it in no project and on no card, wherever it runs.
        #[arg(long, conflicts_with_all = ["card", "project"])]
        home: bool,
        /// The decision's ULID, so a rerun records nothing twice.
        #[arg(long)]
        id: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// List decisions (default: the caller's project, else all).
    List {
        #[command(flatten)]
        scope: ScopeArgs,
        /// Only those whose what or why holds this text.
        #[arg(long)]
        query: Option<String>,
        /// Continue from a previous reply's `next`.
        #[arg(long)]
        page: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// One decision, with meta.rag_note once RAG holds it. Exits 5 when
    /// there is none.
    Show {
        id: String,
        #[arg(long)]
        json: bool,
    },
}

#[derive(clap::Args)]
struct ScopeArgs {
    /// Only these projects (repeat for more).
    #[arg(long)]
    project: Vec<String>,
    /// Every project.
    #[arg(long, conflicts_with = "project")]
    all: bool,
    /// Home cards (no project) too.
    #[arg(long)]
    include_home: bool,
}

impl From<ScopeArgs> for nebula_tui::board_cli::ScopeFlags {
    fn from(args: ScopeArgs) -> Self {
        Self {
            projects: args.project,
            all: args.all,
            include_home: args.include_home,
        }
    }
}

#[derive(clap::Args)]
struct WriteScopeArgs {
    /// Refuse (exit 5) a card outside this project; repeat for more, `*`
    /// for every project. Unlike --project, it never moves a card.
    #[arg(long = "scope", value_name = "PROJECT")]
    scope: Vec<String>,
    /// Home cards (no project) are in scope too.
    #[arg(long)]
    include_home: bool,
}

impl From<WriteScopeArgs> for nebula_tui::board_cli::ScopeFlags {
    fn from(args: WriteScopeArgs) -> Self {
        Self {
            all: args.scope.iter().any(|p| p == "*"),
            projects: args.scope.into_iter().filter(|p| p != "*").collect(),
            include_home: args.include_home,
        }
    }
}

fn parse_stage(text: &str) -> Result<Stage, String> {
    Stage::parse(text)
        .ok_or_else(|| format!("{text:?} is not a stage (backlog, next, doing, review, done)"))
}

fn parse_kind(text: &str) -> Result<nebula_core::AgentKind, String> {
    nebula_core::AgentKind::parse(text).ok_or_else(|| {
        let kinds: Vec<&str> = nebula_core::AgentKind::ALL
            .iter()
            .map(|k| k.as_str())
            .collect();
        format!("{text:?} is not an agent kind ({})", kinds.join(", "))
    })
}

fn parse_client_request_id(text: &str) -> Result<String, &'static str> {
    nebula_core::validate_client_request_id(text).map(str::to_owned)
}

fn parse_role(text: &str) -> Result<Role, String> {
    Role::parse(text)
        .ok_or_else(|| format!("{text:?} is not a role (worker, review, fix, verify, research)"))
}

#[derive(Subcommand)]
enum RemoteCommand {
    /// nebula version and daemon on the host, this daemon's sessions there,
    /// leftover agent processes, and whether its build and skills mirror
    /// match this machine's (reporting only; `sync`/`upgrade` change them).
    Status,
    /// Sessions on the host: this daemon's, plus the host daemon's own.
    Sessions,
    /// Live session list, refreshed every 2s.
    Watch,
    /// Mirror skills (nebula-sync-skills), fast-forward every remote
    /// checkout, and send the local `.env` files of each project to its
    /// checkout on the host (ones the host already has are kept).
    Sync {
        /// Overwrite `.env` files the host already has with the local ones.
        #[arg(long)]
        force_env: bool,
    },
    /// `nebula upgrade` on the host (its daemon keeps running the old
    /// build until `refresh`).
    Upgrade,
    /// `nebula refresh` on the host: its daemon restarts onto the installed
    /// build and resumes its live agent sessions.
    Refresh {
        /// Print what would be resumed and skipped, and change nothing.
        #[arg(long)]
        dry_run: bool,
        /// Restart the daemon without resuming any session.
        #[arg(long)]
        no_resume: bool,
    },
    /// `nebula kill` on the host: restart its daemon. Ends every session
    /// there — they are the host daemon's.
    Restart,
}

#[derive(Subcommand)]
enum StopsCommand {
    /// Register the command that ends a program, e.g. `-- pkill -f vite`.
    Add {
        #[arg(long)]
        label: String,
        /// Default: $NEBULA_SESSION_ID, else $NEBULA_AGENT_ID.
        #[arg(long)]
        session: Option<String>,
        #[arg(last = true, required = true)]
        command: Vec<String>,
    },
    /// Register a job to keep running after a finished session, with the
    /// command that removes it when the session is archived unfinished.
    Keep {
        #[arg(long)]
        label: String,
        /// A command that exits 0 while the job runs.
        #[arg(long)]
        check: Option<String>,
        #[arg(long)]
        session: Option<String>,
        #[arg(last = true, required = true)]
        command: Vec<String>,
    },
    List {
        #[arg(long)]
        session: Option<String>,
        #[arg(long)]
        json: bool,
    },
    Drop {
        id: u32,
        #[arg(long)]
        session: Option<String>,
    },
}

fn run_stops(command: StopsCommand) -> Result<()> {
    use nebula_daemon::stops::{command_line, EntryKind, StopStore};
    let session_of = |given: Option<String>| {
        given
            .or_else(|| std::env::var("NEBULA_SESSION_ID").ok())
            .or_else(|| std::env::var("NEBULA_AGENT_ID").ok())
            .filter(|s| !s.is_empty())
            .context("no session: pass --session or run inside a nebula session")
    };
    let cwd = || -> Result<String> { Ok(std::env::current_dir()?.to_string_lossy().into_owned()) };
    let store = StopStore::new(&nebula_core::paths::data_dir());
    match command {
        StopsCommand::Add {
            label,
            session,
            command,
        } => {
            let entry = store.add_stop(
                &session_of(session)?,
                &label,
                &command_line(&command),
                &cwd()?,
            )?;
            println!("stop {} registered", entry.id);
        }
        StopsCommand::Keep {
            label,
            check,
            session,
            command,
        } => {
            let entry = store.add_keep(
                &session_of(session)?,
                &label,
                &command_line(&command),
                &cwd()?,
                check,
            )?;
            println!("keep {} registered", entry.id);
        }
        StopsCommand::List { session, json } => {
            let entries = store.list_entries(&session_of(session)?)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&entries)?);
            }
            for e in entries.iter().filter(|_| !json) {
                let kind = match e.kind {
                    EntryKind::Stop => "stop",
                    EntryKind::Keep => "keep",
                };
                println!(
                    "{:>3}  {kind}  {}  — {}  ({})",
                    e.id, e.label, e.command, e.cwd
                );
                if let Some(check) = &e.check_cmd {
                    println!("       check: {check}");
                }
            }
        }
        StopsCommand::Drop { id, session } => {
            if !store.drop_entry(&session_of(session)?, id)? {
                anyhow::bail!("no stop {id} in this session");
            }
            println!("dropped {id}");
        }
    }
    Ok(())
}

#[derive(Subcommand)]
enum HooksCommand {
    /// Install `kind`'s hooks (claude, codex, cursor, pi, antigravity) for `dir`.
    Install {
        kind: String,
        /// The checkout the CLI will run in (default: the current directory).
        #[arg(default_value = ".")]
        dir: String,
    },
}

#[derive(Subcommand)]
enum WorkspaceCommand {
    /// Create a workspace (does not open it).
    Add { name: String },
    /// Open a workspace: projects (and the TUI, live) scope to it.
    Open { name: String },
    /// List workspaces; `*` marks the open one.
    List,
    /// Delete an empty workspace.
    Delete { name: String },
    /// Rename a workspace.
    Rename { name: String, new_name: String },
}

#[cfg(test)]
nebula_core::isolate_test_git_env!();

/// `nebula agent list | head` closes the pipe early, which `println!` can only
/// panic on. End quietly instead, with the status SIGPIPE gives other tools;
/// SIGPIPE itself stays ignored, since it would also kill on a closed socket.
fn exit_quietly_on_closed_stdout() {
    let report = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |panic| {
        if panic.payload_as_str().is_some_and(|why| {
            why.starts_with("failed printing to stdout") && why.contains("Broken pipe")
        }) {
            std::process::exit(141);
        }
        report(panic);
    }));
}

fn main() -> Result<()> {
    nebula_core::build_id::set(env!("NEBULA_BUILD_ID"));
    let cli = Cli::parse();
    // Never in the daemon: a panic in one of its tasks must not exit the
    // process that holds every session.
    if !matches!(cli.command, Some(Command::Daemon { .. })) {
        exit_quietly_on_closed_stdout();
    }
    match cli.command {
        Some(Command::Status { json }) => nebula_tui::run_heartbeat_status(json),
        Some(Command::Usage { json }) => nebula_tui::run_usage(json),
        Some(Command::Preview(Deferred(args))) => preview::run(args),
        Some(Command::Daemon { foreground }) => {
            // Sessions and worktrees span every project; a GIT_DIR from the
            // shell that started the daemon would point them all at one repo.
            // SAFETY: first statement of this arm, before logging or the
            // daemon's runtime start a thread; clap parsing spawns none.
            unsafe { nebula_core::git_env::scrub_repo_selection() };
            init_daemon_logging(foreground)?;
            log_fatal(
                nebula_daemon::run_daemon(),
                nebula_core::paths::daemon_log_path(),
            )
        }
        Some(Command::Add { path }) => nebula_tui::run_add_project(path),
        Some(Command::Stops {
            command: Deferred(command),
        }) => run_stops(command),
        Some(Command::Hooks {
            command: Deferred(HooksCommand::Install { kind, dir }),
        }) => {
            let kind = nebula_core::AgentKind::parse(&kind)
                .ok_or_else(|| anyhow::anyhow!("unknown agent kind: {kind}"))?;
            let dir =
                std::fs::canonicalize(&dir).with_context(|| format!("{dir} does not exist"))?;
            nebula_daemon::hooks::installer::install_for_kind(kind, &dir)?;
            nebula_daemon::hooks::installer::trust_for_kind(kind, &dir)
        }
        Some(Command::Open {
            session: Some(reference),
            project,
            no_focus,
            on,
            ..
        }) => {
            use std::io::IsTerminal;
            if let Some(host) = &on {
                nebula_tui::session_open::check_host(host)?;
            }
            if let Some(host) = on.filter(|h| !nebula_core::host::names_this_machine(h)) {
                let code =
                    nebula_tui::run_open_on_host(&host, &reference, project.as_deref(), !no_focus)?;
                if code != 0 {
                    std::process::exit(code);
                }
                return Ok(());
            }
            let Some(id) = nebula_tui::run_open_session(reference, project, !no_focus)? else {
                return Ok(());
            };
            if std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
                return run_tui_and_handoff(Some(nebula_tui::app::OpenAt::Session(id)));
            }
            eprintln!(
                "nebula: no nebula TUI is running — start one in a terminal with `nebula open --session {id}`"
            );
            std::process::exit(3);
        }
        Some(Command::Open { path, .. }) => {
            // Absolute before the TUI starts: the daemon and the panels
            // both need a path that survives any later cwd changes.
            let dir = std::fs::canonicalize(&path)
                .unwrap_or_else(|_| std::env::current_dir().unwrap_or_default().join(&path));
            run_tui_and_handoff(Some(nebula_tui::app::OpenAt::Dir(dir)))
        }
        Some(Command::Workspace {
            command: Deferred(command),
        }) => {
            use nebula_tui::WorkspaceOp;
            let op = match command {
                WorkspaceCommand::Add { name } => WorkspaceOp::Add { name },
                WorkspaceCommand::Open { name } => WorkspaceOp::Open { name },
                WorkspaceCommand::List => WorkspaceOp::List,
                WorkspaceCommand::Delete { name } => WorkspaceOp::Delete { name },
                WorkspaceCommand::Rename { name, new_name } => {
                    WorkspaceOp::Rename { name, new_name }
                }
            };
            nebula_tui::run_workspace(op)
        }
        Some(Command::Worktree {
            command: Deferred(command),
        }) => match command {
            WorktreeCommand::List { project, all } => nebula_tui::run_worktree_list(project, all),
            WorktreeCommand::New {
                name,
                from,
                project,
            } => nebula_tui::run_worktree_new(name.join(" "), from, project),
            WorktreeCommand::DeleteSafe {
                id,
                branch,
                path,
                check,
                with_archived,
                project,
            } => nebula_tui::run_worktree_delete_safe(
                id,
                branch,
                path,
                check,
                with_archived,
                project,
            ),
            WorktreeCommand::Prune {
                check,
                with_archived,
                project,
            } => nebula_tui::run_worktree_prune(check, with_archived, project),
            WorktreeCommand::Sweep {
                dry_run,
                grace_minutes,
                project,
                all,
            } => nebula_tui::run_worktree_sweep(dry_run, grace_minutes, project, all),
            WorktreeCommand::Delete {
                name,
                force,
                project,
            } => nebula_tui::run_worktree_delete(name, force, project),
            WorktreeCommand::Checkout {
                branch,
                project,
                stop_busy,
            } => nebula_tui::run_worktree_checkout(branch, project, stop_busy),
        },
        Some(Command::Checkout {
            command: Deferred(CheckoutCommand::Ff { repo, skills, json }),
        }) => nebula_tui::run_checkout_ff(repo, skills, json),
        Some(Command::Switch {
            branch,
            from,
            worktree,
            project,
            stop_busy,
        }) => nebula_tui::run_switch(branch, from, worktree, project, stop_busy),
        Some(Command::Agent {
            command: Deferred(command),
        }) => match command {
            AgentCommand::New {
                worktree,
                project,
                kind,
                model,
                effort,
                name,
                prompt,
                writer,
                writer_wait,
                force_writer,
                no_code_mode,
                card,
                no_card,
                role,
                dispatch,
                client_request_id,
                ..
            } => nebula_tui::run_agent_new(nebula_tui::NewAgentOpts {
                worktree,
                project,
                kind,
                model,
                effort,
                name: name.map(|words| words.join(" ")),
                prompt,
                writer: match (writer, force_writer) {
                    (_, true) => nebula_core::WriterClaim::Forced,
                    (true, false) => nebula_core::WriterClaim::Exclusive,
                    (false, false) => nebula_core::WriterClaim::Off,
                },
                writer_wait: std::time::Duration::from_secs(writer_wait),
                code_mode_off: no_code_mode,
                card,
                no_card,
                role,
                dispatch: dispatch
                    .as_deref()
                    .map(nebula_tui::board_cli::dispatch_id)
                    .transpose()?,
                client_request_id,
                parent: None,
            }),
            AgentCommand::Wait {
                names,
                any,
                timeout,
                project,
            } => nebula_tui::run_agent_wait(names, any, timeout, project),
            AgentCommand::List {
                project,
                all,
                active,
                worktree,
            } => nebula_tui::run_agent_list(project, all, active, worktree),
            AgentCommand::Show { name, project } => nebula_tui::run_agent_show(name, project),
            AgentCommand::Read {
                name,
                lines,
                project,
            } => nebula_tui::run_agent_read(name, lines, project),
            AgentCommand::History {
                name,
                project,
                after,
                limit,
            } => nebula_tui::run_agent_history(name, project, after, limit),
            AgentCommand::Send {
                name,
                text,
                file,
                paste,
                resubmit,
                expected_status_at,
                project,
            } => nebula_tui::run_agent_send(
                name,
                text.join(" "),
                file,
                paste,
                resubmit,
                expected_status_at,
                project,
            ),
            AgentCommand::Archive { name, project } => {
                nebula_tui::run_agent_ctl(nebula_tui::AgentCtl::Archive, name, project)
            }
            AgentCommand::Unarchive { name, project } => {
                nebula_tui::run_agent_ctl(nebula_tui::AgentCtl::Unarchive, name, project)
            }
            AgentCommand::Key { name, key, project } => {
                nebula_tui::run_agent_action_id(name, Some(key), project)
            }
            AgentCommand::Approve {
                id,
                expected_status_at,
            } => nebula_tui::run_agent_approve(id, expected_status_at),
            AgentCommand::DeleteId { id, project } => {
                nebula_tui::run_agent_action_id(id, None, project)
            }
            AgentCommand::Delete { name, project } => {
                nebula_tui::run_agent_ctl(nebula_tui::AgentCtl::Delete, name, project)
            }
            AgentCommand::Restart { name, project } => {
                nebula_tui::run_agent_ctl(nebula_tui::AgentCtl::Restart, name, project)
            }
        },
        Some(Command::Diagram {
            command: Deferred(command),
        }) => {
            use nebula_tui::DiagramOp;
            nebula_tui::run_diagram(match command {
                DiagramCommand::New {
                    slug,
                    title,
                    tags,
                    decision,
                    force,
                } => DiagramOp::New {
                    slug,
                    title,
                    tags,
                    decision,
                    force,
                },
                DiagramCommand::Add { file, slug, force } => DiagramOp::Add { file, slug, force },
                DiagramCommand::List { query, json } => DiagramOp::List { query, json },
                DiagramCommand::Open { slug } => DiagramOp::Open { slug },
                DiagramCommand::Rm { slug } => DiagramOp::Rm { slug },
                DiagramCommand::Path => DiagramOp::Path,
                DiagramCommand::Decisions { slug, json } => DiagramOp::Decisions { slug, json },
            })
        }
        Some(Command::Todo { command }) => {
            use nebula_tui::board_cli::TodoVerb;
            let (verb, json) = match command.map(|c| c.0) {
                None => (
                    TodoVerb::List {
                        scope: Default::default(),
                        stage: None,
                        archived: false,
                        page: None,
                    },
                    false,
                ),
                Some(TodoCommand::Add {
                    title,
                    project,
                    home,
                    stage,
                    propose,
                    id,
                    json,
                }) => (
                    TodoVerb::Add {
                        title: title.join(" "),
                        project,
                        home,
                        stage,
                        propose,
                        id,
                    },
                    json,
                ),
                Some(TodoCommand::Edit {
                    card,
                    title,
                    project,
                    home,
                    scope,
                    json,
                }) => (
                    TodoVerb::Edit {
                        card,
                        title,
                        project,
                        home,
                        scope: scope.into(),
                    },
                    json,
                ),
                Some(TodoCommand::Move {
                    card,
                    stage,
                    expect,
                    scope,
                    json,
                }) => (
                    TodoVerb::Move {
                        card,
                        stage,
                        expect,
                        scope: scope.into(),
                    },
                    json,
                ),
                Some(TodoCommand::Archive { card, scope, json }) => (
                    TodoVerb::Archive {
                        card,
                        scope: scope.into(),
                    },
                    json,
                ),
                Some(TodoCommand::Accept { card, scope, json }) => (
                    TodoVerb::Accept {
                        card,
                        scope: scope.into(),
                    },
                    json,
                ),
                Some(TodoCommand::Dismiss { card, scope, json }) => (
                    TodoVerb::Dismiss {
                        card,
                        scope: scope.into(),
                    },
                    json,
                ),
                Some(TodoCommand::Note {
                    card,
                    text,
                    id,
                    scope,
                    json,
                }) => (
                    TodoVerb::Note {
                        card,
                        text: text.join(" "),
                        id,
                        scope: scope.into(),
                    },
                    json,
                ),
                Some(TodoCommand::Block {
                    card,
                    by,
                    scope,
                    json,
                }) => (
                    TodoVerb::Block {
                        card,
                        by,
                        on: true,
                        scope: scope.into(),
                    },
                    json,
                ),
                Some(TodoCommand::Unblock {
                    card,
                    by,
                    scope,
                    json,
                }) => (
                    TodoVerb::Block {
                        card,
                        by,
                        on: false,
                        scope: scope.into(),
                    },
                    json,
                ),
                Some(TodoCommand::List {
                    scope,
                    stage,
                    archived,
                    page,
                    json,
                }) => (
                    TodoVerb::List {
                        scope: scope.into(),
                        stage,
                        archived,
                        page,
                    },
                    json,
                ),
                Some(TodoCommand::Run {
                    card,
                    role,
                    kind,
                    host,
                    worktree,
                    dispatch,
                    forwarded,
                    parent_host,
                    parent_id,
                    scope,
                    json,
                }) => (
                    TodoVerb::Run {
                        card,
                        role,
                        kind,
                        host,
                        worktree,
                        dispatch,
                        scope: scope.into(),
                        forwarded,
                        parent: parent_host.zip(parent_id).map(|(host, id)| {
                            nebula_core::board::SessionAt {
                                host,
                                id: nebula_core::AgentId(id),
                            }
                        }),
                    },
                    json,
                ),
                Some(TodoCommand::Approve {
                    card,
                    session,
                    expected_status_at,
                    scope,
                    json,
                }) => (
                    TodoVerb::Approve {
                        card,
                        session,
                        expected_status_at,
                        scope: scope.into(),
                    },
                    json,
                ),
                Some(TodoCommand::Show { card, scope, json }) => (
                    TodoVerb::Show {
                        card,
                        scope: scope.into(),
                    },
                    json,
                ),
                Some(TodoCommand::Board {
                    scope,
                    since,
                    away_since,
                    page,
                    json,
                }) => (
                    TodoVerb::Board {
                        scope: scope.into(),
                        since,
                        away_since,
                        page,
                    },
                    json,
                ),
            };
            nebula_tui::run_board(verb, json)
        }
        Some(Command::Artifact {
            command: Deferred(command),
        }) => {
            use nebula_tui::artifact_cli::{AddArgs, ArtifactVerb, CardChoice};
            let (verb, json) = match command {
                ArtifactCommand::Add {
                    source,
                    kind,
                    title,
                    card,
                    no_card,
                    project,
                    id,
                    json,
                } => (
                    ArtifactVerb::Add(AddArgs {
                        source,
                        kind,
                        title,
                        project,
                        id,
                        card: match (card, no_card) {
                            (Some(card), _) => CardChoice::Card(card),
                            (None, true) => CardChoice::None,
                            (None, false) => CardChoice::Caller,
                        },
                    }),
                    json,
                ),
                ArtifactCommand::List {
                    scope,
                    card,
                    kind,
                    page,
                    json,
                } => (
                    ArtifactVerb::List {
                        scope: scope.into(),
                        card,
                        kind,
                        page,
                    },
                    json,
                ),
                ArtifactCommand::Show { id, json } => (ArtifactVerb::Show { id }, json),
                ArtifactCommand::Open { id } => (ArtifactVerb::Open { id }, false),
                ArtifactCommand::Rm { id, json } => (ArtifactVerb::Rm { id }, json),
            };
            nebula_tui::run_artifact(verb, json)
        }
        Some(Command::Decision {
            command: Deferred(command),
        }) => {
            use nebula_tui::decision_cli::DecisionVerb;
            let (verb, json) = match command {
                DecisionCommand::Add {
                    what,
                    why,
                    card,
                    project,
                    home,
                    id,
                    json,
                } => (
                    DecisionVerb::Add {
                        what,
                        why,
                        card,
                        project,
                        home,
                        id,
                    },
                    json,
                ),
                DecisionCommand::List {
                    scope,
                    query,
                    page,
                    json,
                } => (
                    DecisionVerb::List {
                        scope: scope.into(),
                        query,
                        page,
                    },
                    json,
                ),
                DecisionCommand::Show { id, json } => (DecisionVerb::Show { id }, json),
            };
            nebula_tui::run_decision(verb, json)
        }
        Some(Command::Inbox {
            project,
            no_board,
            json,
        }) => nebula_tui::run_inbox(project, !no_board, json),
        Some(Command::Kill) => nebula_tui::run_kill(),
        Some(Command::Refresh { dry_run, no_resume }) => {
            nebula_tui::run_refresh(nebula_tui::refresh::Opts { dry_run, no_resume })
        }
        Some(Command::RefreshHandoff {
            after_turn,
            no_resume,
        }) => nebula_tui::run_refresh_handoff(after_turn, no_resume),
        Some(Command::Rename { title, force }) => nebula_tui::run_rename(title.join(" "), force),
        Some(Command::Remote {
            host,
            command: Deferred(command),
        }) => nebula_tui::run_remote(
            host,
            match command {
                RemoteCommand::Status => nebula_tui::RemoteOp::Status,
                RemoteCommand::Sessions => nebula_tui::RemoteOp::Sessions,
                RemoteCommand::Watch => nebula_tui::RemoteOp::Watch,
                RemoteCommand::Sync { force_env } => nebula_tui::RemoteOp::Sync { force_env },
                RemoteCommand::Upgrade => nebula_tui::RemoteOp::Upgrade,
                RemoteCommand::Refresh { dry_run, no_resume } => {
                    nebula_tui::RemoteOp::Refresh(nebula_tui::refresh::Opts { dry_run, no_resume })
                }
                RemoteCommand::Restart => nebula_tui::RemoteOp::Restart,
            },
        ),
        Some(Command::Events {
            follow,
            project,
            all,
            active,
            json: _,
        }) => nebula_tui::run_events(
            project,
            all,
            active,
            follow,
            <Cli as clap::CommandFactory>::command()
                .render_version()
                .trim_end()
                .to_string(),
        ),
        Some(Command::Rag(Deferred(args))) => nebula_rag::cli::run(args),
        Some(Command::Collect {
            selector,
            branch,
            worktree,
            project,
            host,
            agent,
            dry_run,
            timeout,
        }) => {
            use nebula_tui::collect_cli::{CollectOpts, Mode};
            nebula_tui::run_collect(CollectOpts {
                selector,
                mode: if branch {
                    Some(Mode::Branch)
                } else if worktree {
                    Some(Mode::Worktree)
                } else {
                    None
                },
                project,
                host,
                agent,
                dry_run,
                timeout: std::time::Duration::from_secs(timeout),
            })
        }
        Some(Command::Sync {
            to,
            from,
            status,
            dry_run,
            rebase,
            force_env,
            no_skills,
            project,
            worktree,
        }) => {
            // `--to`/`--from` name the host for the reader; the twin decides
            // which host it is, so a mismatch is an error, not a redirect.
            let direction = match (&to, &from) {
                (Some(_), _) => nebula_tui::SyncDirection::To,
                (_, Some(_)) => nebula_tui::SyncDirection::From,
                _ => nebula_tui::SyncDirection::Both,
            };
            nebula_tui::run_sync(nebula_tui::SyncOpts {
                direction,
                named_host: to.or(from),
                status,
                dry_run,
                rebase,
                force_env,
                skills: !no_skills,
                project,
                worktree,
            })
        }
        Some(Command::Host(Deferred(args))) => host::run(args),
        Some(Command::Ssh { host, path }) => ssh::run_ssh(&host, path.as_deref()),
        Some(Command::Upgrade { force, refresh }) => upgrade::run_upgrade(force, refresh),
        Some(Command::Proxy { connect_only }) => nebula_tui::run_proxy(connect_only),
        Some(Command::StaleDaemonNote) => {
            if nebula_daemon::lifecycle::daemon_is_stale() {
                println!("note: the running daemon was built from older code.");
                println!("{}", upgrade::RESTART_HINT);
            }
            Ok(())
        }
        Some(Command::DaemonBuild) => match nebula_daemon::lifecycle::daemon_build_id() {
            Some(id) => {
                println!("{id}");
                Ok(())
            }
            None => std::process::exit(1),
        },
        Some(Command::RawAttach { name }) => nebula_tui::run_raw_attach(&name),
        None => match cli.dir {
            Some(dir) if dir == "notes" => anyhow::bail!(
                "`nebula notes` was removed: notes are board cards now (`nebula todo`); add a directory named notes as `nebula ./notes`"
            ),
            Some(dir) => nebula_tui::run_add_project(dir),
            None => run_tui_and_handoff(None),
        },
    }
}

/// The session a TUI that re-execs itself was showing, for its next image.
const RELOAD_ONTO: &str = "NEBULA_RELOAD_ONTO";

/// Launch the TUI (optionally landing on `open_at`'s project) and honor a
/// handoff: the TUI quit and restored the terminal so a fresh process can
/// exec over us — `nebula ssh` for the hosts picker, or the binary on
/// disk for `⌘K r` reload (the local daemon and its sessions stay up).
fn run_tui_and_handoff(open_at: Option<nebula_tui::app::OpenAt>) -> Result<()> {
    use nebula_tui::event_loop::Handoff;
    let reloaded_onto = std::env::var(RELOAD_ONTO).ok().filter(|id| !id.is_empty());
    std::env::remove_var(RELOAD_ONTO);
    let open_at = match reloaded_onto {
        Some(id) => Some(nebula_tui::app::OpenAt::Session(nebula_core::AgentId(id))),
        None => open_at,
    };
    init_tui_logging()?;
    let handoff = log_fatal(
        nebula_tui::run_tui(open_at),
        nebula_core::paths::tui_log_path(),
    )?;
    match handoff {
        Handoff::Ssh(entry) => {
            eprintln!("nebula: connecting to {}…", entry.host);
            ssh::run_ssh(&entry.host, entry.path.as_deref())
        }
        Handoff::Reload(reload) => {
            // The launch path: after `make install` it holds the new build
            // (cp + mv replaces the file, so the running image was never
            // touched).
            use anyhow::Context as _;
            use std::os::unix::process::CommandExt;
            let exe = nebula_core::paths::installed_exe().context("resolve current executable")?;
            let mut cmd = reload_command(&exe, std::env::args_os().skip(1), reload);
            eprintln!("nebula: reloading…");
            let err = cmd.exec();
            Err(anyhow::anyhow!(
                "re-exec of {} failed: {err}",
                exe.display()
            ))
        }
        Handoff::None => Ok(()),
    }
}

fn reload_command(
    exe: &std::path::Path,
    args: impl Iterator<Item = std::ffi::OsString>,
    reload: nebula_tui::event_loop::Reload,
) -> std::process::Command {
    use nebula_tui::event_loop::Reload;
    let mut cmd = std::process::Command::new(exe);
    match reload {
        Reload::SameCommand => {
            cmd.args(args);
        }
        Reload::Onto(session) => {
            if let Some(id) = session {
                cmd.env(RELOAD_ONTO, id.as_str());
            }
        }
    }
    cmd
}

/// Record a fatal top-level error in the log file before it goes to stderr —
/// the TUI's stderr disappears with the terminal, the daemon's is /dev/null.
fn log_fatal<T>(result: Result<T>, log_path: std::path::PathBuf) -> Result<T> {
    if let Err(err) = &result {
        nebula_core::crashlog::append(&log_path, &format!("FATAL {err:#}"));
    }
    result
}

fn init_daemon_logging(foreground: bool) -> Result<()> {
    // The daemon runs detached with stderr on /dev/null — without this hook a
    // panic (on any thread, tokio workers included) leaves no trace.
    nebula_core::crashlog::install_panic_hook(nebula_core::paths::daemon_log_path());
    let filter = tracing_subscriber::EnvFilter::try_from_env("NEBULA_LOG")
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    if foreground {
        tracing_subscriber::fmt().with_env_filter(filter).init();
    } else {
        use nebula_core::rotating_log::{RotatingLog, KEPT, MAX_BYTES};
        let log = RotatingLog::open(nebula_core::paths::daemon_log_path(), MAX_BYTES, KEPT)?;
        tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_writer(std::sync::Mutex::new(log))
            .with_ansi(false)
            .init();
    }
    Ok(())
}

fn init_tui_logging() -> Result<()> {
    // Panic output to stderr dies with the alternate screen — capture it to
    // the log file. The TUI later wraps this hook with its terminal-restore,
    // so the chain on panic is: restore terminal → log to file → stderr.
    nebula_core::crashlog::install_panic_hook(nebula_core::paths::tui_log_path());
    // stdout belongs to the UI — log to file only.
    std::fs::create_dir_all(nebula_core::paths::log_dir())?;
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(nebula_core::paths::tui_log_path())?;
    let filter = tracing_subscriber::EnvFilter::try_from_env("NEBULA_LOG")
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(file)
        .with_ansi(false)
        .init();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reload_onto_a_newer_daemon_drops_the_old_command_line() {
        use nebula_tui::event_loop::Reload;
        let exe = std::path::Path::new("/bin/nebula");
        let typed = ["open", "--session", "long-gone"];
        let after = |reload| {
            let cmd = reload_command(exe, typed.iter().map(Into::into), reload);
            let args: Vec<_> = cmd.get_args().map(|a| a.to_owned()).collect();
            let onto = cmd.get_envs().find(|(name, _)| *name == RELOAD_ONTO);
            (args, onto.and_then(|(_, id)| id.map(|id| id.to_owned())))
        };
        assert_eq!(
            after(Reload::SameCommand),
            (typed.map(Into::into).to_vec(), None)
        );
        assert_eq!(
            after(Reload::Onto(Some(nebula_core::AgentId("shown".into())))),
            (vec![], Some("shown".into()))
        );
        assert_eq!(after(Reload::Onto(None)), (vec![], None));
    }

    #[test]
    fn deferred_arguments_keep_each_commands_help_text() {
        use clap::CommandFactory;
        let cmd = Cli::command();
        let mut built = cmd.clone();
        built.build();
        for listed in cmd.get_subcommands() {
            let entered = built.find_subcommand(listed.get_name()).unwrap();
            let text = |c: &clap::Command| {
                [c.get_about(), c.get_long_about()].map(|t| t.map(|t| t.to_string()))
            };
            assert_eq!(text(listed), text(entered), "{}", listed.get_name());
        }
    }

    #[test]
    fn client_request_id_requires_a_value_and_accepts_an_explicit_leading_dash() {
        let missing =
            Cli::try_parse_from(["nebula", "agent", "new", "--client-request-id", "--json"]);
        assert_eq!(missing.err().map(|err| err.exit_code()), Some(2));

        let cli =
            Cli::try_parse_from(["nebula", "agent", "new", "--client-request-id=-x"]).unwrap();
        assert!(matches!(cli.command, Some(Command::Agent {
            command: Deferred(AgentCommand::New { client_request_id: Some(id), .. }),
        }) if id == "-x"));
    }
}
