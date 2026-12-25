//! Stamp the binary with the git commit it was built from, so `nebula
//! --version` tells two machines' builds apart even when the crate version
//! matches. `NEBULA_BUILD_ID` set at build time wins (a build without .git).

use std::path::Path;
use std::process::Command;

fn git(root: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Whether the binary can carry its 30,000 load-time relocations packed, which
/// takes 0.25 ms off every start. The C library that starts it must read them:
/// Rust's own musl does; glibc from 2.36, so only a build that runs here asks.
fn packs_relocations() -> bool {
    let var = |name| std::env::var(name).unwrap_or_default();
    match var("CARGO_CFG_TARGET_ENV").as_str() {
        _ if var("CARGO_CFG_TARGET_OS") != "linux" => false,
        "musl" => true,
        "gnu" => var("HOST") == var("TARGET") && glibc_minor().is_some_and(|minor| minor >= 36),
        _ => false,
    }
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn glibc_minor() -> Option<u32> {
    extern "C" {
        fn gnu_get_libc_version() -> *const std::ffi::c_char;
    }
    // SAFETY: glibc returns a static NUL-terminated string.
    let version = unsafe { std::ffi::CStr::from_ptr(gnu_get_libc_version()) };
    version.to_str().ok()?.strip_prefix("2.")?.parse().ok()
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
fn glibc_minor() -> Option<u32> {
    None
}

fn main() {
    if packs_relocations() {
        println!("cargo:rustc-link-arg-bins=-Wl,-z,pack-relative-relocs");
    }
    println!("cargo:rerun-if-env-changed=NEBULA_BUILD_ID");
    if let Ok(id) = std::env::var("NEBULA_BUILD_ID") {
        println!("cargo:rustc-env=NEBULA_BUILD_ID={id}");
        return;
    }
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    // Only what goes into the binary decides "-dirty": an edited doc or
    // web file doesn't make the build differ from its commit.
    let sources = ["crates", "vendor", "Cargo.toml", "Cargo.lock"];
    for source in sources {
        println!("cargo:rerun-if-changed={}", root.join(source).display());
    }
    for git_path in ["HEAD", "index", "packed-refs"] {
        if let Some(p) = git(
            &root,
            &[
                "rev-parse",
                "--path-format=absolute",
                "--git-path",
                git_path,
            ],
        ) {
            println!("cargo:rerun-if-changed={p}");
        }
    }
    if let Some(head_ref) = git(&root, &["symbolic-ref", "-q", "HEAD"]) {
        if let Some(p) = git(
            &root,
            &[
                "rev-parse",
                "--path-format=absolute",
                "--git-path",
                &head_ref,
            ],
        ) {
            println!("cargo:rerun-if-changed={p}");
        }
    }
    let id = match git(&root, &["rev-parse", "--short=7", "HEAD"]) {
        Some(sha) => {
            let mut status = vec!["status", "--porcelain", "--"];
            status.extend(sources);
            let dirty = git(&root, &status).is_some_and(|s| !s.is_empty());
            if dirty {
                format!("{sha}-dirty")
            } else {
                sha
            }
        }
        None => "unknown".to_string(),
    };
    println!("cargo:rustc-env=NEBULA_BUILD_ID={id}");
}
