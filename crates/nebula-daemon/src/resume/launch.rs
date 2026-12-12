use std::path::{Path, PathBuf};

const SH_FAMILY: [&str; 5] = ["sh", "bash", "zsh", "dash", "ksh"];

/// The argv reaches the program as positional parameters, so it is never
/// parsed as shell source. `/usr/bin/env` looks the program up on PATH, past
/// any alias, function or builtin of that name (`command` would still run
/// the `eval` builtin). `\command` keeps an rc alias or function named
/// `/usr/bin/env` from replacing it. The INT trap keeps the launcher alive
/// through a
/// Ctrl-C without job control, and exec resets it, so the program and the
/// login shell after it get the default handler.
const SH_SRC: &str = r#"trap : INT; \command /usr/bin/env -- "$@"; exec "${SHELL:-/bin/sh}" -l"#;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Launch {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: PathBuf,
}

impl Launch {
    pub fn bare_shell(shell: &str, cwd: &Path) -> Self {
        Self {
            program: shell.to_string(),
            args: vec!["-l".into()],
            cwd: cwd.to_path_buf(),
        }
    }
}

/// None for a shell outside the sh family, and for an argv[0] that
/// `/usr/bin/env` would read as a variable assignment.
pub fn launcher(shell: &str, argv: &[String], cwd: &Path) -> Option<Launch> {
    let family = Path::new(shell).file_name()?.to_str()?;
    if !SH_FAMILY.contains(&family) || argv.first()?.contains('=') {
        return None;
    }
    let mut args = vec![
        "-l".into(),
        "-c".into(),
        SH_SRC.into(),
        "nebula-resume".into(),
    ];
    args.extend_from_slice(argv);
    Some(Launch {
        program: shell.to_string(),
        args,
        cwd: cwd.to_path_buf(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pty::{PtySession, SpawnSpec};
    use nebula_core::{SessionRef, TerminalId};
    use std::os::unix::fs::PermissionsExt;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    const WAIT: Duration = Duration::from_secs(10);

    fn strings(argv: &[&str]) -> Vec<String> {
        argv.iter().map(|s| s.to_string()).collect()
    }

    fn installed(shell: &str) -> bool {
        Path::new(shell).exists()
    }

    fn script(path: &Path, body: &str) {
        std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn run(launch: Launch, env: Vec<(String, String)>) -> Arc<PtySession> {
        PtySession::spawn(
            SessionRef::Terminal(TerminalId("launch".into())),
            SpawnSpec {
                program: launch.program,
                args: launch.args,
                cwd: launch.cwd,
                env,
                scrub_env: vec!["BASH_ENV".into(), "ENV".into()],
                redactor: None,
                cols: 200,
                rows: 24,
            },
        )
        .unwrap()
    }

    async fn output_until(session: &PtySession, done: impl Fn(&str) -> bool) -> String {
        let deadline = Instant::now() + WAIT;
        loop {
            let text = String::from_utf8_lossy(&session.snapshot(None).1).into_owned();
            if done(&text) {
                return text;
            }
            assert!(
                Instant::now() < deadline,
                "timed out; output so far: {text:?}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    struct Fixture {
        dir: tempfile::TempDir,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let rc = r#"function probe { echo FUNCTION; }
function eval { [ "$1" = "printf EVALED" ] && echo FUNCTION; }
alias probe='echo ALIAS'
function /usr/bin/env { echo HIJACKED; }
alias /usr/bin/env='echo HIJACKED' 2>/dev/null
"#;
            for name in [
                ".zshenv",
                ".zprofile",
                ".zshrc",
                ".zlogin",
                ".profile",
                ".bash_profile",
                ".bashrc",
            ] {
                std::fs::write(dir.path().join(name), rc).unwrap();
            }
            std::fs::create_dir(dir.path().join("bin")).unwrap();
            script(&dir.path().join("bin/probe"), "printf 'REAL:%s|' \"$@\"");
            script(&dir.path().join("after"), "printf '<after>'; exec sleep 30");
            Self { dir }
        }

        fn env(&self) -> Vec<(String, String)> {
            let home = self.dir.path().display().to_string();
            vec![
                ("HOME".into(), home.clone()),
                ("ZDOTDIR".into(), home.clone()),
                ("SHELL".into(), format!("{home}/after")),
                ("PATH".into(), format!("{home}/bin:/usr/bin:/bin")),
            ]
        }
    }

    async fn program_output(shell: &str, argv: &[&str]) -> String {
        let fx = Fixture::new();
        let launch = launcher(shell, &strings(argv), fx.dir.path()).expect("an sh-family launch");
        let session = run(launch, fx.env());
        let text = output_until(&session, |t| t.ends_with("<after>")).await;
        session.kill();
        text.strip_suffix("<after>").unwrap().to_string()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn argv_reaches_the_program_verbatim_and_never_as_shell_source() {
        for shell in ["/bin/zsh", "/bin/bash"] {
            let out =
                program_output(shell, &["printf", "%s|", "$(reboot)", "a; b", "'", "*"]).await;
            assert_eq!(out, "$(reboot)|a; b|'|*|", "{shell}");
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rc_aliases_functions_and_the_eval_builtin_never_intercept_the_program() {
        for shell in ["/bin/zsh", "/bin/bash"] {
            assert_eq!(
                program_output(shell, &["probe", "x"]).await,
                "REAL:x|",
                "{shell}"
            );
            let out = program_output(shell, &["eval", "printf EVALED"]).await;
            assert!(!out.contains("EVAL"), "{shell} ran eval: {out:?}");
        }
    }

    #[test]
    fn an_unknown_shell_or_an_assignment_in_argv0_gives_no_launch() {
        let cwd = Path::new("/");
        assert_eq!(
            launcher("/opt/homebrew/bin/fish", &strings(&["pi"]), cwd),
            None
        );
        assert_eq!(launcher("/bin/zsh", &strings(&["A=b", "pi"]), cwd), None);
        assert_eq!(launcher("/bin/zsh", &[], cwd), None);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ctrl_c_in_the_resumed_program_leaves_a_login_shell_in_its_directory() {
        for shell in ["/bin/zsh", "/bin/bash", "/bin/dash"]
            .into_iter()
            .filter(|s| installed(s))
        {
            let home = tempfile::tempdir().unwrap();
            let cwd = std::fs::canonicalize(tempfile::tempdir().unwrap().keep()).unwrap();
            let argv = strings(&["/bin/sh", "-c", "echo started; exec sleep 30"]);
            let session = run(
                launcher(shell, &argv, &cwd).unwrap(),
                vec![
                    ("HOME".into(), home.path().display().to_string()),
                    ("ZDOTDIR".into(), home.path().display().to_string()),
                    ("SHELL".into(), shell.into()),
                ],
            );
            output_until(&session, |t| t.contains("started")).await;
            session.write_input(b"\x03").unwrap();
            tokio::time::sleep(Duration::from_millis(300)).await;
            session
                .write_input(b"echo \"dir:$PWD:\"; ps -o args= -p $$\n")
                .unwrap();
            let want_dir = format!("dir:{}:", cwd.display());
            let want_login = format!("{shell} -l");
            output_until(&session, |t| {
                t.contains(&want_dir) && t.contains(&want_login)
            })
            .await;
            session.kill();
            std::fs::remove_dir_all(&cwd).unwrap();
        }
    }
}
