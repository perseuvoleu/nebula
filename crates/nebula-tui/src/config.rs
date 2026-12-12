//! TUI user settings, read from the same `paths::config_path()` JSON the
//! daemon reads (each side deserializes only its own fields; serde ignores
//! the rest). Loaded fresh at each use so edits apply without restarting
//! the TUI. A missing file or unknown fields fall back to defaults; a
//! malformed file is logged and ignored.
//!
//! The settings overlay is the writer: it patches known keys and leaves
//! any other JSON fields (including future daemon keys) untouched.

use nebula_core::AgentKind;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Values the settings overlay cycles through for `session_idle_timeout`
/// (daemon-owned: how long unwatched idle sessions live before their PTY
/// is reaped).
pub const SESSION_IDLE_TIMEOUTS: &[&str] = &["off", "1m", "5m", "15m", "30m", "1h"];

/// Values the settings overlay cycles through for `auto_archive_after`
/// (daemon-owned: how long finished/fresh/disconnected agents stay
/// unarchived).
pub const AUTO_ARCHIVE_AFTERS: &[&str] = &["off", "1h", "12h", "24h", "72h", "168h"];

/// Editor commands the settings overlay cycles through. Every entry
/// accepts `+<line> <file>`, which is how the overlays launch it. As with
/// models, hand-edited configs can name any command the list doesn't.
pub const EDITORS: &[&str] = &["vim", "nvim", "nano", "emacs", "hx"];

/// Model/effort choices for the new-session submenus and the settings
/// overlay. "default" everywhere means "don't pass the flag — let the CLI
/// pick" and is what the daemon sees as None.
pub const CLAUDE_MODELS: &[&str] = &["default", "fable", "opus", "sonnet", "haiku"];
pub const CLAUDE_EFFORTS: &[&str] = &["default", "low", "medium", "high", "xhigh", "max"];
pub const CODEX_MODELS: &[&str] = &["default", "gpt-5.6-sol", "gpt-5.5"];
pub const CODEX_EFFORTS: &[&str] = &["default", "minimal", "low", "medium", "high", "xhigh"];
/// Pi's `--model` takes a fuzzy pattern resolved against whatever providers
/// the user configured, so this list is just common picks — hand-edited
/// configs can name any pattern.
pub const PI_MODELS: &[&str] = &[
    "default",
    "gpt-5.6-sol",
    "gpt-5.5",
    "fable",
    "opus",
    "deepseek-flash",
];
/// A model from Pi's own registry (`<pi agent dir>/models.json`), offered by
/// name on ⌘T. `model` is provider-qualified (`omlx/<id>`) so Pi's
/// `--model` resolves it exactly instead of fuzzy-matching another provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PiNamedModel {
    pub label: String,
    pub model: String,
    /// The id inside its provider, and that provider's `baseUrl`.
    pub id: String,
    pub base_url: Option<String>,
}

/// Only `id` and `name` are read: provider fields such as `apiKey` can be
/// shell commands Pi runs, so nebula never parses, let alone evaluates, them.
#[derive(Deserialize)]
struct PiRegistry {
    #[serde(default)]
    providers: std::collections::BTreeMap<String, PiProvider>,
}

#[derive(Deserialize)]
struct PiProvider {
    #[serde(rename = "baseUrl")]
    base_url: Option<String>,
    #[serde(default)]
    models: Vec<PiRegistryModel>,
}

#[derive(Deserialize)]
struct PiRegistryModel {
    id: String,
    name: Option<String>,
}

/// Every model in Pi's custom registry; a missing or unreadable file is an
/// empty list, so ⌘T keeps its plain rows. A name two entries share gets
/// its qualified id appended, so no two rows look alike but launch different
/// providers.
pub fn pi_named_models() -> Vec<PiNamedModel> {
    let Some(dir) = pi_agent_dir(env_var("PI_CODING_AGENT_DIR"), env_var("HOME")) else {
        return Vec::new();
    };
    let Ok(text) = std::fs::read_to_string(dir.join("models.json")) else {
        return Vec::new();
    };
    let Ok(registry) = serde_json::from_str::<PiRegistry>(&text) else {
        return Vec::new();
    };
    let mut models: Vec<PiNamedModel> = registry
        .providers
        .into_iter()
        .flat_map(|(provider, p)| {
            let base_url = p.base_url;
            p.models.into_iter().map(move |m| PiNamedModel {
                label: m.name.unwrap_or_else(|| m.id.clone()),
                model: format!("{provider}/{}", m.id),
                id: m.id,
                base_url: base_url.clone(),
            })
        })
        .collect();
    let labels: Vec<String> = models.iter().map(|m| m.label.clone()).collect();
    for m in &mut models {
        if labels.iter().filter(|l| **l == m.label).count() > 1 {
            m.label = format!("{} ({})", m.label, m.model);
        }
    }
    models
}

/// Pi's agent dir as Pi resolves it: `PI_CODING_AGENT_DIR` (a leading `~`
/// is the home dir), else `~/.pi/agent`.
fn pi_agent_dir(configured: Option<String>, home: Option<String>) -> Option<PathBuf> {
    match configured {
        Some(dir) => expand_home(&dir, home.as_deref()),
        None => Some(PathBuf::from(home?).join(".pi").join("agent")),
    }
}

fn expand_home(path: &str, home: Option<&str>) -> Option<PathBuf> {
    match path.strip_prefix('~') {
        Some("") => Some(PathBuf::from(home?)),
        Some(rest) if rest.starts_with('/') => Some(PathBuf::from(home?).join(&rest[1..])),
        _ => Some(PathBuf::from(path)),
    }
}

/// A non-empty environment variable. Tests see only what
/// [`with_env`] injects, so they run the same lookups against temp dirs.
pub fn env_var(name: &str) -> Option<String> {
    #[cfg(test)]
    let value = TEST_ENV.with(|e| e.borrow().get(name).cloned());
    #[cfg(not(test))]
    let value = std::env::var(name).ok();
    value.filter(|v| !v.is_empty())
}

#[cfg(test)]
thread_local! {
    static TEST_ENV: std::cell::RefCell<BTreeMap<String, String>> =
        const { std::cell::RefCell::new(BTreeMap::new()) };
}

#[cfg(test)]
pub fn with_env<T>(vars: &[(&str, &str)], f: impl FnOnce() -> T) -> T {
    let next = vars
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    let prev = TEST_ENV.with(|e| e.replace(next));
    let out = f();
    TEST_ENV.with(|e| e.replace(prev));
    out
}

/// Pi calls it "thinking level" (`--thinking`); it plays the effort role.
pub const PI_EFFORTS: &[&str] = &[
    "default", "off", "minimal", "low", "medium", "high", "xhigh", "max",
];

/// `agy models` (1.5.13). The effort is part of each id, so agy has no
/// effort list; `AgentKind::default_model` is the preselected row.
pub const ANTIGRAVITY_MODELS: &[&str] = &[
    "gemini-4-neon-medium",
    "gemini-4-neon-low",
    "gemini-4-neon-high",
    "gemini-4-neon-xhigh",
    "gemini-4-argon-low",
    "gemini-4-argon-medium",
    "gemini-4-argon-high",
    "gemini-4-hydrogen-low",
    "gemini-4-hydrogen-medium",
    "gemini-4-hydrogen-high",
    "gemini-4-hydrogen-xhigh",
    "gemini-pro-orchestrator-neon",
    "gemini-pro-orchestrator-g1-pro",
    "gemini-3.8-flash-low",
    "gemini-3.8-flash-medium",
    "gemini-3.8-flash-high",
    "claude-opus-5-5-low",
    "claude-opus-5-5-medium",
    "claude-opus-5-5-high",
    "claude-sonnet-5-5-low",
    "claude-sonnet-5-5-medium",
    "claude-sonnet-5-5-high",
    "gpt-oss-120b-medium",
];

/// Model choices for a session kind; empty = no model submenu (Cursor).
pub fn model_choices(kind: AgentKind) -> &'static [&'static str] {
    match kind {
        AgentKind::Claude => CLAUDE_MODELS,
        AgentKind::Codex => CODEX_MODELS,
        AgentKind::Cursor => &[],
        AgentKind::Pi => PI_MODELS,
        AgentKind::Antigravity => ANTIGRAVITY_MODELS,
    }
}

/// Effort choices for a session kind; empty = no effort submenu (Cursor).
pub fn effort_choices(kind: AgentKind) -> &'static [&'static str] {
    match kind {
        AgentKind::Claude => CLAUDE_EFFORTS,
        AgentKind::Codex => CODEX_EFFORTS,
        AgentKind::Cursor => &[],
        AgentKind::Pi => PI_EFFORTS,
        AgentKind::Antigravity => &[],
    }
}

/// One setting row in the overlay; rows live inside a [`SettingsTab`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SettingSpec {
    pub kind: SettingKind,
    pub label: &'static str,
    pub hint: &'static str,
}

/// What a tab shows. Ordinary tabs are a list of value settings; the
/// Hotkeys tab is generated from [`crate::keymap::ACTIONS`] instead, so a
/// new action shows up there without being declared twice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TabBody {
    Values(&'static [SettingSpec]),
    Hotkeys,
}

/// One tab of the settings overlay. Selection indices are per-tab: within
/// a `Values` tab they index its settings, within `Hotkeys` they index
/// `keymap::ACTIONS`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SettingsTab {
    pub title: &'static str,
    pub body: TabBody,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingKind {
    PaletteEnterAttaches,
    GitInitOnCreate,
    Editor,
    SkipSessionNaming,
    SessionIdleTimeout,
    AutoArchiveAfter,
    Notifications,
    Theme,
    Animations,
    FocusTint,
    ClaudeModel,
    ClaudeEffort,
    CodexModel,
    CodexEffort,
    PiModel,
    PiEffort,
}

/// The tab strip, left to right. Ordered by how often a setting gets
/// touched, with Hotkeys last because it is the biggest and the least
/// casual.
pub const SETTINGS_TABS: &[SettingsTab] = &[
    SettingsTab {
        title: "General",
        body: TabBody::Values(&[
            SettingSpec {
                kind: SettingKind::PaletteEnterAttaches,
                label: "Search Enter attaches",
                hint: "Enter in / search opens the session in the terminal",
            },
            SettingSpec {
                kind: SettingKind::GitInitOnCreate,
                label: "git init new projects",
                hint: "When adding a missing directory, run git init in it",
            },
            SettingSpec {
                kind: SettingKind::Editor,
                label: "File editor",
                hint: "Editor f/b/F and ⌥click launch (NEBULA_EDITOR overrides)",
            },
        ]),
    },
    SettingsTab {
        title: "Sessions",
        body: TabBody::Values(&[
            SettingSpec {
                kind: SettingKind::SkipSessionNaming,
                label: "Skip session naming",
                hint: "New agents skip the name prompt and take the auto-title the agent sets",
            },
            SettingSpec {
                kind: SettingKind::SessionIdleTimeout,
                label: "Idle session timeout",
                hint: "Kill idle sessions in unviewed worktrees (pinned/busy spared; off disables)",
            },
            SettingSpec {
                kind: SettingKind::AutoArchiveAfter,
                label: "Auto-archive after",
                hint: "Archive sessions idle this long (pinned/busy/attached spared; off disables)",
            },
            SettingSpec {
                kind: SettingKind::Notifications,
                label: "Notifications",
                hint: "macOS notification when a session needs you and the window isn't focused",
            },
        ]),
    },
    SettingsTab {
        title: "Appearance",
        body: TabBody::Values(&[
            SettingSpec {
                kind: SettingKind::Theme,
                label: "Color theme",
                hint: "Accent colors used across the panels and overlays",
            },
            SettingSpec {
                kind: SettingKind::Animations,
                label: "Animations",
                hint: "Status text sweep and splash motion (off = fewer repaints)",
            },
            SettingSpec {
                kind: SettingKind::FocusTint,
                label: "Focused panel tint",
                hint: "Faint accent-colored background on the focused panel",
            },
        ]),
    },
    SettingsTab {
        title: "Agents",
        body: TabBody::Values(&[
            SettingSpec {
                kind: SettingKind::ClaudeModel,
                label: "Claude model",
                hint: "Default model for new Claude sessions (default = CLI's pick)",
            },
            SettingSpec {
                kind: SettingKind::ClaudeEffort,
                label: "Claude effort",
                hint: "Default reasoning effort for new Claude sessions",
            },
            SettingSpec {
                kind: SettingKind::CodexModel,
                label: "Codex model",
                hint: "Default model for new Codex sessions (default = CLI's pick)",
            },
            SettingSpec {
                kind: SettingKind::CodexEffort,
                label: "Codex effort",
                hint: "Default reasoning effort for new Codex sessions",
            },
            SettingSpec {
                kind: SettingKind::PiModel,
                label: "Pi model",
                hint: "Default model pattern for new Pi sessions (default = CLI's pick)",
            },
            SettingSpec {
                kind: SettingKind::PiEffort,
                label: "Pi thinking",
                hint: "Default thinking level for new Pi sessions",
            },
        ]),
    },
    SettingsTab {
        title: "Hotkeys",
        body: TabBody::Hotkeys,
    },
];

/// Index of the Hotkeys tab, which the overlay special-cases.
pub fn hotkeys_tab() -> usize {
    SETTINGS_TABS
        .iter()
        .position(|t| t.body == TabBody::Hotkeys)
        .expect("SETTINGS_TABS declares a Hotkeys tab")
}

pub fn tab_count() -> usize {
    SETTINGS_TABS.len()
}

/// The value settings of a tab; empty for the Hotkeys tab.
pub fn tab_settings(tab: usize) -> &'static [SettingSpec] {
    match SETTINGS_TABS.get(tab).map(|t| t.body) {
        Some(TabBody::Values(settings)) => settings,
        _ => &[],
    }
}

/// How many selectable rows a tab holds.
pub fn tab_len(tab: usize) -> usize {
    match SETTINGS_TABS.get(tab).map(|t| t.body) {
        Some(TabBody::Values(settings)) => settings.len(),
        Some(TabBody::Hotkeys) => crate::keymap::ACTIONS.len(),
        None => 0,
    }
}

/// The value setting at a tab-local index, if the tab has one there.
pub fn setting_at(tab: usize, index: usize) -> Option<&'static SettingSpec> {
    tab_settings(tab).get(index)
}

/// Where a setting lives, as `(tab, row)`. The overlay addresses settings
/// by position, so anything that wants to talk about one by name — tests,
/// and anything that ever jumps the cursor to a named setting — goes
/// through here rather than hardcoding an index.
pub fn locate(kind: SettingKind) -> Option<(usize, usize)> {
    SETTINGS_TABS.iter().enumerate().find_map(|(t, tab)| {
        match tab.body {
            TabBody::Values(settings) => settings.iter().position(|s| s.kind == kind),
            TabBody::Hotkeys => None,
        }
        .map(|i| (t, i))
    })
}

/// Every value setting, tab by tab, for coverage checks.
pub fn all_settings() -> impl Iterator<Item = (usize, usize, &'static SettingSpec)> {
    SETTINGS_TABS.iter().enumerate().flat_map(|(t, tab)| {
        tab_settings(t).iter().enumerate().map(move |(i, s)| {
            let _ = tab;
            (t, i, s)
        })
    })
}

/// The one-line hint under the selected row, whatever kind of row it is.
pub fn hint_at(tab: usize, index: usize) -> &'static str {
    match SETTINGS_TABS.get(tab).map(|t| t.body) {
        Some(TabBody::Values(settings)) => settings.get(index).map(|s| s.hint).unwrap_or(""),
        Some(TabBody::Hotkeys) => crate::keymap::spec_at(index).map(|s| s.hint).unwrap_or(""),
        None => "",
    }
}

/// One terminal row of the settings overlay body, in display order.
/// Shared by the renderer and mouse hit-testing so they can't drift.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsRow {
    Blank,
    Header(&'static str),
    /// Label + value line for the value setting at this tab-local index.
    Setting(usize),
    /// Label + chord list for `keymap::ACTIONS[index]`.
    Hotkey(usize),
}

impl SettingsRow {
    /// The tab-local selection index this row stands for, if it's one the
    /// cursor can land on.
    pub fn index(self) -> Option<usize> {
        match self {
            SettingsRow::Setting(i) | SettingsRow::Hotkey(i) => Some(i),
            _ => None,
        }
    }
}

pub fn settings_rows(tab: usize) -> Vec<SettingsRow> {
    match SETTINGS_TABS.get(tab).map(|t| t.body) {
        Some(TabBody::Values(settings)) => (0..settings.len()).map(SettingsRow::Setting).collect(),
        Some(TabBody::Hotkeys) => {
            // The action table is already grouped; emit a header whenever
            // the group name changes.
            let mut rows = Vec::new();
            let mut group: Option<&'static str> = None;
            for (i, spec) in crate::keymap::ACTIONS.iter().enumerate() {
                if group != Some(spec.group) {
                    if group.is_some() {
                        rows.push(SettingsRow::Blank);
                    }
                    rows.push(SettingsRow::Header(spec.group));
                    group = Some(spec.group);
                }
                rows.push(SettingsRow::Hotkey(i));
            }
            rows
        }
        None => Vec::new(),
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Config {
    /// `/` palette: Enter on a session attaches and focuses the terminal.
    /// When false, Enter only lands on the session's row in the Sessions
    /// panel (previewing it in the pane). Ctrl+O / Ctrl+F always pick
    /// open / focus explicitly, regardless of this setting.
    pub palette_enter_attaches: bool,
    /// Run `git init` after AddProject creates a missing directory.
    /// Owned by the daemon; the TUI writes it so the settings overlay can
    /// toggle every key in the shared file.
    pub git_init_on_create: bool,
    /// Editor command the file finder (`f`), tree browser (`b`),
    /// find-in-files (`F`), and ⌥click file links launch, invoked as
    /// `<editor> +<line> <file>`. Any command passes through verbatim, so
    /// hand-edited configs can name editors the picker doesn't list. The
    /// `NEBULA_EDITOR` env var overrides it for the process; see
    /// [`Config::editor_command`].
    pub editor: String,
    /// Create new agent sessions straight from the kind picker, with no
    /// name prompt: the session takes the generated default name and is
    /// opted into agent-driven auto-titling, exactly as accepting an empty
    /// prompt does. Off by default — naming a session is the deliberate
    /// choice, and skipping it is opting out of that.
    pub skip_session_naming: bool,
    /// How long an idle session in an unviewed worktree lives before the
    /// daemon reaps its PTY: "1m", "5m", "15m", "30m", "1h"; "off"
    /// disables. Owned by the daemon (which does the parsing and reaping);
    /// the TUI writes it so the settings overlay can cycle it.
    pub session_idle_timeout: String,
    /// How long an unpinned agent may sit finished, fresh or disconnected
    /// before the daemon archives it: "24h" by default; "off" disables.
    /// Daemon-owned like `session_idle_timeout`.
    pub auto_archive_after: String,
    /// Post a macOS notification when the window isn't focused and an
    /// agent flips to needs-feedback or finishes a run. No-op on other
    /// platforms.
    pub notifications: bool,
    /// Color theme name (see `theme::THEMES`). Unknown names fall back to
    /// the default theme.
    pub theme: String,
    /// Master switch for the TUI's animations (the running/needs-feedback
    /// status-text sweep and the splash's motion). Off trades them for
    /// fewer repaints on constrained machines.
    pub animations: bool,
    /// Faint accent-tinted background fill on the focused panel. Off by
    /// default — it's a taste call, not everyone wants the extra color.
    pub focus_tint: bool,
    /// Default model/effort for new Claude / Codex sessions. "default"
    /// means "don't pass the flag" (the CLI picks); any other value is
    /// passed through verbatim, so hand-edited configs can name models the
    /// pickers don't list.
    pub claude_model: String,
    pub claude_effort: String,
    pub codex_model: String,
    pub codex_effort: String,
    /// Pi's pair: the "effort" is its `--thinking` level.
    pub pi_model: String,
    pub pi_effort: String,
    /// The Pi registry model (`provider/id`) the PROJECTS header's switch
    /// loads and unloads in oMLX. Empty: the switch picks the only oMLX
    /// model, or asks once when there are several.
    pub local_model: String,
    /// Hotkey overrides, keyed by `keymap::ActionSpec::id`; the value is a
    /// comma-separated chord list (`"j, down"`), and an empty string means
    /// deliberately unbound. Only rows that differ from the defaults are
    /// written, so the file stays small and new defaults reach existing
    /// installs. See [`crate::keymap`].
    pub keybindings: BTreeMap<String, String>,
    /// The perseu-stack checkout `nebula checkout ff --skills` moves.
    /// Unset: ~/Projects/perseu-stack, then ~/perseu-stack. Hand-edited
    /// only, so `save` leaves it as it is in the file.
    pub skills_repo: Option<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            palette_enter_attaches: true,
            git_init_on_create: true,
            editor: "vim".into(),
            skip_session_naming: false,
            session_idle_timeout: "5m".into(),
            auto_archive_after: "24h".into(),
            notifications: true,
            theme: "default".into(),
            animations: true,
            focus_tint: false,
            claude_model: "default".into(),
            claude_effort: "default".into(),
            codex_model: "default".into(),
            codex_effort: "default".into(),
            pi_model: "default".into(),
            pi_effort: "default".into(),
            local_model: String::new(),
            keybindings: BTreeMap::new(),
            skills_repo: None,
        }
    }
}

impl Config {
    pub fn load() -> Self {
        load_from(&settings_path())
    }

    /// Patch this config's known keys into the JSON file, preserving any
    /// other fields already there.
    pub fn save(&self) -> std::io::Result<()> {
        self.save_to(&settings_path())
    }

    pub fn save_to(&self, path: &Path) -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut root = match std::fs::read_to_string(path) {
            Ok(raw) => serde_json::from_str::<serde_json::Value>(&raw)
                .ok()
                .filter(|v| v.is_object())
                .unwrap_or_else(|| serde_json::json!({})),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => serde_json::json!({}),
            Err(err) => return Err(err),
        };
        let obj = root
            .as_object_mut()
            .expect("root filtered to object or empty object");
        obj.insert(
            "palette_enter_attaches".into(),
            serde_json::json!(self.palette_enter_attaches),
        );
        obj.insert(
            "git_init_on_create".into(),
            serde_json::json!(self.git_init_on_create),
        );
        obj.insert("editor".into(), serde_json::json!(self.editor));
        obj.insert(
            "skip_session_naming".into(),
            serde_json::json!(self.skip_session_naming),
        );
        obj.insert(
            "session_idle_timeout".into(),
            serde_json::json!(self.session_idle_timeout),
        );
        obj.insert(
            "auto_archive_after".into(),
            serde_json::json!(self.auto_archive_after),
        );
        obj.insert(
            "notifications".into(),
            serde_json::json!(self.notifications),
        );
        obj.insert("theme".into(), serde_json::json!(self.theme));
        obj.insert("animations".into(), serde_json::json!(self.animations));
        obj.insert("focus_tint".into(), serde_json::json!(self.focus_tint));
        obj.insert("claude_model".into(), serde_json::json!(self.claude_model));
        obj.insert(
            "claude_effort".into(),
            serde_json::json!(self.claude_effort),
        );
        obj.insert("codex_model".into(), serde_json::json!(self.codex_model));
        obj.insert("codex_effort".into(), serde_json::json!(self.codex_effort));
        obj.insert("pi_model".into(), serde_json::json!(self.pi_model));
        obj.insert("pi_effort".into(), serde_json::json!(self.pi_effort));
        obj.insert("local_model".into(), serde_json::json!(self.local_model));
        obj.insert("keybindings".into(), serde_json::json!(self.keybindings));
        let mut bytes = serde_json::to_vec_pretty(&root)
            .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
        if !bytes.ends_with(b"\n") {
            bytes.push(b'\n');
        }
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, &bytes)?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    }

    /// `theme` resolved to the palette the UI draws with.
    pub fn theme(&self) -> crate::theme::Theme {
        crate::theme::Theme::by_name(&self.theme)
    }

    /// The editor the file overlays launch: `NEBULA_EDITOR` when set,
    /// otherwise the `editor` setting, otherwise vim.
    pub fn editor_command(&self) -> String {
        resolve_editor(std::env::var("NEBULA_EDITOR").ok().as_deref(), &self.editor)
    }

    /// The configured default model for new sessions of `kind`, as the
    /// daemon wants it: None = "default" = don't pass the flag.
    pub fn default_model(&self, kind: AgentKind) -> Option<String> {
        let value = match kind {
            AgentKind::Claude => &self.claude_model,
            AgentKind::Codex => &self.codex_model,
            AgentKind::Cursor => return None,
            AgentKind::Pi => &self.pi_model,
            AgentKind::Antigravity => return kind.default_model().map(String::from),
        };
        non_default(value)
    }

    /// The configured default effort for new sessions of `kind`;
    /// None = "default" = don't pass the flag.
    pub fn default_effort(&self, kind: AgentKind) -> Option<String> {
        let value = match kind {
            AgentKind::Claude => &self.claude_effort,
            AgentKind::Codex => &self.codex_effort,
            AgentKind::Cursor | AgentKind::Antigravity => return None,
            AgentKind::Pi => &self.pi_effort,
        };
        non_default(value)
    }

    /// Hotkeys as the event loop dispatches them: defaults with this
    /// config's overrides applied.
    pub fn keymap(&self) -> crate::keymap::Keymap {
        crate::keymap::Keymap::from_overrides(&self.keybindings)
    }

    pub fn value_label(&self, kind: SettingKind) -> String {
        match kind {
            SettingKind::PaletteEnterAttaches => on_off(self.palette_enter_attaches).into(),
            SettingKind::GitInitOnCreate => on_off(self.git_init_on_create).into(),
            SettingKind::Editor => self.editor.clone(),
            SettingKind::SkipSessionNaming => on_off(self.skip_session_naming).into(),
            SettingKind::SessionIdleTimeout => self.session_idle_timeout.clone(),
            SettingKind::AutoArchiveAfter => self.auto_archive_after.clone(),
            SettingKind::Notifications => on_off(self.notifications).into(),
            SettingKind::Theme => self.theme.clone(),
            SettingKind::Animations => on_off(self.animations).into(),
            SettingKind::FocusTint => on_off(self.focus_tint).into(),
            SettingKind::ClaudeModel => self.claude_model.clone(),
            SettingKind::ClaudeEffort => self.claude_effort.clone(),
            SettingKind::CodexModel => self.codex_model.clone(),
            SettingKind::CodexEffort => self.codex_effort.clone(),
            SettingKind::PiModel => self.pi_model.clone(),
            SettingKind::PiEffort => self.pi_effort.clone(),
        }
    }

    /// `delta == 0` means activate (toggle a bool, cycle a choice forward).
    /// Non-zero delta cycles a choice; bools still toggle. `index` is
    /// tab-local — the Hotkeys tab has no cyclable values and no-ops here.
    pub fn cycle(&mut self, tab: usize, index: usize, delta: i32) {
        let Some(spec) = setting_at(tab, index) else {
            return;
        };
        let step = if delta == 0 { 1 } else { delta };
        match spec.kind {
            SettingKind::PaletteEnterAttaches => {
                self.palette_enter_attaches = !self.palette_enter_attaches;
            }
            SettingKind::GitInitOnCreate => {
                self.git_init_on_create = !self.git_init_on_create;
            }
            SettingKind::Editor => {
                self.editor = cycle_choice(&self.editor, EDITORS, step).into();
            }
            SettingKind::SkipSessionNaming => {
                self.skip_session_naming = !self.skip_session_naming;
            }
            SettingKind::SessionIdleTimeout => {
                self.session_idle_timeout =
                    cycle_choice(&self.session_idle_timeout, SESSION_IDLE_TIMEOUTS, step).into();
            }
            SettingKind::AutoArchiveAfter => {
                self.auto_archive_after =
                    cycle_choice(&self.auto_archive_after, AUTO_ARCHIVE_AFTERS, step).into();
            }
            SettingKind::Notifications => {
                self.notifications = !self.notifications;
            }
            SettingKind::Theme => {
                self.theme = cycle_choice(&self.theme, crate::theme::THEMES, step).into();
            }
            SettingKind::Animations => {
                self.animations = !self.animations;
            }
            SettingKind::FocusTint => {
                self.focus_tint = !self.focus_tint;
            }
            SettingKind::ClaudeModel => {
                self.claude_model = cycle_choice(&self.claude_model, CLAUDE_MODELS, step).into();
            }
            SettingKind::ClaudeEffort => {
                self.claude_effort = cycle_choice(&self.claude_effort, CLAUDE_EFFORTS, step).into();
            }
            SettingKind::CodexModel => {
                self.codex_model = cycle_choice(&self.codex_model, CODEX_MODELS, step).into();
            }
            SettingKind::CodexEffort => {
                self.codex_effort = cycle_choice(&self.codex_effort, CODEX_EFFORTS, step).into();
            }
            SettingKind::PiModel => {
                self.pi_model = cycle_choice(&self.pi_model, PI_MODELS, step).into();
            }
            SettingKind::PiEffort => {
                self.pi_effort = cycle_choice(&self.pi_effort, PI_EFFORTS, step).into();
            }
        }
    }
}

/// First non-blank of env override → configured value → vim.
fn resolve_editor(env: Option<&str>, configured: &str) -> String {
    for value in [env.unwrap_or(""), configured] {
        let value = value.trim();
        if !value.is_empty() {
            return value.to_string();
        }
    }
    "vim".into()
}

/// "default" (or blank) → None; anything else passes through.
fn non_default(value: &str) -> Option<String> {
    let value = value.trim();
    (!value.is_empty() && !value.eq_ignore_ascii_case("default")).then(|| value.to_string())
}

fn on_off(v: bool) -> &'static str {
    if v {
        "on"
    } else {
        "off"
    }
}

fn cycle_choice<'a>(current: &str, choices: &[&'a str], delta: i32) -> &'a str {
    let n = choices.len() as i32;
    let pos = choices
        .iter()
        .position(|c| c.eq_ignore_ascii_case(current.trim()))
        .unwrap_or(0) as i32;
    choices[(pos + delta).rem_euclid(n) as usize]
}

fn load_from(path: &Path) -> Config {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return Config::default();
    };
    serde_json::from_str(&raw).unwrap_or_else(|err| {
        tracing::warn!("ignoring malformed {}: {err}", path.display());
        Config::default()
    })
}

fn settings_path() -> PathBuf {
    #[cfg(test)]
    {
        if let Some(path) = CONFIG_PATH_OVERRIDE.with(|p| p.borrow().clone()) {
            return path;
        }
    }
    nebula_core::paths::config_path()
}

#[cfg(test)]
thread_local! {
    static CONFIG_PATH_OVERRIDE: std::cell::RefCell<Option<PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub fn with_config_path<T>(path: PathBuf, f: impl FnOnce() -> T) -> T {
    CONFIG_PATH_OVERRIDE.with(|slot| {
        let prev = slot.replace(Some(path));
        let out = f();
        slot.replace(prev);
        out
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keymap::Keymap;

    #[test]
    fn pi_registry_resolves_like_pi_and_disambiguates_shared_names() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join("pi-profile");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("models.json"),
            serde_json::json!({"providers": {
                "omlx": {"baseUrl": "http://127.0.0.1:8000/v1", "models": [
                    {"id": "qwen-local", "name": "Qwen"},
                    {"id": "inkling", "name": "Inkling"}
                ]},
                "hosted": {"models": [{"id": "qwen-cloud", "name": "Qwen"}]}
            }})
            .to_string(),
        )
        .unwrap();
        let home_s = home.path().to_str().unwrap();
        let labels = with_env(
            &[("HOME", home_s), ("PI_CODING_AGENT_DIR", "~/pi-profile")],
            || {
                pi_named_models()
                    .into_iter()
                    .map(|m| (m.label, m.model))
                    .collect::<Vec<_>>()
            },
        );
        assert_eq!(
            labels,
            [
                (
                    "Qwen (hosted/qwen-cloud)".to_string(),
                    "hosted/qwen-cloud".to_string()
                ),
                (
                    "Qwen (omlx/qwen-local)".to_string(),
                    "omlx/qwen-local".to_string()
                ),
                ("Inkling".to_string(), "omlx/inkling".to_string()),
            ]
        );
        assert_eq!(
            pi_agent_dir(None, Some("/h".into())),
            Some(PathBuf::from("/h/.pi/agent"))
        );
        assert_eq!(
            pi_agent_dir(Some("/abs".into()), None),
            Some(PathBuf::from("/abs"))
        );
        assert_eq!(
            pi_agent_dir(Some("~/p".into()), None),
            None,
            "no home, no guess"
        );
        assert!(
            with_env(&[], pi_named_models).is_empty(),
            "no env, no registry"
        );
    }

    #[test]
    fn defaults_enter_attaches() {
        assert!(Config::default().palette_enter_attaches);
        let cfg: Config = serde_json::from_str("{}").unwrap();
        assert!(cfg.palette_enter_attaches);
        let cfg: Config = serde_json::from_str(r#"{"palette_enter_attaches": false}"#).unwrap();
        assert!(!cfg.palette_enter_attaches);
    }

    #[test]
    fn daemon_fields_are_ignored() {
        let cfg: Config = serde_json::from_str(r#"{"git_init_on_create": false}"#).unwrap();
        assert!(cfg.palette_enter_attaches);
        assert!(!cfg.git_init_on_create);
    }

    #[test]
    fn skip_session_naming_defaults_off_toggles_and_persists() {
        assert!(
            !Config::default().skip_session_naming,
            "naming is the default; skipping it is opt-in"
        );
        let cfg: Config = serde_json::from_str("{}").unwrap();
        assert!(!cfg.skip_session_naming);

        let mut cfg = Config::default();
        let (tab, row) = locate(SettingKind::SkipSessionNaming).unwrap();
        assert_eq!(cfg.value_label(SettingKind::SkipSessionNaming), "off");
        cfg.cycle(tab, row, 0);
        assert!(cfg.skip_session_naming);
        assert_eq!(cfg.value_label(SettingKind::SkipSessionNaming), "on");

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        cfg.save_to(&path).unwrap();
        assert!(load_from(&path).skip_session_naming);
    }

    #[test]
    fn cycle_toggles_bools_and_walks_choices() {
        let mut cfg = Config::default();
        let (t, r) = locate(SettingKind::PaletteEnterAttaches).unwrap();
        assert!(cfg.palette_enter_attaches);
        cfg.cycle(t, r, 0);
        assert!(!cfg.palette_enter_attaches);
        cfg.cycle(t, r, 1);
        assert!(cfg.palette_enter_attaches);

        assert_eq!(cfg.session_idle_timeout, "5m");
        let (t, r) = locate(SettingKind::SessionIdleTimeout).unwrap();
        cfg.cycle(t, r, 0);
        assert_eq!(cfg.session_idle_timeout, "15m");
        cfg.cycle(t, r, -1);
        assert_eq!(cfg.session_idle_timeout, "5m");
        cfg.cycle(t, r, -1);
        assert_eq!(cfg.session_idle_timeout, "1m");
    }

    #[test]
    fn editor_defaults_cycles_and_persists() {
        let mut cfg = Config::default();
        assert_eq!(cfg.editor, "vim");
        let (tab, row) = locate(SettingKind::Editor).unwrap();
        cfg.cycle(tab, row, 1);
        assert_eq!(cfg.editor, "nvim");
        cfg.cycle(tab, row, -1);
        assert_eq!(cfg.editor, "vim");
        // Hand-edited commands the picker doesn't list cycle from the start.
        cfg.editor = "kak".into();
        cfg.cycle(tab, row, 1);
        assert_eq!(cfg.editor, "nvim");

        cfg.editor = "nvim".into();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        cfg.save_to(&path).unwrap();
        assert_eq!(load_from(&path).editor, "nvim");
        // A config predating the key keeps vim.
        let cfg: Config = serde_json::from_str("{}").unwrap();
        assert_eq!(cfg.editor, "vim");
    }

    #[test]
    fn editor_resolution_prefers_env_then_setting_then_vim() {
        assert_eq!(resolve_editor(Some("hx"), "nvim"), "hx");
        assert_eq!(resolve_editor(Some("  "), "nvim"), "nvim");
        assert_eq!(resolve_editor(None, " nvim "), "nvim");
        assert_eq!(resolve_editor(None, ""), "vim");
    }

    #[test]
    fn session_idle_timeout_cycles_and_persists() {
        let mut cfg = Config::default();
        assert_eq!(cfg.session_idle_timeout, "5m");
        let (tab, row) = locate(SettingKind::SessionIdleTimeout).unwrap();
        cfg.cycle(tab, row, 1);
        assert_eq!(cfg.session_idle_timeout, "15m");
        cfg.cycle(tab, row, -2);
        assert_eq!(cfg.session_idle_timeout, "1m");
        cfg.cycle(tab, row, -1);
        assert_eq!(cfg.session_idle_timeout, "off");

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        cfg.save_to(&path).unwrap();
        assert_eq!(load_from(&path).session_idle_timeout, "off");
    }

    #[test]
    fn auto_archive_after_cycles_and_persists() {
        let mut cfg = Config::default();
        assert_eq!(cfg.auto_archive_after, "24h");
        let (tab, row) = locate(SettingKind::AutoArchiveAfter).unwrap();
        assert_eq!(
            locate(SettingKind::SessionIdleTimeout).unwrap(),
            (tab, row - 1)
        );
        cfg.cycle(tab, row, 1);
        assert_eq!(cfg.auto_archive_after, "72h");
        cfg.cycle(tab, row, -2);
        assert_eq!(cfg.auto_archive_after, "12h");
        cfg.cycle(tab, row, -2);
        assert_eq!(cfg.auto_archive_after, "off");
        assert_eq!(cfg.value_label(SettingKind::AutoArchiveAfter), "off");

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        cfg.save_to(&path).unwrap();
        assert_eq!(load_from(&path).auto_archive_after, "off");
    }

    #[test]
    fn theme_cycles_through_presets_and_resolves() {
        let mut cfg = Config::default();
        assert_eq!(cfg.theme, "default");
        assert_eq!(cfg.theme(), crate::theme::Theme::default());
        let (tab, theme_row) = locate(SettingKind::Theme).unwrap();
        cfg.cycle(tab, theme_row, 1);
        assert_eq!(cfg.theme, "ocean");
        assert_ne!(cfg.theme(), crate::theme::Theme::default());
        cfg.cycle(tab, theme_row, -1);
        assert_eq!(cfg.theme, "default");
        // Unknown names (hand-edited config) cycle from the start and
        // resolve to the default palette rather than erroring.
        cfg.theme = "sparkle".into();
        assert_eq!(cfg.theme(), crate::theme::Theme::default());
    }

    #[test]
    fn notifications_default_on_toggle_and_persist() {
        let mut cfg = Config::default();
        assert!(cfg.notifications);
        let (tab, row) = locate(SettingKind::Notifications).unwrap();
        cfg.cycle(tab, row, 0);
        assert!(!cfg.notifications);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        cfg.save_to(&path).unwrap();
        assert!(!load_from(&path).notifications);
        // A config predating the key keeps notifications on.
        let cfg: Config = serde_json::from_str("{}").unwrap();
        assert!(cfg.notifications);
    }

    #[test]
    fn animations_default_on_toggle_and_persist() {
        let mut cfg = Config::default();
        assert!(cfg.animations);
        let (tab, row) = locate(SettingKind::Animations).unwrap();
        cfg.cycle(tab, row, 0);
        assert!(!cfg.animations);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        cfg.save_to(&path).unwrap();
        assert!(!load_from(&path).animations);
        // A config predating the key keeps animations on.
        let cfg: Config = serde_json::from_str("{}").unwrap();
        assert!(cfg.animations);
    }

    #[test]
    fn focus_tint_default_off_toggle_and_persist() {
        let mut cfg = Config::default();
        assert!(!cfg.focus_tint);
        let (tab, row) = locate(SettingKind::FocusTint).unwrap();
        cfg.cycle(tab, row, 0);
        assert!(cfg.focus_tint);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        cfg.save_to(&path).unwrap();
        assert!(load_from(&path).focus_tint);
        // A config predating the key keeps the tint off.
        let cfg: Config = serde_json::from_str("{}").unwrap();
        assert!(!cfg.focus_tint);
    }

    #[test]
    fn model_effort_defaults_resolve_and_cycle() {
        let mut cfg = Config::default();
        // "default" everywhere → no flags for any kind.
        assert_eq!(cfg.default_model(AgentKind::Claude), None);
        assert_eq!(cfg.default_effort(AgentKind::Claude), None);
        assert_eq!(cfg.default_model(AgentKind::Codex), None);
        assert_eq!(cfg.default_effort(AgentKind::Codex), None);

        cfg.claude_model = "opus".into();
        cfg.codex_effort = "high".into();
        assert_eq!(
            cfg.default_model(AgentKind::Claude).as_deref(),
            Some("opus")
        );
        assert_eq!(cfg.default_effort(AgentKind::Claude), None);
        assert_eq!(cfg.default_model(AgentKind::Codex), None);
        assert_eq!(
            cfg.default_effort(AgentKind::Codex).as_deref(),
            Some("high")
        );
        // Cursor has no model/effort knobs regardless of settings.
        assert_eq!(cfg.default_model(AgentKind::Cursor), None);
        assert_eq!(cfg.default_effort(AgentKind::Cursor), None);

        // The settings rows walk the same choice lists the submenus show.
        let (tab, row) = locate(SettingKind::ClaudeModel).unwrap();
        cfg.claude_model = "default".into();
        cfg.cycle(tab, row, 1);
        assert_eq!(cfg.claude_model, "fable");
        cfg.cycle(tab, row, -1);
        assert_eq!(cfg.claude_model, "default");
        let (tab, row) = locate(SettingKind::CodexEffort).unwrap();
        cfg.cycle(tab, row, 0);
        assert_eq!(
            cfg.codex_effort, "xhigh",
            "activate steps forward from high"
        );
    }

    #[test]
    fn save_persists_model_effort_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let cfg = Config {
            claude_model: "sonnet".into(),
            codex_effort: "xhigh".into(),
            ..Config::default()
        };
        cfg.save_to(&path).unwrap();
        let reread = load_from(&path);
        assert_eq!(reread.claude_model, "sonnet");
        assert_eq!(reread.claude_effort, "default");
        assert_eq!(reread.codex_model, "default");
        assert_eq!(reread.codex_effort, "xhigh");
    }

    #[test]
    fn save_patches_known_keys_and_keeps_unknown_fields() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(
            &path,
            r#"{
  "git_init_on_create": false,
  "future_daemon_flag": true,
  "recent_window": "5m",
  "prewarm_sessions": true
}
"#,
        )
        .unwrap();

        let mut cfg = load_from(&path);
        assert!(!cfg.git_init_on_create);
        cfg.palette_enter_attaches = false;
        cfg.git_init_on_create = true;
        cfg.save_to(&path).unwrap();

        let saved: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(saved["palette_enter_attaches"], false);
        assert_eq!(saved["git_init_on_create"], true);
        assert_eq!(saved["recent_window"], "5m", "a retired key is left alone");
        assert_eq!(
            saved["prewarm_sessions"], true,
            "a retired key is left alone"
        );
        assert_eq!(saved["future_daemon_flag"], true);
    }

    #[test]
    fn tabs_cover_every_setting_once_and_rows_match() {
        // Every SettingKind appears exactly once across the tabs.
        let mut kinds: Vec<SettingKind> = all_settings().map(|(_, _, s)| s.kind).collect();
        let total = kinds.len();
        kinds.sort_by_key(|k| format!("{k:?}"));
        kinds.dedup();
        assert_eq!(kinds.len(), total, "a kind repeats across tabs");

        // Each tab's rows walk its own index space, in order.
        for (t, tab) in SETTINGS_TABS.iter().enumerate() {
            let indices: Vec<usize> = settings_rows(t)
                .into_iter()
                .filter_map(|row| row.index())
                .collect();
            assert_eq!(
                indices,
                (0..tab_len(t)).collect::<Vec<_>>(),
                "{} rows",
                tab.title
            );
        }

        // Value tabs are a bare list; only Hotkeys carries headers.
        for (t, tab) in SETTINGS_TABS.iter().enumerate() {
            let headers = settings_rows(t)
                .into_iter()
                .filter(|row| matches!(row, SettingsRow::Header(_)))
                .count();
            match tab.body {
                TabBody::Values(_) => assert_eq!(headers, 0, "{}", tab.title),
                TabBody::Hotkeys => assert!(headers > 0, "hotkeys tab groups its rows"),
            }
        }
    }

    #[test]
    fn every_tab_holds_something() {
        assert!(tab_count() >= 2);
        for (t, tab) in SETTINGS_TABS.iter().enumerate() {
            assert!(tab_len(t) > 0, "{} is empty", tab.title);
            assert!(!tab.title.is_empty());
        }
        assert_eq!(tab_len(hotkeys_tab()), crate::keymap::ACTIONS.len());
    }

    #[test]
    fn keybindings_round_trip_through_the_config_file() {
        let mut cfg = Config::default();
        assert!(cfg.keybindings.is_empty(), "no overrides out of the box");
        let mut keymap = cfg.keymap();
        let quit = crate::keymap::index_of(crate::keymap::Action::Quit).unwrap();
        keymap.bind(quit, crate::keymap::KeyChord::parse("f9").unwrap(), false);
        cfg.keybindings = keymap.overrides();

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        cfg.save_to(&path).unwrap();
        let reloaded = load_from(&path);
        assert_eq!(
            reloaded.keybindings.get("quit").map(String::as_str),
            Some("f9")
        );
        assert_eq!(
            reloaded.keymap().lookup(
                crate::keymap::Scope::Global,
                &crate::keymap::KeyChord::parse("f9").unwrap()
            ),
            Some(crate::keymap::Action::Quit)
        );
        // A config predating the key still gets the full default keymap.
        let old: Config = serde_json::from_str("{}").unwrap();
        assert_eq!(
            old.keymap().label(crate::keymap::Action::Quit),
            Keymap::default().label(crate::keymap::Action::Quit)
        );
    }

    #[test]
    fn save_creates_file_when_missing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("config.json");
        Config::default().save_to(&path).unwrap();
        let saved: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(saved["palette_enter_attaches"], true);
        assert_eq!(saved["git_init_on_create"], true);
    }
}
