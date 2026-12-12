use std::path::{Component, Path, PathBuf};

use serde::Deserialize;

#[derive(Debug, Clone)]
pub struct TrustTable {
    rules: Vec<Rule>,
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
    AllowFlags(Vec<KeepFlag>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeepFlag {
    pub name: String,
    pub takes_value: bool,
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

impl Default for TrustTable {
    fn default() -> Self {
        Self {
            rules: vec![builtin_pi_rule()],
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
#[serde(deny_unknown_fields)]
struct ResumeFileConfig {
    #[serde(default)]
    rules: Vec<RuleConfig>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RuleConfig {
    #[serde(default)]
    name: Option<String>,
    program: String,
    #[serde(default)]
    dirs: Vec<String>,
    #[serde(default)]
    keep_flags: Vec<KeepFlagConfig>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum KeepFlagConfig {
    Name(String),
    Spec(KeepFlagSpec),
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct KeepFlagSpec {
    name: String,
    #[serde(default)]
    takes_value: bool,
}

impl From<KeepFlagConfig> for KeepFlag {
    fn from(cfg: KeepFlagConfig) -> Self {
        match cfg {
            KeepFlagConfig::Name(name) => Self {
                name,
                takes_value: false,
            },
            KeepFlagConfig::Spec(spec) => Self {
                name: spec.name,
                takes_value: spec.takes_value,
            },
        }
    }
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
        for r in cfg.rules {
            if r.program.is_empty() {
                continue;
            }
            let name = r.name.unwrap_or_else(|| r.program.clone());
            let had_dirs = !r.dirs.is_empty();
            let mut dirs = Vec::with_capacity(r.dirs.len());
            for raw_dir in &r.dirs {
                let Some(expanded) =
                    expand_tilde(raw_dir, home).filter(|p| p.is_absolute() && !has_parent_dir(p))
                else {
                    tracing::warn!(
                        "ignoring invalid dir {raw_dir:?} in rule {name:?} of {}",
                        path.display()
                    );
                    continue;
                };
                dirs.push(std::fs::canonicalize(&expanded).unwrap_or(expanded));
            }
            if had_dirs && dirs.is_empty() {
                continue;
            }
            let keep_flags = r.keep_flags.into_iter().map(KeepFlag::from).collect();
            table.rules.push(Rule {
                name,
                program: r.program,
                shape: Shape::AllowFlags(keep_flags),
                dirs,
            });
        }
        table
    }

    /// Checks whether `argv` is trusted to resume in `cwd`.
    ///
    /// Callers must pass a canonicalized `cwd`; rule `dirs` are canonicalized at load time.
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
            match check_rule(rule, argv, cwd) {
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

fn expand_tilde(raw: &str, home: Option<&Path>) -> Option<PathBuf> {
    if raw == "~" {
        return home.map(Path::to_path_buf);
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        let home = home?;
        let suffix = Path::new(rest);
        if suffix.is_absolute()
            || suffix
                .components()
                .any(|c| matches!(c, Component::RootDir | Component::Prefix(_)))
        {
            return None;
        }
        return Some(home.join(suffix));
    }
    Some(PathBuf::from(raw))
}

fn has_parent_dir(path: &Path) -> bool {
    path.components().any(|c| matches!(c, Component::ParentDir))
}

fn dir_matches(prefix: &Path, cwd: &Path) -> bool {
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

fn check_rule(rule: &Rule, argv: &[String], cwd: &Path) -> Result<ResumeCommand, Untrusted> {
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
        Shape::AllowFlags(keep_flags) => {
            if !args_allowed(&argv[1..], keep_flags) {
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
    }
}

fn args_allowed(args: &[String], keep_flags: &[KeepFlag]) -> bool {
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        let exact = keep_flags
            .iter()
            .any(|flag| !flag.name.is_empty() && arg == &flag.name);
        if exact {
            let takes_value = keep_flags
                .iter()
                .any(|flag| !flag.name.is_empty() && arg == &flag.name && flag.takes_value);
            if takes_value {
                match args.get(i + 1) {
                    Some(next) if next.starts_with('-') => return false,
                    Some(_) => i += 2,
                    None => i += 1,
                }
            } else {
                i += 1;
            }
            continue;
        }
        let eq = keep_flags.iter().any(|flag| {
            !flag.name.is_empty()
                && arg
                    .strip_prefix(flag.name.as_str())
                    .is_some_and(|rest| rest.starts_with('='))
        });
        if eq {
            i += 1;
            continue;
        }
        return false;
    }
    true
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
                    {
                        "name": "claude",
                        "program": "claude",
                        "dirs": ["~/code", "/code"],
                        "keep_flags": [{ "name": "--resume", "takes_value": true }]
                    }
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
    fn allowlist_rejects_unlisted_flags_and_accepts_kept_flags() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("resume.json");
        std::fs::write(
            &path,
            r#"{
                "rules": [
                    {
                        "name": "claude",
                        "program": "claude",
                        "keep_flags": [{ "name": "--resume", "takes_value": true }]
                    }
                ]
            }"#,
        )
        .unwrap();

        let table = TrustTable::load_from(&path, None);
        let cwd = Path::new("/tmp");

        for rejected in [
            &["claude", "--dangerously-skip-permissions"][..],
            &["claude", "--yolo"][..],
            &["claude", "--permission-mode", "bypassPermissions"][..],
            &["claude", "--allow-dangerously-skip-permissions"][..],
            &["claude", "--resume", "--dangerously-skip-permissions"][..],
            &["claude", "--resume=abc", "extra"][..],
            &["claude", "--resumefoo"][..],
        ] {
            assert_eq!(
                table.check(&args(rejected), cwd),
                Err(Untrusted::ExtraArgument),
                "expected Untrusted for {rejected:?}"
            );
        }

        for accepted in [
            &["claude"][..],
            &["claude", "--resume"][..],
            &["claude", "--resume=abc"][..],
            &["claude", "--resume", "abc"][..],
        ] {
            let expected = args(accepted);
            let cmd = table
                .check(&expected, cwd)
                .unwrap_or_else(|e| panic!("expected Ok for {accepted:?}, got {e:?}"));
            assert_eq!(cmd.rule, "claude");
            assert_eq!(cmd.argv, expected);
        }
    }

    #[test]
    fn keep_flags_with_value_requires_all_present_flags_to_be_kept() {
        let dir = tempfile::tempdir().unwrap();
        let model_only = dir.path().join("model_only.json");
        std::fs::write(
            &model_only,
            r#"{
                "rules": [
                    {
                        "program": "claude",
                        "keep_flags": [{ "name": "--model", "takes_value": true }]
                    }
                ]
            }"#,
        )
        .unwrap();

        let cwd = Path::new("/tmp");
        let table = TrustTable::load_from(&model_only, None);
        assert_eq!(
            table.check(&args(&["claude", "--model", "opus", "--resume", "x"]), cwd),
            Err(Untrusted::ExtraArgument)
        );
        let model_cmd = table
            .check(&args(&["claude", "--model", "opus"]), cwd)
            .expect("model only trusted");
        assert_eq!(model_cmd.argv, args(&["claude", "--model", "opus"]));

        let both = dir.path().join("both.json");
        std::fs::write(
            &both,
            r#"{
                "rules": [
                    {
                        "program": "claude",
                        "keep_flags": [
                            { "name": "--model", "takes_value": true },
                            { "name": "--resume", "takes_value": true },
                            "--verbose"
                        ]
                    }
                ]
            }"#,
        )
        .unwrap();

        let table = TrustTable::load_from(&both, None);
        let argv = args(&["claude", "--model", "opus", "--resume", "x"]);
        let cmd = table.check(&argv, cwd).expect("model and resume trusted");
        assert_eq!(cmd.argv, argv);

        let bare_and_eq = args(&["claude", "--verbose", "--verbose=1", "--model=opus"]);
        let cmd = table
            .check(&bare_and_eq, cwd)
            .expect("bare and equals forms trusted");
        assert_eq!(cmd.argv, bare_and_eq);

        assert_eq!(
            table.check(&args(&["claude", "--verbose", "positional"]), cwd),
            Err(Untrusted::ExtraArgument)
        );
        assert_eq!(
            table.check(
                &args(&["claude", "--model", "--resume", "do-anything"]),
                cwd
            ),
            Err(Untrusted::ExtraArgument)
        );
        assert_eq!(
            table.check(&args(&["claude", "--model", "--verbose"]), cwd),
            Err(Untrusted::ExtraArgument)
        );
        let trailing_value_flag = args(&["claude", "--model"]);
        let cmd = table
            .check(&trailing_value_flag, cwd)
            .expect("trailing value flag trusted");
        assert_eq!(cmd.argv, trailing_value_flag);
    }

    fn load_with_warn_count(path: &Path, home: Option<&Path>) -> (TrustTable, usize) {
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

        let warns = Arc::new(AtomicUsize::new(0));
        let subscriber = tracing_subscriber::registry().with(WarnCounter(Arc::clone(&warns)));
        let table =
            tracing::subscriber::with_default(subscriber, || TrustTable::load_from(path, home));
        (table, warns.load(Ordering::SeqCst))
    }

    #[test]
    fn malformed_file_returns_builtins_and_emits_one_warning() {
        let dir = tempfile::tempdir().unwrap();
        let bad_path = dir.path().join("resume.json");
        std::fs::write(&bad_path, "{ not valid json").unwrap();

        let (table, warns) = load_with_warn_count(&bad_path, None);
        assert_eq!(warns, 1);

        let uuid = "015d3962-6f9e-45c3-92bc-c7cef5068215";
        let argv = args(&["pi", "--session", uuid]);
        assert!(table.check(&argv, Path::new("/tmp")).is_ok());

        let (missing_table, missing_warns) =
            load_with_warn_count(&dir.path().join("absent.json"), None);
        assert_eq!(missing_warns, 0);
        assert!(missing_table.check(&argv, Path::new("/tmp")).is_ok());
    }

    #[test]
    fn unknown_config_fields_fail_closed_with_one_warning() {
        let dir = tempfile::tempdir().unwrap();
        let uuid = "015d3962-6f9e-45c3-92bc-c7cef5068215";
        let pi_argv = args(&["pi", "--session", uuid]);
        let claude_argv = args(&["claude", "--resume", "x"]);

        for (filename, content) in [
            (
                "typo_dir.json",
                r#"{ "rules": [{ "program": "claude", "dir": ["/code"], "keep_flags": [{ "name": "--resume", "takes_value": true }] }] }"#,
            ),
            (
                "unknown_top.json",
                r#"{ "drop_flags": [], "rules": [{ "program": "claude", "keep_flags": [{ "name": "--resume", "takes_value": true }] }] }"#,
            ),
            (
                "typo_keep_flag.json",
                r#"{ "rules": [{ "program": "claude", "keep_flags": [{ "name": "--resume", "takes_val": true }] }] }"#,
            ),
        ] {
            let path = dir.path().join(filename);
            std::fs::write(&path, content).unwrap();
            let (table, warns) = load_with_warn_count(&path, None);
            assert_eq!(warns, 1, "expected 1 warning for {filename}");
            assert_eq!(
                table.check(&claude_argv, Path::new("/etc")),
                Err(Untrusted::NoRule),
                "expected fail-closed for {filename}"
            );
            assert!(table.check(&pi_argv, Path::new("/tmp")).is_ok());
        }
    }

    #[test]
    fn rule_dirs_canonicalize_symlinks_and_fall_back_to_lexical_when_missing() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        let proj = real.join("proj");
        std::fs::create_dir_all(&proj).unwrap();

        let link = dir.path().join("link");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let missing = dir.path().join("does-not-exist");
        let cfg_path = dir.path().join("resume.json");
        let cfg = serde_json::json!({
            "rules": [{
                "program": "claude",
                "dirs": [link.to_string_lossy(), missing.to_string_lossy()],
                "keep_flags": [{ "name": "--resume", "takes_value": true }]
            }]
        });
        std::fs::write(&cfg_path, cfg.to_string()).unwrap();

        let table = TrustTable::load_from(&cfg_path, None);
        let argv = args(&["claude", "--resume", "abc"]);

        let canonical_proj = std::fs::canonicalize(&proj).unwrap();
        assert!(table.check(&argv, &canonical_proj).is_ok());
        assert!(table.check(&argv, &missing.join("sub")).is_ok());
    }

    #[test]
    fn invalid_dir_entries_are_dropped_with_one_warning_each() {
        let dir = tempfile::tempdir().unwrap();
        let mixed = dir.path().join("mixed.json");
        std::fs::write(
            &mixed,
            r#"{
                "rules": [{
                    "program": "claude",
                    "dirs": ["relative/code", "/code/../etc", "~bob/x", "/valid/code"],
                    "keep_flags": [{ "name": "--resume", "takes_value": true }]
                }]
            }"#,
        )
        .unwrap();

        let (table, warns) = load_with_warn_count(&mixed, None);
        assert_eq!(warns, 3);
        let argv = args(&["claude", "--resume", "abc"]);
        assert!(table.check(&argv, Path::new("/valid/code/proj")).is_ok());
        assert_eq!(
            table.check(&argv, Path::new("/etc")),
            Err(Untrusted::DirNotAllowed)
        );

        let all_bad = dir.path().join("all_bad.json");
        std::fs::write(
            &all_bad,
            r#"{
                "rules": [{
                    "program": "claude",
                    "dirs": ["relative/code", "/code/../etc", "~/code"],
                    "keep_flags": [{ "name": "--resume", "takes_value": true }]
                }]
            }"#,
        )
        .unwrap();

        let (table, warns) = load_with_warn_count(&all_bad, None);
        assert_eq!(warns, 3);
        assert!(table.check(&argv, Path::new("/etc")).is_err());
    }

    #[test]
    fn tilde_dir_with_absolute_suffix_never_escapes_home() {
        let dir = tempfile::tempdir().unwrap();
        let home = Path::new("/home/alice");
        let argv = args(&["demo"]);

        for (filename, bad_dir, escaped_cwd) in [
            ("double_slash.json", "~//", "/"),
            ("triple_slash_etc.json", "~///etc", "/etc"),
            ("double_slash_x.json", "~//x", "/x"),
        ] {
            let path = dir.path().join(filename);
            let cfg = serde_json::json!({
                "rules": [{ "program": "demo", "dirs": [bad_dir] }]
            });
            std::fs::write(&path, cfg.to_string()).unwrap();

            let (table, warns) = load_with_warn_count(&path, Some(home));
            assert_eq!(warns, 1, "expected 1 warning for {bad_dir}");
            assert!(
                table.check(&argv, Path::new(escaped_cwd)).is_err(),
                "{bad_dir} must not allow {escaped_cwd}"
            );
            assert!(
                table.check(&argv, Path::new("/etc/sub")).is_err(),
                "{bad_dir} must not allow /etc/sub"
            );
        }

        let mixed = dir.path().join("mixed_tilde.json");
        std::fs::write(
            &mixed,
            r#"{
                "rules": [{
                    "program": "demo",
                    "dirs": ["~//x", "~/"]
                }]
            }"#,
        )
        .unwrap();
        let (table, warns) = load_with_warn_count(&mixed, Some(home));
        assert_eq!(warns, 1);
        assert_eq!(
            table.check(&argv, Path::new("/x")),
            Err(Untrusted::DirNotAllowed)
        );
        assert_eq!(
            table.check(&argv, Path::new("/")),
            Err(Untrusted::DirNotAllowed)
        );
        assert!(table.check(&argv, Path::new("/home/alice/proj")).is_ok());
    }
}
