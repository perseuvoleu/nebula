//! The git environment a process inherits: the repository a parent git
//! process pins (a hook or `git rebase -x` exports GIT_DIR, which beats
//! `git -C`), and, for tests, the user's own git config.

/// Variables that choose which repository, work tree, index or object store
/// git acts on. Config and transport variables (GIT_CONFIG_*, GIT_SSH*,
/// GIT_ASKPASS, GIT_AUTHOR_*, GIT_COMMITTER_*) are the user's and stay.
pub const REPO_SELECTION_VARS: [&str; 13] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_NAMESPACE",
    "GIT_PREFIX",
    "GIT_GRAFT_FILE",
    "GIT_SHALLOW_FILE",
    "GIT_NO_REPLACE_OBJECTS",
    "GIT_REPLACE_REF_BASE",
];

/// Removes [`REPO_SELECTION_VARS`], so every `git` this process spawns finds
/// its repository from its own cwd or `-C`.
///
/// # Safety
/// Mutates the process environment: call it while this process is still
/// single-threaded, before any thread starts that could read the environment.
pub unsafe fn scrub_repo_selection() {
    for k in REPO_SELECTION_VARS {
        std::env::remove_var(k);
    }
}

/// [`scrub_repo_selection`], plus the user's system and global config and
/// any config injected through the environment, so a pushurl, insteadOf or
/// hooksPath of the machine running the tests cannot redirect a test's git.
///
/// # Safety
/// Same contract as [`scrub_repo_selection`].
pub unsafe fn isolate_for_tests() {
    scrub_repo_selection();
    let injected: Vec<_> = std::env::vars_os()
        .map(|(k, _)| k)
        .filter(|k| {
            k.to_str().is_some_and(|k| {
                k == "GIT_CONFIG"
                    || k == "GIT_CONFIG_PARAMETERS"
                    || k == "GIT_CONFIG_SYSTEM"
                    || k.starts_with("GIT_CONFIG_COUNT")
                    || k.starts_with("GIT_CONFIG_KEY_")
                    || k.starts_with("GIT_CONFIG_VALUE_")
            })
        })
        .collect();
    for k in injected {
        std::env::remove_var(k);
    }
    std::env::set_var("GIT_CONFIG_NOSYSTEM", "1");
    std::env::set_var("GIT_CONFIG_GLOBAL", "/dev/null");
}

/// Runs [`isolate_for_tests`] before `main` of the test binary it is
/// expanded in. Every test binary expands it at its crate root: an inherited
/// GIT_DIR once sent test commits, branches and a push to the real repository
/// and GitHub main.
#[macro_export]
macro_rules! isolate_test_git_env {
    () => {
        #[used]
        #[cfg_attr(target_os = "linux", link_section = ".init_array")]
        #[cfg_attr(target_vendor = "apple", link_section = "__DATA,__mod_init_func")]
        static ISOLATE_TEST_GIT_ENV: extern "C" fn() = {
            extern "C" fn isolate() {
                // SAFETY: a loader constructor runs before main and before
                // libtest starts its workers; no Rust code has spawned a
                // thread yet, and no native dependency of nebula starts one
                // from its own constructor.
                unsafe { $crate::git_env::isolate_for_tests() }
            }
            isolate
        };
    };
}

#[cfg(test)]
mod tests {
    const INVOCATION: &str = "isolate_test_git_env!();";

    /// Every target cargo builds a test binary from (lib, bin, test), as
    /// `cargo metadata` lists them.
    fn test_roots() -> Vec<std::path::PathBuf> {
        let out = std::process::Command::new(env!("CARGO"))
            .args([
                "metadata",
                "--no-deps",
                "--offline",
                "--format-version",
                "1",
            ])
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let meta: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        let mut roots = Vec::new();
        for pkg in meta["packages"].as_array().unwrap() {
            for t in pkg["targets"].as_array().unwrap() {
                let kinds = t["kind"].as_array().unwrap();
                if kinds
                    .iter()
                    .any(|k| ["lib", "bin", "test"].contains(&k.as_str().unwrap()))
                {
                    roots.push(t["src_path"].as_str().unwrap().into());
                }
            }
        }
        roots
    }

    fn invokes(src: &str) -> bool {
        src.lines().any(|l| {
            let l = l.trim();
            l == INVOCATION || l == format!("nebula_core::{INVOCATION}")
        })
    }

    #[test]
    fn an_invocation_counts_only_when_it_is_live_code() {
        assert!(invokes(
            "#[cfg(test)]\nnebula_core::isolate_test_git_env!();\n"
        ));
        assert!(invokes("    isolate_test_git_env!();"));
        assert!(!invokes("// nebula_core::isolate_test_git_env!();"));
        assert!(!invokes("/* isolate_test_git_env!(); */"));
        assert!(!invokes("let s = \"isolate_test_git_env!();\";"));
    }

    /// Each lib, bin and integration-test target is its own test binary; one
    /// without the guard runs its git helpers on the caller's repo and config.
    #[test]
    fn every_test_binary_isolates_the_git_env() {
        let roots = test_roots();
        assert!(roots.len() > 5, "found only {roots:?}");
        let missing: Vec<_> = roots
            .iter()
            .filter(|r| !invokes(&std::fs::read_to_string(r).unwrap()))
            .collect();
        assert!(
            missing.is_empty(),
            "add `nebula_core::{INVOCATION}` (under #[cfg(test)] in a lib or bin root) to {missing:?}"
        );
    }
}
