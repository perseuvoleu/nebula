//! TUI state: the Elm-ish Model.

use crate::git_diff::{CommitEntry, DiffBase, DiffFile};
use crate::pull_request::PullRequest;
use crate::text_input::TextInput;
use nebula_core::{
    Agent, AgentId, AgentKind, AgentStatus, Link, LinkId, Note, NoteId, NoteOwner, Project,
    ProjectId, SessionRef, TerminalId, TerminalTab, Todo, TodoId, TodoOwner, Workspace,
    WorkspaceId, Worktree, WorktreeId,
};
use ratatui::layout::Rect;
use std::collections::{HashMap, HashSet};

#[cfg(test)]
thread_local! {
    // Deterministic complexity regression check; no production instrumentation.
    pub(crate) static PANEL_PROJECTIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Frame duration of the status-sweep text animation: the event loop's
/// repaint cadence while [`App::status_anim_active`] holds, and the step
/// size of [`App::sweep_phase`] (one text cell per frame).
pub const SWEEP_FRAME: std::time::Duration = std::time::Duration::from_millis(100);

/// Wall-clock epoch ms, comparable to the daemon's `status_changed_at`.
pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    Projects,
    Worktrees,
    Sessions,
    Terminal,
}

/// What a screen cell maps to; rebuilt on every draw for hit-testing.
#[derive(Debug, Clone, PartialEq)]
pub enum HitTarget {
    /// Row index into `App::project_rows()` (projects and dividers both).
    Project(usize),
    /// A checkout row — an index into `App::panel_entries()` (the value
    /// `sel_worktree` takes to land on it).
    Worktree(usize),
    /// A compact session row nested under a panel row: the row's index
    /// into `App::panel_entries()`, then the row index into
    /// `App::panel_row_sessions` for it.
    WorktreeSession(usize, usize),
    /// A checkout-less local branch row — an index into
    /// `App::panel_entries()`, same as `Worktree`.
    WorktreeBranch(usize),
    /// Client-side host visibility checkboxes; never change session lifecycle.
    ToggleLocal,
    ToggleRemote,
    /// Toggle rows without open sessions.
    ToggleAll,
    /// Toggle showing only rows with a running, waiting or unseen-finished agent.
    ToggleActive,
    /// The `⎇ branch ▾` control beside them: a click opens the fuzzy
    /// branch picker that checks the pick out on the primary checkout.
    CheckoutBranch,
    Session(usize),
    /// Row in the Projects panel's all-projects SESSIONS section — an
    /// index into `App::global_sessions()`; a click jumps to the session.
    GlobalSession(usize),
    /// The SESSIONS section's background (registered after its rows, so
    /// rows win) — the wheel scrolls the list here.
    GlobalSessionsBg,
    /// The ARCHIVED group header (either form); a click toggles the group
    /// open/closed, same as the A key.
    ArchivedHeader,
    /// The `▾ n` chip at the right of the PROJECTS header; a click opens
    /// the hidden-projects dropdown.
    HiddenProjects,
    /// The local-model switch in the PROJECTS header; a click turns the
    /// model on or off in oMLX.
    LocalModel,
    /// Panel background (registered after rows, so rows win).
    PanelBg(Focus),
    TerminalPane,
    /// The ⌘D split's right-hand pane; a click locks input onto its shell.
    SplitTerminalPane,
    /// Draggable vertical boundary between panels, left to right:
    /// 0 = projects|worktrees, 1 = worktrees|terminal.
    Splitter(usize),
    /// A tab of the top view bar.
    ViewTab(ViewTab),
    /// A row of the RAG view's note list.
    RagNote(usize),
}

/// Top-level views, in tab-bar order. Not persisted: every launch opens on
/// `Code`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ViewTab {
    #[default]
    Code,
    Rag,
    Decisions,
}

impl ViewTab {
    pub const ALL: [ViewTab; 3] = [ViewTab::Code, ViewTab::Rag, ViewTab::Decisions];

    pub fn label(self) -> &'static str {
        match self {
            ViewTab::Code => "CODE",
            ViewTab::Rag => "RAG",
            ViewTab::Decisions => "DECISIONS",
        }
    }
}

/// Default widths of the Projects / Worktrees panels (sessions render as
/// tabs in the terminal header, not as a column).
pub const DEFAULT_PANEL_WIDTHS: [u16; 2] = [20, 22];
/// A panel can't be dragged narrower than this.
pub const MIN_PANEL_W: u16 = 10;
/// The terminal pane always keeps at least this much width.
pub const MIN_TERM_W: u16 = 20;

/// How many parked terminal parsers [`App::term_cache`] keeps. Each holds a
/// vt100 grid plus 10k lines of scrollback, so the cap trades memory for
/// instant re-attach across the handful of sessions one walks between.
pub const TERM_CACHE_CAP: usize = 8;

/// Default outer width of the diff modal's file-list panel.
pub const DEFAULT_DIFF_FILES_W: u16 = 34;
/// The diff modal's file list can't be dragged narrower than this.
pub const MIN_DIFF_FILES_W: u16 = 16;
/// The diff pane always keeps at least this much width.
pub const MIN_DIFF_PANE_W: u16 = 24;

// ---- overlays ----

#[derive(Debug, Clone, PartialEq)]
pub enum MenuAction {
    Attach(SessionRef),
    RestartAgent(AgentId),
    RenameAgent(AgentId),
    /// Opens the destination-worktree picker for this agent.
    MoveAgent(AgentId),
    /// Picker result: re-home the agent under this worktree.
    MoveAgentToWorktree(AgentId, WorktreeId),
    ArchiveAgent(AgentId),
    UnarchiveAgent(AgentId),
    SetAgentPinned(AgentId, bool),
    DeleteAgent(AgentId),
    NewAgent(WorktreeId),
    /// Picker result: create an agent of this kind (chains into the name
    /// prompt). `model`/`effort` are submenu choices: None means the row
    /// hasn't drilled into that submenu (its configured default applies);
    /// "default" is the submenu row that picks the default explicitly.
    NewAgentOfKind {
        worktree: WorktreeId,
        kind: AgentKind,
        model: Option<String>,
        effort: Option<String>,
    },
    /// Shell terminal in the worktree's directory; created immediately with
    /// a default name (no prompt), renameable later.
    NewTerminal(WorktreeId),
    /// ⌘T picker row: create an agent of this kind as a normal tab —
    /// configured default model/effort, generated name, auto-title, no name
    /// prompt. ⌘T's promise is "one keypress lands in a ready session", so
    /// the picker only chooses WHAT runs, never stops to ask for a name.
    QuickAgentOfKind {
        worktree: WorktreeId,
        kind: AgentKind,
    },
    /// ⌘T row for a named model from Pi's registry: the same instant tab as
    /// `QuickAgentOfKind`, spawned with this provider-qualified model.
    QuickAgentWithModel {
        worktree: WorktreeId,
        kind: AgentKind,
        model: String,
    },
    /// Header switch's one-time choice: the Pi model (`provider/id`) it
    /// drives, saved as `local_model`.
    PickLocalModel(String),
    /// ⌘D picker row: create an agent of this kind — configured default
    /// model/effort, generated name, auto-title — and mount it in the
    /// split's right pane. No name prompt: the split is a "work now" pane.
    SplitAgentOfKind {
        worktree: WorktreeId,
        kind: AgentKind,
    },
    /// ⌘D picker row: fresh shell mounted in the split's right pane.
    SplitShell(WorktreeId),
    /// The `a` palette command's branch row: open the normal new-session
    /// picker on this branch's checkout, creating the worktree first when
    /// the branch has none (kind is picked AFTER the branch here).
    AgentOnBranch {
        project: ProjectId,
        branch: String,
    },
    /// Resolve this branch on the selected host before continuing the session action.
    CheckoutThen {
        project: ProjectId,
        branch: String,
        next: AfterCheckout,
    },
    /// Open the name/base picker and create a Git branch without moving a checkout.
    NewBranch(ProjectId),
    /// A base-branch-picker row (new-branch flow): run
    /// `git branch <name> <base>` without moving the primary checkout.
    CreateBranchFrom {
        project: ProjectId,
        name: String,
        base: String,
    },
    /// Deliberately switch primary; the daemon refuses occupied or already hosted branches.
    CheckoutPrimary {
        project: ProjectId,
        branch: String,
    },
    /// Delete a checkout-less local branch (`git branch -d` after a
    /// confirm — git itself refuses an unmerged branch).
    DeleteBranch {
        project: ProjectId,
        branch: String,
    },
    /// A base-branch-picker row (manual worktree flow): create the named
    /// worktree branching from this base. `None` = the daemon's default
    /// base (the repo root's HEAD).
    CreateWorktreeFrom {
        project: ProjectId,
        branch: String,
        base: Option<String>,
    },
    RenameTerminal(TerminalId),
    CloseTerminal(TerminalId),
    NewWorktree(ProjectId),
    /// Open the note modal for this owner (project or worktree).
    OpenNotes(NoteOwner),
    /// Open the todo modal for this owner (project or worktree).
    OpenTodos(TodoOwner),
    /// Attach a URL to this worktree (prompts for it).
    NewLink(WorktreeId),
    /// Hand a link row's URL to the browser.
    OpenLink(String),
    EditLink(LinkId),
    DeleteLink(LinkId),
    SetWorktreePinned(WorktreeId, bool),
    DeleteWorktree(WorktreeId),
    AddProject,
    RemoveProject(ProjectId),
    /// Take this project off the Projects panel (client-side, persisted
    /// in the UI state). Its worktrees and sessions stay put on the daemon;
    /// the header's `▾ n` chip lists hidden projects to bring back.
    HideProject(ProjectId),
    /// Hidden-projects dropdown row: list the project again.
    UnhideProject(ProjectId),
    /// Workspace-switcher row: open this workspace. The switcher's other
    /// verbs are keys, not rows — n: new, r: rename, d: delete (footer
    /// hints, the notes-modal pattern).
    OpenWorkspace(WorkspaceId),
    SetProjectDivider {
        id: ProjectId,
        before: bool,
        present: bool,
    },
    LabelDivider(ProjectId, bool),
    ToggleArchived,
    /// A command-palette row (the ⇧P launcher): a global command that
    /// either runs directly or chains into an existing picker/prompt.
    Command(PaletteCommand),
}

/// Everything the command palette can launch. Creation commands carry the
/// project they act on; the rest reuse the same code their hotkey runs.
#[derive(Debug, Clone, PartialEq)]
pub enum PaletteCommand {
    /// Filterable picker over the project's LOCAL BRANCHES, then the
    /// normal new-session picker on the picked branch's checkout (created
    /// first when the branch has none).
    NewAgentOnBranch(ProjectId),
    /// Filterable picker over the project's worktrees, then the normal
    /// new-session picker (kind → model/effort → name) on the pick.
    NewAgentInWorktree(ProjectId),
    /// Filterable picker over the project's LOCAL BRANCHES; the pick is
    /// checked out on the primary checkout (the panel's `⎇` control).
    CheckoutBranch(ProjectId),
    /// Shell terminal TAB in the current context's checkout (the `t`
    /// hotkey's rule).
    NewTerminal,
    /// The ⌘T floating quick terminal, opened from the palette (`t`).
    QuickTerminal,
    /// The kind-fixed aliases (acc/ac/acu/ap): create the agent RIGHT NOW
    /// on this worktree — configured default model/effort, generated name,
    /// auto-title on (the agent renames itself from its first prompt). No
    /// prompt, no picker.
    NewAgentNow {
        worktree: WorktreeId,
        kind: AgentKind,
    },
    /// Quit and re-exec the binary on disk in the same window — picks up
    /// a freshly `make install`ed build without closing anything.
    ReloadUi,
    /// Select the project and focus its worktrees, as `/` does on a project.
    GoToProject(ProjectId),
    SearchSessions,
    SearchEverything,
    GitDiff,
    Notes,
    Todos,
    Settings,
    Workspaces,
}

/// Which submenu → (right arrow) opens from a menu row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubmenuKind {
    /// Model list for a Claude/Codex session (new-session picker rows).
    Models,
    /// Effort list, offered once a model row is highlighted.
    Efforts,
}

impl MenuAction {
    /// The submenu this action's row expands into, if any. Drives both the
    /// `▸` indicator and the → key. New-session rows drill kind → model →
    /// effort; a row that already carries an effort is a leaf.
    pub fn submenu(&self) -> Option<SubmenuKind> {
        match self {
            MenuAction::NewAgentOfKind {
                kind,
                model,
                effort,
                ..
            } => {
                if crate::config::model_choices(*kind).is_empty() {
                    return None;
                }
                match (model, effort) {
                    (None, None) => Some(SubmenuKind::Models),
                    (Some(_), None) => Some(SubmenuKind::Efforts),
                    _ => None,
                }
            }
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct MenuItem {
    pub label: String,
    pub action: MenuAction,
    pub destructive: bool,
}

/// Type-to-filter state for a picker-style menu (the branch pickers).
/// `Some` on `ContextMenu.filter` opts the menu in: typed chars build the
/// query and `items` is rebuilt from `all` via `crate::fuzzy::rank`, best
/// match first. Plain context menus leave it `None`, so their single-letter
/// keys (j/k, the workspace switcher's n/r/d) keep working.
#[derive(Debug, Clone, Default)]
pub struct MenuFilter {
    pub query: String,
    /// The full unfiltered item list `items` is rebuilt from.
    pub all: Vec<MenuItem>,
}

#[derive(Debug, Clone)]
pub struct ContextMenu {
    /// Optional title rendered in the border (used by picker-style menus).
    pub title: Option<String>,
    pub items: Vec<MenuItem>,
    /// Anchor position for context menus; `None` centers the menu in the
    /// frame (used by picker-style menus opened from the keyboard).
    pub at: Option<(u16, u16)>,
    pub hover: usize,
    /// Set during draw for click hit-testing.
    pub area: Rect,
    /// The menu ← returns to when this one is a submenu.
    pub parent: Option<Box<ContextMenu>>,
    /// `Some` = typing fuzzy-filters the rows (see `MenuFilter`).
    pub filter: Option<MenuFilter>,
}

impl ContextMenu {
    /// Is this the `w` workspace switcher? Its rows are all OpenWorkspace,
    /// which gates the switcher-only keys (n/r/d) and its footer hint.
    pub fn is_workspace_picker(&self) -> bool {
        self.items
            .iter()
            .any(|i| matches!(i.action, MenuAction::OpenWorkspace(_)))
    }

    /// The workspace under the switcher's cursor, if this is the switcher.
    pub fn hovered_workspace(&self) -> Option<WorkspaceId> {
        match &self.items.get(self.hover)?.action {
            MenuAction::OpenWorkspace(id) => Some(id.clone()),
            _ => None,
        }
    }

    /// First item drawn when only `visible` rows fit: the window slides
    /// just enough to keep the hovered row on screen. Derived from `hover`
    /// alone (no stored scroll state), so the draw and the click hit-test
    /// always agree.
    pub fn scroll_offset(&self, visible: usize) -> usize {
        if visible == 0 {
            return self.hover;
        }
        (self.hover + 1).saturating_sub(visible)
    }

    /// Opt this picker into type-to-filter: typed chars fuzzy-filter the
    /// rows (best match hovered), Backspace edits the query, Esc clears
    /// it before it closes.
    pub fn filterable(mut self) -> Self {
        self.filter = Some(MenuFilter {
            query: String::new(),
            all: self.items.clone(),
        });
        self
    }

    pub fn filter_push(&mut self, c: char) {
        if let Some(f) = &mut self.filter {
            f.query.push(c);
            self.apply_filter();
        }
    }

    pub fn filter_pop(&mut self) {
        if let Some(f) = &mut self.filter {
            f.query.pop();
            self.apply_filter();
        }
    }

    pub fn filter_clear(&mut self) {
        if let Some(f) = &mut self.filter {
            f.query.clear();
            self.apply_filter();
        }
    }

    /// Rebuild `items` from the full list against the query: matching rows
    /// best-first, so the hovered row (0) is always the best match. An
    /// empty query restores every row in its original order.
    ///
    /// Vim-style aliases: a row labeled `"<alias> · <name>"` (the command
    /// palette's convention) is pinned to the top when the query IS its
    /// alias, so `⌘K a Enter` runs one deterministic command regardless of
    /// how the fuzzy scores land. The alias always fuzzy-matches its own
    /// row (it's the label's prefix), so pinning only reorders.
    fn apply_filter(&mut self) {
        let Some(f) = &self.filter else { return };
        let mut items: Vec<MenuItem> =
            crate::fuzzy::rank(&f.query, f.all.iter().map(|i| i.label.as_str()))
                .into_iter()
                .map(|(i, _)| f.all[i].clone())
                .collect();
        let q = f.query.trim();
        if !q.is_empty() {
            if let Some(pos) = items.iter().position(|i| {
                i.label
                    .split_once(" · ")
                    .is_some_and(|(alias, _)| alias.eq_ignore_ascii_case(q))
            }) {
                let pinned = items.remove(pos);
                items.insert(0, pinned);
            }
        }
        self.items = items;
        self.hover = 0;
    }
}

/// Destructive action waiting behind a confirmation.
#[derive(Debug, Clone, PartialEq)]
pub enum PendingAction {
    /// AddProject aimed at a path that doesn't exist yet: create the
    /// directory (daemon-side, `git init` per its config) and add it.
    CreateProjectDir(std::path::PathBuf),
    DeleteAgent(AgentId),
    CloseTerminal(TerminalId),
    DeleteWorktree(WorktreeId),
    /// Shift+D: every deletable worktree of the selected project.
    DeleteAllWorktrees(Vec<WorktreeId>),
    /// Shift+D: every session row the panel currently shows — agents and
    /// terminals both.
    DeleteAllSessions {
        agents: Vec<AgentId>,
        terminals: Vec<TerminalId>,
    },
    RemoveProject(ProjectId),
    DeleteLink(LinkId),
    /// Confirmed branch-row delete: `git branch -d <branch>` in the
    /// project's primary checkout (git refuses unmerged branches; the
    /// error lands as a flash).
    DeleteBranch {
        project: ProjectId,
        branch: String,
    },
    StopBusyAndCheckout {
        project: ProjectId,
        branch: String,
        next: AfterCheckout,
        sessions: Vec<String>,
    },
    Quit,
}

#[derive(Debug, Clone)]
pub struct ConfirmDialog {
    pub title: String,
    pub message: String,
    pub action: PendingAction,
}

/// Where a new agent session will run: an existing checkout.
#[derive(Debug, Clone, PartialEq)]
pub enum SpawnTarget {
    Worktree(WorktreeId),
}

#[derive(Debug, Clone, PartialEq)]
pub enum PromptKind {
    AddProject,
    /// Label for one of this project's dividers (`before` = the leading
    /// divider above the list).
    DividerLabel {
        id: ProjectId,
        before: bool,
    },
    /// Name for a new local branch; submit opens the base picker.
    /// Creating the branch leaves every checkout on its current branch.
    NewBranch {
        project: ProjectId,
    },
    NewWorktree {
        project: ProjectId,
        /// Random `<adj>-<noun>-<verb>` name minted when the prompt
        /// opened; shown in the label and used when Enter arrives on an
        /// empty input, so the name offered is the name created.
        suggestion: String,
    },
    NewAgent {
        /// Where the session will run — an existing checkout, or a picked
        /// branch whose checkout submit creates first.
        target: SpawnTarget,
        kind: AgentKind,
        /// Resolved launch options (picker choice or configured default);
        /// None = the CLI's own default.
        model: Option<String>,
        effort: Option<String>,
    },
    RenameAgent {
        id: AgentId,
    },
    RenameTerminal {
        id: TerminalId,
    },
    /// Name for a workspace created from the switcher; opened on Ack.
    NewWorkspace,
    RenameWorkspace {
        id: WorkspaceId,
    },
    /// Pin a URL to this worktree.
    NewLink {
        worktree: WorktreeId,
    },
    /// Rewrite a pinned link's URL.
    EditLink {
        id: LinkId,
    },
}

#[derive(Debug, Clone)]
pub struct PromptDialog {
    pub title: String,
    pub label: String,
    pub input: TextInput,
    pub kind: PromptKind,
    /// Live directory listing under the input (path prompts only): the
    /// typed parent's subdirectories narrowed by the partial segment.
    pub dirs: Vec<crate::completion::DirEntry>,
    /// Listing row highlighted by ↓↑; None = the typed path itself.
    pub hover: Option<usize>,
    /// Recursive scan below the typed parent, backing the fuzzy finder —
    /// computed once per parent (the key is `deep_parent`) and narrowed
    /// per keystroke, so typing stays cheap.
    pub deep: Vec<crate::completion::DirEntry>,
    /// Typed parent `deep` was scanned under; a different parent rescans.
    pub deep_parent: Option<String>,
    /// Screen rect of the listing rows, written during draw for click
    /// hit-testing.
    pub list_area: Rect,
}

impl PromptDialog {
    pub fn new(
        title: impl Into<String>,
        label: impl Into<String>,
        input: impl Into<String>,
        kind: PromptKind,
    ) -> Self {
        let mut prompt = Self {
            title: title.into(),
            label: label.into(),
            input: TextInput::with_text(input),
            kind,
            dirs: Vec::new(),
            hover: None,
            deep: Vec::new(),
            deep_parent: None,
            list_area: Rect::default(),
        };
        prompt.refresh_dirs();
        prompt
    }

    /// Does Tab complete filesystem paths in this prompt?
    pub fn completes_paths(&self) -> bool {
        matches!(self.kind, PromptKind::AddProject)
    }

    fn home() -> Option<std::path::PathBuf> {
        std::env::var_os("HOME").map(std::path::PathBuf::from)
    }

    /// Recompute `dirs` from `input` after any edit; the hover returns to
    /// the input row. Non-path prompts keep an empty listing. An empty (or
    /// dotted — the hidden-dirs opt-in) partial browses the parent level;
    /// anything else fuzzy-searches the whole scanned tree below it, so
    /// "neb" finds Desktop/nebula without walking folders.
    pub fn refresh_dirs(&mut self) {
        self.hover = None;
        if !self.completes_paths() {
            self.dirs = Vec::new();
            return;
        }
        let home = Self::home();
        let (typed_parent, partial) = crate::completion::split_input(&self.input);
        if partial.is_empty() || partial.starts_with('.') {
            self.dirs = crate::completion::list_dirs(&self.input, home.as_deref());
            return;
        }
        if self.deep_parent.as_deref() != Some(typed_parent) {
            self.deep_parent = Some(typed_parent.to_string());
            self.deep = crate::completion::scan_parent(&self.input, home.as_deref());
        }
        self.dirs = crate::completion::filter_deep(&self.deep, partial);
    }

    /// Full path of the hovered listing row (typed parent + entry name).
    pub fn hovered_path(&self) -> Option<String> {
        let entry = self.dirs.get(self.hover?)?;
        let (parent, _) = crate::completion::split_input(&self.input);
        Some(format!("{parent}{}", entry.name))
    }

    /// ↓↑ over the listing; Up from the first row returns to the input.
    pub fn move_hover(&mut self, delta: i32) {
        if self.dirs.is_empty() {
            return;
        }
        let next = self.hover.map_or(-1, |h| h as i32) + delta;
        self.hover = (next >= 0).then(|| (next as usize).min(self.dirs.len() - 1));
    }

    /// → (or a click) on listing row `i`: step into that directory.
    pub fn dive(&mut self, i: usize) {
        let Some(entry) = self.dirs.get(i) else {
            return;
        };
        let (parent, _) = crate::completion::split_input(&self.input);
        self.input.set_text(format!("{parent}{}/", entry.name));
        self.refresh_dirs();
    }

    /// ← steps up: a typed partial segment is cleared first; from a bare
    /// "dir/" the last segment is dropped. "~/" expands so browsing keeps
    /// working above the home directory.
    pub fn ascend(&mut self) {
        let (parent, partial) = crate::completion::split_input(&self.input);
        if !partial.is_empty() {
            let parent = parent.to_string();
            self.input.set_text(parent);
            self.refresh_dirs();
            return;
        }
        let mut path = self.input.to_string();
        if path == "~/" {
            match Self::home() {
                Some(home) => path = format!("{}/", home.display()),
                None => return,
            }
        }
        if path.len() <= 1 {
            return; // "" or "/" — nowhere further up
        }
        path.pop(); // the trailing '/'
        let cut = path.rfind('/').map(|i| i + 1).unwrap_or(0);
        path.truncate(cut);
        self.input.set_text(path);
        self.refresh_dirs();
    }

    /// First visible listing row of the stateless follow-window for a list
    /// `height` rows tall.
    pub fn window_start(&self, height: usize) -> usize {
        self.hover.map_or(0, |h| h + 1).saturating_sub(height)
    }
}

/// One visible row of the diff-view file list: an index into `files` plus
/// the char positions of `path` the filter matched, for highlighting.
#[derive(Debug, Clone)]
pub struct DiffMatch {
    pub file: usize,
    pub positions: Vec<usize>,
}

/// Full-screen git-diff viewer: file list left, scrollable diff right.
#[derive(Debug, Clone)]
pub struct DiffView {
    /// What the diffs are read from.
    pub source: crate::git_diff::Source,
    /// Branch name for the pane title.
    pub branch: String,
    pub files: Vec<DiffFile>,
    /// Type-to-filter query over `files` paths; always live.
    pub filter: TextInput,
    /// Visible rows: `files` narrowed by `filter`, best matches first
    /// (git order when the filter is empty); reviewed ✓ files always sink
    /// to the bottom.
    pub matches: Vec<DiffMatch>,
    /// Index into `matches` (not `files`).
    pub selected: usize,
    /// Diff text of the selected file (reloaded on selection change).
    pub diff: String,
    /// Cached line count of `diff`, for scroll clamping.
    pub diff_line_count: usize,
    /// Top visible diff line.
    pub scroll: u16,
    /// Inner height of the diff pane, written back during draw (the
    /// `ContextMenu::area` pattern) so paging and clamping track resizes.
    pub view_height: u16,
    /// Screen rect of the file-list rows (filter row excluded), written back
    /// during draw so clicks can hit-test rows.
    pub list_area: Rect,
    /// Full modal rect, written back during draw; bounds the file-panel
    /// splitter drag and hit-tests its border.
    pub area: Rect,
    /// Outer width of the file-list panel; drag the panel border to resize.
    pub files_width: u16,
    /// In-progress drag of the files/diff border: `boundary_x - grab column`
    /// at mouse-down (the `SplitterDrag::grab_offset` pattern).
    pub files_drag: Option<i32>,
    /// Whether the repo has a commit; picks the diff command.
    pub head_ok: bool,
    /// Reviewed ✓ marks: file path → fingerprint of the approved diff text.
    /// Nebula-side bookkeeping only (persisted via `review::store_marks`);
    /// never stages or otherwise touches git state.
    pub reviewed: HashMap<String, u64>,
    /// HEAD OID the working-tree marks are scoped to (empty on an unborn
    /// HEAD). A moved HEAD — commit, checkout — resets them on next open.
    pub head_key: String,
    /// What `files` and `diff` compare (see `DiffBase`); the ^g picker
    /// switches it. Default: the working tree against HEAD.
    pub base: DiffBase,
    /// The branch's tracking ref, if any — the picker's "vs upstream" row.
    pub upstream: Option<crate::git_diff::GitRef>,
    /// Picker rows below the working-tree ones; loaded on the first ^g.
    pub commits: Vec<CommitEntry>,
    /// The picker's branch-mode rows (every other branch); loaded on the
    /// first ^g.
    pub branches: Vec<crate::git_diff::GitRef>,
    /// The ^g base picker while it is open.
    pub picker: Option<BasePicker>,
    /// Screen rect of the "compare with" row under the filter (the ▾ base
    /// line), written back during draw so a click can open the picker.
    pub base_area: Rect,
    /// First visible file-list row. The wheel moves it freely; a selection
    /// change pulls it back so the selected row stays on screen
    /// (`follow_selection`).
    pub list_scroll: usize,
    /// First visible row of the commit strip under the ▾ base row. The
    /// wheel moves it freely; a base change pulls it back to the picked
    /// commit (`follow_commit`).
    pub commit_scroll: usize,
    /// Screen rect of the commit strip, written back during draw so
    /// clicks and the wheel can hit-test it.
    pub commits_area: Rect,
    /// Screen rect of the pinned "Current" row above the strip (the way
    /// back to the uncommitted changes), written back during draw.
    pub current_area: Rect,
    /// The checkout on show; `None` for a view not opened from the panel.
    pub worktree: Option<WorktreeId>,
    /// The project's review queue as last built: when the viewer opened,
    /// a ^n/^p step landed, or the ^l list opened.
    pub queue_snapshot: crate::review_queue::ReviewQueue,
    /// The ^l review list while it is open.
    pub queue_picker: Option<QueuePicker>,
}

/// The ^l popup over the diff viewer: one row per review queue entry.
#[derive(Debug, Clone, Default)]
pub struct QueuePicker {
    /// Index of the hovered entry.
    pub hover: usize,
    /// Screen rect of the rows (border excluded), written back during
    /// draw for click hit-testing.
    pub list_area: Rect,
    /// Full popup rect, written back during draw; a click outside closes.
    pub area: Rect,
}

impl QueuePicker {
    /// First visible row for a window `visible` rows tall.
    pub fn scroll_offset(&self, visible: usize) -> usize {
        (self.hover + 1).saturating_sub(visible.max(1))
    }
}

/// Rows of the commit strip under the diff viewer's ▾ base row.
pub const DIFF_COMMIT_ROWS: usize = 5;

/// The ^g popup over the diff viewer: pick what the diff compares. Two
/// modes, flipped with Tab. Commits: row 0 is the working tree vs HEAD,
/// row 1 the upstream (when there is one), then the commits newest first.
/// Branches: every other branch, to see all the work since the merge base.
#[derive(Debug, Clone, Default)]
pub struct BasePicker {
    pub hover: usize,
    /// Branch mode (the rows are `DiffView::branches`) instead of commits.
    pub branches: bool,
    /// Screen rect of the rows (border excluded), written back during
    /// draw for click hit-testing.
    pub list_area: Rect,
    /// Full popup rect, written back during draw; a click outside closes.
    pub area: Rect,
}

impl BasePicker {
    /// First visible row for a window `visible` rows tall (the
    /// `ContextMenu::scroll_offset` pattern).
    pub fn scroll_offset(&self, visible: usize) -> usize {
        if visible == 0 {
            return self.hover;
        }
        (self.hover + 1).saturating_sub(visible)
    }
}

impl DiffView {
    /// Whether the ^g picker is showing branches rather than commits.
    fn picker_branch_mode(&self) -> bool {
        self.picker.as_ref().is_some_and(|p| p.branches)
    }

    /// Number of ^g picker rows: working tree, optional upstream, commits
    /// — or the branches in branch mode.
    pub fn picker_rows(&self) -> usize {
        if self.picker_branch_mode() {
            return self.branches.len();
        }
        usize::from(self.source.has_working_tree())
            + usize::from(self.upstream.is_some())
            + self.commits.len()
    }

    /// The base a picker row stands for.
    pub fn picker_base(&self, row: usize) -> Option<DiffBase> {
        if self.picker_branch_mode() {
            return self.branches.get(row).cloned().map(DiffBase::Branch);
        }
        let mut row = row;
        if self.source.has_working_tree() {
            if row == 0 {
                return Some(DiffBase::WorkingTree);
            }
            row -= 1;
        }
        if let Some(up) = &self.upstream {
            if row == 0 {
                return Some(DiffBase::Upstream(up.clone()));
            }
            row -= 1;
        }
        self.commits.get(row).cloned().map(DiffBase::Commit)
    }

    /// The picker row for the current base (its initial hover).
    pub fn picker_row_of_base(&self) -> usize {
        (0..self.picker_rows())
            .find(|&r| self.picker_base(r).as_ref() == Some(&self.base))
            .unwrap_or(0)
    }

    /// Open the ^g picker hovering the current base, in the mode that
    /// base belongs to.
    pub fn open_picker(&mut self) {
        self.picker = Some(BasePicker {
            branches: matches!(self.base, DiffBase::Branch(_)),
            ..BasePicker::default()
        });
        self.picker_hover(self.picker_row_of_base() as i64);
    }

    /// Flip the ^g picker between commits and branches.
    pub fn toggle_picker_mode(&mut self) {
        if let Some(p) = &mut self.picker {
            p.branches = !p.branches;
        }
        self.picker_hover(self.picker_row_of_base() as i64);
    }

    /// Clamped move of the picker hover.
    pub fn picker_hover(&mut self, row: i64) {
        let max = self.picker_rows().saturating_sub(1) as i64;
        if let Some(p) = &mut self.picker {
            p.hover = row.clamp(0, max) as usize;
        }
    }

    /// The base `delta` steps along the strip's order — the working tree,
    /// then the commits newest first — or `None` at either end. An
    /// upstream or branch base counts as the working tree's position.
    pub fn step_base(&self, delta: i64) -> Option<DiffBase> {
        let pos = match &self.base {
            DiffBase::Commit(c) => self
                .commits
                .iter()
                .position(|e| e == c)
                .map_or(0, |i| i + 1),
            _ => 0,
        };
        let next = (pos as i64 + delta).clamp(0, self.commits.len() as i64) as usize;
        let base = match next.checked_sub(1) {
            Some(i) => DiffBase::Commit(self.commits[i].clone()),
            None if self.source.has_working_tree() => DiffBase::WorkingTree,
            None => return None,
        };
        (base != self.base).then_some(base)
    }

    /// First visible strip row for a strip `height` rows tall:
    /// `commit_scroll`, re-clamped so the last page stays full.
    pub fn commit_window_start(&self, height: usize) -> usize {
        self.commit_scroll
            .min(self.commits.len().saturating_sub(height.max(1)))
    }

    /// Pull `commit_scroll` so the base's commit is inside the strip.
    pub fn follow_commit(&mut self) {
        let DiffBase::Commit(c) = &self.base else {
            return;
        };
        let Some(i) = self.commits.iter().position(|e| e == c) else {
            return;
        };
        let height = match self.commits_area.height as usize {
            0 => DIFF_COMMIT_ROWS,
            h => h,
        };
        if i < self.commit_scroll {
            self.commit_scroll = i;
        } else if i >= self.commit_scroll + height {
            self.commit_scroll = i + 1 - height;
        }
    }

    /// Wheel over the commit strip: move its window, leave the base alone.
    pub fn scroll_commits_by(&mut self, delta: i32) {
        let height = (self.commits_area.height as usize).max(1);
        let max = self.commits.len().saturating_sub(height) as i32;
        self.commit_scroll = (self.commit_scroll as i32 + delta).clamp(0, max) as usize;
    }

    /// Where the current base's ✓ marks are stored; `None` for the bases
    /// that have none (the upstream, a commit).
    pub fn mark_scope(&self) -> Option<crate::review::MarkScope<'_>> {
        let crate::git_diff::Source::Checkout(_) = &self.source else {
            return None;
        };
        self.base.mark_scope(&self.head_key)
    }

    pub fn new(
        source: crate::git_diff::Source,
        branch: String,
        files: Vec<DiffFile>,
        head_ok: bool,
    ) -> Self {
        let mut view = Self {
            source,
            branch,
            files,
            filter: TextInput::new(),
            matches: Vec::new(),
            selected: 0,
            diff: String::new(),
            diff_line_count: 0,
            scroll: 0,
            view_height: 0,
            list_area: Rect::default(),
            area: Rect::default(),
            files_width: DEFAULT_DIFF_FILES_W,
            files_drag: None,
            head_ok,
            reviewed: HashMap::new(),
            head_key: String::new(),
            base: DiffBase::WorkingTree,
            upstream: None,
            commits: Vec::new(),
            branches: Vec::new(),
            picker: None,
            base_area: Rect::default(),
            list_scroll: 0,
            commit_scroll: 0,
            commits_area: Rect::default(),
            current_area: Rect::default(),
            worktree: None,
            queue_snapshot: Default::default(),
            queue_picker: None,
        };
        view.apply_filter();
        view
    }

    pub fn max_scroll(&self) -> u16 {
        (self.diff_line_count as u16).saturating_sub(self.view_height.max(1))
    }

    /// Screen x of the files/diff boundary — the column where the diff panel
    /// starts.
    pub fn splitter_x(&self) -> u16 {
        self.area.x + self.files_width
    }

    /// Move the files/diff boundary to `boundary_x`, clamped so the file list
    /// keeps `MIN_DIFF_FILES_W` and the diff pane keeps `MIN_DIFF_PANE_W`.
    pub fn set_files_width(&mut self, boundary_x: i32) {
        let max = self.area.width.saturating_sub(MIN_DIFF_PANE_W);
        if max < MIN_DIFF_FILES_W {
            return; // modal too small to honor the minimums
        }
        let want = (boundary_x - self.area.x as i32).max(0) as u16;
        self.files_width = want.clamp(MIN_DIFF_FILES_W, max);
    }

    /// Clamped relative scroll.
    pub fn scroll_by(&mut self, delta: i32) {
        self.scroll = (self.scroll as i32 + delta).clamp(0, self.max_scroll() as i32) as u16;
    }

    /// Clamped absolute selection in the filtered list; true when it changed
    /// (the caller reloads the diff).
    pub fn select(&mut self, index: i64) -> bool {
        let max = self.matches.len().saturating_sub(1) as i64;
        let clamped = index.clamp(0, max) as usize;
        let changed = clamped != self.selected;
        self.selected = clamped;
        self.follow_selection();
        changed
    }

    /// Pull `list_scroll` so the selected row is inside the list window
    /// (`list_area` tall; a no-op before the first draw).
    pub fn follow_selection(&mut self) {
        let height = self.list_area.height as usize;
        if height == 0 {
            return;
        }
        if self.selected < self.list_scroll {
            self.list_scroll = self.selected;
        } else if self.selected >= self.list_scroll + height {
            self.list_scroll = self.selected + 1 - height;
        }
    }

    /// Wheel over the file list: move the window without touching the
    /// selection, clamped so the last page stays full.
    pub fn scroll_list_by(&mut self, delta: i32) {
        let height = (self.list_area.height as usize).max(1);
        let max = self.matches.len().saturating_sub(height) as i32;
        self.list_scroll = (self.list_scroll as i32 + delta).clamp(0, max) as usize;
    }

    /// The file behind the current selection, if any row is visible.
    pub fn selected_file(&self) -> Option<&DiffFile> {
        self.files.get(self.matches.get(self.selected)?.file)
    }

    /// First visible row of the file list for a list `height` rows tall:
    /// `list_scroll`, re-clamped so a resize never strands the window past
    /// the end.
    pub fn window_start(&self, height: usize) -> usize {
        let max = self.matches.len().saturating_sub(height.max(1));
        self.list_scroll.min(max)
    }

    /// Recompute `matches` from `filter` and reset the selection to the top
    /// row; true when the selected file changed (the caller reloads the
    /// diff).
    pub fn apply_filter(&mut self) -> bool {
        let before = self.matches.get(self.selected).map(|m| m.file);
        self.recompute_matches();
        self.selected = 0;
        self.list_scroll = 0;
        before != self.matches.first().map(|m| m.file)
    }

    /// Rebuild the visible rows from `filter` and the reviewed marks: best
    /// matches first (git order when the filter is empty), reviewed ✓ files
    /// stably sunk to the bottom. The selection index is left alone —
    /// callers reset or fix it up.
    pub fn recompute_matches(&mut self) {
        self.matches = crate::fuzzy::rank(&self.filter, self.files.iter().map(|f| f.path.as_str()))
            .into_iter()
            .map(|(file, positions)| DiffMatch { file, positions })
            .collect();
        let files = &self.files;
        let reviewed = &self.reviewed;
        self.matches
            .sort_by_key(|m| reviewed.contains_key(&files[m.file].path));
    }

    /// Toggle the reviewed ✓ on the selected file and re-sink reviewed
    /// files. Marking keeps the selection row — with the marked file sunk,
    /// that lands on the next file in the list; unmarking advances to the
    /// next still-reviewed file so repeated presses clear a batch of marks.
    /// Only when the last visible mark is cleared does the selection follow
    /// the file back to its natural spot. `None` when no row is selected,
    /// otherwise whether the selected file changed (the caller reloads the
    /// diff; it persists `reviewed` either way).
    pub fn toggle_reviewed(&mut self) -> Option<bool> {
        let path = self.selected_file()?.path.clone();
        let before = self.matches.get(self.selected).map(|m| m.file);
        let unmarked = self.reviewed.remove(&path).is_some();
        if !unmarked {
            let mark = crate::review::fingerprint(&self.diff);
            self.reviewed.insert(path.clone(), mark);
        }
        self.recompute_matches();
        let marks_visible = self
            .matches
            .iter()
            .any(|m| self.reviewed.contains_key(&self.files[m.file].path));
        if unmarked && marks_visible {
            // The reviewed zone is contiguous at the bottom and the selection
            // sat inside it, so one row down is the next still-marked file.
            self.selected = (self.selected + 1).min(self.matches.len().saturating_sub(1));
        } else if unmarked {
            if let Some(pos) = self
                .matches
                .iter()
                .position(|m| self.files[m.file].path == path)
            {
                self.selected = pos;
            }
        } else {
            self.selected = self.selected.min(self.matches.len().saturating_sub(1));
        }
        self.follow_selection();
        Some(before != self.matches.get(self.selected).map(|m| m.file))
    }
}

/// Where `nebula open` lands the TUI.
#[derive(Debug, Clone)]
pub enum OpenAt {
    /// `nebula open <dir>`: whichever project/worktree owns the directory
    /// (adding the repo as a project when nebula doesn't know it yet).
    Dir(std::path::PathBuf),
    /// `nebula open --session`: that session, attached.
    Session(AgentId),
}

/// A `nebula open --session` landing: the session's project is revealed,
/// the session shown, then attached; it ends once the daemon sends the
/// session's screen, or with an error by `deadline`.
pub struct OpenSession {
    pub agent: AgentId,
    /// The running-TUI request to answer; None when the command started
    /// this TUI (an error is then only flashed).
    pub request: Option<crate::session_open::Request>,
    pub stage: OpenStage,
    pub deadline: std::time::Instant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenStage {
    /// Revealing and showing the session; no reply awaited yet.
    Showing,
    /// The session's workspace was asked open; ActiveWorkspaceChanged
    /// resumes the landing.
    AwaitingWorkspace,
    /// The Attach is on its way; the session's Scrollback ends the landing.
    Attaching,
}

/// What a `/` palette row jumps to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaletteTarget {
    Project(ProjectId),
    Worktree(WorktreeId),
    Session(AgentId),
}

/// One searchable row of the `/` palette. `text` is both the string the
/// fuzzy filter runs over and the string rendered after the kind badge, so
/// match highlighting always lines up: `name` for projects,
/// `project/branch` for worktrees, `project/branch/name` for sessions —
/// letting a query narrow by parent context.
#[derive(Debug, Clone)]
pub struct PaletteItem {
    pub target: PaletteTarget,
    pub text: String,
    pub archived: bool,
    /// The status this row's panel row would show: a rollup for projects
    /// and worktrees, its own status for a session. Drives the glyph color
    /// and the text sweep, so a running session reads as running in the
    /// palette too. Refreshed by [`Palette::rebuild`] as upserts land.
    pub status: Option<AgentStatus>,
}

/// One visible palette row: an index into `items` plus the char positions of
/// `text` the query matched, for highlighting.
#[derive(Debug, Clone)]
pub struct PaletteMatch {
    pub item: usize,
    pub positions: Vec<usize>,
}

/// Fuzzy-search palette over every project, worktree, and session (`/`).
#[derive(Debug, Clone)]
pub struct Palette {
    pub items: Vec<PaletteItem>,
    /// Type-to-filter query over `items` texts; always live.
    pub query: TextInput,
    /// Visible rows: `items` narrowed by `query`, best matches first (build
    /// order when the query is empty).
    pub matches: Vec<PaletteMatch>,
    /// Index into `matches` (not `items`).
    pub selected: usize,
    /// Whether Enter (and a click) on a session row attaches to it, or only
    /// lands on its Sessions-panel row. Snapshot of the config setting at
    /// open time; Ctrl+O / Ctrl+F pick explicitly either way.
    pub enter_attaches: bool,
    /// The Cmd+K flavor: list only agent sessions (no project/worktree
    /// rows), for jumping straight into one.
    pub sessions_only: bool,
    /// Whole modal rect, written back during draw so clicks outside close.
    pub area: Rect,
    /// Screen rect of the result rows (query row excluded), written back
    /// during draw so clicks can hit-test rows.
    pub list_area: Rect,
}

impl Palette {
    pub fn new(tree: &Tree, show_archived: bool, enter_attaches: bool) -> Self {
        Self::build(tree, show_archived, enter_attaches, false)
    }

    /// The Cmd+K flavor: only agent sessions, and Enter always attaches —
    /// jumping into a session is the whole point of searching one.
    pub fn sessions(tree: &Tree, show_archived: bool) -> Self {
        Self::build(tree, show_archived, true, true)
    }

    fn build(tree: &Tree, show_archived: bool, enter_attaches: bool, sessions_only: bool) -> Self {
        let mut palette = Self {
            items: build_palette_items(tree, show_archived, sessions_only),
            query: TextInput::new(),
            matches: Vec::new(),
            selected: 0,
            enter_attaches,
            sessions_only,
            area: Rect::default(),
            list_area: Rect::default(),
        };
        palette.apply_filter();
        palette
    }

    /// Re-derive `items` after the tree changed under an open palette,
    /// keeping the query — and the cursor: agent status flips arrive as
    /// upserts every few seconds, and a rebuild must not yank the user's
    /// ↑/↓ position to the top. The selection follows its target's row;
    /// only a vanished target falls back to the best match.
    pub fn rebuild(&mut self, tree: &Tree, show_archived: bool) {
        let keep = self.selected_target().cloned();
        self.items = build_palette_items(tree, show_archived, self.sessions_only);
        self.apply_filter();
        if let Some(target) = keep {
            if let Some(row) = self
                .matches
                .iter()
                .position(|m| self.items[m.item].target == target)
            {
                self.selected = row;
            }
        }
    }

    /// First visible row of the result list's stateless follow-window for a
    /// list of `height` rows.
    pub fn window_start(&self, height: usize) -> usize {
        (self.selected + 1).saturating_sub(height)
    }

    /// Clamped absolute selection in the filtered list.
    pub fn select(&mut self, index: i64) {
        let max = self.matches.len().saturating_sub(1) as i64;
        self.selected = index.clamp(0, max) as usize;
    }

    /// The jump target behind the current selection, if any row is visible.
    pub fn selected_target(&self) -> Option<&PaletteTarget> {
        Some(
            &self
                .items
                .get(self.matches.get(self.selected)?.item)?
                .target,
        )
    }

    /// Recompute `matches` from `query` and reset the selection to the top
    /// row. Best matches first, build order when the query is empty.
    pub fn apply_filter(&mut self) {
        self.matches = crate::fuzzy::rank(&self.query, self.items.iter().map(|i| i.text.as_str()))
            .into_iter()
            .map(|(item, positions)| PaletteMatch { item, positions })
            .collect();
        self.selected = 0;
    }
}

/// Every jumpable entity: projects in tree order, then each project's
/// worktrees, then each worktree's sessions. Archived sessions appear only
/// when the archived toggle is on (the Sessions panel rule). Scoped to the
/// open workspace — `/` never searches across other workspaces.
fn build_palette_items(tree: &Tree, show_archived: bool, sessions_only: bool) -> Vec<PaletteItem> {
    let projects: Vec<&Project> = tree.projects.iter().filter(|p| tree.is_listed(p)).collect();
    let mut items = Vec::new();
    if !sessions_only {
        let rollups = Rollups::new(tree, |i| tree.agent_home(&tree.agents[i]));
        for p in &projects {
            items.push(PaletteItem {
                target: PaletteTarget::Project(p.id.clone()),
                text: p.name.clone(),
                archived: false,
                status: rollups.project(&p.id),
            });
        }
        for p in &projects {
            for w in tree.worktrees.iter().filter(|w| w.project_id == p.id) {
                items.push(PaletteItem {
                    target: PaletteTarget::Worktree(w.id.clone()),
                    text: format!("{}/{}", p.name, w.branch),
                    archived: false,
                    status: rollups.worktree(&w.id),
                });
            }
        }
    }
    for p in &projects {
        for w in tree.worktrees.iter().filter(|w| w.project_id == p.id) {
            for a in tree.agents.iter().filter(|a| a.worktree_id == w.id) {
                if a.archived && !show_archived {
                    continue;
                }
                let text = format!("{}/{}/{}", p.name, w.branch, a.name);
                items.push(PaletteItem {
                    target: PaletteTarget::Session(a.id.clone()),
                    text,
                    archived: a.archived,
                    status: Some(a.status),
                });
            }
        }
    }
    items
}

/// One visible row of the file finder: an index into `files` plus the char
/// positions of the path the query matched, for highlighting.
#[derive(Debug, Clone)]
pub struct FinderMatch {
    pub file: usize,
    pub positions: Vec<usize>,
}

/// Fuzzy file finder over every file of the selected worktree (`f`).
#[derive(Debug, Clone)]
pub struct FileFinder {
    /// What the listing was read from.
    pub source: crate::git_diff::Source,
    /// Branch name for the modal title.
    pub branch: String,
    /// Editor command Enter launches (NEBULA_EDITOR, then the `editor`
    /// setting, default vim), captured at open time.
    pub editor: String,
    /// Paths relative to `root`, in git listing order.
    pub files: Vec<String>,
    /// Type-to-filter query over `files`; always live.
    pub query: TextInput,
    /// Visible rows: `files` narrowed by `query`, best matches first
    /// (listing order when the query is empty).
    pub matches: Vec<FinderMatch>,
    /// Index into `matches` (not `files`).
    pub selected: usize,
    /// Whole modal rect, written back during draw so clicks outside close.
    pub area: Rect,
    /// Screen rect of the result rows (query row excluded), written back
    /// during draw so clicks can hit-test rows.
    pub list_area: Rect,
}

impl FileFinder {
    pub fn new(
        source: crate::git_diff::Source,
        branch: String,
        editor: String,
        files: Vec<String>,
    ) -> Self {
        let mut finder = Self {
            source,
            branch,
            editor,
            files,
            query: TextInput::new(),
            matches: Vec::new(),
            selected: 0,
            area: Rect::default(),
            list_area: Rect::default(),
        };
        finder.apply_filter();
        finder
    }

    /// First visible row of the result list's stateless follow-window for a
    /// list of `height` rows.
    pub fn window_start(&self, height: usize) -> usize {
        (self.selected + 1).saturating_sub(height)
    }

    /// Clamped absolute selection in the filtered list.
    pub fn select(&mut self, index: i64) {
        let max = self.matches.len().saturating_sub(1) as i64;
        self.selected = index.clamp(0, max) as usize;
    }

    /// The path behind the current selection, if any row is visible.
    pub fn selected_path(&self) -> Option<&str> {
        self.files
            .get(self.matches.get(self.selected)?.file)
            .map(String::as_str)
    }

    /// Recompute `matches` from `query` and reset the selection to the top
    /// row. Best matches first, listing order when the query is empty.
    pub fn apply_filter(&mut self) {
        self.matches = crate::fuzzy::rank(&self.query, self.files.iter().map(String::as_str))
            .into_iter()
            .map(|(file, positions)| FinderMatch { file, positions })
            .collect();
        self.selected = 0;
    }
}

/// Find-in-files overlay (`F`): live `git grep` over the selected worktree.
#[derive(Debug, Clone)]
pub struct GrepView {
    /// What the search runs over.
    pub source: crate::git_diff::Source,
    /// Branch name for the modal title.
    pub branch: String,
    /// Editor command Enter launches (NEBULA_EDITOR, then the `editor`
    /// setting, default vim), captured at open time.
    pub editor: String,
    /// The search text; every edit re-runs the grep.
    pub query: TextInput,
    /// Current results, best-first in git grep order (path, then line).
    pub hits: Vec<crate::grep_search::GrepHit>,
    /// The search stopped at the result cap — the title says so.
    pub truncated: bool,
    /// A failed grep's message, shown in the list area until the next edit.
    pub error: Option<String>,
    /// Index into `hits`.
    pub selected: usize,
    /// Whole modal rect, written back during draw so clicks outside close.
    pub area: Rect,
    /// Screen rect of the result rows (query row excluded), written back
    /// during draw so clicks can hit-test rows.
    pub list_area: Rect,
    /// `query` parsed at the last search, for highlighting and the title.
    pub parsed: crate::grep_search::GrepQuery,
    /// The selected hit's file, syntax-highlighted, or one plain
    /// placeholder line.
    pub preview_lines: Vec<Vec<(crate::syntax::TokenKind, String)>>,
    /// File line number of `preview_lines[0]`.
    pub preview_first: u64,
    /// Whether `preview_lines` is real file contents (earns the gutter).
    pub preview_is_file: bool,
    /// Top preview line once Shift+↑/↓ or Ctrl+d/u scrolled; `None` keeps
    /// the hit a third of the way down.
    pub scroll: Option<u16>,
    /// Preview rows, written back during draw.
    pub view_height: u16,
    /// Inner rect of the preview pane, written back during draw; empty
    /// when the overlay is too narrow for one.
    pub preview_area: Rect,
}

impl GrepView {
    pub fn new(source: crate::git_diff::Source, branch: String, editor: String) -> Self {
        Self {
            source,
            branch,
            editor,
            query: TextInput::new(),
            hits: Vec::new(),
            truncated: false,
            error: None,
            selected: 0,
            area: Rect::default(),
            list_area: Rect::default(),
            parsed: Default::default(),
            preview_lines: Vec::new(),
            preview_first: 1,
            preview_is_file: false,
            scroll: None,
            view_height: 0,
            preview_area: Rect::default(),
        }
    }

    /// Re-run the grep for the current query and reset the selection to the
    /// top row. Queries under `MIN_QUERY_LEN` just clear the results.
    pub fn run_search(&mut self) {
        self.selected = 0;
        self.error = None;
        self.parsed = crate::grep_search::GrepQuery::parse(&self.query);
        if self.query.chars().count() < crate::grep_search::MIN_QUERY_LEN {
            self.hits.clear();
            self.truncated = false;
            self.load_preview();
            return;
        }
        match crate::grep_search::search(&self.source, &self.query) {
            Ok((hits, truncated)) => {
                self.hits = hits;
                self.truncated = truncated;
            }
            Err(msg) => {
                self.hits.clear();
                self.truncated = false;
                self.error = Some(msg);
            }
        }
        self.load_preview();
    }

    fn load_preview(&mut self) {
        self.scroll = None;
        let Some((path, line)) = self.selected_hit().map(|h| (h.path.clone(), h.line)) else {
            self.preview_lines.clear();
            return;
        };
        let (first, text, is_file) =
            match crate::tree_browser::read_source_window(&self.source, &path, line) {
                Ok((first, text)) => (first, text, true),
                Err(msg) => (1, msg, false),
            };
        let mut hl = if is_file {
            crate::syntax::Highlighter::for_path(&path)
        } else {
            crate::syntax::Highlighter::plain()
        };
        self.preview_lines = text.lines().map(|l| hl.line(l)).collect();
        self.preview_first = first;
        self.preview_is_file = is_file;
    }

    /// Top visible preview line in a pane `height` rows tall: the scrolled
    /// position, or the hit line a third of the way down.
    pub fn preview_top(&self, height: u16) -> u16 {
        let height = height.max(1);
        let max = (self.preview_lines.len() as u16).saturating_sub(height);
        let follow = || {
            self.selected_hit().map_or(0, |h| {
                let line = h
                    .line
                    .saturating_sub(self.preview_first)
                    .min(u16::MAX as u64) as u16;
                line.saturating_sub(height / 3)
            })
        };
        self.scroll.unwrap_or_else(follow).min(max)
    }

    pub fn scroll_preview(&mut self, delta: i32) {
        let max = (self.preview_lines.len() as i32 - self.view_height.max(1) as i32).max(0);
        self.scroll =
            Some((self.preview_top(self.view_height) as i32 + delta).clamp(0, max) as u16);
    }

    /// First visible row of the result list's stateless follow-window for a
    /// list of `height` rows.
    pub fn window_start(&self, height: usize) -> usize {
        (self.selected + 1).saturating_sub(height)
    }

    /// Clamped absolute selection.
    pub fn select(&mut self, index: i64) {
        let max = self.hits.len().saturating_sub(1) as i64;
        self.selected = index.clamp(0, max) as usize;
        self.load_preview();
    }

    /// The hit behind the current selection, if any row is visible.
    pub fn selected_hit(&self) -> Option<&crate::grep_search::GrepHit> {
        self.hits.get(self.selected)
    }
}

/// In-progress add/edit inside the note modal; keys feed `text` while set.
#[derive(Debug, Clone)]
pub struct NoteInput {
    /// None = creating a new note; Some = rewriting that note's text.
    pub editing: Option<NoteId>,
    pub text: TextInput,
}

/// Note notes modal (`o`) for one owner — a project (high-level notes) or
/// a worktree. The rows themselves live in `App::tree.notes` (kept fresh
/// by upserts) — the view only holds the owner plus cursor/input state.
#[derive(Debug, Clone)]
pub struct NoteView {
    pub owner: NoteOwner,
    /// `project` or `project/branch`, for the modal title.
    pub context: String,
    /// Index into the owner's note rows.
    pub selected: usize,
    /// Active add/edit input, if any.
    pub input: Option<NoteInput>,
    /// Whole modal rect, written back during draw so clicks outside close.
    pub area: Rect,
    /// Screen rect of the note rows, written back during draw so clicks can
    /// hit-test rows.
    pub list_area: Rect,
}

impl NoteView {
    pub fn new(owner: NoteOwner, context: String) -> Self {
        Self {
            owner,
            context,
            selected: 0,
            input: None,
            area: Rect::default(),
            list_area: Rect::default(),
        }
    }

    /// First visible row of the list's stateless follow-window for a list of
    /// `height` rows.
    pub fn window_start(&self, height: usize) -> usize {
        (self.selected + 1).saturating_sub(height)
    }
}

/// What the todo modal's input is writing: the list's own add/edit, or a
/// child note's add/edit inside the detail view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TodoInputTarget {
    /// Creating a new todo (list mode).
    NewTodo,
    /// Rewriting this todo's text (list mode).
    EditTodo(TodoId),
    /// Creating a child note under the opened todo (detail mode).
    NewNote,
    /// Rewriting this child note's text (detail mode).
    EditNote(NoteId),
}

/// In-progress add/edit inside the todo modal; keys feed `text` while set.
#[derive(Debug, Clone)]
pub struct TodoInput {
    pub target: TodoInputTarget,
    pub text: TextInput,
}

/// First-class todo modal (`E`) for one owner — a project or a worktree,
/// the same shell as the notes modal plus a drill-in: Enter on a todo opens
/// its detail, where that todo's child notes live. The rows themselves stay
/// in `App::tree.todos` / `App::tree.notes` (kept fresh by upserts) — the
/// view only holds the owner plus cursor/mode/input state.
#[derive(Debug, Clone)]
pub struct TodoView {
    pub owner: TodoOwner,
    /// `project` or `project/branch`, for the modal title.
    pub context: String,
    /// Cursor into the owner's todo rows (list mode).
    pub selected: usize,
    /// Some = detail mode: this todo is open and `note_selected` walks its
    /// child notes; Esc drops back to the list.
    pub detail: Option<TodoId>,
    /// Cursor into the opened todo's child notes (detail mode).
    pub note_selected: usize,
    /// Active add/edit input, if any (todo text or child-note text, per
    /// its target).
    pub input: Option<TodoInput>,
    /// Whole modal rect, written back during draw so clicks outside close.
    pub area: Rect,
    /// Screen rect of the rows, written back during draw so clicks can
    /// hit-test rows.
    pub list_area: Rect,
}

impl TodoView {
    pub fn new(owner: TodoOwner, context: String) -> Self {
        Self {
            owner,
            context,
            selected: 0,
            detail: None,
            note_selected: 0,
            input: None,
            area: Rect::default(),
            list_area: Rect::default(),
        }
    }

    /// The cursor the current mode moves: child notes in detail, todos in
    /// the list.
    pub fn cursor(&self) -> usize {
        if self.detail.is_some() {
            self.note_selected
        } else {
            self.selected
        }
    }

    /// First visible row of the list's stateless follow-window for a list
    /// of `height` rows.
    pub fn window_start(&self, height: usize) -> usize {
        (self.cursor() + 1).saturating_sub(height)
    }
}

/// Recent-hosts modal (`h`): destinations remembered by `nebula ssh`.
/// Enter (or a click) quits the TUI and execs a fresh `nebula ssh` at the
/// selected entry; `a` types a new destination, `d` forgets one. The rows
/// are a snapshot loaded when the modal opens — nothing else writes the
/// list while the TUI is up.
#[derive(Debug, Clone)]
pub struct HostsView {
    pub hosts: Vec<crate::hosts::HostEntry>,
    /// Cursor into `hosts`.
    pub selected: usize,
    /// Active "connect to a new destination" input (`a`), if any — typed as
    /// `user@host [dir]`, Enter connects like a `nebula ssh` invocation.
    pub input: Option<TextInput>,
    /// Whole modal rect, written back during draw so clicks outside close.
    pub area: Rect,
    /// Screen rect of the host rows, written back during draw so clicks can
    /// hit-test rows.
    pub list_area: Rect,
}

impl HostsView {
    pub fn new(hosts: Vec<crate::hosts::HostEntry>) -> Self {
        Self {
            hosts,
            selected: 0,
            input: None,
            area: Rect::default(),
            list_area: Rect::default(),
        }
    }

    /// First visible row of the list's stateless follow-window for a list of
    /// `height` rows.
    pub fn window_start(&self, height: usize) -> usize {
        (self.selected + 1).saturating_sub(height)
    }
}

/// A live rebind in the Hotkeys tab: the overlay is holding still, waiting
/// for the user to press the key they want.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HotkeyCapture {
    /// Index into [`crate::keymap::ACTIONS`].
    pub action: usize,
    /// Add the chord as an alternate instead of replacing the row's list.
    pub add: bool,
    /// A chord captured but held back because another action in the same
    /// scope already answers to it: Enter takes it anyway (and the other
    /// action loses it), Esc backs out. The `Vec` is the losers, for the
    /// warning text.
    pub pending: Option<(crate::keymap::KeyChord, Vec<usize>)>,
}

/// How loudly the line under the settings body is speaking.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeLevel {
    Info,
    Warn,
}

#[derive(Debug, Clone, Default)]
pub struct SettingsView {
    /// Index into [`crate::config::SETTINGS_TABS`].
    pub tab: usize,
    /// Cursor row *within the current tab*.
    pub selected: usize,
    /// The tab strip itself has the cursor: ←/→ walk the tabs, ↓ drops
    /// back into the list. Stepping up off the top row is what puts it
    /// here, so arrows can steer tabs without ever fighting the ←/→ that
    /// cycles a setting's value.
    pub on_tabs: bool,
    /// Set during draw for click hit-testing.
    pub area: Rect,
    /// Screen x-range of each tab label, written during draw so clicks on
    /// the strip land on the right tab.
    pub tab_hits: Vec<(u16, u16)>,
    /// Body rect and the first body row visible in it, written during draw
    /// so click hit-testing agrees with what's actually on screen.
    pub body_area: Rect,
    pub first_row: usize,
    /// Set while the Hotkeys tab is waiting for a key press.
    pub capture: Option<HotkeyCapture>,
    /// Transient line under the body: duplicate warnings, host-terminal
    /// warnings, "reset to default".
    pub notice: Option<(String, NoticeLevel)>,
}

impl SettingsView {
    /// `tab`/`selected` are the remembered cursor position
    /// (`App::settings_tab` / `App::settings_selected`), clamped in case
    /// the lists shrank between builds.
    pub fn new(tab: usize, selected: usize) -> Self {
        let tab = tab.min(crate::config::tab_count().saturating_sub(1));
        Self {
            tab,
            selected: selected.min(crate::config::tab_len(tab).saturating_sub(1)),
            ..Self::default()
        }
    }

    /// True while a key press should be captured as a binding rather than
    /// steering the overlay.
    pub fn capturing(&self) -> bool {
        self.capture.as_ref().is_some_and(|c| c.pending.is_none())
    }

    pub fn is_hotkeys(&self) -> bool {
        self.tab == crate::config::hotkeys_tab()
    }

    pub fn warn(&mut self, text: impl Into<String>) {
        self.notice = Some((text.into(), NoticeLevel::Warn));
    }

    pub fn info(&mut self, text: impl Into<String>) {
        self.notice = Some((text.into(), NoticeLevel::Info));
    }
}

/// Memory-usage modal (`M`): how much RAM nebula and every live session's
/// process tree (claude, codex, shells and their children) are using. The
/// daemon's half arrives async as `ServerEvent::Metrics`; the event loop
/// re-requests on a slow poll while the modal is open.
#[derive(Debug, Clone, Default)]
pub struct MetricsView {
    /// Last daemon reading; None until the first reply lands.
    pub snapshot: Option<nebula_core::MetricsSnapshot>,
    /// This TUI process's own RSS, sampled client-side with each request
    /// (the daemon can't see us — we're not its child).
    pub client_rss_bytes: u64,
    /// Cursor into `rows`; Enter opens the session under it.
    pub selected: usize,
    /// Scroll offset into the per-session rows, clamped during draw.
    pub scroll: usize,
    /// Display order of the rows, written back during draw so the key and
    /// mouse handlers agree with what's on screen. `None` = one of nebula's
    /// own processes (daemon / this UI) — selectable but not openable.
    pub rows: Vec<Option<SessionRef>>,
    /// Whole modal rect, written back during draw so clicks outside close.
    pub area: Rect,
    /// Screen rect of the session rows, written back during draw so clicks
    /// can hit-test rows.
    pub list_area: Rect,
}

impl MetricsView {
    pub fn new() -> Self {
        Self::default()
    }
}

#[derive(Debug, Clone)]
pub enum Overlay {
    Menu(ContextMenu),
    Confirm(ConfirmDialog),
    Prompt(PromptDialog),
    Help,
    Settings(SettingsView),
    Diff(Box<DiffView>),
    Palette(Palette),
    Files(FileFinder),
    Grep(GrepView),
    Tree(crate::tree_browser::TreeBrowser),
    /// ⌘I: type a path, read the file below.
    FileView(crate::file_view::FileView),
    Notes(NoteView),
    Todos(TodoView),
    Metrics(MetricsView),
    Hosts(HostsView),
}

/// What the ⌘T quick terminal displaced, restored when it closes.
#[derive(Debug, Clone)]
pub struct QuickTermRestore {
    /// Session that was attached in the terminal pane, if any.
    pub attach: Option<SessionRef>,
    pub focus: Focus,
    pub locked: bool,
}

/// Rows optimistically removed for an in-flight DeleteWorktree, kept so an
/// Error reply can put them back exactly where they were.
#[derive(Debug, Clone)]
pub struct WorktreeRollback {
    /// Index the worktree held in `tree.worktrees`.
    pub index: usize,
    pub worktree: Worktree,
    /// Its agents, each with the index it held in `tree.agents`.
    pub agents: Vec<(usize, Agent)>,
}

/// What to do when an Ack (or Error) for this req_id arrives.
#[derive(Debug, Clone)]
pub enum PendingIntent {
    /// Best-effort display-only read; errors stay silent even after timeout/navigation.
    AttachPreview,
    /// Attach the created session and focus the terminal.
    AttachCreated,
    /// ⌘D: attach the created shell in the split's right pane and move the
    /// input lock onto it (the left pane keeps the current attachment).
    AttachCreatedSplit,
    /// Select the created worktree in the Worktrees panel.
    SelectCreatedWorktree,
    /// Project added by `nebula open <dir>`: land the selection on it.
    SelectAddedProject,
    /// Move the note modal's cursor onto the created note.
    SelectCreatedNote,
    /// Move the todo modal's cursor onto the created todo.
    SelectCreatedTodo,
    /// Move the Sessions panel's cursor onto the link just created.
    SelectCreatedLink,
    /// Open the workspace this Ack just created (switcher's "New workspace…"
    /// flow: creating from there means you want to be in it).
    OpenCreatedWorkspace,
    /// Worktree removed optimistically; restore these rows on Error.
    DeleteWorktree(WorktreeRollback),
    /// The `a` palette flow picked a branch with no checkout: once the
    /// worktree's Ack lands, open the new-session picker on it.
    PickAgentOnCreatedWorktree,
    /// Continue on the acknowledged checkout, retaining the requested branch for spawn validation.
    ResolveBranchThen {
        project: ProjectId,
        branch: String,
        next: AfterCheckout,
    },
    /// An explicitly requested primary checkout movement.
    CheckoutPrimaryThen {
        project: ProjectId,
        branch: String,
        next: AfterCheckout,
    },
    None,
}

/// What to do once the selected host acknowledges an execution checkout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AfterCheckout {
    /// Just select the primary row — the branch is where the user now is.
    Land,
    Attach(SessionRef),
    /// Open the new-session picker on the resolved checkout.
    PickAgent,
    /// Create and attach a shell on the resolved checkout.
    Terminal,
    /// ⌘T row: create and attach an agent of this kind, no prompts.
    QuickAgent(AgentKind),
    /// ⌘D row: create an agent of this kind in the split's right pane.
    SplitAgent(AgentKind),
    /// ⌘D row: create a shell in the split's right pane.
    SplitShell,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnState {
    Connected,
    Disconnected,
}

/// One row of the Sessions panel's LINKS group: a URL the user pinned to
/// the worktree, or the pull request nebula found on its branch.
#[derive(Debug, Clone)]
pub enum LinkRow {
    /// Discovered by `gh pr view`, backed by nothing in the store — so it
    /// can be opened but not edited or deleted.
    PullRequest(PullRequest),
    /// A saved link. `pr` is set when this link's URL *is* the detected
    /// pull request: the row then shows the PR's title and badge instead of
    /// a bare URL, and stays editable — it is still the user's own row.
    Saved { link: Link, pr: Option<PullRequest> },
}

impl LinkRow {
    pub fn url(&self) -> &str {
        match self {
            LinkRow::PullRequest(pr) => &pr.url,
            LinkRow::Saved { link, .. } => &link.url,
        }
    }

    /// The stored link behind the row; None for the detected pull request,
    /// which is what makes it un-editable and un-deletable.
    pub fn id(&self) -> Option<&LinkId> {
        match self {
            LinkRow::PullRequest(_) => None,
            LinkRow::Saved { link, .. } => Some(&link.id),
        }
    }

    /// The pull request this row stands for, however it got here.
    pub fn pull_request(&self) -> Option<&PullRequest> {
        match self {
            LinkRow::PullRequest(pr) => Some(pr),
            LinkRow::Saved { pr, .. } => pr.as_ref(),
        }
    }

    /// Comments and reviews other people left on this row's pull request
    /// since it was last opened from nebula. Zero for a row that isn't a
    /// pull request — nothing else has a conversation to fall behind on.
    pub fn unseen_comments(&self, seen: &HashMap<String, String>) -> usize {
        match self.pull_request() {
            Some(pr) => pr.unseen(seen.get(&pr.url).map(String::as_str)),
            None => 0,
        }
    }

    /// Row text: a pull request reads as `#42 title`, anything else as its
    /// URL with the noise (scheme, `www.`, trailing slash) stripped.
    pub fn label(&self) -> String {
        match self.pull_request() {
            Some(pr) if !pr.title.is_empty() => format!("#{} {}", pr.number, pr.title),
            Some(pr) => format!("#{}", pr.number),
            None => pretty_url(self.url()),
        }
    }
}

/// A URL as a person reads it: no scheme, no `www.`, no trailing slash.
/// Purely cosmetic — the full URL is what gets opened.
pub fn pretty_url(url: &str) -> String {
    let bare = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .unwrap_or(url);
    let bare = bare.strip_prefix("www.").unwrap_or(bare);
    bare.strip_suffix('/').unwrap_or(bare).to_string()
}

/// One row in the Sessions panel: agents (pinned / recent / unpinned), then
/// shell terminals, then the worktree's links, then archived agents.
#[derive(Debug, Clone)]
pub enum SessionRow {
    Agent(Agent),
    Terminal(TerminalTab),
    Link(LinkRow),
}

impl SessionRow {
    pub fn name(&self) -> &str {
        match self {
            SessionRow::Agent(a) => &a.name,
            SessionRow::Terminal(t) => &t.name,
            SessionRow::Link(l) => l.url(),
        }
    }

    /// The attachable session behind the row. Link rows have none — they
    /// open a browser, not a PTY.
    pub fn sref(&self) -> Option<SessionRef> {
        match self {
            SessionRow::Agent(a) => Some(SessionRef::Agent(a.id.clone())),
            SessionRow::Terminal(t) => Some(SessionRef::Terminal(t.id.clone())),
            SessionRow::Link(_) => None,
        }
    }

    pub fn is_archived_agent(&self) -> bool {
        matches!(self, SessionRow::Agent(a) if a.archived)
    }

    /// Raw last-interaction stamp, or 0 for rows that carry no "23m ago"
    /// label (terminals, links, sessions that have never run).
    pub fn last_interaction_at(&self) -> i64 {
        match self {
            SessionRow::Agent(a) => a.status_changed_at,
            SessionRow::Terminal(_) | SessionRow::Link(_) => 0,
        }
    }

    pub fn as_link(&self) -> Option<&LinkRow> {
        match self {
            SessionRow::Link(l) => Some(l),
            _ => None,
        }
    }

    /// Identity for double-click tracking: distinct per row, and stable
    /// across the repaints between the two clicks.
    pub fn click_key(&self) -> RowKey {
        match self.sref() {
            Some(sref) => RowKey::Session(sref),
            None => RowKey::Link(self.name().to_string()),
        }
    }
}

/// What a click landed on, for the double-click window. Sessions are their
/// own reference; a link has none (the pull-request row isn't even stored),
/// so its URL is the identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RowKey {
    Session(SessionRef),
    Link(String),
}

/// Aggregate status for a worktree row: red > yellow > green > gray,
/// archived agents excluded. Rolls up the sessions the row *lists* —
/// those homed on the checkout's branch (see [`Tree::agent_home`]), on
/// this host-owned checkout only.
///
/// The per-row reference definition; the panels and the palette read
/// [`Rollups`], and tests hold the two to the same answer.
#[cfg(test)]
pub fn worktree_rollup(tree: &Tree, worktree_id: &WorktreeId) -> Option<AgentStatus> {
    let family = tree.worktree_family(worktree_id);
    rollup(
        tree.agents
            .iter()
            .filter(|a| !a.archived)
            .filter(
                |a| matches!(tree.agent_home(a), SessionHome::Worktree(w) if family.contains(&w)),
            )
            .map(|a| a.status),
    )
}

/// The same aggregate over every worktree of a project — and of its
/// twins, whose sessions the row lists too.
#[cfg(test)]
pub fn project_rollup(tree: &Tree, project_id: &ProjectId) -> Option<AgentStatus> {
    let projects = tree.project_family(project_id);
    let wt_ids: Vec<&WorktreeId> = tree
        .worktrees
        .iter()
        .filter(|w| projects.contains(&w.project_id))
        .map(|w| &w.id)
        .collect();
    rollup(
        tree.agents
            .iter()
            .filter(|a| wt_ids.contains(&&a.worktree_id) && !a.archived)
            .map(|a| a.status),
    )
}

/// A project row's live sessions mid-turn: running, and waiting on the user.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Activity {
    pub running: usize,
    pub waiting: usize,
}

/// Every worktree and project rollup from one pass over the live agents,
/// so a frame reads each row's status instead of rescanning every agent.
#[derive(Default)]
struct Rollups {
    worktrees: HashMap<WorktreeId, AgentStatus>,
    projects: HashMap<ProjectId, AgentStatus>,
    activity: HashMap<ProjectId, Activity>,
}

impl Rollups {
    /// `home(i)` is `tree.agents[i]`'s home, asked only for live agents.
    fn new(tree: &Tree, home: impl Fn(usize) -> SessionHome) -> Self {
        let live: Vec<usize> = (0..tree.agents.len())
            .filter(|&i| !tree.agents[i].archived)
            .collect();
        let mut by_worktree: HashMap<WorktreeId, Vec<AgentStatus>> = HashMap::new();
        for &i in &live {
            if let SessionHome::Worktree(w) = home(i) {
                by_worktree
                    .entry(w)
                    .or_default()
                    .push(tree.agents[i].status);
            }
        }
        let mut projects_of: HashMap<&WorktreeId, Vec<&ProjectId>> = HashMap::new();
        for w in &tree.worktrees {
            let projects = projects_of.entry(&w.id).or_default();
            if !projects.contains(&&w.project_id) {
                projects.push(&w.project_id);
            }
        }
        let mut by_project: HashMap<&ProjectId, Vec<usize>> = HashMap::new();
        for &i in &live {
            for p in projects_of
                .get(&tree.agents[i].worktree_id)
                .into_iter()
                .flatten()
            {
                by_project.entry(p).or_default().push(i);
            }
        }
        let mut projects = HashMap::new();
        let mut activity = HashMap::new();
        for p in &tree.projects {
            // Tree order across the family, so rank ties resolve as one scan would.
            let mut indexes: Vec<usize> = tree
                .project_family(&p.id)
                .iter()
                .filter_map(|q| by_project.get(q))
                .flatten()
                .copied()
                .collect();
            indexes.sort_unstable();
            indexes.dedup();
            let mut counts = Activity::default();
            for &i in &indexes {
                match tree.agents[i].status {
                    AgentStatus::Running => counts.running += 1,
                    AgentStatus::NeedsFeedback => counts.waiting += 1,
                    _ => {}
                }
            }
            activity.insert(p.id.clone(), counts);
            if let Some(status) = rollup(indexes.into_iter().map(|i| tree.agents[i].status)) {
                projects.insert(p.id.clone(), status);
            }
        }
        Self {
            worktrees: by_worktree
                .into_iter()
                .filter_map(|(w, statuses)| Some((w, rollup(statuses.into_iter())?)))
                .collect(),
            projects,
            activity,
        }
    }

    fn worktree(&self, id: &WorktreeId) -> Option<AgentStatus> {
        self.worktrees.get(id).copied()
    }

    fn project(&self, id: &ProjectId) -> Option<AgentStatus> {
        self.projects.get(id).copied()
    }
}

/// One selectable row in the Projects panel. The payload indexes
/// `tree.projects`; a `Divider` is the separator hanging below that project
/// — or, with `before`, the leading divider drawn above the whole list
/// (always owned by project 0).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProjectRow {
    Project(usize),
    Divider { project: usize, before: bool },
}

impl ProjectRow {
    /// Index of the project this row belongs to (a divider belongs to the
    /// project that owns it).
    pub fn project_index(&self) -> usize {
        match self {
            ProjectRow::Project(i) | ProjectRow::Divider { project: i, .. } => *i,
        }
    }
}

/// A session that is mid-turn or blocked on the user.
pub fn is_active_status(s: AgentStatus) -> bool {
    matches!(s, AgentStatus::Running | AgentStatus::NeedsFeedback)
}

/// Deepest indent level a nested worktree row reports — chains longer than
/// this still nest in order, but the indent stops growing so the narrow
/// worktrees panel keeps room for the branch name.
pub const WORKTREE_NEST_MAX_DEPTH: usize = 3;

/// One row of the WORKTREES & BRANCHES panel: a checkout (the primary or
/// a linked worktree) or a local branch without one. Both kinds sit in
/// one lineage tree — a branch checked out on the primary still nests
/// under the branch it was cut from, and a branch whose checkout moved on
/// keeps its place (and its chats) as a plain branch row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PanelRow {
    Worktree(WorktreeId),
    Branch(String),
}

/// A panel row with its nesting depth (capped at
/// `WORKTREE_NEST_MAX_DEPTH`) and recorded base — the base rides along so
/// a flat row can print a `from <base>` sub-line when its parent is not a
/// row it could nest under.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PanelEntry {
    pub row: PanelRow,
    pub depth: usize,
    pub base: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ViewSource {
    /// What git reads; a branch row's commit is pinned when the view opens.
    pub source: crate::git_diff::Source,
    /// The name the base and upstream lookups start from; files are read
    /// from `source`.
    pub branch: String,
    /// The base the row shows (`from <base>`), the first thing a branch
    /// row's diff compares with.
    pub base: Option<String>,
    /// The primary checkout's branch, a branch row's last comparison
    /// fallback; `None` for a checkout row.
    pub primary: Option<String>,
    /// `None` for a branch row, which has no review marks or queue entry.
    pub worktree: Option<WorktreeId>,
}

/// Where a session is listed: under a checkout row, or under the branch
/// row of a branch no checkout holds any more. A session belongs to the
/// branch it was spawned on (`Agent::branch`); a checkout switching to
/// another branch leaves it behind on the old one once its process has
/// stopped (see `Tree::session_home`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum SessionHome {
    Worktree(WorktreeId),
    Branch(ProjectId, String),
}

/// Reorder one pinned/unpinned worktree group into lineage order: each
/// worktree whose `created_from` names another group member's branch is
/// emitted directly after that parent's subtree, tagged with its depth.
/// Roots (no parent in the group) and siblings keep the incoming order.
/// The primary checkout nests like any other row: the branch it holds
/// belongs under the branch it was cut from. A `created_from` loop in the
/// data cannot recurse forever: any row whose parent chain fails to reach
/// a root is placed flat instead.
fn nest_by_lineage(rows: Vec<&Worktree>) -> Vec<(&Worktree, usize)> {
    let parent: Vec<Option<usize>> = rows
        .iter()
        .enumerate()
        .map(|(i, w)| {
            w.created_from.as_ref().and_then(|base| {
                rows.iter()
                    .position(|p| &p.branch == base)
                    .filter(|&p| p != i)
            })
        })
        .collect();
    nest_by_parent(rows, parent)
}

/// The lineage nester shared by worktree rows and the checkout-less branch
/// rows: emit each row directly after its parent's subtree, tagged with a
/// depth capped at `WORKTREE_NEST_MAX_DEPTH`. Roots and siblings keep the
/// incoming order; a parent loop degrades to flat placement instead of
/// recursing forever.
fn nest_by_parent<T>(rows: Vec<T>, mut parent: Vec<Option<usize>>) -> Vec<(T, usize)> {
    for i in 0..rows.len() {
        let mut cursor = i;
        let mut steps = 0;
        while let Some(p) = parent[cursor] {
            cursor = p;
            steps += 1;
            if steps > rows.len() {
                parent[i] = None;
                break;
            }
        }
    }
    let mut children: Vec<Vec<usize>> = vec![Vec::new(); rows.len()];
    let mut roots = Vec::new();
    for (i, p) in parent.iter().enumerate() {
        match p {
            Some(p) => children[*p].push(i),
            None => roots.push(i),
        }
    }
    let mut slots: Vec<Option<T>> = rows.into_iter().map(Some).collect();
    let mut out = Vec::with_capacity(slots.len());
    let mut stack: Vec<(usize, usize)> = roots.into_iter().rev().map(|i| (i, 0)).collect();
    while let Some((i, depth)) = stack.pop() {
        if let Some(row) = slots[i].take() {
            out.push((row, depth.min(WORKTREE_NEST_MAX_DEPTH)));
        }
        for &child in children[i].iter().rev() {
            stack.push((child, depth + 1));
        }
    }
    out
}

fn nest_by_spawner(rows: Vec<Agent>) -> Vec<(Agent, usize)> {
    let parent: Vec<Option<usize>> = rows
        .iter()
        .enumerate()
        .map(|(i, a)| {
            a.spawned_by
                .as_ref()
                .and_then(|by| rows.iter().position(|p| &p.id == by).filter(|&p| p != i))
        })
        .collect();
    nest_by_parent(rows, parent)
}

/// Epoch ms of the last interaction with a session — the stamp the sessions
/// list sorts on and renders as "23m ago". A working session counts as
/// interacting *now*: it is producing output as you look at it, so it holds
/// the top of the list however long the turn has taken. 0 = never run.
pub fn last_interaction_ms(a: &Agent, now: i64) -> i64 {
    if is_active_status(a.status) {
        now
    } else {
        a.status_changed_at
    }
}

/// Sort key for "most recently interacted with, first". Applied with a
/// stable sort, so never-run sessions (stamp 0) fall to the bottom of their
/// group in tree order.
fn recency_key(a: &Agent, now: i64) -> std::cmp::Reverse<i64> {
    std::cmp::Reverse(last_interaction_ms(a, now))
}

/// Priority-ordered aggregate: needs-feedback > running > finished > fresh.
fn rollup(statuses: impl Iterator<Item = AgentStatus>) -> Option<AgentStatus> {
    let mut best: Option<AgentStatus> = None;
    fn rank(s: AgentStatus) -> u8 {
        match s {
            AgentStatus::NeedsFeedback => 4,
            AgentStatus::Running => 3,
            AgentStatus::Finished => 2,
            AgentStatus::Terminated | AgentStatus::Disconnected => 1,
            AgentStatus::Fresh => 0,
        }
    }
    for s in statuses {
        best = Some(match best {
            Some(b) if rank(b) >= rank(s) => b,
            _ => s,
        });
    }
    best
}

/// Client-side mirror of the entity tree. `projects` holds EVERY workspace's
/// projects; the view layer scopes to `active_workspace` (see
/// [`App::project_rows`] and [`build_palette_items`]), so a workspace switch
/// is a pure re-filter — no refetch, and background workspaces keep
/// receiving status updates.
#[derive(Debug, Clone, Default)]
pub struct Tree {
    pub workspaces: Vec<Workspace>,
    /// The open workspace (daemon-global; every client shows the same one).
    pub active_workspace: WorkspaceId,
    pub projects: Vec<Project>,
    pub worktrees: Vec<Worktree>,
    pub agents: Vec<Agent>,
    pub terminals: Vec<TerminalTab>,
    pub notes: Vec<Note>,
    pub todos: Vec<Todo>,
    pub links: Vec<Link>,
    /// Client-side: projects the user hid from the panel (`Hide` in the
    /// project menu). Not part of the daemon snapshot — persisted in the
    /// UI-state blob instead — so a snapshot replaces every other field
    /// and leaves this one alone.
    pub hidden_projects: HashSet<ProjectId>,
}

impl Tree {
    /// Is this project in the open workspace (i.e. visible)?
    pub fn in_active_workspace(&self, p: &Project) -> bool {
        p.workspace_id == self.active_workspace
    }

    /// A remote project whose local twin (same name, same workspace, no
    /// host) exists is *absorbed*: the Projects panel, the palette and the
    /// project jump show only the local row, and that row carries the
    /// twin's remote-only checkouts and sessions (pink `@host`). One
    /// project to look at, two checkouts behind it. The twin is still a
    /// row in the tree — `--project name@host` reaches it — and it
    /// resurfaces on its own the moment the local project is removed.
    pub fn absorbed_by_twin(&self, p: &Project) -> bool {
        p.host.is_some()
            && self
                .projects
                .iter()
                .any(|q| q.host.is_none() && q.name == p.name && q.workspace_id == p.workspace_id)
    }

    /// What the panels list: in the open workspace, not absorbed, and not
    /// hidden by the user.
    pub fn is_listed(&self, p: &Project) -> bool {
        self.in_active_workspace(p) && !self.absorbed_by_twin(p) && !self.is_hidden(p)
    }

    pub fn is_hidden(&self, p: &Project) -> bool {
        self.hidden_projects.contains(&p.id)
    }

    /// Hidden projects of the open workspace, in tree order — the rows of
    /// the header's `▾ n` dropdown.
    /// A project and its twins (the same project added from other hosts:
    /// same name, same workspace, different host).
    pub fn project_family(&self, id: &ProjectId) -> Vec<ProjectId> {
        let mut family = vec![id.clone()];
        let Some(project) = self.projects.iter().find(|p| &p.id == id) else {
            return family;
        };
        family.extend(
            self.projects
                .iter()
                .filter(|p| {
                    p.id != project.id
                        && p.name == project.name
                        && p.workspace_id == project.workspace_id
                        && p.host != project.host
                })
                .map(|p| p.id.clone()),
        );
        family
    }

    /// Checkout rows own only their own sessions. Twins share a project
    /// list, never checkout identity or session membership.
    pub fn worktree_family(&self, id: &WorktreeId) -> Vec<WorktreeId> {
        vec![id.clone()]
    }

    fn session_home(
        &self,
        worktree_id: &WorktreeId,
        branch: Option<&str>,
        alive: bool,
    ) -> SessionHome {
        let where_it_runs = SessionHome::Worktree(worktree_id.clone());
        if alive {
            return where_it_runs;
        }
        let Some(own) = self.worktrees.iter().find(|w| &w.id == worktree_id) else {
            return where_it_runs;
        };
        let Some(left_behind) = branch.filter(|b| *b != own.branch) else {
            return where_it_runs;
        };
        let holder = self
            .worktrees
            .iter()
            .find(|w| w.project_id == own.project_id && w.branch == left_behind);
        match holder {
            Some(holder) => SessionHome::Worktree(holder.id.clone()),
            None => SessionHome::Branch(own.project_id.clone(), left_behind.to_owned()),
        }
    }

    /// The row that lists `agent`, which is not always where it executes:
    /// a stopped agent can be listed under another checkout or a branch
    /// row while `agent.worktree_id` still names the checkout it resumes in.
    pub fn agent_home(&self, agent: &Agent) -> SessionHome {
        self.session_home(&agent.worktree_id, agent.branch.as_deref(), agent.alive)
    }

    /// The row that lists `terminal`; like [`Tree::agent_home`] it can
    /// differ from `terminal.worktree_id` once the shell has stopped.
    pub fn terminal_home(&self, terminal: &TerminalTab) -> SessionHome {
        self.session_home(
            &terminal.worktree_id,
            terminal.branch.as_deref(),
            terminal.alive,
        )
    }

    /// The names of the branches in `project` (or its twins) that only
    /// sessions remember: chats parked on a branch no checkout holds.
    pub fn parked_branches(&self, project_id: &ProjectId) -> Vec<String> {
        let projects = self.project_family(project_id);
        let mut names: Vec<String> = Vec::new();
        let homes = self
            .agents
            .iter()
            .map(|a| self.agent_home(a))
            .chain(self.terminals.iter().map(|t| self.terminal_home(t)));
        for home in homes {
            if let SessionHome::Branch(p, b) = home {
                if projects.contains(&p) && !names.contains(&b) {
                    names.push(b);
                }
            }
        }
        names
    }

    pub fn hidden_listed_projects(&self) -> Vec<&Project> {
        self.projects
            .iter()
            .filter(|p| {
                self.in_active_workspace(p) && !self.absorbed_by_twin(p) && self.is_hidden(p)
            })
            .collect()
    }

    /// Display name of the open workspace, for the footer and switcher.
    pub fn active_workspace_name(&self) -> &str {
        self.workspaces
            .iter()
            .find(|w| w.id == self.active_workspace)
            .map(|w| w.name.as_str())
            .unwrap_or("default")
    }

    /// Any project visible in the open workspace? (The splash and the
    /// empty-panel hints key off this, not the raw project list — other
    /// workspaces' projects don't count.)
    pub fn has_visible_projects(&self) -> bool {
        self.projects.iter().any(|p| self.is_listed(p))
    }

    /// Visible-project count for the PROJECTS panel header.
    pub fn visible_project_count(&self) -> usize {
        self.projects.iter().filter(|p| self.is_listed(p)).count()
    }
}

/// The entity tree plus a generation stamp that changes on EVERY mutable
/// access. The memoized panel projection keys on it, so a tree write cannot
/// forget to invalidate: `app.tree.agents.push(..)` goes through `DerefMut`
/// like any other write. Reads (`Deref`) leave the stamp alone. Stamps are
/// process-unique, so replacing the whole value never reuses one.
#[derive(Debug)]
pub struct TrackedTree {
    tree: Tree,
    generation: u64,
}

fn next_generation() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

impl TrackedTree {
    pub fn generation(&self) -> u64 {
        self.generation
    }
}

impl Default for TrackedTree {
    fn default() -> Self {
        Tree::default().into()
    }
}

impl From<Tree> for TrackedTree {
    fn from(tree: Tree) -> Self {
        Self {
            tree,
            generation: next_generation(),
        }
    }
}

impl std::ops::Deref for TrackedTree {
    type Target = Tree;
    fn deref(&self) -> &Tree {
        &self.tree
    }
}

impl std::ops::DerefMut for TrackedTree {
    fn deref_mut(&mut self) -> &mut Tree {
        self.generation = next_generation();
        &mut self.tree
    }
}

/// Everything the WORKTREES & BRANCHES projection reads besides the tree
/// itself. Compared by value on every lookup, so none of these can go
/// stale either. Nothing here (or in the projection) depends on the clock.
#[derive(PartialEq)]
struct PanelKey {
    tree: u64,
    sel_project: usize,
    hide_local: bool,
    hide_remote: bool,
    hide_empty: bool,
    /// The unseen-finished set, kept only while `active_only` reads it.
    active_only: Option<HashSet<AgentId>>,
    branch_list: Option<(ProjectId, Vec<crate::branches::LocalBranch>)>,
}

/// The memoized projection: the panel rows plus the session→row index the
/// per-row session lists are served from.
struct PanelProjection {
    key: PanelKey,
    entries: Vec<PanelEntry>,
    homes: HomeIndex,
    rollups: Rollups,
}

/// Agents and terminals grouped by the row they are listed under, as
/// indexes into `tree.agents` / `tree.terminals` in tree order. Sessions
/// whose home is on a hidden host are left out, so a lookup is exactly
/// `lists_home`.
#[derive(Default)]
struct HomeIndex {
    agents: HashMap<SessionHome, Vec<usize>>,
    terminals: HashMap<SessionHome, Vec<usize>>,
    /// Every session's home, hidden hosts included, index-aligned with
    /// `tree.agents` / `tree.terminals`.
    agent_homes: Vec<SessionHome>,
    terminal_homes: Vec<SessionHome>,
}

impl HomeIndex {
    /// `Tree::parked_branches` off the precomputed homes: the branches in
    /// `projects` that only sessions remember, in first-seen order.
    fn parked_branches(&self, projects: &[ProjectId]) -> Vec<String> {
        let mut names: Vec<String> = Vec::new();
        for home in self.agent_homes.iter().chain(&self.terminal_homes) {
            if let SessionHome::Branch(p, b) = home {
                if projects.contains(p) && !names.contains(b) {
                    names.push(b.clone());
                }
            }
        }
        names
    }
}

pub struct AttachedTerm {
    /// Time the current attach started; cleared only by its Scrollback reply.
    pub awaiting_snapshot: Option<std::time::Instant>,
    /// Safe attach attempts in this recovery cycle, capped at three.
    pub attach_attempts: u8,
    /// Compact, display-only screen while a cold attach waits for replay.
    pub attach_preview: Option<String>,
    /// Correlation and deadline origin; never reused across attachments.
    pub preview_request: Option<(u64, std::time::Instant)>,
    /// Startup ends at the first visible text, not an empty replay/control sequence.
    pub has_content: bool,
    pub starting_label: String,
    /// Host outage requires replacing the parser even if sequence numbers match.
    pub fresh_snapshot: bool,
    pub sref: SessionRef,
    pub parser: vt100::Parser,
    pub exited: bool,
    /// Size the parser (and daemon PTY) currently uses.
    pub cols: u16,
    pub rows: u16,
    /// Scrollback offset; 0 = live tail.
    pub scroll: usize,
    /// The child's kitty keyboard flags (daemon-tracked); picks the key
    /// encoding dialect. 0 = legacy.
    pub kitty_flags: u8,
    /// Seq the next PTY byte is expected to carry — i.e. everything below it
    /// has already been fed to the parser. Re-attaching with this as
    /// `from_seq` asks the daemon for a DELTA instead of the whole ring.
    pub end_seq: u64,
    /// Bumped whenever the visible screen may have changed (output, replay,
    /// resize, scrollback), so screen-derived work can be memoized per
    /// change instead of per frame.
    pub screen_gen: u64,
    /// The Ghostty VT engine for this pane, when the `ghostty` feature is
    /// built and enabled at runtime. Fed the same bytes as `parser`; only
    /// the drawing switches (see `crate::ghostty_pane`).
    #[cfg(feature = "ghostty")]
    pub gh: Option<crate::ghostty_pane::GhosttyPane>,
    /// Link-scan memo: the generation it was computed at, plus the scan.
    links_cache: Option<(
        u64,
        Vec<crate::links::TermLink>,
        Vec<crate::links::FileLink>,
    )>,
}

impl AttachedTerm {
    pub fn new(sref: SessionRef, cols: u16, rows: u16) -> Self {
        Self {
            sref,
            awaiting_snapshot: Some(std::time::Instant::now()),
            attach_attempts: 1,
            attach_preview: None,
            preview_request: None,
            has_content: false,
            starting_label: "session".into(),
            fresh_snapshot: false,
            parser: vt100::Parser::new(rows, cols, 10_000),
            #[cfg(feature = "ghostty")]
            gh: crate::ghostty_pane::enabled_by_env()
                .then(|| crate::ghostty_pane::GhosttyPane::new(cols, rows))
                .flatten(),
            exited: false,
            cols,
            rows,
            scroll: 0,
            kitty_flags: 0,
            end_seq: 0,
            screen_gen: 0,
            links_cache: None,
        }
    }

    /// Reset the parser (fresh replay is about to arrive).
    pub fn reset(&mut self) {
        self.attach_preview = None;
        self.preview_request = None;
        self.has_content = false;
        self.parser = vt100::Parser::new(self.rows, self.cols, 10_000);
        #[cfg(feature = "ghostty")]
        if self.gh.is_some() {
            self.gh = crate::ghostty_pane::GhosttyPane::new(self.cols, self.rows);
        }
        self.exited = false;
        self.scroll = 0;
        self.touch();
    }

    pub fn set_scroll(&mut self, scroll: usize) {
        self.scroll = scroll;
        self.parser.screen_mut().set_scrollback(scroll);
        #[cfg(feature = "ghostty")]
        if let Some(gh) = &mut self.gh {
            gh.set_scroll(scroll);
        }
        self.touch();
    }

    /// Feed PTY bytes to the parser, invalidating screen-derived memos.
    pub fn feed(&mut self, data: &[u8]) {
        self.parser.process(data);
        if !self.has_content && !self.parser.screen().contents().trim().is_empty() {
            self.has_content = true;
            self.attach_preview = None;
        }
        #[cfg(feature = "ghostty")]
        if let Some(gh) = &mut self.gh {
            gh.feed(data);
        }
        self.touch();
    }

    /// Mark the screen changed: the next [`Self::links`] call rescans.
    pub fn touch(&mut self) {
        self.screen_gen = self.screen_gen.wrapping_add(1);
    }

    /// The visible URL and file links, rescanned only when the screen
    /// changed since the last call — the scan walks every visible cell,
    /// far too much to repeat on every 60fps frame of a streaming agent.
    pub fn links(&mut self) -> (Vec<crate::links::TermLink>, Vec<crate::links::FileLink>) {
        let fresh = matches!(&self.links_cache, Some((g, ..)) if *g == self.screen_gen);
        if !fresh {
            let screen = self.parser.screen();
            self.links_cache = Some((
                self.screen_gen,
                crate::links::visible_links(screen),
                crate::links::visible_file_links(screen),
            ));
        }
        let (_, links, files) = self.links_cache.as_ref().unwrap();
        (links.clone(), files.clone())
    }
}

/// Opaque UI state persisted in the daemon's DB for session restore.
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct UiState {
    pub project: Option<String>,
    pub worktree: Option<String>,
    pub session_agent: Option<String>,
    pub show_archived: bool,
    #[serde(default)]
    pub hide_local: bool,
    #[serde(default)]
    pub hide_remote: bool,
    /// Hide branch and worktree rows without non-archived agents or terminals.
    #[serde(default)]
    pub hide_empty: bool,
    /// Show only rows with a running, waiting or unseen-finished agent.
    #[serde(default)]
    pub active_only: bool,
    pub collapsed: bool,
    /// Panel widths (projects, worktrees); absent in older blobs. Kept as a
    /// Vec so blobs written when Sessions was still a third column (3 wide)
    /// keep deserializing — extras are ignored on restore.
    #[serde(default)]
    pub panel_widths: Option<Vec<u16>>,
    /// Diff modal file-list width; absent in older blobs.
    #[serde(default)]
    pub diff_files_width: Option<u16>,
    /// Agent ids that finished unseen (blue accent); absent in older blobs.
    /// Restored only for agents that still exist and are still Finished.
    #[serde(default)]
    pub unseen_finished: Vec<String>,
    /// Projects hidden from the panel via the context menu; absent in
    /// older blobs. Restored only for projects the snapshot still has.
    #[serde(default)]
    pub hidden_projects: Vec<String>,
}

/// A mouse selection over the terminal pane (drag or double-click word), in
/// pane-relative cell coordinates `(col, row)` with inclusive endpoints.
/// Nebula owns the mouse (the emulator's native shift+drag never reaches us
/// reliably — Terminal.app has no such bypass at all), so selection is
/// implemented app-side and copied to the system clipboard when it completes.
/// The highlight persists after mouse-up; it's cleared by the next click,
/// scrolling, typing into the PTY, or a resize/reattach (anything that moves
/// the content under it — the selection is in screen coordinates).
#[derive(Debug, Clone, Copy)]
pub struct TermSelection {
    pub anchor: (u16, u16),
    pub head: (u16, u16),
    /// Still being dragged (button down). Cleared on mouse-up.
    pub dragging: bool,
    /// A real selection, not just an armed click. Set once a drag leaves its
    /// starting cell (and kept if it returns), or immediately for a
    /// double-click word selection — which may be a single cell, so
    /// `anchor == head` can't be the "just a click" test.
    pub active: bool,
}

impl TermSelection {
    /// Endpoints normalized to row-major order: (start, end).
    pub fn bounds(&self) -> ((u16, u16), (u16, u16)) {
        let anchor_key = (self.anchor.1, self.anchor.0);
        let head_key = (self.head.1, self.head.0);
        if anchor_key <= head_key {
            (self.anchor, self.head)
        } else {
            (self.head, self.anchor)
        }
    }
}

/// An in-progress drag of a panel splitter.
#[derive(Debug, Clone, Copy)]
pub struct SplitterDrag {
    /// Which boundary (see `HitTarget::Splitter`).
    pub idx: usize,
    /// `boundary_x - grab column` at mouse-down, so the boundary tracks the
    /// cursor without jumping a cell depending on which border cell was
    /// grabbed.
    pub grab_offset: i32,
}

/// Mouse pointer shape the outer terminal should show, requested via the
/// xterm OSC 22 pointer-shape escape (CSS cursor names, per the kitty
/// pointer-shapes protocol). Mouse handlers record the want here; the event
/// loop emits the escape when it changes. Terminals that don't support the
/// sequence (Terminal.app) parse and drop it, so requesting is always safe.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PointerShape {
    #[default]
    Default,
    /// Horizontal-resize arrows over a draggable panel boundary.
    ColResize,
    /// The hand cursor over anything a click acts on — rows, tabs, buttons.
    Pointer,
}

impl PointerShape {
    /// The shape's name inside the OSC 22 escape.
    pub fn osc_name(self) -> &'static str {
        match self {
            PointerShape::Default => "default",
            PointerShape::ColResize => "col-resize",
            PointerShape::Pointer => "pointer",
        }
    }
}

pub struct App {
    pub tree: TrackedTree,
    pub focus: Focus,
    /// Selected row in the Projects panel — indexes `project_rows()`, which
    /// interleaves projects and their dividers.
    pub sel_project: usize,
    pub sel_worktree: usize,
    pub sel_session: usize,
    pub term: Option<AttachedTerm>,
    /// ⌘D split: a fresh shell rendered in the right half of the terminal
    /// pane, alongside whatever `term` shows on the left. `None` = no split.
    pub split_term: Option<AttachedTerm>,
    /// ⌘D pairings that survive tab switches: left-pane session → the
    /// split session opened from it. The pane itself mounts only while its
    /// owner is attached — walking to another tab/worktree/project hides
    /// it, walking back restores it. Forgotten on ⌘D-close, on either
    /// session dying, or when the split session is mounted as a main tab.
    pub split_pairs: std::collections::HashMap<SessionRef, SessionRef>,
    /// Parsers parked when a session is switched away from, so coming back
    /// can ask the daemon for a scrollback DELTA (`from_seq`) instead of
    /// replaying — and re-parsing — the session's whole 1 MiB ring on every
    /// visit. Least-recently-parked first; capped at [`TERM_CACHE_CAP`].
    pub term_cache: Vec<AttachedTerm>,
    /// Which split pane the input lock feeds: `true` = the ⌘D shell on the
    /// right, `false` = the main attachment on the left. Meaningless while
    /// `split_term` is `None`.
    pub split_focused: bool,
    /// Inner rect of the split's right pane from the last draw, so the
    /// post-draw `sync_pty_size` keeps its PTY sized to it.
    pub split_term_area: Rect,
    /// Input lock: keys forward to the attached PTY. Focusing the terminal
    /// pane alone (Tab / arrows) does NOT lock — Enter, a click, or `z` does.
    pub term_locked: bool,
    /// ⌘T: the attached terminal renders in a centered floating window
    /// instead of the terminal pane (`term_area` follows the window, so the
    /// PTY resizes to it).
    pub quick_term: bool,
    /// What ⌘T displaced, so closing the quick terminal puts the user back
    /// exactly where they were: the previously attached session (if any),
    /// the focused panel, and whether input was locked.
    pub quick_term_restore: Option<QuickTermRestore>,
    pub conn: ConnState,
    /// Hosts with a reported relay outage; cleared by a fresh screen.
    pub unavailable_relays: std::collections::HashSet<String>,
    pub hits: Vec<(Rect, HitTarget)>,
    /// Inner rect of the terminal pane from the last draw.
    pub term_area: Rect,
    pub dirty: bool,
    pub should_quit: bool,
    /// Set with `should_quit` when the hosts picker chose a destination:
    /// after teardown the binary execs `nebula ssh` at it, replacing this
    /// process with a fresh connection.
    pub pending_ssh: Option<crate::hosts::HostEntry>,
    /// Set with `should_quit` by the palette's `r · Reload nebula`: after
    /// teardown the process re-execs the binary on disk, so a freshly
    /// installed build takes over this same window (state restored via
    /// SaveUiState; the daemon and its sessions stay up).
    pub pending_reload: bool,
    pub flash: Option<String>,
    pub overlay: Option<Overlay>,
    pub show_archived: bool,
    /// View-only filters, shared across projects. False keeps old saved states visible.
    pub hide_local: bool,
    pub hide_remote: bool,
    /// Show only rows with non-archived agents or terminals when true.
    pub hide_empty: bool,
    /// Show only rows with a running, waiting or unseen-finished (blue) agent.
    pub active_only: bool,
    /// Sidebars collapsed (z) — terminal takes the full width.
    pub collapsed: bool,
    pub view_tab: ViewTab,
    /// RAG notes per project, read off-loop when the RAG tab shows it.
    pub rag: HashMap<ProjectId, crate::rag_view::RagList>,
    pub rag_inflight: HashSet<ProjectId>,
    /// Selected row of the RAG view's note list.
    pub rag_sel: usize,
    /// Where off-loop RAG reads answer; None under test (tests seed `rag`).
    pub rag_tx: Option<tokio::sync::mpsc::UnboundedSender<(ProjectId, crate::rag_view::RagList)>>,
    pub next_req_id: u64,
    pub pending: HashMap<u64, PendingIntent>,
    /// Session created by us, awaiting its upsert to fix the selection.
    pub select_when_seen: Option<SessionRef>,
    /// A divider we asked to move, awaiting the upsert that lands it on
    /// this project (`true` = its leading divider) so the selection can
    /// follow it there.
    pub select_divider_when_seen: Option<(ProjectId, bool)>,
    /// Worktree created by us, awaiting its upsert to fix the selection.
    pub select_worktree_when_seen: Option<WorktreeId>,
    /// Branch captured when a session picker/resolution starts, retained until spawn.
    pub session_creation_branches: HashMap<WorktreeId, String>,
    /// Project added by `nebula open`, awaiting its upsert to land the
    /// selection on it.
    pub select_project_when_seen: Option<ProjectId>,
    /// What `nebula open` named: the first snapshot lands on it, then
    /// clears.
    pub open_at: Option<OpenAt>,
    /// A `nebula open --session` landing in flight.
    pub open_session: Option<OpenSession>,
    /// Note created by us, awaiting its upsert to land the modal's cursor.
    pub select_note_when_seen: Option<NoteId>,
    /// Todo created by us, awaiting its upsert to land the modal's cursor.
    pub select_todo_when_seen: Option<TodoId>,
    /// Link created by us, awaiting its upsert to land the panel cursor on
    /// the new row.
    pub select_link_when_seen: Option<LinkId>,
    /// Last selected worktree per project — switching back to a project
    /// returns to the worktree the user left it on.
    pub last_worktree_for_project: HashMap<ProjectId, WorktreeId>,
    /// Last selected session per project, including sessions parked on branches.
    pub last_session_for_project: HashMap<ProjectId, SessionRef>,
    /// Last selected session per worktree — switching back to a worktree
    /// re-shows the session the user left it on.
    pub last_session_for_worktree: HashMap<WorktreeId, SessionRef>,
    /// Wheel scroll of the Projects column's SESSIONS section (rows to
    /// skip from the top). The section has no cursor, so this is real
    /// state; the draw clamps it to the list.
    pub global_sessions_scroll: usize,
    /// Standing keep-warm: when to next re-assert the selected worktree's
    /// warm default-spec Claude session, so one is always ready to adopt.
    /// Re-armed after every send; disarmed when nothing is selected.
    pub next_keepwarm: Option<std::time::Instant>,
    /// Mouse drag-selection over the terminal pane, if any.
    pub term_selection: Option<TermSelection>,
    /// Last left-click on the terminal pane (time + pane-relative cell), for
    /// double-click detection.
    pub last_term_click: Option<(std::time::Instant, (u16, u16))>,
    /// Last left-click on a session row (time + session), for double-click
    /// attach detection (a single click only selects the row).
    pub last_session_click: Option<(std::time::Instant, RowKey)>,
    /// URLs detected on the visible screen during the last draw; hit-tested
    /// on ⌥click and underlined by the renderer.
    pub term_links: Vec<crate::links::TermLink>,
    /// File paths detected on the visible screen during the last draw;
    /// ⌥click opens them in the editor modal.
    pub term_file_links: Vec<crate::links::FileLink>,
    /// Widths of the Projects / Worktrees / Sessions panels; the terminal
    /// pane takes the remainder.
    pub panel_widths: [u16; 2],
    /// Widths as the user last dragged them. `normalize_panel_widths` re-fits
    /// `panel_widths` from these on every draw, so a temporarily narrow
    /// window (split screen, tiling) doesn't permanently lose the layout —
    /// growing back restores it.
    pub desired_panel_widths: [u16; 2],
    /// File-list width of the diff modal, remembered across opens.
    pub diff_files_width: u16,
    /// Selected tab of the settings modal, remembered across opens.
    pub settings_tab: usize,
    /// Cursor row of the settings modal, one per tab, remembered across
    /// opens so switching tabs and coming back lands where you left.
    pub settings_selected: Vec<usize>,
    /// Hotkeys as the panels dispatch them: `config.keymap()`, cached here
    /// because a keymap lookup happens on every single key press. The
    /// event loop refreshes it at startup and whenever a binding changes.
    pub keymap: crate::keymap::Keymap,
    /// In-progress splitter drag, if any.
    pub splitter_drag: Option<SplitterDrag>,
    /// Main-screen splitter under the mouse (a drag counts), highlighting
    /// that boundary's grip. Only ever set in terminals that report plain
    /// mouse motion; elsewhere the grip just stays in its resting shade.
    pub hover_splitter: Option<usize>,
    /// Pointer shape the outer terminal should currently show (OSC 22).
    pub pointer_shape: PointerShape,
    /// Body rect (everything above the footer) from the last draw; bounds
    /// splitter drags.
    pub body_area: Rect,
    /// Short machine hostname, shown at the far left of the footer.
    pub hostname: String,
    /// Running inside an ssh session (SSH_CONNECTION/SSH_TTY) — the footer
    /// colors the hostname as a remote warning.
    pub is_remote: bool,
    /// Active color theme. From config (`theme`); the event loop refreshes
    /// it when the setting changes.
    pub theme: crate::theme::Theme,
    /// Embedded editor modal (find-in-files Enter), above every overlay.
    pub vim: Option<crate::vim_term::VimTerm>,
    /// Where editor reader threads send output; the main loop installs it.
    pub vim_tx: Option<tokio::sync::mpsc::UnboundedSender<crate::vim_term::VimEvent>>,
    /// Stamp for the current editor spawn, so a closed editor's buffered
    /// events can't touch its successor.
    pub vim_generation: u64,
    /// Changed-file count of the selected worktree's checkout (staged +
    /// unstaged + untracked), the worktree panel's bottom badge. Keyed by
    /// worktree so a selection change can't show another checkout's count;
    /// the inner `None` means the checkout wasn't readable. The event loop
    /// refreshes it on a slow poll and before drawing a changed selection.
    pub git_changes: Option<(WorktreeId, Option<usize>)>,
    /// A changed-file read is running off-loop; don't stack another. The
    /// answer lands on the event loop's git channel.
    pub git_inflight: bool,
    /// The selected project's local branches, keyed by project so a
    /// selection change can't show another repo's list. Read off-loop on
    /// the git poll (and after branch ops) — the draw path only filters
    /// this cache, it never runs git.
    pub branch_list: Option<(ProjectId, Vec<crate::branches::LocalBranch>)>,
    /// The last branch listing of every project visited this session, so
    /// the panel's rows keep their slots across a project switch while the
    /// fresh listing is still a poll away.
    pub seen_branch_lists: HashMap<ProjectId, Vec<crate::branches::LocalBranch>>,
    /// A branch listing is running off-loop; don't stack another.
    pub branch_inflight: bool,
    /// Where off-loop branch listings and `git branch` ops send their
    /// answers; the main loop installs it (None under test = run sync).
    pub branch_tx: Option<tokio::sync::mpsc::UnboundedSender<crate::event_loop::BranchEvent>>,
    /// The PROJECTS header's local-model switch.
    pub local_model: crate::local_model::Switch,
    /// What `gh pr view` last said about each worktree's branch: `Some(pr)`
    /// when one exists, `None` when the lookup came back empty (no PR, no
    /// `gh`, no remote). A missing key means "not looked up yet". An empty
    /// answer is re-asked on a backing-off timer (`pr_recheck`), since the
    /// PR a session opens appears well after the first lookup; a found one
    /// is final.
    pub pull_requests: HashMap<WorktreeId, Option<PullRequest>>,
    /// How far the user has read into each pull request's conversation,
    /// keyed by PR URL — the daemon's `pr_seen` rows, plus whatever this
    /// session has marked since. What's newer than the mark is what the
    /// row's unread badge counts.
    pub pr_seen: HashMap<String, String>,
    /// Worktrees with a lookup in flight, so a repaint can't stack a second
    /// `gh` process on the first.
    pub pr_inflight: std::collections::HashSet<WorktreeId>,
    /// When to ask `gh` about a worktree again, and the step that produced
    /// that deadline: a steady beat once its pull request is known (so the
    /// unread-comment count keeps up), a doubling backoff while it isn't.
    /// Switching into a worktree drops its entry, so arriving somewhere
    /// always asks again promptly.
    pub pr_recheck: HashMap<WorktreeId, (std::time::Instant, std::time::Duration)>,
    /// Latest daemon metrics reading (daemon + per-session process trees),
    /// for the footer's memory/session readout. Refreshed on a slow poll;
    /// the metrics modal shares the same replies at a faster cadence.
    pub last_metrics: Option<nebula_core::MetricsSnapshot>,
    /// This TUI process's own RSS, sampled alongside each metrics request
    /// (the daemon can't see us).
    pub client_rss_bytes: u64,
    /// Launch instant; the first-run splash animation and the status-sweep
    /// text animation are pure functions of time elapsed since this. (The
    /// N-key splash preview resets it to restart the fade-in — the sweep
    /// isn't visible under the splash, so the phase jump never shows.)
    pub splash_epoch: std::time::Instant,
    /// Splash summoned on demand (N) with a populated tree; any key
    /// dismisses it.
    pub splash_preview: bool,
    /// The `animations` setting: master switch for the status-text sweep
    /// and the splash's motion (off = fewer repaints). Mirrors the config,
    /// refreshed at startup and when the settings overlay applies a change.
    pub animations: bool,
    /// The `focus_tint` setting: paints the focused panel's background
    /// with a faint accent tint. Off by default; mirrors the config,
    /// refreshed at startup and when the settings overlay applies a change.
    pub focus_tint: bool,
    /// Whether the terminal window has focus, tracked from crossterm's
    /// focus-change events. Defaults to true so terminals that never
    /// report focus behave as before (never notify).
    pub window_focused: bool,
    /// The `notifications` setting: post a macOS notification when a
    /// status flip needs the user while the window isn't focused.
    /// Mirrors the config, refreshed at startup and when the settings
    /// overlay applies a change.
    pub notifications: bool,
    /// When each agent last posted a notification, so a flapping status
    /// can't spam the notification center (30s cooldown per agent).
    pub notified_at: HashMap<AgentId, std::time::Instant>,
    /// Desktop notifications waiting to ride the output stream as OSC 777
    /// (`(title, body)` pairs); the event loop drains and emits them. Used
    /// when the host terminal posts its own notifications (Ghostty) —
    /// macOS silently drops `osascript` toasts on most setups.
    pub notify_queue: Vec<(String, String)>,
    /// Sessions that finished while the user was attached elsewhere (or
    /// nowhere): rendered with the blue "unseen" accent until the user
    /// attaches to ANY session on the same worktree, which marks the whole
    /// worktree seen at once. Persisted in `UiState` across restarts.
    pub unseen_finished: HashSet<AgentId>,
    /// Unseen marks restore from the persisted blob only once per process:
    /// reconnect snapshots re-run `restore_ui_state`, and the stale quit-time
    /// blob must not resurrect marks the user already cleared by visiting.
    pub unseen_restored: bool,
    /// The memoized panel projection — see [`App::projection`].
    panel_cache: std::cell::RefCell<Option<std::rc::Rc<PanelProjection>>>,
}

impl Default for App {
    fn default() -> Self {
        Self::new()
    }
}

impl App {
    pub fn new() -> Self {
        Self {
            tree: TrackedTree::default(),
            focus: Focus::Projects,
            sel_project: 0,
            sel_worktree: 0,
            sel_session: 0,
            term: None,
            split_term: None,
            split_pairs: std::collections::HashMap::new(),
            term_cache: Vec::new(),
            split_focused: false,
            split_term_area: Rect::default(),
            term_locked: false,
            quick_term: false,
            quick_term_restore: None,
            conn: ConnState::Disconnected,
            unavailable_relays: std::collections::HashSet::new(),
            hits: Vec::new(),
            term_area: Rect::default(),
            dirty: true,
            should_quit: false,
            pending_ssh: None,
            pending_reload: false,
            flash: None,
            overlay: None,
            show_archived: false,
            hide_local: false,
            hide_remote: false,
            hide_empty: false,
            active_only: false,
            collapsed: false,
            view_tab: ViewTab::Code,
            rag: HashMap::new(),
            rag_inflight: HashSet::new(),
            rag_sel: 0,
            rag_tx: None,
            next_req_id: 1,
            pending: HashMap::new(),
            select_when_seen: None,
            select_divider_when_seen: None,
            select_worktree_when_seen: None,
            session_creation_branches: HashMap::new(),
            select_project_when_seen: None,
            open_at: None,
            open_session: None,
            select_note_when_seen: None,
            select_todo_when_seen: None,
            select_link_when_seen: None,
            last_worktree_for_project: HashMap::new(),
            last_session_for_project: HashMap::new(),
            last_session_for_worktree: HashMap::new(),
            global_sessions_scroll: 0,
            next_keepwarm: None,
            term_selection: None,
            last_term_click: None,
            last_session_click: None,
            term_links: Vec::new(),
            term_file_links: Vec::new(),
            panel_widths: DEFAULT_PANEL_WIDTHS,
            desired_panel_widths: DEFAULT_PANEL_WIDTHS,
            diff_files_width: DEFAULT_DIFF_FILES_W,
            settings_tab: 0,
            settings_selected: vec![0; crate::config::tab_count()],
            keymap: crate::keymap::Keymap::default(),
            splitter_drag: None,
            hover_splitter: None,
            pointer_shape: PointerShape::default(),
            body_area: Rect::default(),
            hostname: nebula_core::host::hostname(),
            is_remote: nebula_core::host::is_remote_session(),
            theme: crate::theme::Theme::default(),
            vim: None,
            vim_tx: None,
            vim_generation: 0,
            git_changes: None,
            git_inflight: false,
            branch_list: None,
            seen_branch_lists: HashMap::new(),
            branch_inflight: false,
            branch_tx: None,
            local_model: Default::default(),
            pull_requests: HashMap::new(),
            pr_seen: HashMap::new(),
            pr_inflight: std::collections::HashSet::new(),
            pr_recheck: HashMap::new(),
            last_metrics: None,
            client_rss_bytes: 0,
            splash_epoch: std::time::Instant::now(),
            splash_preview: false,
            animations: true,
            focus_tint: false,
            window_focused: true,
            notifications: true,
            notified_at: HashMap::new(),
            notify_queue: Vec::new(),
            unseen_finished: HashSet::new(),
            unseen_restored: false,
            panel_cache: Default::default(),
        }
    }

    /// Remembered cursor row for a settings tab, clamped to what that tab
    /// currently holds.
    pub fn settings_row(&self, tab: usize) -> usize {
        self.settings_selected
            .get(tab)
            .copied()
            .unwrap_or(0)
            .min(crate::config::tab_len(tab).saturating_sub(1))
    }

    pub fn remember_settings_row(&mut self, tab: usize, row: usize) {
        if self.settings_selected.len() < crate::config::tab_count() {
            self.settings_selected.resize(crate::config::tab_count(), 0);
        }
        if let Some(slot) = self.settings_selected.get_mut(tab) {
            *slot = row;
        }
    }

    /// Remote host owning this session, resolved through the project tree.
    pub fn attached_session_host(&self, session: &SessionRef) -> Option<&str> {
        let worktree = self.worktree_of_sref(session)?;
        let worktree = self.tree.worktrees.iter().find(|w| w.id == worktree)?;
        self.tree
            .projects
            .iter()
            .find(|p| p.id == worktree.project_id)?
            .host
            .as_deref()
    }

    /// Persistent recovery text for a remote pane awaiting a fresh screen.
    pub fn relay_pane_notice(&self, term: &AttachedTerm) -> Option<String> {
        let host = self.attached_session_host(&term.sref)?;
        // A normal reconnect must not cover the cached frame/compact preview.
        if (term.has_content || term.attach_preview.is_some())
            && !self.unavailable_relays.contains(host)
        {
            return None;
        }
        let since = term.awaiting_snapshot?;
        let state =
            if term.attach_attempts >= 3 && since.elapsed() >= std::time::Duration::from_secs(10) {
                "unavailable"
            } else if self.unavailable_relays.contains(host) {
                "reconnecting"
            } else {
                "connecting"
            };
        Some(format!("{host}: {state} — Ctrl+R to retry"))
    }
    /// The worktree a session lives on, resolved through the tree.
    pub fn worktree_of_sref(&self, sref: &SessionRef) -> Option<WorktreeId> {
        match sref {
            SessionRef::Agent(id) => self
                .tree
                .agents
                .iter()
                .find(|a| &a.id == id)
                .map(|a| a.worktree_id.clone()),
            SessionRef::Terminal(id) => self
                .tree
                .terminals
                .iter()
                .find(|t| &t.id == id)
                .map(|t| t.worktree_id.clone()),
        }
    }

    /// Entering a session drops its blue unseen-finished accent.
    pub fn mark_session_seen(&mut self, sref: &SessionRef) {
        if let SessionRef::Agent(id) = sref {
            if self.unseen_finished.remove(id) {
                self.dirty = true;
            }
        }
    }

    /// The splash is what the body is showing: only when summoned with N
    /// (and the panels aren't collapsed away). An empty workspace no longer
    /// opens on it — the panels always show, so projects can be added right
    /// there. True whether it's animating or drawn as a still frame, so the
    /// footer can key its hints off it.
    pub fn splash_showing(&self) -> bool {
        !self.collapsed && self.splash_preview
    }

    /// The animated splash is on screen and should be ticking: nothing in
    /// the tree yet (first run) or summoned with N, panels not collapsed,
    /// no editor modal covering the body, animations enabled (off, the
    /// splash still draws — as a still frame).
    pub fn splash_active(&self) -> bool {
        self.animations && self.splash_showing() && self.vim.is_none()
    }

    /// Some sidebar row is showing a running (yellow) or needs-feedback
    /// (red) status, so its text sweep should be ticking. Any live agent in
    /// one of those states surfaces somewhere — its own row, or a worktree /
    /// project rollup — unless the panels are hidden (collapsed, editor
    /// modal, splash) or animations are switched off.
    pub fn status_anim_active(&self) -> bool {
        self.animations
            && !self.collapsed
            && self.vim.is_none()
            && !self.splash_active()
            && self.tree.agents.iter().any(|a| {
                !a.archived && matches!(a.status, AgentStatus::Running | AgentStatus::NeedsFeedback)
            })
    }

    /// Frame counter for the status-sweep text animation — a pure function
    /// of elapsed time (same model as the splash), so a missed tick just
    /// skips ahead instead of stuttering.
    pub fn sweep_phase(&self) -> usize {
        (self.splash_epoch.elapsed().as_millis() / SWEEP_FRAME.as_millis()) as usize
    }

    /// Screen x of splitter `idx` — the column where the panel to its right
    /// starts (prefix sum of panel widths).
    pub fn splitter_x(&self, idx: usize) -> u16 {
        self.panel_widths[..=idx].iter().sum()
    }

    /// Move splitter `idx` so its boundary lands at `boundary_x`, clamped so
    /// the panel keeps `MIN_PANEL_W` and the terminal pane keeps `MIN_TERM_W`.
    pub fn set_splitter(&mut self, idx: usize, boundary_x: i32, body_w: u16) {
        let left: u16 = self.panel_widths[..idx].iter().sum();
        let fixed_right: u16 = self.panel_widths[idx + 1..].iter().sum();
        let max = body_w.saturating_sub(left + fixed_right + MIN_TERM_W);
        if max < MIN_PANEL_W {
            return; // terminal too small to honor the minimums
        }
        let want = boundary_x.max(0) as u16;
        self.panel_widths[idx] = want.saturating_sub(left).clamp(MIN_PANEL_W, max);
        self.desired_panel_widths[idx] = self.panel_widths[idx];
    }

    /// Re-fit panel widths from the user's desired widths to the current
    /// body width, shrinking the rightmost panel first, each floored at
    /// `MIN_PANEL_W`. Keeps the terminal pane at `MIN_TERM_W` whenever the
    /// screen allows it at all. Starting from `desired_panel_widths` each
    /// time means a shrink is never permanent: the layout springs back when
    /// the window regains its width.
    pub fn normalize_panel_widths(&mut self, body_w: u16) {
        self.panel_widths = self.desired_panel_widths;
        let budget = body_w.saturating_sub(MIN_TERM_W);
        for i in (0..2).rev() {
            let others: u16 = self
                .panel_widths
                .iter()
                .enumerate()
                .filter(|(j, _)| *j != i)
                .map(|(_, w)| *w)
                .sum();
            let max = budget.saturating_sub(others);
            self.panel_widths[i] = self.panel_widths[i].clamp(MIN_PANEL_W, max.max(MIN_PANEL_W));
        }
    }

    pub fn alloc_req_id(&mut self, intent: PendingIntent) -> u64 {
        let id = self.next_req_id;
        self.next_req_id += 1;
        self.pending.insert(id, intent);
        id
    }

    /// Projects panel rows in display order: the leading divider (when
    /// present), then each project with its divider directly below it.
    /// Scoped to the open workspace — rows index the FULL `tree.projects`
    /// list but other workspaces' projects get no row.
    pub fn project_rows(&self) -> Vec<ProjectRow> {
        let mut rows = Vec::with_capacity(self.tree.projects.len() + 1);
        let mut first = true;
        for (i, p) in self.tree.projects.iter().enumerate() {
            if !self.tree.is_listed(p) {
                continue;
            }
            if first && p.divider_before {
                rows.push(ProjectRow::Divider {
                    project: i,
                    before: true,
                });
            }
            first = false;
            rows.push(ProjectRow::Project(i));
            if p.divider_after {
                rows.push(ProjectRow::Divider {
                    project: i,
                    before: false,
                });
            }
        }
        rows
    }

    /// Is the Projects-panel selection sitting on a divider row? The
    /// Worktrees/Sessions panels and the terminal pane blank their content
    /// while it is — a separator has nothing underneath it to show.
    pub fn divider_focused(&self) -> bool {
        matches!(
            self.selected_project_row(),
            Some(ProjectRow::Divider { .. })
        )
    }

    pub fn selected_project_row(&self) -> Option<ProjectRow> {
        self.project_rows().get(self.sel_project).copied()
    }

    /// The project giving the current selection its context. Selecting a
    /// divider keeps the context of the project it hangs below, so the
    /// Worktrees/Sessions panels stay put while walking the list.
    pub fn selected_project(&self) -> Option<&Project> {
        let row = self.selected_project_row()?;
        self.tree.projects.get(row.project_index())
    }

    /// The ssh host a worktree's project lives on; None = this machine.
    pub fn worktree_host(&self, id: &WorktreeId) -> Option<&str> {
        let w = self.tree.worktrees.iter().find(|w| &w.id == id)?;
        self.tree
            .projects
            .iter()
            .find(|p| p.id == w.project_id)?
            .host
            .as_deref()
    }

    /// The ssh host a session runs on (via its worktree's project); None
    /// for local sessions and links.
    pub fn session_host(&self, row: &SessionRow) -> Option<&str> {
        let worktree = match row {
            SessionRow::Agent(a) => &a.worktree_id,
            SessionRow::Terminal(t) => &t.worktree_id,
            SessionRow::Link(_) => return None,
        };
        self.worktree_host(worktree)
    }

    /// The checkout ids whose sessions belong on this row.
    pub fn worktree_family(&self, id: &WorktreeId) -> Vec<WorktreeId> {
        self.tree.worktree_family(id)
    }

    /// Resolve a session jump to its actual checkout, including remote twins.
    pub fn listed_worktree_for(&self, id: &WorktreeId) -> Option<WorktreeId> {
        self.listed_project_for(id).map(|_| id.clone())
    }

    /// The Projects-panel row under which worktree `id` is listed: its own
    /// project when that is listed, else the local twin absorbing it.
    pub fn listed_project_for(&self, id: &WorktreeId) -> Option<ProjectId> {
        let w = self.tree.worktrees.iter().find(|w| &w.id == id)?;
        let project = self.tree.projects.iter().find(|p| p.id == w.project_id)?;
        if self.tree.is_listed(project) {
            return Some(project.id.clone());
        }
        self.tree
            .projects
            .iter()
            .find(|q| {
                q.host.is_none()
                    && q.name == project.name
                    && q.workspace_id == project.workspace_id
                    && self.tree.is_listed(q)
            })
            .map(|q| q.id.clone())
    }

    /// Push every remote checkout path into the process-wide host map so
    /// the git-backed panels reach the right machine. Called whenever the
    /// tree's projects or worktrees change.
    pub fn sync_remote_hosts(&self) {
        let entries = self.tree.projects.iter().filter_map(|p| {
            let host = p.host.clone()?;
            let mut paths = vec![p.repo_path.clone()];
            paths.extend(
                self.tree
                    .worktrees
                    .iter()
                    .filter(|w| w.project_id == p.id)
                    .map(|w| w.path.clone()),
            );
            Some(paths.into_iter().map(move |path| (path, host.clone())))
        });
        nebula_core::remote::replace_all(entries.flatten());
    }

    /// Index into `visible_worktrees()`.
    pub fn selected_worktree_index(&self) -> Option<usize> {
        Some(self.sel_worktree)
    }

    /// Panel index of worktree `id`'s row.
    pub fn worktree_row_index(&self, id: &WorktreeId) -> Option<usize> {
        self.projection()
            .entries
            .iter()
            .position(|entry| matches!(&entry.row, PanelRow::Worktree(w) if w == id))
    }

    pub fn selected_worktree(&self) -> Option<&Worktree> {
        match self.selected_panel_row()? {
            PanelRow::Worktree(id) => self.worktree_by_id(&id),
            PanelRow::Branch(_) => None,
        }
    }

    /// The cursor's row as a view source, resolving a branch row's tip with
    /// git. `Err` is the flash: nothing selected, a twin's branch on another
    /// host, an unreachable repository, or a branch that no longer exists.
    pub fn selected_view_source(&self) -> Result<ViewSource, String> {
        let no_selection = || "no worktree selected".to_string();
        let entry = self
            .projection()
            .entries
            .get(self.sel_worktree)
            .cloned()
            .ok_or_else(no_selection)?;
        let row = match entry.row {
            PanelRow::Worktree(id) => self.worktree_view_source(&id).ok_or_else(no_selection)?,
            PanelRow::Branch(name) => {
                let project = self.selected_project().ok_or_else(no_selection)?;
                if let Some(host) = self.remote_twin_host(project, &name) {
                    return Err(format!("{name} is a branch on {host} — open it there"));
                }
                if let Some(msg) = crate::event_loop::checkout_unreachable(&project.repo_path) {
                    return Err(msg);
                }
                ViewSource {
                    source: crate::git_diff::Source::branch_tip(&project.repo_path, &name)?,
                    branch: name,
                    base: entry.base,
                    primary: self
                        .tree
                        .worktrees
                        .iter()
                        .find(|w| w.project_id == project.id && w.is_main)
                        .map(|w| w.branch.clone()),
                    worktree: None,
                }
            }
        };
        if let Some(msg) = crate::event_loop::checkout_unreachable(row.source.dir()) {
            return Err(msg);
        }
        Ok(row)
    }

    fn remote_twin_host(&self, project: &Project, name: &str) -> Option<String> {
        let owner = self.branch_owner(project, name);
        if owner == project.id {
            return None;
        }
        self.tree
            .projects
            .iter()
            .find(|p| p.id == owner)
            .and_then(|p| p.host.clone())
    }

    fn branch_owner(&self, project: &Project, name: &str) -> ProjectId {
        if self.lists_own_branch(project, name) {
            return project.id.clone();
        }
        self.twin_parked_on(project, name)
            .unwrap_or_else(|| project.id.clone())
    }

    fn lists_own_branch(&self, project: &Project, name: &str) -> bool {
        self.project_host_visible(&project.id)
            && self
                .branch_listing(&project.id)
                .is_some_and(|list| list.iter().any(|b| b.name == name))
    }

    fn twin_parked_on(&self, project: &Project, name: &str) -> Option<ProjectId> {
        let owners: Vec<ProjectId> = self
            .sessions_for_panel_row(&PanelRow::Branch(name.to_string()))
            .iter()
            .filter_map(|session| match session {
                SessionRow::Agent(agent) => Some(self.tree.agent_home(agent)),
                SessionRow::Terminal(terminal) => Some(self.tree.terminal_home(terminal)),
                SessionRow::Link(_) => None,
            })
            .filter_map(|home| match home {
                SessionHome::Branch(owner, _) => Some(owner),
                SessionHome::Worktree(_) => None,
            })
            .collect();
        if owners.contains(&project.id) {
            return None;
        }
        self.tree
            .projects
            .iter()
            .find(|p| owners.contains(&p.id))
            .map(|p| p.id.clone())
    }

    pub fn selected_branch_target(&self) -> Option<(ProjectId, String)> {
        let project = self.selected_project()?;
        let name = self.selected_branch_row()?;
        Some((self.branch_owner(project, &name), name))
    }

    pub fn parked_branch(&self, sref: &SessionRef) -> Option<(ProjectId, String)> {
        match self.session_home_of(sref)? {
            SessionHome::Branch(project, branch) => Some((project, branch)),
            SessionHome::Worktree(_) => None,
        }
    }

    pub fn parked_placeholder_branch(&self) -> Option<String> {
        if self.quick_term {
            return None;
        }
        let sref = self.selected_session_row()?.sref()?;
        if self.term.as_ref().is_some_and(|t| t.sref == sref) {
            return None;
        }
        self.parked_branch(&sref).map(|(_, branch)| branch)
    }

    fn session_home_of(&self, sref: &SessionRef) -> Option<SessionHome> {
        match sref {
            SessionRef::Agent(id) => self
                .tree
                .agents
                .iter()
                .find(|a| &a.id == id)
                .map(|a| self.tree.agent_home(a)),
            SessionRef::Terminal(id) => self
                .tree
                .terminals
                .iter()
                .find(|t| &t.id == id)
                .map(|t| self.tree.terminal_home(t)),
        }
    }

    fn branch_listing(&self, project: &ProjectId) -> Option<&Vec<crate::branches::LocalBranch>> {
        match &self.branch_list {
            Some((id, list)) if id == project => Some(list),
            _ => self.seen_branch_lists.get(project),
        }
    }

    /// `None` once checkout `id` has left the tree.
    pub fn worktree_view_source(&self, id: &WorktreeId) -> Option<ViewSource> {
        let worktree = self.worktree_by_id(id)?;
        Some(ViewSource {
            source: crate::git_diff::Source::Checkout(worktree.path.clone()),
            branch: worktree.branch.clone(),
            base: worktree.created_from.clone(),
            primary: None,
            worktree: Some(id.clone()),
        })
    }

    /// The cached changed-file count when it belongs to the selected
    /// worktree; `None` while unknown or the checkout is unreadable.
    pub fn selected_worktree_changes(&self) -> Option<usize> {
        let wt = self.selected_worktree()?;
        match &self.git_changes {
            Some((id, count)) if *id == wt.id => *count,
            _ => None,
        }
    }

    /// Does the cache describe a different worktree than the selection?
    /// The event loop refreshes before drawing when it does, so the badge
    /// never lags a j/k by a poll interval.
    pub fn git_changes_stale(&self) -> bool {
        self.git_changes.as_ref().map(|(id, _)| id) != self.selected_worktree().map(|w| &w.id)
    }

    /// The full row list the panel shows — `sel_session` indexes this.
    pub fn visible_session_rows(&self) -> Vec<SessionRow> {
        let Some(home) = self.selected_home() else {
            return vec![];
        };
        self.session_rows_for_home(&home, self.show_archived)
            .into_iter()
            .map(|(row, _)| row)
            .collect()
    }

    /// The compact session sub-list for a worktree row. It uses the same
    /// ordering and row kinds as [`Self::visible_session_rows`], but never
    /// includes archived agents.
    pub fn worktree_session_rows(&self, worktree: &WorktreeId) -> Vec<SessionRow> {
        self.session_rows_for_home(&SessionHome::Worktree(worktree.clone()), false)
            .into_iter()
            .map(|(row, _)| row)
            .collect()
    }

    /// Each row with its spawn-nest depth; terminals and links sit at 0.
    fn session_rows_for_home(
        &self,
        home: &SessionHome,
        show_archived: bool,
    ) -> Vec<(SessionRow, usize)> {
        let agents = self.sessions_for_home(home, show_archived);
        let (pinned, unpinned, _) = self.session_group_counts_for_home(home);
        let active = (pinned + unpinned).min(agents.len());
        let mut rows: Vec<(SessionRow, usize)> = agents[..active]
            .iter()
            .cloned()
            .map(|(a, depth)| (SessionRow::Agent(a), depth))
            .collect();
        rows.extend(
            self.terminals_for_home(home)
                .into_iter()
                .map(|t| (SessionRow::Terminal(t), 0)),
        );
        rows.extend(
            self.links_for_home(home)
                .into_iter()
                .map(|l| (SessionRow::Link(l), 0)),
        );
        rows.extend(
            agents[active..]
                .iter()
                .cloned()
                .map(|(a, depth)| (SessionRow::Agent(a), depth)),
        );
        // The ⌘D split's session is a normal row/tab like any other — it's
        // an independent session that happens to render in the right pane.
        // `attach` guards the one hazard: selecting its row focuses the
        // split instead of mounting the same PTY in both halves.
        rows
    }

    /// Park a parser for a session we are leaving, so the next visit can
    /// resume it from `end_seq`. Exited sessions and not-yet-attached preview
    /// requests are never parked: neither has resumable live parser state.
    pub fn park_term(&mut self, term: AttachedTerm) {
        if term.exited || term.preview_request.is_some() {
            self.drop_cached_term(&term.sref);
            return;
        }
        self.term_cache.retain(|t| t.sref != term.sref);
        self.term_cache.push(term);
        while self.term_cache.len() > TERM_CACHE_CAP {
            self.term_cache.remove(0);
        }
    }

    /// Take back a parked parser, but only when it was parked at the size
    /// the pane has now: feeding a delta produced at another grid size into
    /// a resized parser garbles the screen, so a size change falls back to a
    /// full replay.
    pub fn take_cached_term(
        &mut self,
        sref: &SessionRef,
        cols: u16,
        rows: u16,
    ) -> Option<AttachedTerm> {
        let i = self
            .term_cache
            .iter()
            .position(|t| &t.sref == sref && t.cols == cols && t.rows == rows)?;
        Some(self.term_cache.remove(i))
    }

    /// Forget a session's parked parser — it exited, was closed, or its
    /// worktree went away.
    pub fn drop_cached_term(&mut self, sref: &SessionRef) {
        self.term_cache.retain(|t| &t.sref != sref);
    }

    /// Drop parked parsers whose session no longer exists in the tree —
    /// covers every removal cascade (agent, terminal, worktree, project) in
    /// one place.
    pub fn prune_term_cache(&mut self) {
        let tree = &self.tree;
        self.term_cache.retain(|t| match &t.sref {
            SessionRef::Agent(id) => tree.agents.iter().any(|a| &a.id == id),
            SessionRef::Terminal(id) => tree.terminals.iter().any(|x| &x.id == id),
        });
    }

    /// The selected worktree's LINKS group: the pull request on its branch
    /// first (however it got there), then the saved links in list order.
    /// A saved link that *is* the pull request is shown once, as the
    /// pull-request row — a duplicate would just be the same destination
    /// twice.
    pub fn visible_links(&self) -> Vec<LinkRow> {
        let Some(worktree) = self.selected_worktree() else {
            return vec![];
        };
        self.links_for_worktree(&worktree.id)
    }

    /// Links hang off checkouts; a branch row has none.
    fn links_for_home(&self, home: &SessionHome) -> Vec<LinkRow> {
        match home {
            SessionHome::Worktree(id) => self.links_for_worktree(id),
            SessionHome::Branch(..) => vec![],
        }
    }

    fn links_for_worktree(&self, worktree: &WorktreeId) -> Vec<LinkRow> {
        let saved: Vec<&Link> = self
            .tree
            .links
            .iter()
            .filter(|l| &l.worktree_id == worktree)
            .collect();
        let pr = self.pull_requests.get(worktree).cloned().flatten();
        let matched = pr
            .as_ref()
            .and_then(|p| saved.iter().position(|l| l.url == p.url));
        let mut rows: Vec<LinkRow> = Vec::new();
        match (&pr, matched) {
            (Some(pr), Some(i)) => rows.push(LinkRow::Saved {
                link: saved[i].clone(),
                pr: Some(pr.clone()),
            }),
            (Some(pr), None) => rows.push(LinkRow::PullRequest(pr.clone())),
            (None, _) => {}
        }
        for (i, link) in saved.iter().enumerate() {
            if Some(i) != matched {
                rows.push(LinkRow::Saved {
                    link: (*link).clone(),
                    pr: None,
                });
            }
        }
        rows
    }

    /// The link row under the cursor, when the cursor is on one.
    pub fn selected_link(&self) -> Option<LinkRow> {
        match self.selected_session_row() {
            Some(SessionRow::Link(l)) => Some(l),
            _ => None,
        }
    }

    pub fn selected_session_row(&self) -> Option<SessionRow> {
        self.visible_session_rows()
            .into_iter()
            .nth(self.sel_session)
    }

    /// The selected row's agent, when it is one (terminal rows return None).
    pub fn selected_session(&self) -> Option<Agent> {
        match self.selected_session_row() {
            Some(SessionRow::Agent(a)) => Some(a),
            _ => None,
        }
    }

    /// Shell terminals of the selected row, in tree order.
    pub fn visible_terminals(&self) -> Vec<TerminalTab> {
        let Some(home) = self.selected_home() else {
            return vec![];
        };
        self.terminals_for_home(&home)
    }

    fn terminals_for_home(&self, home: &SessionHome) -> Vec<TerminalTab> {
        self.terminals_listed(&self.projection().homes, home)
            .into_iter()
            .cloned()
            .collect()
    }

    /// Does the row for `home` list a session whose own home is
    /// `session_home`? A checkout row lists only its own host's sessions;
    /// a checkout-less branch row lists parked sessions across twins.
    ///
    /// The per-agent reference definition. The panels answer it through
    /// the projection's `HomeIndex`; tests hold the two to the same answer.
    #[cfg(test)]
    fn lists_home(&self, home: &SessionHome, session_home: &SessionHome) -> bool {
        if !self.home_host_visible(session_home) {
            return false;
        }
        match (home, session_home) {
            (SessionHome::Worktree(row), SessionHome::Worktree(w)) => {
                self.worktree_family(row).contains(w)
            }
            (SessionHome::Branch(project, name), SessionHome::Branch(p, b)) => {
                name == b && self.tree.project_family(project).contains(p)
            }
            _ => false,
        }
    }

    pub fn project_host_visible(&self, id: &ProjectId) -> bool {
        self.tree
            .projects
            .iter()
            .find(|p| &p.id == id)
            .is_some_and(|p| {
                if p.host.is_some() {
                    !self.hide_remote
                } else {
                    !self.hide_local
                }
            })
    }

    pub fn home_host_visible(&self, home: &SessionHome) -> bool {
        match home {
            SessionHome::Worktree(id) => self
                .worktree_by_id(id)
                .is_some_and(|w| self.project_host_visible(&w.project_id)),
            SessionHome::Branch(id, _) => self.project_host_visible(id),
        }
    }

    /// First free `prefix-N` name within the selected worktree.
    pub fn default_session_name(&self, prefix: &str) -> String {
        let taken: Vec<String> = self
            .visible_sessions()
            .iter()
            .map(|a| a.name.clone())
            .collect();
        let mut n = 1;
        loop {
            let candidate = format!("{prefix}-{n}");
            if !taken.contains(&candidate) {
                return candidate;
            }
            n += 1;
        }
    }

    /// Every panel row in draw order: primary checkouts, pinned worktrees,
    /// then unpinned worktrees and branches nested by lineage. Primary rows
    /// stay outside lineage so switching their branch never moves the checkout.
    /// `sel_worktree` indexes this list; empty rows can be hidden with `hide_empty`.
    pub fn panel_entries(&self) -> Vec<PanelEntry> {
        self.projection().entries.clone()
    }

    /// The memoized panel projection. Every helper that needs the panel
    /// rows or a row's sessions reads this, so one redraw (and one idle
    /// loop pass) costs at most one rebuild — and none at all while the
    /// inputs in [`PanelKey`] hold still.
    fn projection(&self) -> std::rc::Rc<PanelProjection> {
        let listing = self.selected_project().and_then(|p| {
            self.branch_list
                .as_ref()
                .filter(|(id, _)| id == &p.id)
                .map(|(_, list)| (&p.id, list))
                .or_else(|| self.seen_branch_lists.get(&p.id).map(|list| (&p.id, list)))
        });
        if let Some(cached) = self.panel_cache.borrow().as_ref() {
            let key = &cached.key;
            if key.tree == self.tree.generation()
                && key.sel_project == self.sel_project
                && key.hide_local == self.hide_local
                && key.hide_remote == self.hide_remote
                && key.hide_empty == self.hide_empty
                && key.active_only.as_ref() == self.active_only.then_some(&self.unseen_finished)
                && key.branch_list.as_ref().map(|(id, list)| (id, list)) == listing
            {
                return cached.clone();
            }
        }
        let key = PanelKey {
            tree: self.tree.generation(),
            sel_project: self.sel_project,
            hide_local: self.hide_local,
            hide_remote: self.hide_remote,
            hide_empty: self.hide_empty,
            active_only: self.active_only.then(|| self.unseen_finished.clone()),
            branch_list: listing.map(|(id, list)| (id.clone(), list.clone())),
        };
        let homes = self.build_home_index();
        let mut entries = self.build_panel_entries(&homes);
        if self.hide_empty || self.active_only {
            let project = self.selected_project().map(|p| p.id.clone());
            let mut retained_depths = Vec::new();
            entries.retain_mut(|entry| {
                retained_depths.truncate(entry.depth);
                let home = match &entry.row {
                    PanelRow::Worktree(id) => SessionHome::Worktree(id.clone()),
                    PanelRow::Branch(name) => {
                        SessionHome::Branch(project.clone().unwrap(), name.clone())
                    }
                };
                let agents = self.agents_listed(&homes, &home);
                let keep = if self.active_only {
                    agents.iter().any(|a| {
                        !a.archived
                            && (is_active_status(a.status) || self.unseen_finished.contains(&a.id))
                    })
                } else {
                    agents.iter().any(|a| !a.archived)
                        || !self.terminals_listed(&homes, &home).is_empty()
                };
                let depth = retained_depths.iter().filter(|&&kept| kept).count();
                retained_depths.push(keep);
                entry.depth = depth;
                keep
            });
        }
        let rollups = Rollups::new(&self.tree, |i| homes.agent_homes[i].clone());
        let projection = std::rc::Rc::new(PanelProjection {
            key,
            entries,
            homes,
            rollups,
        });
        *self.panel_cache.borrow_mut() = Some(projection.clone());
        projection
    }

    /// One pass over the tree resolving every session's home — what
    /// `Tree::session_home` + `lists_home` answer per agent, per row.
    fn build_home_index(&self) -> HomeIndex {
        let tree = &*self.tree;
        let mut host_visible: HashMap<&ProjectId, bool> = HashMap::new();
        for p in &tree.projects {
            host_visible.entry(&p.id).or_insert(if p.host.is_some() {
                !self.hide_remote
            } else {
                !self.hide_local
            });
        }
        // First match wins, like the linear `find`s these maps replace.
        let mut by_id: HashMap<&WorktreeId, &Worktree> = HashMap::new();
        for w in &tree.worktrees {
            by_id.entry(&w.id).or_insert(w);
        }
        let visible = |home: &SessionHome| {
            let project = match home {
                SessionHome::Worktree(id) => by_id.get(id).map(|w| &w.project_id),
                SessionHome::Branch(id, _) => Some(id),
            };
            project
                .and_then(|id| host_visible.get(id))
                .copied()
                .unwrap_or(false)
        };
        let mut index = HomeIndex::default();
        for (i, a) in tree.agents.iter().enumerate() {
            let home = tree.agent_home(a);
            index.agent_homes.push(home.clone());
            if visible(&home) {
                index.agents.entry(home).or_default().push(i);
            }
        }
        for (i, t) in tree.terminals.iter().enumerate() {
            let home = tree.terminal_home(t);
            index.terminal_homes.push(home.clone());
            if visible(&home) {
                index.terminals.entry(home).or_default().push(i);
            }
        }
        index
    }

    /// The homes a row lists: a checkout row its own, a checkout-less
    /// branch row that branch across the project's twins (`lists_home`).
    fn listed_homes(&self, home: &SessionHome) -> Vec<SessionHome> {
        match home {
            SessionHome::Worktree(id) => self
                .worktree_family(id)
                .into_iter()
                .map(SessionHome::Worktree)
                .collect(),
            SessionHome::Branch(project, name) => self
                .tree
                .project_family(project)
                .into_iter()
                .map(|p| SessionHome::Branch(p, name.clone()))
                .collect(),
        }
    }

    /// The agents row `home` lists, in tree order.
    fn agents_listed(&self, homes: &HomeIndex, home: &SessionHome) -> Vec<&Agent> {
        let mut indexes: Vec<usize> = self
            .listed_homes(home)
            .iter()
            .filter_map(|h| homes.agents.get(h))
            .flatten()
            .copied()
            .collect();
        indexes.sort_unstable();
        indexes.dedup();
        indexes
            .into_iter()
            .filter_map(|i| self.tree.agents.get(i))
            .collect()
    }

    /// The terminals row `home` lists, in tree order.
    fn terminals_listed(&self, homes: &HomeIndex, home: &SessionHome) -> Vec<&TerminalTab> {
        let mut indexes: Vec<usize> = self
            .listed_homes(home)
            .iter()
            .filter_map(|h| homes.terminals.get(h))
            .flatten()
            .copied()
            .collect();
        indexes.sort_unstable();
        indexes.dedup();
        indexes
            .into_iter()
            .filter_map(|i| self.tree.terminals.get(i))
            .collect()
    }

    fn build_panel_entries(&self, homes: &HomeIndex) -> Vec<PanelEntry> {
        #[cfg(test)]
        PANEL_PROJECTIONS.with(|count| count.set(count.get() + 1));
        let Some(project) = self.selected_project() else {
            return vec![];
        };
        let mut pinned: Vec<&Worktree> = self
            .tree
            .worktrees
            .iter()
            .filter(|w| {
                w.project_id == project.id
                    && w.pinned
                    && !w.is_main
                    && self.project_host_visible(&w.project_id)
            })
            .collect();
        let unpinned: Vec<&Worktree> = self
            .tree
            .worktrees
            .iter()
            .filter(|w| {
                w.project_id == project.id
                    && !w.pinned
                    && !w.is_main
                    && self.project_host_visible(&w.project_id)
            })
            .collect();
        // Keep the last known branch list while another project's poll is
        // in flight. Primary checkouts have fixed leading slots; other rows
        // keep branch creation order regardless of session activity.
        let listing = self.branch_listing(&project.id);
        let births: HashMap<&str, (u8, i64)> = listing
            .into_iter()
            .flatten()
            .enumerate()
            .map(|(i, b)| {
                (
                    b.name.as_str(),
                    b.created_at.map_or((1, i as i64), |at| (0, at)),
                )
            })
            .collect();
        let slot = |name: &str| births.get(name).copied().unwrap_or((2, 0));
        pinned.sort_by_key(|w| slot(&w.branch));
        let mut out: Vec<PanelEntry> = nest_by_lineage(pinned)
            .into_iter()
            .map(|(w, depth)| PanelEntry {
                row: PanelRow::Worktree(w.id.clone()),
                depth,
                base: w.created_from.clone(),
            })
            .collect();

        let primary: Vec<PanelEntry> = self
            .tree
            .worktrees
            .iter()
            .filter(|w| {
                w.is_main
                    && self
                        .tree
                        .project_family(&project.id)
                        .contains(&w.project_id)
                    && self.project_host_visible(&w.project_id)
            })
            .map(|w| PanelEntry {
                row: PanelRow::Worktree(w.id.clone()),
                depth: 0,
                base: w.created_from.clone(),
            })
            .collect();
        out.splice(0..0, primary);

        // Every twin checkout retains its host-owned row, even on the same
        // branch as a local checkout. Branch names are not checkout identities.
        struct Node<'a> {
            project_id: &'a ProjectId,
            row: PanelRow,
            name: &'a str,
            base: Option<String>,
        }
        let mut nodes: Vec<Node> = unpinned
            .iter()
            .map(|w| Node {
                project_id: &w.project_id,
                row: PanelRow::Worktree(w.id.clone()),
                name: w.branch.as_str(),
                base: w.created_from.clone(),
            })
            .collect();
        let checked_out: Vec<&str> = self
            .tree
            .worktrees
            .iter()
            .filter(|w| w.project_id == project.id)
            .map(|w| w.branch.as_str())
            .collect();
        for twin in self.tree.projects.iter().filter(|q| {
            q.id != project.id
                && self.tree.absorbed_by_twin(q)
                && q.name == project.name
                && q.workspace_id == project.workspace_id
        }) {
            let twin_only: Vec<&Worktree> = self
                .tree
                .worktrees
                .iter()
                .filter(|w| {
                    w.project_id == twin.id
                        && !w.is_main
                        && self.project_host_visible(&w.project_id)
                })
                .collect();
            for w in twin_only {
                nodes.push(Node {
                    project_id: &w.project_id,
                    row: PanelRow::Worktree(w.id.clone()),
                    name: w.branch.as_str(),
                    base: w.created_from.clone(),
                });
            }
        }
        // Local branches without a checkout, from the off-loop cache (the
        // draw path never runs git); then the branches only sessions
        // remember, which the listing may lack (deleted, or the cache is
        // a poll behind).
        let mut branches: Vec<(&str, Option<String>)> = Vec::new();
        if let Some(list) = listing {
            if self.project_host_visible(&project.id) {
                branches.extend(
                    list.iter()
                        .filter(|b| !checked_out.contains(&b.name.as_str()))
                        .map(|b| (b.name.as_str(), b.created_from.clone())),
                );
            }
        }
        let parked = homes.parked_branches(&self.tree.project_family(&project.id));
        for name in &parked {
            let home = SessionHome::Branch(project.id.clone(), name.clone());
            // Parked rows can aggregate both hosts: retain the row if any
            // visible host still has a session, not just its project's host.
            let has_visible_sessions = !self.agents_listed(homes, &home).is_empty()
                || !self.terminals_listed(homes, &home).is_empty();
            if has_visible_sessions && !branches.iter().any(|(n, _)| n == name) {
                branches.push((name.as_str(), None));
            }
        }
        nodes.extend(branches.into_iter().map(|(name, base)| Node {
            project_id: &project.id,
            row: PanelRow::Branch(name.to_owned()),
            name,
            base,
        }));
        nodes.sort_by_key(|n| slot(n.name));
        let parent: Vec<Option<usize>> = nodes
            .iter()
            .enumerate()
            .map(|(i, n)| {
                n.base.as_ref().and_then(|base| {
                    nodes
                        .iter()
                        .position(|p| p.project_id == n.project_id && p.name == base)
                        .filter(|&p| p != i)
                })
            })
            .collect();
        out.extend(
            nest_by_parent(nodes, parent)
                .into_iter()
                .map(|(n, depth)| PanelEntry {
                    row: n.row,
                    depth,
                    base: n.base,
                }),
        );
        out
    }

    /// The checkout rows of the panel in draw order — the worktree
    /// entries of `panel_entries` with the branch rows skipped. NOT
    /// index-aligned with `sel_worktree` (use `worktree_row_index`).
    pub fn visible_worktrees(&self) -> Vec<&Worktree> {
        self.visible_worktrees_with_depth()
            .into_iter()
            .map(|(worktree, _)| worktree)
            .collect()
    }

    /// `visible_worktrees` plus each row's nesting depth.
    pub fn visible_worktrees_with_depth(&self) -> Vec<(&Worktree, usize)> {
        self.panel_entries()
            .into_iter()
            .filter_map(|entry| match entry.row {
                PanelRow::Worktree(id) => self.worktree_by_id(&id).map(|w| (w, entry.depth)),
                PanelRow::Branch(_) => None,
            })
            .collect()
    }

    fn worktree_by_id(&self, id: &WorktreeId) -> Option<&Worktree> {
        self.tree.worktrees.iter().find(|w| &w.id == id)
    }

    /// Local branches of the selected project WITHOUT a checkout — the dim
    /// ○ rows of the panel, in draw order (`branch_rows_with_depth` with
    /// the depths dropped). NOT index-aligned with `sel_worktree` (use
    /// `branch_row_index`).
    pub fn branch_rows(&self) -> Vec<String> {
        self.branch_rows_with_depth()
            .into_iter()
            .map(|(name, _, _)| name)
            .collect()
    }

    /// `branch_rows` plus each row's nesting depth and recorded base.
    pub fn branch_rows_with_depth(&self) -> Vec<(String, usize, Option<String>)> {
        self.panel_entries()
            .into_iter()
            .filter_map(|entry| match entry.row {
                PanelRow::Branch(name) => Some((name, entry.depth, entry.base)),
                PanelRow::Worktree(_) => None,
            })
            .collect()
    }

    /// Every row `sel_worktree` can land on.
    pub fn worktree_panel_len(&self) -> usize {
        self.projection().entries.len()
    }

    /// The panel row under the cursor.
    pub fn selected_panel_row(&self) -> Option<PanelRow> {
        self.projection()
            .entries
            .get(self.sel_worktree)
            .map(|entry| entry.row.clone())
    }

    /// The branch row under the cursor, when `sel_worktree` sits on one
    /// (where `selected_worktree()` is None).
    pub fn selected_branch_row(&self) -> Option<String> {
        match self.selected_panel_row()? {
            PanelRow::Branch(name) => Some(name),
            PanelRow::Worktree(_) => None,
        }
    }

    /// Panel index of the branch row named `branch`.
    pub fn branch_row_index(&self, branch: &str) -> Option<usize> {
        self.projection()
            .entries
            .iter()
            .position(|entry| matches!(&entry.row, PanelRow::Branch(name) if name == branch))
    }

    /// Where the sessions the cursor's row lists live.
    pub fn selected_home(&self) -> Option<SessionHome> {
        let project = self.selected_project()?.id.clone();
        Some(match self.selected_panel_row()? {
            PanelRow::Worktree(id) => SessionHome::Worktree(id),
            PanelRow::Branch(name) => SessionHome::Branch(project, name),
        })
    }

    /// The home of a session as the panel lists it, and the panel index
    /// of that row (None when the selected project doesn't list it).
    pub fn row_index_for_session(&self, sref: &SessionRef) -> Option<usize> {
        let home = self.session_home_of(sref)?;
        match home {
            // A remote session's own checkout may be hidden behind its
            // local twin; land on the row that actually lists it.
            SessionHome::Worktree(id) => self
                .listed_worktree_for(&id)
                .and_then(|id| self.worktree_row_index(&id)),
            SessionHome::Branch(_, name) => self.branch_row_index(&name),
        }
    }

    /// The compact session sub-list of panel row `index`.
    pub fn panel_row_sessions(&self, index: usize) -> Vec<SessionRow> {
        self.projection()
            .entries
            .get(index)
            .map(|entry| self.sessions_for_panel_row(&entry.row))
            .unwrap_or_default()
    }

    /// Rendering already holds the projected rows; don't rebuild the entire
    /// tree just to recover the identity of each row again.
    pub fn sessions_for_panel_row(&self, row: &PanelRow) -> Vec<SessionRow> {
        self.nested_sessions_for_panel_row(row)
            .into_iter()
            .map(|(row, _)| row)
            .collect()
    }

    /// [`Self::sessions_for_panel_row`] with each row's spawn-nest depth.
    pub fn nested_sessions_for_panel_row(&self, row: &PanelRow) -> Vec<(SessionRow, usize)> {
        let Some(project) = self.selected_project() else {
            return vec![];
        };
        let home = match row {
            PanelRow::Worktree(id) => SessionHome::Worktree(id.clone()),
            PanelRow::Branch(name) => SessionHome::Branch(project.id.clone(), name.clone()),
        };
        self.session_rows_for_home(&home, false)
    }

    /// (pinned, unpinned) worktree counts for the selected project.
    pub fn worktree_group_counts(&self) -> (usize, usize) {
        let visible = self.visible_worktrees();
        let pinned = visible.iter().filter(|w| w.pinned && !w.is_main).count();
        let unpinned = visible.iter().filter(|w| !w.pinned && !w.is_main).count();
        (pinned, unpinned)
    }

    /// Every live (non-archived) session across every project of the open
    /// workspace, most recent activity first — working sessions lead.
    /// Feeds the Projects panel's all-projects SESSIONS section.
    pub fn global_sessions(&self) -> Vec<Agent> {
        let now = now_ms();
        let mut working: Vec<Agent> = Vec::new();
        let mut rest: Vec<Agent> = Vec::new();
        for a in self.tree.agents.iter().filter(|a| {
            !a.archived
                && self.project_of_agent(a).is_some_and(|p| {
                    self.tree.in_active_workspace(p) && self.project_host_visible(&p.id)
                })
        }) {
            if matches!(a.status, AgentStatus::Running | AgentStatus::NeedsFeedback) {
                working.push(a.clone());
            } else {
                rest.push(a.clone());
            }
        }
        working.sort_by_key(|a| recency_key(a, now));
        rest.sort_by_key(|a| recency_key(a, now));
        working.extend(rest);
        working
    }

    /// The project a session's worktree belongs to, for the global list's
    /// sub-line.
    pub fn project_of_agent(&self, a: &Agent) -> Option<&Project> {
        let wt = self.tree.worktrees.iter().find(|w| w.id == a.worktree_id)?;
        self.tree.projects.iter().find(|p| p.id == wt.project_id)
    }

    pub fn visible_sessions(&self) -> Vec<Agent> {
        let Some(home) = self.selected_home() else {
            return vec![];
        };
        self.sessions_for_home(&home, self.show_archived)
            .into_iter()
            .map(|(a, _)| a)
            .collect()
    }

    /// A row's sessions: pinned agents, then the rest, then (when shown)
    /// archived agents. Most recent activity first within each live group:
    /// working sessions lead, then whichever finished last. Never-run
    /// sessions keep tree order at the bottom (stable sort).
    fn sessions_for_home(&self, home: &SessionHome, show_archived: bool) -> Vec<(Agent, usize)> {
        let projection = self.projection();
        let listed = self.agents_listed(&projection.homes, home);
        let collect = |keep: &dyn Fn(&Agent) -> bool| -> Vec<Agent> {
            listed
                .iter()
                .filter(|a| keep(a))
                .map(|a| (*a).clone())
                .collect()
        };
        let now = now_ms();
        let mut rows = collect(&|a| !a.archived && a.pinned);
        rows.sort_by_key(|a| recency_key(a, now));
        let mut rows = nest_by_spawner(rows);
        let mut unpinned = collect(&|a| !a.archived && !a.pinned);
        unpinned.sort_by_key(|a| recency_key(a, now));
        rows.extend(nest_by_spawner(unpinned));
        if show_archived {
            let mut archived = collect(&|a| a.archived);
            // Most recently archived first; pre-`archived_at` rows (stamp 0)
            // keep tree order at the bottom (stable sort).
            archived.sort_by_key(|a| std::cmp::Reverse(a.archived_at));
            rows.extend(archived.into_iter().map(|a| (a, 0)));
        }
        rows
    }

    /// (pinned, unpinned, archived-total) for the selected row.
    pub fn session_group_counts(&self) -> (usize, usize, usize) {
        let Some(home) = self.selected_home() else {
            return (0, 0, 0);
        };
        self.session_group_counts_for_home(&home)
    }

    fn session_group_counts_for_home(&self, home: &SessionHome) -> (usize, usize, usize) {
        let projection = self.projection();
        let listed = self.agents_listed(&projection.homes, home);
        let pinned = listed.iter().filter(|a| !a.archived && a.pinned).count();
        let unpinned = listed.iter().filter(|a| !a.archived && !a.pinned).count();
        let archived = listed.iter().filter(|a| a.archived).count();
        (pinned, unpinned, archived)
    }

    /// Whether `gh` should be asked about this worktree now: not while an
    /// answer is in flight, and not before the timer the last answer armed.
    /// A found PR no longer retires the worktree — the PR doesn't change,
    /// but its conversation does, and the unread badge is only as fresh as
    /// the last poll.
    pub fn pr_lookup_due(&self, worktree: &WorktreeId) -> bool {
        if self.pr_inflight.contains(worktree) {
            return false;
        }
        match self.pr_recheck.get(worktree) {
            Some((due, _)) => std::time::Instant::now() >= *due,
            None => true,
        }
    }

    /// Delay until the standing keep-warm re-send is due. None when disarmed.
    pub fn keepwarm_delay(&self) -> Option<std::time::Duration> {
        let at = self.next_keepwarm.as_ref()?;
        Some(at.saturating_duration_since(std::time::Instant::now()))
    }

    /// An owner's notes, in tree order (snapshot order; new ones append).
    pub fn notes_for(&self, owner: &NoteOwner) -> Vec<&Note> {
        self.tree
            .notes
            .iter()
            .filter(|t| &t.owner == owner)
            .collect()
    }

    /// (open, total) note counts for an owner — the row badges.
    pub fn note_stats(&self, owner: &NoteOwner) -> (usize, usize) {
        let total = self.tree.notes.iter().filter(|t| &t.owner == owner).count();
        let open = self
            .tree
            .notes
            .iter()
            .filter(|t| &t.owner == owner && !t.done)
            .count();
        (open, total)
    }

    /// An owner's todos, in tree order (snapshot order; new ones append).
    pub fn todos_for(&self, owner: &TodoOwner) -> Vec<&Todo> {
        self.tree
            .todos
            .iter()
            .filter(|t| &t.owner == owner)
            .collect()
    }

    /// Aggregate status for a worktree row: red > yellow > green > gray,
    /// archived agents excluded.
    pub fn worktree_rollup(&self, worktree_id: &WorktreeId) -> Option<AgentStatus> {
        self.projection().rollups.worktree(worktree_id)
    }

    /// Aggregate status for a checkout-less branch row of the selected
    /// project: the chats parked on that branch.
    pub fn branch_rollup(&self, branch: &str) -> Option<AgentStatus> {
        let project = self.selected_project()?;
        let home = SessionHome::Branch(project.id.clone(), branch.to_owned());
        rollup(
            self.agents_listed(&self.projection().homes, &home)
                .into_iter()
                .filter(|a| !a.archived)
                .map(|a| a.status),
        )
    }

    pub fn project_rollup(&self, project_id: &ProjectId) -> Option<AgentStatus> {
        self.projection().rollups.project(project_id)
    }

    pub fn project_activity(&self, project_id: &ProjectId) -> Activity {
        self.projection()
            .rollups
            .activity
            .get(project_id)
            .copied()
            .unwrap_or_default()
    }

    /// The session after `current` (`forward`) or before it in the cycle of
    /// listed live sessions that need the user: waiting on an answer
    /// first, then running, each longest-in-that-state first. The cycle
    /// wraps; a `current` outside it steps onto its first (or, backwards,
    /// last) session.
    pub fn attention_step(&self, current: Option<&AgentId>, forward: bool) -> Option<AgentId> {
        let mut cycle: Vec<&Agent> = self
            .tree
            .agents
            .iter()
            .filter(|a| {
                !a.archived
                    && matches!(a.status, AgentStatus::NeedsFeedback | AgentStatus::Running)
                    && self.listed_project_for(&a.worktree_id).is_some()
            })
            .collect();
        cycle.sort_by_key(|a| (a.status != AgentStatus::NeedsFeedback, a.status_changed_at));
        let len = cycle.len();
        if len == 0 {
            return None;
        }
        let next = match (
            current.and_then(|c| cycle.iter().position(|a| &a.id == c)),
            forward,
        ) {
            (Some(i), true) => (i + 1) % len,
            (Some(i), false) => (i + len - 1) % len,
            (None, true) => 0,
            (None, false) => len - 1,
        };
        Some(cycle[next].id.clone())
    }

    pub fn hit_at(&self, x: u16, y: u16) -> Option<HitTarget> {
        self.hits
            .iter()
            .find(|(rect, _)| {
                x >= rect.x && x < rect.x + rect.width && y >= rect.y && y < rect.y + rect.height
            })
            .map(|(_, t)| t.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn twin_checkouts_keep_distinct_rows_and_session_homes() {
        let (mut app, local) = link_app();
        let mut project = app.tree.projects[0].clone();
        project.id = ProjectId("remote-project".into());
        project.host = Some("findl".into());
        project.repo_path = "/home/demo".into();
        let mut remote = app.tree.worktrees[0].clone();
        remote.id = WorktreeId("remote-checkout".into());
        remote.project_id = project.id.clone();
        remote.path = "/home/demo".into();
        let remote_id = remote.id.clone();
        app.tree.projects.push(project);
        app.tree.worktrees.push(remote);
        let rows: Vec<_> = app.panel_entries().iter().map(|e| e.row.clone()).collect();
        assert!(rows.contains(&PanelRow::Worktree(local.clone())));
        assert!(rows.contains(&PanelRow::Worktree(remote_id.clone())));
        assert_eq!(app.listed_worktree_for(&remote_id), Some(remote_id.clone()));
        app.tree
            .agents
            .push(agent_on("local-agent", &local, Some("main")));
        app.tree
            .agents
            .push(agent_on("remote-agent", &remote_id, Some("main")));
        let entries = app.panel_entries();
        let local_row = entries
            .iter()
            .position(|e| e.row == PanelRow::Worktree(local.clone()))
            .unwrap();
        let remote_row = entries
            .iter()
            .position(|e| e.row == PanelRow::Worktree(remote_id.clone()))
            .unwrap();
        assert_eq!(app.panel_row_sessions(local_row).len(), 1);
        assert_eq!(app.panel_row_sessions(remote_row).len(), 1);
        assert_eq!(
            app.row_index_for_session(&SessionRef::Agent(AgentId("remote-agent".into()))),
            Some(remote_row)
        );
        assert_eq!(
            app.row_index_for_session(&SessionRef::Agent(AgentId("local-agent".into()))),
            Some(local_row)
        );
    }

    #[test]
    fn twin_checkout_does_not_hide_local_branch_or_take_its_children() {
        let (mut app, local) = link_app();
        let project_id = app.tree.projects[0].id.clone();
        app.tree.worktrees[0].branch = "feature/landing".into();
        app.tree.worktrees[0].created_from = Some("develop".into());
        let mut project = app.tree.projects[0].clone();
        project.id = ProjectId("remote-project".into());
        project.host = Some("findl".into());
        project.repo_path = "/home/demo".into();
        let mut remote = app.tree.worktrees[0].clone();
        remote.id = WorktreeId("remote-checkout".into());
        remote.project_id = project.id.clone();
        remote.path = "/home/demo".into();
        remote.branch = "develop".into();
        remote.created_from = None;
        app.tree.projects.push(project);
        app.tree.worktrees.push(remote);
        app.branch_list = Some((project_id, vec!["develop".into(), "feature/landing".into()]));
        let rows: Vec<_> = app
            .panel_entries()
            .into_iter()
            .map(|entry| (entry.row, entry.depth))
            .collect();
        assert_eq!(
            rows,
            vec![
                (PanelRow::Worktree(local), 0),
                (PanelRow::Worktree(WorktreeId("remote-checkout".into())), 0),
                (PanelRow::Branch("develop".into()), 0),
            ]
        );
    }

    // ---- worktree links ----

    fn link_app() -> (App, WorktreeId) {
        let mut app = App::new();
        let project_id = ProjectId("p1".into());
        let worktree_id = WorktreeId("w1".into());
        app.tree.projects.push(Project {
            workspace_id: Default::default(),
            id: project_id.clone(),
            name: "demo".into(),
            repo_path: "/tmp/demo".into(),
            sort_order: 0,
            divider_after: false,
            divider_label: None,
            divider_before: false,
            divider_before_label: None,
            host: None,
        });
        app.tree.worktrees.push(Worktree {
            id: worktree_id.clone(),
            project_id,
            path: "/tmp/demo".into(),
            branch: "main".into(),
            is_main: true,
            created_from: None,
            pinned: false,
            for_branch: false,
            sort_order: 0,
        });
        (app, worktree_id)
    }

    /// A listed branch with a known creation time and no recorded base.
    fn born(name: &str, at: i64) -> crate::branches::LocalBranch {
        crate::branches::LocalBranch {
            name: name.into(),
            created_from: None,
            created_at: Some(at),
        }
    }

    fn link(id: &str, worktree: &WorktreeId, url: &str, sort_order: i64) -> Link {
        Link {
            id: LinkId(id.into()),
            worktree_id: worktree.clone(),
            url: url.into(),
            sort_order,
        }
    }

    fn pr(url: &str) -> PullRequest {
        PullRequest {
            number: 7,
            url: url.into(),
            title: "Attach links".into(),
            state: "OPEN".into(),
            is_draft: false,
            activity: Vec::new(),
        }
    }

    #[test]
    fn saved_links_list_in_order_under_the_pull_request() {
        let (mut app, wt) = link_app();
        app.tree
            .links
            .push(link("l1", &wt, "https://a.dev/spec", 0));
        app.tree
            .links
            .push(link("l2", &wt, "https://b.dev/issue", 1));
        // Another worktree's links never leak into this list.
        app.tree
            .links
            .push(link("l3", &WorktreeId("other".into()), "https://c.dev", 0));

        let rows = app.visible_links();
        let urls: Vec<&str> = rows.iter().map(|l| l.url()).collect();
        assert_eq!(urls, ["https://a.dev/spec", "https://b.dev/issue"]);

        app.pull_requests
            .insert(wt, Some(pr("https://github.com/o/r/pull/7")));
        let rows = app.visible_links();
        assert_eq!(
            rows[0].url(),
            "https://github.com/o/r/pull/7",
            "the pull request leads the list"
        );
        assert_eq!(rows[0].label(), "#7 Attach links");
        assert!(rows[0].id().is_none(), "it is not a stored row");
        assert_eq!(rows.len(), 3);
    }

    /// A link the user pasted before nebula found the PR is the same
    /// destination: it shows once, as the pull-request row, and stays
    /// deletable because it is still the user's own row.
    #[test]
    fn a_saved_link_matching_the_pull_request_is_shown_once() {
        let (mut app, wt) = link_app();
        let url = "https://github.com/o/r/pull/7";
        app.tree
            .links
            .push(link("l1", &wt, "https://a.dev/spec", 0));
        app.tree.links.push(link("l2", &wt, url, 1));
        app.pull_requests.insert(wt, Some(pr(url)));

        let rows = app.visible_links();
        assert_eq!(rows.len(), 2, "no duplicate row for the same URL");
        assert_eq!(rows[0].url(), url);
        assert_eq!(rows[0].label(), "#7 Attach links", "shown as the PR");
        assert_eq!(
            rows[0].id().map(|id| id.as_str()),
            Some("l2"),
            "still the stored row, so it can be edited and deleted"
        );
        assert_eq!(rows[1].url(), "https://a.dev/spec");
    }

    #[test]
    fn links_sit_between_terminals_and_archived_sessions() {
        let (mut app, wt) = link_app();
        app.tree.agents.push(Agent {
            id: AgentId("a1".into()),
            worktree_id: wt.clone(),
            name: "live".into(),
            status: AgentStatus::Fresh,
            archived: false,
            archived_at: 0,
            pinned: false,
            status_changed_at: 0,
            kind: AgentKind::Claude,
            model: None,
            effort: None,
            session_id: None,
            sort_order: 0,
            alive: true,
            branch: None,
            spawned_by: None,
            writer: false,
            code_mode_off: false,
        });
        let template = app.tree.agents[0].clone();
        app.tree.agents.push(Agent {
            id: AgentId("a2".into()),
            name: "old".into(),
            archived: true,
            ..template
        });
        app.tree.terminals.push(TerminalTab {
            id: TerminalId("t1".into()),
            worktree_id: wt.clone(),
            name: "shell".into(),
            sort_order: 0,
            alive: true,
            branch: None,
            busy: false,
            status: None,
            status_changed_at: 0,
        });
        app.tree
            .links
            .push(link("l1", &wt, "https://a.dev/spec", 0));
        app.show_archived = true;

        let rows = app.visible_session_rows();
        let names: Vec<&str> = rows.iter().map(|r| r.name()).collect();
        assert_eq!(names, ["live", "shell", "https://a.dev/spec", "old"]);
    }

    #[test]
    fn session_tabs_and_worktree_sublists_order_by_recency() {
        let (mut app, worktree) = link_app();
        for (id, status, pinned) in [
            ("blocked", AgentStatus::NeedsFeedback, false),
            ("idle", AgentStatus::Fresh, false),
            ("pinned-idle", AgentStatus::Fresh, true),
            ("running", AgentStatus::Running, false),
        ] {
            app.tree.agents.push(Agent {
                id: AgentId(id.into()),
                worktree_id: worktree.clone(),
                name: id.into(),
                status,
                archived: false,
                archived_at: 0,
                pinned,
                status_changed_at: 0,
                kind: AgentKind::Claude,
                model: None,
                effort: None,
                session_id: None,
                sort_order: 0,
                alive: true,
                branch: None,
                spawned_by: None,
                writer: false,
                code_mode_off: false,
            });
        }
        app.tree.terminals.push(TerminalTab {
            id: TerminalId("t1".into()),
            worktree_id: worktree.clone(),
            name: "shell".into(),
            sort_order: 0,
            alive: true,
            branch: None,
            busy: false,
            status: None,
            status_changed_at: 0,
        });
        app.tree
            .links
            .push(link("l1", &worktree, "https://a.dev/spec", 0));

        let visible: Vec<String> = app
            .visible_session_rows()
            .iter()
            .map(|row| row.name().to_string())
            .collect();
        let sublist: Vec<String> = app
            .worktree_session_rows(&worktree)
            .iter()
            .map(|row| row.name().to_string())
            .collect();
        let expected = [
            "pinned-idle",
            "blocked",
            "running",
            "idle",
            "shell",
            "https://a.dev/spec",
        ];
        assert_eq!(visible, expected, "terminal-header tab order");
        assert_eq!(sublist, expected, "worktree session sublist order");
    }

    #[test]
    fn link_rows_have_no_session_to_attach() {
        let (mut app, wt) = link_app();
        app.tree
            .links
            .push(link("l1", &wt, "https://a.dev/spec", 0));
        let rows = app.visible_session_rows();
        assert!(rows[0].sref().is_none(), "a link is not attachable");
        assert!(!rows[0].is_archived_agent());
        assert_eq!(
            rows[0].click_key(),
            RowKey::Link("https://a.dev/spec".into())
        );
    }

    #[test]
    fn pretty_url_strips_the_parts_nobody_reads() {
        assert_eq!(pretty_url("https://www.example.com/a/b"), "example.com/a/b");
        assert_eq!(pretty_url("http://x.dev/"), "x.dev");
        assert_eq!(pretty_url("https://x.dev"), "x.dev");
        // Not a URL shape we produce, but the function must not panic.
        assert_eq!(pretty_url(""), "");
    }

    #[test]
    fn visible_worktrees_hold_their_branch_slot_whatever_runs() {
        let (mut app, _main) = link_app();
        let project = app.tree.projects[0].id.clone();
        let mut add_worktree = |id: &str, branch: &str, pinned: bool| {
            let sort_order = app.tree.worktrees.len() as i64;
            app.tree.worktrees.push(Worktree {
                id: WorktreeId(id.into()),
                project_id: project.clone(),
                path: format!("/tmp/demo-worktrees/{branch}").into(),
                branch: branch.into(),
                is_main: false,
                created_from: None,
                pinned,
                for_branch: false,
                sort_order,
            });
        };
        add_worktree("p-old", "pinned-old", true);
        add_worktree("p-new", "pinned-new", true);
        add_worktree("old", "old", false);
        add_worktree("new", "new", false);
        let branches = |app: &App| -> Vec<String> {
            app.visible_worktrees()
                .iter()
                .map(|w| w.branch.clone())
                .collect()
        };
        // No listing yet: tree order, pinned group first.
        assert_eq!(
            branches(&app),
            ["main", "pinned-old", "pinned-new", "old", "new"]
        );

        // Creation times decide, not the tree: "new" was born before "old".
        app.branch_list = Some((
            project.clone(),
            vec![
                born("main", 1),
                born("new", 2),
                born("old", 3),
                born("pinned-new", 4),
                born("pinned-old", 5),
            ],
        ));
        let fixed = ["main", "pinned-new", "pinned-old", "new", "old"];
        assert_eq!(branches(&app), fixed);

        for worktree in ["p-old", "old"] {
            app.tree.agents.push(Agent {
                id: AgentId(format!("{worktree}-agent")),
                worktree_id: WorktreeId(worktree.into()),
                name: worktree.into(),
                status: AgentStatus::Running,
                archived: false,
                archived_at: 0,
                pinned: false,
                status_changed_at: 0,
                kind: AgentKind::Claude,
                model: None,
                effort: None,
                session_id: None,
                sort_order: 0,
                alive: true,
                branch: None,
                spawned_by: None,
                writer: false,
                code_mode_off: false,
            });
        }
        assert_eq!(branches(&app), fixed, "running sessions move no row");

        // A switch away and back before the next poll lands: the listing
        // seen last time keeps the slots.
        let list = app.branch_list.take().unwrap().1;
        app.seen_branch_lists.insert(project, list);
        assert_eq!(branches(&app), fixed);
    }

    #[test]
    fn checkout_on_the_primary_keeps_the_checkout_first() {
        let (mut app, primary) = link_app();
        let project = app.tree.projects[0].id.clone();
        lineage_worktree(&mut app, "wt", "feat-wt", Some("main"), false);
        let based = |name: &str, base: &str, at: i64| crate::branches::LocalBranch {
            created_from: Some(base.into()),
            ..born(name, at)
        };
        app.branch_list = Some((
            project,
            vec![
                born("main", 100),
                based("feat-x", "main", 200),
                based("feat-wt", "main", 300),
                born("zeta", 400),
            ],
        ));
        app.tree
            .agents
            .push(agent_on("on-main", &primary, Some("main")));
        let rows = |app: &App| -> Vec<(String, usize)> {
            app.panel_entries()
                .iter()
                .map(|e| match &e.row {
                    PanelRow::Worktree(id) => (id.0.clone(), e.depth),
                    PanelRow::Branch(name) => (format!("branch:{name}"), e.depth),
                })
                .collect()
        };
        let names = |rows: Vec<SessionRow>| -> Vec<String> {
            rows.iter().map(|r| r.name().to_string()).collect()
        };
        assert_eq!(
            rows(&app),
            [
                ("w1".into(), 0),
                ("branch:feat-x".into(), 0),
                ("wt".into(), 0),
                ("branch:zeta".into(), 0)
            ]
        );
        assert_eq!(names(app.panel_row_sessions(0)), ["on-main"]);

        // The daemon's view after `CheckoutPrimary feat-x`.
        let w1 = app
            .tree
            .worktrees
            .iter_mut()
            .find(|w| w.id == primary)
            .unwrap();
        w1.branch = "feat-x".into();
        w1.created_from = Some("main".into());
        assert_eq!(
            rows(&app),
            [
                ("w1".into(), 0),
                ("branch:main".into(), 0),
                ("wt".into(), 1),
                ("branch:zeta".into(), 0)
            ],
            "primary keeps its leading slot"
        );
        assert_eq!(
            names(app.panel_row_sessions(1)),
            ["on-main"],
            "a stopped session stays with its branch"
        );
        assert!(app.panel_row_sessions(0).is_empty());
    }

    /// The panel's branch rows come straight from the cache, minus every
    /// branch that already has a checkout, and only for the project the
    /// cache was read for — a selection change can't show another repo's
    /// branches.
    #[test]
    fn cached_project_branches_stay_visible_while_another_project_is_polled() {
        let (mut app, _) = link_app();
        let project = app.tree.projects[0].id.clone();
        let list = vec![born("main", 1), born("empty", 2)];
        app.branch_list = Some((project.clone(), list.clone()));
        app.seen_branch_lists.insert(project.clone(), list);
        let before = app.panel_entries();
        app.branch_list = Some((ProjectId("another".into()), vec!["foreign".into()]));
        assert_eq!(app.panel_entries(), before);
        app.seen_branch_lists
            .get_mut(&project)
            .unwrap()
            .push(born("new", 3));
        assert_eq!(app.branch_rows(), ["empty", "new"]);
    }

    #[test]
    fn session_filter_keeps_terminal_only_rows_and_flattens_hidden_parents() {
        let (mut app, main) = link_app();
        lineage_worktree(&mut app, "empty-parent", "base", None, true);
        lineage_worktree(&mut app, "shell-child", "shells", Some("base"), true);
        app.tree.terminals.push(TerminalTab {
            id: TerminalId("shell".into()),
            worktree_id: WorktreeId("shell-child".into()),
            name: "shell".into(),
            sort_order: 0,
            alive: true,
            busy: false,
            status: None,
            status_changed_at: 0,
            branch: None,
        });
        let mut archived = agent_on("archived", &main, None);
        archived.archived = true;
        app.tree.agents.push(archived);
        app.hide_empty = true;
        assert_eq!(branches_with_depth(&app), [("shells".into(), 0)]);
        assert_eq!(app.worktree_group_counts(), (1, 0));
        app.tree.terminals.clear();
        assert!(app.panel_entries().is_empty());
    }

    #[test]
    fn branch_rows_list_only_checkoutless_branches_of_the_selected_project() {
        let (mut app, _main) = link_app();
        let project = app.tree.projects[0].id.clone();
        app.branch_list = Some((project, vec!["main".into(), "feature".into(), "fix".into()]));
        assert_eq!(
            app.branch_rows(),
            ["feature", "fix"],
            "main is checked out on w1, so only the checkout-less rest shows"
        );
        app.branch_list = Some((ProjectId("other".into()), vec!["ghost".into()]));
        assert!(
            app.branch_rows().is_empty(),
            "a cache keyed to another project renders nothing"
        );
    }

    /// `sel_worktree` walks worktree rows first, then the branch rows —
    /// past the worktrees, `selected_worktree()` is None and
    /// `selected_branch_row()` names the branch under the cursor.
    #[test]
    fn selected_branch_row_indexes_past_the_worktree_rows() {
        let (mut app, _main) = link_app();
        let project = app.tree.projects[0].id.clone();
        app.branch_list = Some((project, vec![born("main", 1), born("feature", 2)]));
        assert_eq!(app.worktree_panel_len(), 2);
        app.sel_worktree = 0;
        assert!(app.selected_branch_row().is_none());
        assert!(app.selected_worktree().is_some());
        app.sel_worktree = 1;
        assert_eq!(app.selected_branch_row().as_deref(), Some("feature"));
        assert!(
            app.selected_worktree().is_none(),
            "a branch row is not a checkout"
        );
    }

    fn agent_on(id: &str, worktree: &WorktreeId, branch: Option<&str>) -> Agent {
        Agent {
            id: AgentId(id.into()),
            worktree_id: worktree.clone(),
            name: id.into(),
            status: AgentStatus::Finished,
            archived: false,
            archived_at: 0,
            pinned: false,
            kind: AgentKind::Claude,
            model: None,
            effort: None,
            session_id: None,
            sort_order: 0,
            status_changed_at: 0,
            alive: false,
            branch: branch.map(str::to_owned),
            spawned_by: None,
            writer: false,
            code_mode_off: false,
        }
    }

    fn projections() -> usize {
        PANEL_PROJECTIONS.with(|count| count.get())
    }

    /// Local + findl twin, a second checkout, sessions on their checkout,
    /// on a branch another checkout now holds, and parked on branches
    /// nothing holds (one on each host), plus terminals.
    fn twin_app() -> (App, WorktreeId, WorktreeId) {
        let (mut app, local) = link_app();
        let mut project = app.tree.projects[0].clone();
        project.id = ProjectId("remote-project".into());
        project.host = Some("findl".into());
        let mut remote = app.tree.worktrees[0].clone();
        remote.id = WorktreeId("remote-checkout".into());
        remote.project_id = project.id.clone();
        let remote_id = remote.id.clone();
        let mut feature = app.tree.worktrees[0].clone();
        feature.id = WorktreeId("w-feature".into());
        feature.branch = "feature".into();
        feature.is_main = false;
        app.tree.projects.push(project);
        app.tree.worktrees.push(remote);
        app.tree.worktrees.push(feature);
        for (id, worktree, branch) in [
            ("on-main", &local, None),
            ("remote-parked", &remote_id, Some("gone")),
            ("moved-to-feature", &local, Some("feature")),
            ("local-parked", &local, Some("gone")),
            ("other-parked", &local, Some("older")),
            ("on-remote", &remote_id, Some("main")),
            ("orphan", &WorktreeId("deleted".into()), None),
        ] {
            app.tree.agents.push(agent_on(id, worktree, branch));
        }
        for (id, worktree, branch) in [
            ("t-main", &local, None),
            ("t-parked", &remote_id, Some("shells")),
        ] {
            app.tree.terminals.push(TerminalTab {
                id: TerminalId(id.into()),
                worktree_id: worktree.clone(),
                name: id.into(),
                sort_order: 0,
                alive: true,
                branch: branch.map(str::to_owned),
                busy: false,
                status: None,
                status_changed_at: 0,
            });
        }
        (app, local, remote_id)
    }

    /// The index the panels read is an optimisation of `lists_home` +
    /// `Tree::session_home`, never a second opinion: every row lists the
    /// same sessions, in tree order, under every host filter.
    #[test]
    fn home_index_lists_exactly_what_the_per_session_rule_lists() {
        let (mut app, _, _) = twin_app();
        let mut homes: Vec<SessionHome> = app
            .tree
            .worktrees
            .iter()
            .map(|w| SessionHome::Worktree(w.id.clone()))
            .collect();
        for project in &app.tree.projects {
            for branch in ["gone", "older", "shells", "main", "nope"] {
                homes.push(SessionHome::Branch(project.id.clone(), branch.into()));
            }
        }
        for (hide_local, hide_remote) in
            [(false, false), (true, false), (false, true), (true, true)]
        {
            app.hide_local = hide_local;
            app.hide_remote = hide_remote;
            let projection = app.projection();
            for home in &homes {
                let expected: Vec<&AgentId> = app
                    .tree
                    .agents
                    .iter()
                    .filter(|a| app.lists_home(home, &app.tree.agent_home(a)))
                    .map(|a| &a.id)
                    .collect();
                let got: Vec<&AgentId> = app
                    .agents_listed(&projection.homes, home)
                    .iter()
                    .map(|a| &a.id)
                    .collect();
                assert_eq!(
                    got, expected,
                    "agents of {home:?} ({hide_local}/{hide_remote})"
                );
                let expected: Vec<&TerminalId> = app
                    .tree
                    .terminals
                    .iter()
                    .filter(|t| app.lists_home(home, &app.tree.terminal_home(t)))
                    .map(|t| &t.id)
                    .collect();
                let got: Vec<&TerminalId> = app
                    .terminals_listed(&projection.homes, home)
                    .iter()
                    .map(|t| &t.id)
                    .collect();
                assert_eq!(
                    got, expected,
                    "terminals of {home:?} ({hide_local}/{hide_remote})"
                );
            }
            for project in &app.tree.projects {
                assert_eq!(
                    projection
                        .homes
                        .parked_branches(&app.tree.project_family(&project.id)),
                    app.tree.parked_branches(&project.id),
                );
            }
        }
    }

    /// Twins, a second project with two checkouts, archived rows that
    /// outrank every live one, and rank ties broken by tree order.
    fn rollup_app() -> App {
        let (mut app, _, _) = twin_app();
        for (name, status, archived) in [
            ("on-main", AgentStatus::NeedsFeedback, true),
            ("moved-to-feature", AgentStatus::Running, false),
            ("on-remote", AgentStatus::Disconnected, false),
        ] {
            let a = app.tree.agents.iter_mut().find(|a| a.name == name).unwrap();
            a.status = status;
            a.archived = archived;
        }
        let mut other = app.tree.projects[0].clone();
        other.id = ProjectId("p2".into());
        other.name = "other".into();
        app.tree.projects.push(other);
        for (id, branch) in [("w2a", "main"), ("w2b", "topic")] {
            let mut w = app.tree.worktrees[0].clone();
            w.id = WorktreeId(id.into());
            w.project_id = ProjectId("p2".into());
            w.branch = branch.into();
            app.tree.worktrees.push(w);
        }
        for (id, worktree, status, archived) in [
            ("p2-old", "w2a", AgentStatus::NeedsFeedback, true),
            ("p2-gone", "w2b", AgentStatus::Disconnected, false),
            ("p2-stopped", "w2a", AgentStatus::Terminated, false),
            ("p2-done", "w2a", AgentStatus::Fresh, false),
        ] {
            let mut a = agent_on(id, &WorktreeId(worktree.into()), None);
            a.status = status;
            a.archived = archived;
            app.tree.agents.push(a);
        }
        app
    }

    /// The memoized rollups answer exactly what the per-row scans answer,
    /// under every host filter, and drop archived rows.
    #[test]
    fn memoized_rollups_match_the_per_row_scans() {
        let mut app = rollup_app();
        let wt = |id: &str| WorktreeId(id.into());
        let pr = |id: &str| ProjectId(id.into());
        for (hide_local, hide_remote) in
            [(false, false), (true, false), (false, true), (true, true)]
        {
            app.hide_local = hide_local;
            app.hide_remote = hide_remote;
            let rollups = &app.projection().rollups;
            let mut worktrees: Vec<WorktreeId> =
                app.tree.worktrees.iter().map(|w| w.id.clone()).collect();
            worktrees.push(wt("deleted"));
            for id in &worktrees {
                assert_eq!(
                    rollups.worktree(id),
                    worktree_rollup(&app.tree, id),
                    "{id:?}"
                );
                assert_eq!(app.worktree_rollup(id), worktree_rollup(&app.tree, id));
            }
            for p in &app.tree.projects {
                assert_eq!(
                    rollups.project(&p.id),
                    project_rollup(&app.tree, &p.id),
                    "{:?}",
                    p.id
                );
                assert_eq!(app.project_rollup(&p.id), project_rollup(&app.tree, &p.id));
            }
        }
        assert_eq!(app.worktree_rollup(&wt("w1")), None, "only archived on w1");
        assert_eq!(
            app.worktree_rollup(&wt("w-feature")),
            Some(AgentStatus::Running)
        );
        assert_eq!(
            app.worktree_rollup(&wt("remote-checkout")),
            Some(AgentStatus::Disconnected)
        );
        assert_eq!(
            app.worktree_rollup(&wt("w2a")),
            Some(AgentStatus::Terminated)
        );
        assert_eq!(app.project_rollup(&pr("p1")), Some(AgentStatus::Running));
        assert_eq!(
            app.project_rollup(&pr("remote-project")),
            Some(AgentStatus::Running),
            "a twin rolls up the family"
        );
        assert_eq!(
            app.project_rollup(&pr("p2")),
            Some(AgentStatus::Disconnected),
            "a rank tie keeps the first row in tree order"
        );
        let palette = Palette::new(&app.tree, false, false);
        for item in &palette.items {
            let expected = match &item.target {
                PaletteTarget::Project(id) => project_rollup(&app.tree, id),
                PaletteTarget::Worktree(id) => worktree_rollup(&app.tree, id),
                _ => continue,
            };
            assert_eq!(item.status, expected, "palette {:?}", item.target);
        }
    }

    /// `rollup_app` plus two waiting and two running agents across both
    /// projects, stamped so neither the tree order nor the project order
    /// is the cycle order.
    fn attention_app() -> App {
        let mut app = rollup_app();
        for (id, worktree, status, at) in [
            ("run-late", "w2b", AgentStatus::Running, 40),
            ("ask-late", "w1", AgentStatus::NeedsFeedback, 30),
            ("ask-early", "w2a", AgentStatus::NeedsFeedback, 10),
            ("run-early", "w-feature", AgentStatus::Running, 20),
        ] {
            let mut a = agent_on(id, &WorktreeId(worktree.into()), None);
            a.status = status;
            a.status_changed_at = at;
            app.tree.agents.push(a);
        }
        app
    }

    #[test]
    fn attention_cycle_steps_waiting_then_running_and_wraps() {
        let app = attention_app();
        let step = |current: Option<&str>, forward: bool| {
            app.attention_step(current.map(|c| AgentId(c.into())).as_ref(), forward)
                .map(|id| id.0)
        };
        let mut walked = vec![];
        let mut current = None;
        for _ in 0..6 {
            current = step(current.as_deref(), true);
            walked.push(current.clone().unwrap());
        }
        assert_eq!(
            walked,
            [
                "ask-early",
                "ask-late",
                "moved-to-feature",
                "run-early",
                "run-late",
                "ask-early"
            ],
            "waiting oldest-first, then running oldest-first, then around"
        );
        assert_eq!(step(None, false).as_deref(), Some("run-late"));
        assert_eq!(step(Some("ask-early"), false).as_deref(), Some("run-late"));
        assert_eq!(
            step(Some("run-early"), false).as_deref(),
            Some("moved-to-feature")
        );
        assert_eq!(
            step(Some("p2-done"), true).as_deref(),
            Some("ask-early"),
            "a session outside the cycle steps onto its start"
        );
    }

    #[test]
    fn attention_cycle_skips_archived_and_unlisted_sessions() {
        let mut app = attention_app();
        app.tree.hidden_projects.insert(ProjectId("p2".into()));
        app.tree
            .agents
            .iter_mut()
            .find(|a| a.id.0 == "ask-late")
            .unwrap()
            .archived = true;
        let mut walked = vec![];
        let mut current: Option<AgentId> = None;
        for _ in 0..3 {
            current = app.attention_step(current.as_ref(), true);
            walked.push(current.clone().unwrap().0);
        }
        assert_eq!(
            walked,
            ["moved-to-feature", "run-early", "moved-to-feature"]
        );
        for a in &mut app.tree.agents {
            a.status = AgentStatus::Finished;
        }
        assert_eq!(app.attention_step(None, true), None);
    }

    #[test]
    fn project_rows_count_running_and_waiting_sessions() {
        let app = attention_app();
        assert_eq!(
            app.project_activity(&ProjectId("p1".into())),
            Activity {
                running: 2,
                waiting: 1
            },
            "the twin family's live rows; the archived ask on main is left out"
        );
        assert_eq!(
            app.project_activity(&ProjectId("p2".into())),
            Activity {
                running: 1,
                waiting: 1
            }
        );
        assert_eq!(
            app.project_activity(&ProjectId("nope".into())),
            Activity::default()
        );
    }

    #[test]
    fn panel_projection_is_built_once_and_shared_by_every_helper() {
        let (app, _, _) = twin_app();
        let before = projections();
        for _ in 0..3 {
            app.panel_entries();
            app.selected_home();
            app.selected_worktree();
            app.visible_session_rows();
            app.selected_session_row();
            app.session_group_counts();
            app.visible_terminals();
            app.git_changes_stale();
            app.worktree_row_index(&WorktreeId("w-feature".into()));
            app.worktree_rollup(&WorktreeId("w-feature".into()));
            for p in &app.tree.projects {
                app.project_rollup(&p.id);
            }
            for entry in app.panel_entries() {
                app.sessions_for_panel_row(&entry.row);
            }
        }
        assert_eq!(projections() - before, 1);
    }

    fn row_names(app: &App) -> Vec<String> {
        app.panel_entries()
            .iter()
            .map(|e| match &e.row {
                PanelRow::Worktree(id) => id.0.clone(),
                PanelRow::Branch(name) => format!("branch:{name}"),
            })
            .collect()
    }

    fn session_names(app: &App) -> Vec<String> {
        app.visible_session_rows()
            .iter()
            .map(|row| row.name().to_string())
            .collect()
    }

    /// Each input of the projection, changed on its own with the panel
    /// already drawn once, shows up in the very next read.
    #[test]
    fn panel_projection_follows_every_input() {
        let (mut app, local, remote) = twin_app();
        assert_eq!(
            row_names(&app),
            [
                "w1",
                "remote-checkout",
                "w-feature",
                "branch:gone",
                "branch:older"
            ]
        );
        assert_eq!(session_names(&app), ["on-main", "t-main"]);
        assert_eq!(sessions_under(&app, "w-feature"), ["moved-to-feature"]);
        assert_eq!(
            sessions_under(&app, "branch:gone"),
            ["remote-parked", "local-parked"]
        );

        // Tree upsert: a new session, then a status change in place.
        app.tree.agents.push(agent_on("new", &local, None));
        assert_eq!(session_names(&app), ["on-main", "new", "t-main"]);
        app.tree
            .agents
            .iter_mut()
            .find(|a| a.name == "new")
            .unwrap()
            .status = AgentStatus::Running;
        assert_eq!(
            session_names(&app),
            ["new", "on-main", "t-main"],
            "a working session leads"
        );
        // Tree removal.
        app.tree.agents.retain(|a| a.name != "new");
        assert_eq!(session_names(&app), ["on-main", "t-main"]);
        app.tree.agents.retain(|a| a.name != "other-parked");
        assert!(!row_names(&app).contains(&"branch:older".to_string()));
        app.tree
            .worktrees
            .iter_mut()
            .find(|w| w.id.0 == "w-feature")
            .unwrap()
            .branch = "gone".into();
        assert_eq!(
            row_names(&app),
            [
                "w1",
                "remote-checkout",
                "w-feature",
                "branch:gone",
                "branch:feature"
            ]
        );
        assert_eq!(sessions_under(&app, "w-feature"), ["local-parked"]);
        assert_eq!(sessions_under(&app, "branch:gone"), ["remote-parked"]);
        assert_eq!(sessions_under(&app, "branch:feature"), ["moved-to-feature"]);

        // Selection move.
        app.sel_worktree = app.worktree_row_index(&remote).unwrap();
        assert_eq!(
            app.selected_home(),
            Some(SessionHome::Worktree(remote.clone()))
        );
        assert_eq!(session_names(&app), ["on-remote", "t-parked"]);
        assert_eq!(app.selected_worktree().map(|w| &w.id), Some(&remote));
        app.sel_worktree = 0;

        // show_archived.
        app.tree
            .agents
            .iter_mut()
            .find(|a| a.name == "on-main")
            .unwrap()
            .archived = true;
        assert_eq!(session_names(&app), ["t-main"]);
        app.show_archived = true;
        assert_eq!(session_names(&app), ["t-main", "on-main"]);
        assert_eq!(
            app.worktree_session_rows(&local).len(),
            1,
            "sublists never show archived"
        );

        app.hide_remote = true;
        assert_eq!(row_names(&app), ["w1", "w-feature", "branch:feature"]);
        app.hide_remote = false;
        app.hide_local = true;
        assert_eq!(row_names(&app), ["remote-checkout", "branch:gone"]);
        app.hide_local = false;
        assert!(row_names(&app).starts_with(&["w1".into(), "remote-checkout".into()]));

        // The cached branch listing, set and then edited in place.
        app.branch_list = Some((
            ProjectId("p1".into()),
            vec![crate::branches::LocalBranch {
                name: "topic".into(),
                created_from: None,
                created_at: None,
            }],
        ));
        assert!(row_names(&app).contains(&"branch:topic".to_string()));
        app.branch_list.as_mut().unwrap().1[0].name = "renamed".into();
        assert!(row_names(&app).contains(&"branch:renamed".to_string()));

        // Hidden projects and the project selection.
        let mut other = app.tree.projects[0].clone();
        other.id = ProjectId("p2".into());
        other.name = "other".into();
        let mut checkout = app.tree.worktrees[0].clone();
        checkout.id = WorktreeId("w-other".into());
        checkout.project_id = other.id.clone();
        app.tree.projects.push(other);
        app.tree.worktrees.push(checkout);
        assert!(row_names(&app).contains(&"w1".to_string()));
        app.sel_project = 1;
        assert_eq!(row_names(&app), ["w-other"]);
        app.sel_project = 0;
        assert!(row_names(&app).contains(&"w1".to_string()));
        app.tree.hidden_projects.insert(ProjectId("p1".into()));
        assert_eq!(row_names(&app), ["w-other"], "p2 is now row 0");
        app.tree.hidden_projects.clear();
        assert!(row_names(&app).contains(&"w1".to_string()));
    }

    /// Reads never invalidate: only a mutable access to the tree moves the
    /// generation, and every mutable access does.
    #[test]
    fn tree_generation_moves_on_writes_only() {
        let (mut app, _, _) = twin_app();
        let generation = app.tree.generation();
        let _ = (
            app.tree.agents.len(),
            app.tree.parked_branches(&ProjectId("p1".into())),
        );
        let _ = Palette::new(&app.tree, false, false);
        assert_eq!(app.tree.generation(), generation);
        app.tree.agents[0].pinned = true;
        assert_ne!(app.tree.generation(), generation);
    }

    fn terminal_on(id: &str, worktree: &WorktreeId, branch: Option<&str>) -> TerminalTab {
        TerminalTab {
            id: TerminalId(id.into()),
            worktree_id: worktree.clone(),
            name: id.into(),
            sort_order: 0,
            alive: false,
            busy: false,
            status: None,
            status_changed_at: 0,
            branch: branch.map(str::to_owned),
        }
    }

    fn sessions_under(app: &App, row: &str) -> Vec<String> {
        app.panel_entries()
            .iter()
            .filter(|e| match &e.row {
                PanelRow::Worktree(id) => id.0 == row,
                PanelRow::Branch(name) => format!("branch:{name}") == row,
            })
            .flat_map(|e| app.sessions_for_panel_row(&e.row))
            .map(|s| s.name().to_string())
            .collect()
    }

    fn linked_checkout(app: &mut App, id: &str, branch: &str) {
        let mut linked = app.tree.worktrees[0].clone();
        linked.id = WorktreeId(id.into());
        linked.path = format!("/tmp/{id}").into();
        linked.branch = branch.into();
        linked.is_main = false;
        app.tree.worktrees.push(linked);
    }

    #[test]
    fn a_stopped_session_is_listed_under_its_branch_row_once_primary_moves_on() {
        let (mut app, primary) = link_app();
        app.tree
            .agents
            .push(agent_on("agent", &primary, Some("feature")));
        app.tree
            .terminals
            .push(terminal_on("shell", &primary, Some("feature")));
        assert_eq!(row_names(&app), ["w1", "branch:feature"]);
        assert_eq!(sessions_under(&app, "branch:feature"), ["agent", "shell"]);
        assert_eq!(sessions_under(&app, "w1"), [] as [&str; 0]);

        app.tree.worktrees[0].branch = "feature".into();
        assert_eq!(row_names(&app), ["w1"]);
        assert_eq!(sessions_under(&app, "w1"), ["agent", "shell"]);
    }

    #[test]
    fn a_branch_row_rolls_up_only_the_sessions_it_lists() {
        let (mut app, _, _) = twin_app();
        app.tree
            .agents
            .iter_mut()
            .find(|a| a.name == "remote-parked")
            .unwrap()
            .status = AgentStatus::NeedsFeedback;
        assert_eq!(app.branch_rollup("gone"), Some(AgentStatus::NeedsFeedback));

        app.hide_remote = true;
        assert_eq!(sessions_under(&app, "branch:gone"), ["local-parked"]);
        assert_eq!(app.branch_rollup("gone"), Some(AgentStatus::Finished));

        app.tree.agents.retain(|a| a.name != "local-parked");
        assert_eq!(app.branch_rollup("gone"), None);
    }

    #[test]
    fn a_live_session_stays_under_the_checkout_its_process_runs_in() {
        let (mut app, primary) = link_app();
        linked_checkout(&mut app, "w-feature", "feature");
        let mut agent = agent_on("agent", &primary, Some("feature"));
        agent.alive = true;
        app.tree.agents.push(agent);
        let mut shell = terminal_on("shell", &primary, Some("feature"));
        shell.alive = true;
        app.tree.terminals.push(shell);
        assert_eq!(sessions_under(&app, "w1"), ["agent", "shell"]);
        assert_eq!(sessions_under(&app, "w-feature"), [] as [&str; 0]);

        app.tree.worktrees.pop();
        assert_eq!(row_names(&app), ["w1"]);
        assert_eq!(sessions_under(&app, "w1"), ["agent", "shell"]);
    }

    #[test]
    fn a_stopped_session_is_listed_under_the_linked_checkout_holding_its_branch() {
        let (mut app, primary) = link_app();
        linked_checkout(&mut app, "w-feature", "feature");
        app.tree
            .agents
            .push(agent_on("agent", &primary, Some("feature")));
        app.tree
            .terminals
            .push(terminal_on("shell", &primary, Some("feature")));
        app.tree.agents.push(agent_on("legacy", &primary, None));
        assert_eq!(row_names(&app), ["w1", "w-feature"]);
        assert_eq!(sessions_under(&app, "w-feature"), ["agent", "shell"]);
        assert_eq!(sessions_under(&app, "w1"), ["legacy"]);
    }

    /// Branch rows nest by their recorded creation base like worktrees do:
    /// children trail their parent (chains ramify), a base with a checkout
    /// nests the row under that checkout, a base that loops leaves the row
    /// flat, and `selected_branch_row` walks the same nested order.
    #[test]
    fn branch_rows_nest_under_the_branch_they_were_created_from() {
        let (mut app, _main) = link_app();
        let project = app.tree.projects[0].id.clone();
        let branch = |name: &str, base: Option<&str>| crate::branches::LocalBranch {
            name: name.into(),
            created_from: base.map(str::to_owned),
            created_at: None,
        };
        app.branch_list = Some((
            project,
            vec![
                born("main", 1),
                branch("feat-a", Some("main")),
                branch("feat-b", None),
                branch("feat-b-sub", Some("feat-b")),
                branch("feat-b-sub-sub", Some("feat-b-sub")),
                branch("loop-x", Some("loop-y")),
                branch("loop-y", Some("loop-x")),
            ],
        ));
        assert_eq!(
            app.branch_rows_with_depth(),
            [
                // Primary is outside lineage; its children stay flat.
                ("feat-a".into(), 0, Some("main".into())),
                ("feat-b".into(), 0, None),
                ("feat-b-sub".into(), 1, Some("feat-b".into())),
                ("feat-b-sub-sub".into(), 2, Some("feat-b-sub".into())),
                ("loop-x".into(), 0, Some("loop-y".into())),
                ("loop-y".into(), 1, Some("loop-x".into())),
            ],
            "chains ramify below their base, a checked-out base keeps the row flat"
        );
        app.sel_worktree = app.visible_worktrees().len() + 3;
        assert_eq!(
            app.selected_branch_row().as_deref(),
            Some("feat-b-sub-sub"),
            "selection walks the nested order"
        );
    }

    fn lineage_worktree(
        app: &mut App,
        id: &str,
        branch: &str,
        created_from: Option<&str>,
        pinned: bool,
    ) {
        let project = app.tree.projects[0].id.clone();
        let sort_order = app.tree.worktrees.len() as i64;
        app.tree.worktrees.push(Worktree {
            id: WorktreeId(id.into()),
            project_id: project,
            path: format!("/tmp/demo-worktrees/{branch}").into(),
            branch: branch.into(),
            is_main: false,
            created_from: created_from.map(str::to_owned),
            pinned,
            for_branch: false,
            sort_order,
        });
    }

    fn branches_with_depth(app: &App) -> Vec<(String, usize)> {
        app.visible_worktrees_with_depth()
            .iter()
            .map(|(w, d)| (w.branch.clone(), *d))
            .collect()
    }

    /// Lineage nesting: children follow their parent (chains included),
    /// siblings keep their order even when one of them runs, and a worktree
    /// whose base branch has no visible checkout stays a flat row.
    #[test]
    fn worktrees_nest_under_the_branch_they_were_created_from() {
        let (mut app, _main) = link_app();
        lineage_worktree(&mut app, "a", "feat-a", Some("main"), false);
        lineage_worktree(&mut app, "b", "feat-b", Some("feat-a"), false);
        lineage_worktree(&mut app, "c", "feat-c", Some("main"), false);
        lineage_worktree(&mut app, "o", "orphan", Some("ghost"), false);
        app.tree.agents.push(Agent {
            id: AgentId("busy".into()),
            worktree_id: WorktreeId("c".into()),
            name: "busy".into(),
            status: AgentStatus::Running,
            archived: false,
            archived_at: 0,
            pinned: false,
            status_changed_at: 0,
            kind: AgentKind::Claude,
            model: None,
            effort: None,
            session_id: None,
            sort_order: 0,
            alive: true,
            branch: None,
            spawned_by: None,
            writer: false,
            code_mode_off: false,
        });

        assert_eq!(
            branches_with_depth(&app),
            [
                ("main".into(), 0),
                ("feat-a".into(), 0),
                ("feat-b".into(), 1),
                ("feat-c".into(), 0),
                ("orphan".into(), 0),
            ],
            "children trail their parent, the running one keeps its place, orphan flat"
        );
    }

    /// A parent pinned into the other group is never torn apart from it:
    /// the child stays a flat row of its own group.
    #[test]
    fn worktree_nesting_never_crosses_pin_groups() {
        let (mut app, _main) = link_app();
        lineage_worktree(&mut app, "base", "base", None, true);
        lineage_worktree(&mut app, "leaf", "leaf", Some("base"), false);

        assert_eq!(
            branches_with_depth(&app),
            [("main".into(), 0), ("base".into(), 0), ("leaf".into(), 0)],
            "pinned parent keeps its group, unpinned child stays flat"
        );
    }

    /// A created_from loop in the data degrades to flat placement instead
    /// of looping forever.
    #[test]
    fn worktree_nesting_survives_a_created_from_cycle() {
        let (mut app, _main) = link_app();
        lineage_worktree(&mut app, "x", "x", Some("y"), false);
        lineage_worktree(&mut app, "y", "y", Some("x"), false);

        assert_eq!(
            branches_with_depth(&app),
            [("main".into(), 0), ("x".into(), 0), ("y".into(), 1)],
            "the cycle breaks at one member, everything stays visible"
        );
    }

    /// Codex (ratatui inline viewport) inserts chat history by scrolling a
    /// TOP-ANCHORED DECSTBM region, which stock vt100 discards instead of
    /// saving — leaving nothing to scroll back to. This exercises the
    /// vendored vt100 patch through the real dependency, so it also fails if
    /// the `[patch.crates-io]` wiring is ever dropped.
    #[test]
    fn top_anchored_region_scroll_lands_in_scrollback() {
        let sref = SessionRef::Agent(AgentId::from("test-agent".to_string()));
        let mut term = AttachedTerm::new(sref, 80, 24);

        // Codex-style history insert: region rows 1..=10 (viewport below),
        // cursor at region bottom, newlines scroll history off the top.
        term.parser.process(b"\x1b[1;10r\x1b[10;1H");
        for i in 0..20 {
            term.parser
                .process(format!("history line {i}\r\n").as_bytes());
        }
        term.parser.process(b"\x1b[r");

        term.set_scroll(5);
        assert_eq!(
            term.parser.screen().scrollback(),
            5,
            "rows scrolled out of a top-anchored region must be recallable"
        );
        let top_row = term.parser.screen().contents();
        let top_row = top_row.lines().next().unwrap_or("");
        assert!(
            top_row.starts_with("history line"),
            "scrolled-back view should show an evicted history line, got {top_row:?}"
        );
    }

    /// The alternate screen (vim, htop) has no scrollback buffer, so region
    /// scrolls there must stay discarded even with the vendored patch.
    #[test]
    fn alternate_screen_region_scroll_stays_unscrollable() {
        let sref = SessionRef::Agent(AgentId::from("test-agent".to_string()));
        let mut term = AttachedTerm::new(sref, 80, 24);

        term.parser.process(b"\x1b[?1049h\x1b[1;10r\x1b[10;1H");
        for i in 0..20 {
            term.parser.process(format!("alt line {i}\r\n").as_bytes());
        }

        term.set_scroll(5);
        assert_eq!(
            term.parser.screen().scrollback(),
            0,
            "alternate screen must not accumulate scrollback"
        );
    }

    /// The link scan is memoized per screen generation; new PTY bytes must
    /// invalidate it, or a URL printed after the first scan never gets its
    /// underline (and ⌥click misses it).
    #[test]
    fn link_scan_memo_invalidates_on_new_output() {
        let sref = SessionRef::Agent(AgentId::from("test-agent".to_string()));
        let mut term = AttachedTerm::new(sref, 80, 24);

        term.feed(b"plain text, no links here");
        let (links, files) = term.links();
        assert!(links.is_empty() && files.is_empty(), "nothing to find yet");

        // Served from the memo: same generation, same (empty) answer.
        let (links, _) = term.links();
        assert!(links.is_empty());

        term.feed(b"\r\nsee https://example.com and src/app.rs:12");
        let (links, files) = term.links();
        assert_eq!(links.len(), 1, "new output must be rescanned");
        assert_eq!(links[0].url, "https://example.com");
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path, "src/app.rs");
    }

    #[test]
    fn toggle_reviewed_sinks_marks_and_moves_the_selection() {
        let files = ["a", "b", "c"]
            .map(|p| DiffFile {
                path: p.into(),
                orig_path: None,
                xy: ['M', ' '],
            })
            .to_vec();
        let mut v = DiffView::new(
            crate::git_diff::Source::Checkout("/nonexistent-review".into()),
            "main".into(),
            files,
            true,
        );
        let order = |v: &DiffView| -> Vec<String> {
            v.matches
                .iter()
                .map(|m| v.files[m.file].path.clone())
                .collect()
        };

        // Mark the middle file: it sinks and the next file takes its row.
        v.select(1);
        assert_eq!(v.toggle_reviewed(), Some(true), "moved on to c");
        assert_eq!(order(&v), ["a", "c", "b"]);
        assert_eq!(v.selected_file().unwrap().path, "c");

        // Mark c too: the reviewed zone keeps git order and the selection
        // row lands in it (nothing unreviewed is left below c).
        assert_eq!(v.toggle_reviewed(), Some(true));
        assert_eq!(order(&v), ["a", "b", "c"]);
        assert_eq!(v.selected_file().unwrap().path, "b");

        // Unmark b: it pops back to its natural spot but the selection
        // advances to the next still-marked file (c), so repeated presses
        // clear a batch of marks.
        assert_eq!(v.toggle_reviewed(), Some(true), "advanced to c");
        assert_eq!(order(&v), ["a", "b", "c"]);
        assert_eq!(v.selected_file().unwrap().path, "c");
        assert_eq!(v.reviewed.len(), 1, "only c is still marked");

        // Unmark c — the last mark: nothing left to batch through, so the
        // selection follows the file back to its natural spot — same file,
        // no diff reload.
        assert_eq!(v.toggle_reviewed(), Some(false), "c stays selected");
        assert!(v.reviewed.is_empty());
        assert_eq!(order(&v), ["a", "b", "c"]);
        assert_eq!(v.selected_file().unwrap().path, "c");

        // With every other file reviewed, marking keeps the file selected —
        // there is nowhere further to advance.
        assert_eq!(v.toggle_reviewed(), Some(false), "c stays selected");
        v.select(1);
        assert_eq!(v.toggle_reviewed(), Some(false), "b stays selected");
        v.select(0);
        assert_eq!(v.toggle_reviewed(), Some(false), "a stays selected");
        assert_eq!(order(&v), ["a", "b", "c"]);
        assert_eq!(v.reviewed.len(), 3);

        // Batch unmark from the top of the reviewed zone: each press clears
        // the selected mark and lands on the next one down.
        assert_eq!(v.toggle_reviewed(), Some(true), "a cleared, on to b");
        assert_eq!(v.selected_file().unwrap().path, "b");
        assert_eq!(v.toggle_reviewed(), Some(true), "b cleared, on to c");
        assert_eq!(v.selected_file().unwrap().path, "c");
        assert_eq!(v.toggle_reviewed(), Some(false), "last mark, c stays");
        assert!(v.reviewed.is_empty());
        assert_eq!(order(&v), ["a", "b", "c"]);

        // No visible row (dead-end filter): toggling is a no-op.
        v.filter = "zzz".into();
        v.apply_filter();
        assert_eq!(v.toggle_reviewed(), None);
    }
}
