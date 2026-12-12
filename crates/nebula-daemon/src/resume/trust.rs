use std::path::{Component, Path, PathBuf};

use serde::Deserialize;

#[derive(Debug, Clone)]
pub struct TrustTable {
    rules: Vec<Rule>,
    drop_flags: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rule {
    pub name: String,
    pub program: String,
    pub shape: Shape,
    pub dirs: Vec<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Shape {
    Fixed(Vec<Matcher>),
    AnyArgs { drop_flags: Vec<String> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Matcher {
    Lit(String),
    Uuid,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResumeCommand {
    pub rule: String,
    pub argv: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Untrusted {
    NoRule,
    DirNotAllowed,
    ExtraArgument,
    RelativeProgram,
}

pub const DEFAULT_DROP_FLAGS: &[&str] = &["--dangerously-skip-permissions"];

impl Default for TrustTable {
    fn default() -> Self {
        Self {
            rules: vec![builtin_pi_rule()],
            drop_flags: DEFAULT_DROP_FLAGS
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
        }
    }
}

fn builtin_pi_rule() -> Rule {
    Rule {
        name: "pi".to_string(),
        program: "pi".to_string(),
        shape: Shape::Fixed(vec![
            Matcher::Lit("pi".to_string()),
            Matcher::Lit("--session".to_string()),
            Matcher::Uuid,
        ]),
        dirs: Vec::new(),
    }
}

#[derive(Debug, Deserialize)]
struct ResumeFileConfig {
    #[serde(default)]
    drop_flags: Option<Vec<String>>,
    #[serde(default)]
    rules: Vec<RuleConfig>,
}

#[derive(Debug, Deserialize)]
struct RuleConfig {
    #[serde(default)]
    name: Option<String>,
    program: String,
    #[serde(default)]
    dirs: Vec<String>,
    #[serde(default)]
    drop_flags: Vec<String>,
}

impl TrustTable {
    pub fn load() -> Self {
        let path = nebula_core::paths::config_path().with_file_name("resume.json");
        let home = std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        Self::load_from(&path, home.as_deref())
    }

    pub fn load_from(path: &Path, home: Option<&Path>) -> Self {
        let raw = match std::fs::read_to_string(path) {
            Ok(raw) => raw,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Self::default(),
            Err(err) => {
                tracing::warn!("ignoring unreadable {}: {err}", path.display());
                return Self::default();
            }
        };
        let cfg = match serde_json::from_str::<ResumeFileConfig>(&raw) {
            Ok(cfg) => cfg,
            Err(err) => {
                tracing::warn!("ignoring malformed {}: {err}", path.display());
                return Self::default();
            }
        };
        let mut table = Self::default();
        if let Some(flags) = cfg.drop_flags {
            table.drop_flags = flags;
        }
        for r in cfg.rules {
            if r.program.is_empty() {
                continue;
            }
            let name = r.name.unwrap_or_else(|| r.program.clone());
            let dirs = r.dirs.iter().map(|d| expand_tilde(d, home)).collect();
            table.rules.push(Rule {
                name,
                program: r.program,
                shape: Shape::AnyArgs {
                    drop_flags: r.drop_flags,
                },
                dirs,
            });
        }
        table
    }

    pub fn check(&self, argv: &[String], cwd: &Path) -> Result<ResumeCommand, Untrusted> {
        let Some(program) = argv.first() else {
            return Err(Untrusted::NoRule);
        };
        if program.is_empty() {
            return Err(Untrusted::NoRule);
        }
        if program.contains('/') && !Path::new(program).is_absolute() {
            return Err(Untrusted::RelativeProgram);
        }

        let mut best_err = Untrusted::NoRule;
        for rule in &self.rules {
            if rule.program != *program {
                continue;
            }
            match check_rule(rule, argv, cwd, &self.drop_flags) {
                Ok(cmd) => return Ok(cmd),
                Err(err) => {
                    if err_priority(err) > err_priority(best_err) {
                        best_err = err;
                    }
                }
            }
        }
        Err(best_err)
    }
}

fn expand_tilde(raw: &str, home: Option<&Path>) -> PathBuf {
    if raw == "~" {
        if let Some(h) = home {
            return h.to_path_buf();
        }
    } else if let Some(rest) = raw.strip_prefix("~/") {
        if let Some(h) = home {
            return h.join(rest);
        }
    }
    PathBuf::from(raw)
}

fn has_parent_dir(path: &Path) -> bool {
    path.components().any(|c| matches!(c, Component::ParentDir))
}

fn dir_matches(prefix: &Path, cwd: &Path) -> bool {
    if !prefix.is_absolute() || has_parent_dir(prefix) {
        return false;
    }
    if !cwd.is_absolute() || has_parent_dir(cwd) {
        return false;
    }
    cwd.starts_with(prefix)
}

fn dir_allowed(dirs: &[PathBuf], cwd: &Path) -> bool {
    dirs.is_empty() || dirs.iter().any(|p| dir_matches(p, cwd))
}

fn err_priority(err: Untrusted) -> u8 {
    match err {
        Untrusted::NoRule => 0,
        Untrusted::ExtraArgument => 1,
        Untrusted::DirNotAllowed => 2,
        Untrusted::RelativeProgram => 3,
    }
}

fn check_rule(
    rule: &Rule,
    argv: &[String],
    cwd: &Path,
    table_drop_flags: &[String],
) -> Result<ResumeCommand, Untrusted> {
    match &rule.shape {
        Shape::Fixed(matchers) => {
            if argv.len() < matchers.len() {
                return Err(Untrusted::NoRule);
            }
            for (arg, matcher) in argv.iter().zip(matchers.iter()) {
                if !matcher.matches(arg) {
                    return Err(Untrusted::NoRule);
                }
            }
            if argv.len() > matchers.len() {
                return Err(Untrusted::ExtraArgument);
            }
            if !dir_allowed(&rule.dirs, cwd) {
                return Err(Untrusted::DirNotAllowed);
            }
            Ok(ResumeCommand {
                rule: rule.name.clone(),
                argv: argv.to_vec(),
            })
        }
        Shape::AnyArgs { drop_flags } => {
            if !dir_allowed(&rule.dirs, cwd) {
                return Err(Untrusted::DirNotAllowed);
            }
            let mut filtered = Vec::with_capacity(argv.len());
            filtered.push(argv[0].clone());
            for arg in &argv[1..] {
                if !is_dropped_flag(arg, table_drop_flags, drop_flags) {
                    filtered.push(arg.clone());
                }
            }
            Ok(ResumeCommand {
                rule: rule.name.clone(),
                argv: filtered,
            })
        }
    }
}

fn is_dropped_flag(arg: &str, table_flags: &[String], rule_flags: &[String]) -> bool {
    table_flags
        .iter()
        .chain(rule_flags.iter())
        .filter(|f| !f.is_empty())
        .any(|flag| {
            arg == flag
                || arg
                    .strip_prefix(flag.as_str())
                    .is_some_and(|rest| rest.starts_with('='))
        })
}

impl Matcher {
    fn matches(&self, arg: &str) -> bool {
        match self {
            Matcher::Lit(lit) => arg == lit,
            Matcher::Uuid => is_uuid(arg),
        }
    }
}

fn is_uuid(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    for (i, &b) in bytes.iter().enumerate() {
        let is_dash = matches!(i, 8 | 13 | 18 | 23);
        if is_dash {
            if b != b'-' {
                return false;
            }
        } else if !b.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn builtin_pi_trusts_session_uuid() {
        let table = TrustTable::default();
        let uuid = "015d3962-6f9e-45c3-92bc-c7cef5068215";
        let argv = args(&["pi", "--session", uuid]);

        let cmd = table.check(&argv, Path::new("/tmp")).expect("pi trusted");
        assert_eq!(cmd.rule, "pi");
        assert_eq!(cmd.argv, argv);
    }

    #[test]
    fn builtin_pi_rejects_bad_uuid_extra_arg_and_non_bare_program() {
        let table = TrustTable::default();
        let uuid = "015d3962-6f9e-45c3-92bc-c7cef5068215";
        let cwd = Path::new("/tmp");

        assert_eq!(
            table.check(&args(&["pi", "--session", "notauuid"]), cwd),
            Err(Untrusted::NoRule)
        );
        assert_eq!(
            table.check(&args(&["pi", "--session", uuid, "extra"]), cwd),
            Err(Untrusted::ExtraArgument)
        );
        assert_eq!(
            table.check(&args(&["/tmp/x/pi", "--session", uuid]), cwd),
            Err(Untrusted::NoRule)
        );
        assert_eq!(
            table.check(&args(&["./pi", "--session", uuid]), cwd),
            Err(Untrusted::RelativeProgram)
        );
    }

    #[test]
    fn user_rule_dir_prefixes_match_components_expand_tilde_and_reject_parent_dir() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("resume.json");
        std::fs::write(
            &path,
            r#"{
                "rules": [
                    { "name": "claude", "program": "claude", "dirs": ["~/code", "/code"] }
                ]
            }"#,
        )
        .unwrap();

        let table = TrustTable::load_from(&path, Some(Path::new("/home/alice")));
        let argv = args(&["claude", "--resume", "abc"]);

        let ok_home = table
            .check(&argv, Path::new("/home/alice/code/proj"))
            .expect("under ~/code");
        assert_eq!(ok_home.rule, "claude");
        assert_eq!(ok_home.argv, argv);

        assert!(table.check(&argv, Path::new("/home/alice/code")).is_ok());
        assert!(table.check(&argv, Path::new("/code/proj")).is_ok());

        assert_eq!(
            table.check(&argv, Path::new("/code2")),
            Err(Untrusted::DirNotAllowed)
        );
        assert_eq!(
            table.check(&argv, Path::new("/code2/proj")),
            Err(Untrusted::DirNotAllowed)
        );
        assert_eq!(
            table.check(&argv, Path::new("/home/alice/code2/proj")),
            Err(Untrusted::DirNotAllowed)
        );
        assert_eq!(
            table.check(&argv, Path::new("/code/../etc")),
            Err(Untrusted::DirNotAllowed)
        );
        assert_eq!(
            table.check(&argv, Path::new("/code/sub/../other")),
            Err(Untrusted::DirNotAllowed)
        );
        assert_eq!(
            table.check(&argv, Path::new("/home/alice/code/../secrets")),
            Err(Untrusted::DirNotAllowed)
        );
    }

    #[test]
    fn dropped_flags_strip_both_bare_and_equals_forms() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("resume.json");
        std::fs::write(
            &path,
            r#"{
                "rules": [
                    { "name": "tool", "program": "tool", "drop_flags": ["--f"] }
                ]
            }"#,
        )
        .unwrap();

        let table = TrustTable::load_from(&path, None);
        let cmd = table
            .check(
                &args(&["tool", "--f", "--keep", "--f=v", "--foo", "--foo=bar"]),
                Path::new("/tmp"),
            )
            .expect("tool trusted");
        assert_eq!(cmd.argv, args(&["tool", "--keep", "--foo", "--foo=bar"]));
    }

    #[test]
    fn dangerously_skip_permissions_dropped_by_default_and_kept_with_empty_drop_flags() {
        let dir = tempfile::tempdir().unwrap();
        let default_path = dir.path().join("default.json");
        std::fs::write(&default_path, r#"{ "rules": [{ "program": "claude" }] }"#).unwrap();

        let table = TrustTable::load_from(&default_path, None);
        let cmd = table
            .check(
                &args(&[
                    "claude",
                    "--dangerously-skip-permissions",
                    "--dangerously-skip-permissions=true",
                    "--resume",
                    "abc",
                ]),
                Path::new("/tmp"),
            )
            .expect("claude trusted");
        assert_eq!(cmd.argv, args(&["claude", "--resume", "abc"]));

        let keep_path = dir.path().join("keep.json");
        std::fs::write(
            &keep_path,
            r#"{ "drop_flags": [], "rules": [{ "program": "claude" }] }"#,
        )
        .unwrap();

        let table = TrustTable::load_from(&keep_path, None);
        let argv = args(&[
            "claude",
            "--dangerously-skip-permissions",
            "--resume",
            "abc",
        ]);
        let cmd = table
            .check(&argv, Path::new("/tmp"))
            .expect("claude trusted");
        assert_eq!(cmd.argv, argv);
    }

    #[test]
    fn malformed_file_returns_builtins_and_emits_one_warning() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        use tracing_subscriber::layer::SubscriberExt;

        struct WarnCounter(Arc<AtomicUsize>);
        impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for WarnCounter {
            fn on_event(
                &self,
                event: &tracing::Event<'_>,
                _ctx: tracing_subscriber::layer::Context<'_, S>,
            ) {
                if *event.metadata().level() == tracing::Level::WARN {
                    self.0.fetch_add(1, Ordering::SeqCst);
                }
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let bad_path = dir.path().join("resume.json");
        std::fs::write(&bad_path, "{ not valid json").unwrap();

        let warns = Arc::new(AtomicUsize::new(0));
        let subscriber = tracing_subscriber::registry().with(WarnCounter(Arc::clone(&warns)));

        let table = tracing::subscriber::with_default(subscriber, || {
            TrustTable::load_from(&bad_path, None)
        });

        assert_eq!(warns.load(Ordering::SeqCst), 1);

        let uuid = "015d3962-6f9e-45c3-92bc-c7cef5068215";
        let argv = args(&["pi", "--session", uuid]);
        assert!(table.check(&argv, Path::new("/tmp")).is_ok());

        let missing_warns = Arc::new(AtomicUsize::new(0));
        let missing_sub =
            tracing_subscriber::registry().with(WarnCounter(Arc::clone(&missing_warns)));
        let missing_table = tracing::subscriber::with_default(missing_sub, || {
            TrustTable::load_from(&dir.path().join("absent.json"), None)
        });
        assert_eq!(missing_warns.load(Ordering::SeqCst), 0);
        assert!(missing_table.check(&argv, Path::new("/tmp")).is_ok());
    }
}
