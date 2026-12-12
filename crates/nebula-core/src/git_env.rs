//! The repository a parent git process pins through the environment.

/// `git rev-parse --local-env-vars`: the variables git itself clears before
/// it runs a command in another repository (a submodule).
pub const REPO_LOCAL_VARS: [&str; 15] = [
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_CONFIG",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
    "GIT_OBJECT_DIRECTORY",
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_GRAFT_FILE",
    "GIT_INDEX_FILE",
    "GIT_NO_REPLACE_OBJECTS",
    "GIT_REPLACE_REF_BASE",
    "GIT_PREFIX",
    "GIT_SHALLOW_FILE",
    "GIT_COMMON_DIR",
];

/// Removes [`REPO_LOCAL_VARS`] from this process, so every `git` it spawns
/// finds its repository from its own cwd or `-C`. A git hook or
/// `git rebase -x` exports GIT_DIR, which beats `-C`. Call it before any
/// thread starts.
pub fn scrub() {
    for k in REPO_LOCAL_VARS {
        std::env::remove_var(k);
    }
}

/// Runs [`scrub`] before `main` of the binary it is expanded in. Every test
/// binary expands it at its crate root: tests run git against their own temp
/// repos, and an inherited GIT_DIR once sent their commits, branches and a
/// push to the real repository and GitHub main.
#[macro_export]
macro_rules! scrub_git_env_before_main {
    () => {
        #[used]
        #[cfg_attr(target_os = "linux", link_section = ".init_array")]
        #[cfg_attr(target_vendor = "apple", link_section = "__DATA,__mod_init_func")]
        static SCRUB_GIT_ENV: extern "C" fn() = {
            extern "C" fn scrub() {
                $crate::git_env::scrub();
            }
            scrub
        };
    };
}

#[cfg(test)]
mod tests {
    /// Each crate root and integration test file is its own test binary;
    /// one without the scrub runs its git helpers against an inherited GIT_DIR.
    #[test]
    fn every_test_binary_scrubs_the_git_env() {
        let crates = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let mut roots = Vec::new();
        for krate in std::fs::read_dir(&crates).unwrap() {
            let krate = krate.unwrap().path();
            for root in ["src/lib.rs", "src/main.rs"] {
                if krate.join(root).is_file() {
                    roots.push(krate.join(root));
                }
            }
            if let Ok(tests) = std::fs::read_dir(krate.join("tests")) {
                for t in tests {
                    let t = t.unwrap().path();
                    if t.extension().is_some_and(|e| e == "rs") {
                        roots.push(t);
                    }
                }
            }
        }
        assert!(roots.len() > 5, "found only {roots:?}");
        let missing: Vec<_> = roots
            .iter()
            .filter(|r| {
                !std::fs::read_to_string(r)
                    .unwrap()
                    .contains("scrub_git_env_before_main!();")
            })
            .collect();
        assert!(
            missing.is_empty(),
            "add `nebula_core::scrub_git_env_before_main!();` (under #[cfg(test)] in a crate root) to {missing:?}"
        );
    }
}
