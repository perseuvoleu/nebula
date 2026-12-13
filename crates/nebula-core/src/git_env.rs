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

/// Drops every inherited GIT_* variable and the user's system and global
/// config, so a pushurl, insteadOf, hooksPath or template of the machine
/// running the tests cannot redirect a test's git. Git reads dozens of GIT_*
/// knobs (GIT_TEMPLATE_DIR copies a config into every new repo), so the
/// tests keep none rather than a list that misses the next one.
///
/// # Safety
/// Same contract as [`scrub_repo_selection`].
pub unsafe fn isolate_for_tests() {
    let inherited: Vec<_> = std::env::vars_os()
        .map(|(k, _)| k)
        .filter(|k| k.as_encoded_bytes().starts_with(b"GIT_"))
        .collect();
    for k in inherited {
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

    /// Root files of the targets `cargo test` builds a test binary from:
    /// those whose `test` flag is on, whatever their kind.
    fn test_roots(meta: &serde_json::Value) -> Vec<std::path::PathBuf> {
        meta["packages"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|pkg| pkg["targets"].as_array().unwrap())
            .filter(|t| t["test"].as_bool().unwrap())
            .map(|t| t["src_path"].as_str().unwrap().into())
            .collect()
    }

    fn cargo_metadata() -> serde_json::Value {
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
        serde_json::from_slice(&out.stdout).unwrap()
    }

    /// True when the file expands the guard as a top-level item, alone or
    /// under `#[cfg(test)]`. Parsed as Rust, so comments and strings that
    /// merely contain the invocation do not count.
    fn invokes(src: &str) -> bool {
        let file = syn::parse_file(src).unwrap();
        file.items.iter().any(|item| {
            let syn::Item::Macro(m) = item else {
                return false;
            };
            m.mac
                .path
                .segments
                .last()
                .is_some_and(|s| s.ident == "isolate_test_git_env")
                && m.attrs.iter().all(|a| {
                    a.path().is_ident("cfg")
                        && a.parse_args::<syn::Ident>().is_ok_and(|i| i == "test")
                })
        })
    }

    #[test]
    fn an_invocation_counts_only_when_it_is_live_code() {
        assert!(invokes(
            "#[cfg(test)]\nnebula_core::isolate_test_git_env!();\n"
        ));
        assert!(invokes(&format!("    {INVOCATION}")));
        assert!(!invokes(&format!("// nebula_core::{INVOCATION}")));
        assert!(!invokes(&format!("/* {INVOCATION} */")));
        assert!(!invokes(&format!("/*\n{INVOCATION}\n*/")));
        assert!(!invokes(&format!("const S: &str = \"\n{INVOCATION}\n\";")));
        assert!(!invokes(&format!("#[cfg(any())]\n{INVOCATION}")));
    }

    #[test]
    fn test_targets_are_chosen_by_their_test_flag() {
        let meta = serde_json::json!({"packages": [{"targets": [
            {"kind": ["lib"], "test": true, "src_path": "lib.rs"},
            {"kind": ["example"], "test": true, "src_path": "tested_example.rs"},
            {"kind": ["bench"], "test": true, "src_path": "tested_bench.rs"},
            {"kind": ["example"], "test": false, "src_path": "plain_example.rs"},
            {"kind": ["custom-build"], "test": false, "src_path": "build.rs"},
        ]}]});
        let roots: Vec<_> = test_roots(&meta)
            .into_iter()
            .map(|p| p.display().to_string())
            .collect();
        assert_eq!(roots, ["lib.rs", "tested_example.rs", "tested_bench.rs"]);
    }

    /// Each target `cargo test` builds is its own test binary; one without
    /// the guard runs its git helpers on the caller's repo and config.
    #[test]
    fn every_test_binary_isolates_the_git_env() {
        let roots = test_roots(&cargo_metadata());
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
