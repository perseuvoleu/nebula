use std::path::{Path, PathBuf};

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
            drop_flags: DEFAULT_DROP_FLAGS.iter().map(|s| (*s).to_string()).collect(),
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

impl TrustTable {
    pub fn load() -> Self {
        Self::default()
    }

    pub fn check(&self, argv: &[String], _cwd: &Path) -> Result<ResumeCommand, Untrusted> {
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
            match check_rule(rule, argv, &self.drop_flags) {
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

fn err_priority(err: Untrusted) -> u8 {
    match err {
        Untrusted::NoRule => 0,
        Untrusted::ExtraArgument => 1,
        Untrusted::DirNotAllowed => 2,
        Untrusted::RelativeProgram => 3,
    }
}

fn check_rule(rule: &Rule, argv: &[String], _table_drop_flags: &[String]) -> Result<ResumeCommand, Untrusted> {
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
            Ok(ResumeCommand {
                rule: rule.name.clone(),
                argv: argv.to_vec(),
            })
        }
        Shape::AnyArgs { .. } => Err(Untrusted::NoRule),
    }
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
}
