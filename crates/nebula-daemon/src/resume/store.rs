use nebula_core::TerminalId;
use serde::{Deserialize, Serialize};
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

const EXT: &str = ".json";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredRecord {
    pub owner_pid: u32,
    pub owner_start: (i64, i64),
    pub depth: u8,
    pub uid: u32,
    pub reported_argv: Vec<String>,
    pub cwd: PathBuf,
    pub cwd_from_report: bool,
    pub accepted_time: u64,
    pub owner_exited_at: Option<i64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalFile {
    pub records: Vec<StoredRecord>,
}

/// Ids name files, so only ids that cannot climb out of `dir` or hide as a
/// temp file are stored.
fn path_of(dir: &Path, id: &TerminalId) -> io::Result<PathBuf> {
    let safe = !id.0.is_empty()
        && !id.0.starts_with('.')
        && id
            .0
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
    if !safe {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "unsafe terminal id",
        ));
    }
    Ok(dir.join(format!("{}{EXT}", id.0)))
}

fn ensure_dir(dir: &Path) -> io::Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
}

/// Writes a fresh 0600 file beside the target and renames it over, so a
/// reader sees the old records or the new ones, never a mix.
pub fn save(dir: &Path, id: &TerminalId, f: &TerminalFile) -> io::Result<()> {
    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let target = path_of(dir, id)?;
    ensure_dir(dir)?;
    let tmp = dir.join(format!(
        ".{}.{}.{}.tmp",
        id.0,
        std::process::id(),
        TMP_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let written = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        file.write_all(&serde_json::to_vec(f)?)?;
        file.sync_all()?;
        fs::rename(&tmp, &target)
    })();
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    written
}

pub fn remove(dir: &Path, id: &TerminalId) -> io::Result<()> {
    match fs::remove_file(path_of(dir, id)?) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        r => r,
    }
}

/// Every readable record file in `dir`. Leftover temp files and files that
/// do not parse are deleted.
pub fn load_all(dir: &Path) -> Vec<(TerminalId, TerminalFile)> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        let parsed = name
            .strip_suffix(EXT)
            .map(|stem| TerminalId(stem.to_owned()))
            .filter(|id| path_of(dir, id).is_ok_and(|p| p == path))
            .and_then(|id| {
                let f = serde_json::from_slice(&fs::read(&path).ok()?).ok()?;
                Some((id, f))
            });
        match parsed {
            Some(record) => out.push(record),
            None => {
                tracing::warn!(file = %path.display(), "dropping unreadable resume file");
                let _ = fs::remove_file(&path);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    fn file(argv: &str) -> TerminalFile {
        TerminalFile {
            records: vec![StoredRecord {
                owner_pid: 7,
                owner_start: (1, 2),
                depth: 1,
                uid: 501,
                reported_argv: vec![argv.into()],
                cwd: "/w".into(),
                cwd_from_report: false,
                accepted_time: 10,
                owner_exited_at: None,
            }],
        }
    }

    fn mode(p: &Path) -> u32 {
        fs::metadata(p).unwrap().mode() & 0o777
    }

    #[test]
    fn a_saved_file_is_0600_in_a_0700_dir_and_loads_back() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("resume");
        let id = TerminalId("t1".into());
        save(&dir, &id, &file("pi")).unwrap();
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(&dir.join("t1.json")), 0o600);
        assert_eq!(load_all(&dir), vec![(id, file("pi"))]);
    }

    #[test]
    fn an_existing_dir_is_tightened_to_0700() {
        let tmp = tempfile::tempdir().unwrap();
        fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o755)).unwrap();
        save(tmp.path(), &TerminalId("t1".into()), &file("pi")).unwrap();
        assert_eq!(mode(tmp.path()), 0o700);
    }

    #[test]
    fn a_save_replaces_the_file_by_rename_and_leaves_no_temp_file() {
        let tmp = tempfile::tempdir().unwrap();
        let id = TerminalId("t1".into());
        save(tmp.path(), &id, &file("old")).unwrap();
        let old_link = tmp.path().join("old-link");
        fs::hard_link(tmp.path().join("t1.json"), &old_link).unwrap();
        save(tmp.path(), &id, &file("new")).unwrap();
        let read =
            |p: &Path| serde_json::from_slice::<TerminalFile>(&fs::read(p).unwrap()).unwrap();
        assert_eq!(read(&tmp.path().join("t1.json")), file("new"));
        assert_eq!(
            read(&old_link),
            file("old"),
            "the old inode was never rewritten"
        );
        fs::remove_file(old_link).unwrap();
        let names: Vec<_> = fs::read_dir(tmp.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["t1.json"]);
    }

    #[test]
    fn remove_unlinks_and_tolerates_a_missing_file() {
        let tmp = tempfile::tempdir().unwrap();
        let id = TerminalId("t1".into());
        save(tmp.path(), &id, &file("pi")).unwrap();
        remove(tmp.path(), &id).unwrap();
        remove(tmp.path(), &id).unwrap();
        assert!(load_all(tmp.path()).is_empty());
    }

    #[test]
    fn an_id_that_escapes_the_dir_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("resume");
        for bad in ["../t1", "a/b", ".hidden", ""] {
            assert!(
                save(&dir, &TerminalId(bad.into()), &file("pi")).is_err(),
                "{bad:?}"
            );
        }
        assert!(!tmp.path().join("t1.json").exists());
    }

    #[test]
    fn load_drops_temp_leftovers_and_unparseable_files() {
        let tmp = tempfile::tempdir().unwrap();
        save(tmp.path(), &TerminalId("good".into()), &file("pi")).unwrap();
        fs::write(tmp.path().join(".good.1.0.tmp"), "{").unwrap();
        fs::write(tmp.path().join("bad.json"), "not json").unwrap();
        let loaded: Vec<_> = load_all(tmp.path())
            .into_iter()
            .map(|(id, _)| id.0)
            .collect();
        assert_eq!(loaded, ["good"]);
        let names: Vec<_> = fs::read_dir(tmp.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["good.json"]);
    }
}
