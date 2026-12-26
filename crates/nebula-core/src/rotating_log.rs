//! The daemon's log file, kept to a fixed size. The current log is always the
//! file at the given path, where `crashlog` appends too: a full one moves to
//! `<path>.1`, `.1` to `.2` and so on, and the last of them goes.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

pub const MAX_BYTES: u64 = 10 * 1024 * 1024;
pub const KEPT: u32 = 3;

pub struct RotatingLog {
    path: PathBuf,
    max_bytes: u64,
    kept: u32,
    file: File,
    /// The log from before the limit could not move at startup. It is tried
    /// again, and never numbered, since a numbered log is dropped in time.
    aside_due: bool,
}

impl RotatingLog {
    /// Opens the log at `path`, creating its directory. A file more than twice
    /// `max_bytes` was not written under this limit: it moves to the first free
    /// `<path>.old`, `<path>.old.1`…, which no rotation touches.
    pub fn open(path: PathBuf, max_bytes: u64, kept: u32) -> io::Result<Self> {
        fs::create_dir_all(parent(&path))?;
        let aside_due = set_aside(&path, max_bytes).is_err();
        let file = append_to(&path)?;
        Ok(Self {
            path,
            max_bytes,
            kept,
            file,
            aside_due,
        })
    }

    /// Whether the open file is still the one at the path (a second daemon
    /// starting up may have rotated it) and can take `incoming` bytes.
    fn has_room(&self, incoming: u64) -> io::Result<bool> {
        let (at_path, open) = (fs::metadata(&self.path)?, self.file.metadata()?);
        Ok((at_path.dev(), at_path.ino()) == (open.dev(), open.ino())
            && !is_full(at_path.len(), incoming, self.max_bytes))
    }
}

impl Write for RotatingLog {
    /// Writes all of `buf` to one file. When the log cannot be rotated the
    /// line still goes to the file already open.
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let incoming = buf.len() as u64;
        if !self.has_room(incoming).unwrap_or(false) {
            let file = if self.aside_due {
                self.aside_due = set_aside(&self.path, self.max_bytes).is_err();
                append_to(&self.path)
            } else {
                open_with_room(&self.path, self.max_bytes, self.kept, incoming)
            };
            if let Ok(file) = file {
                self.file = file;
            }
        }
        self.file.write_all(buf)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

fn is_full(len: u64, incoming: u64, max_bytes: u64) -> bool {
    len > 0 && len + incoming > max_bytes
}

/// The log at `path`, moved aside first when full. One that cannot be moved
/// keeps taking lines.
fn open_with_room(path: &Path, max_bytes: u64, kept: u32, incoming: u64) -> io::Result<File> {
    let _ = make_room(path, max_bytes, kept, incoming);
    append_to(path)
}

/// Locks the directory, so two processes never rotate the same log twice.
fn make_room(path: &Path, max_bytes: u64, kept: u32, incoming: u64) -> io::Result<()> {
    let dir = File::open(parent(path))?;
    dir.lock()?;
    let Ok(full) = fs::metadata(path) else {
        return Ok(());
    };
    if is_full(full.len(), incoming, max_bytes) {
        shift(path, kept)?;
        replace(path, &numbered(path, 1), || create_like(path, &full))?;
    }
    Ok(())
}

/// Moves a log from before the limit to the first free `.old` name.
fn set_aside(path: &Path, max_bytes: u64) -> io::Result<()> {
    let dir = File::open(parent(path))?;
    dir.lock()?;
    let Ok(old) = fs::metadata(path) else {
        return Ok(());
    };
    if old.len() > max_bytes * 2 {
        let aside = std::iter::once(suffixed(path, "old"))
            .chain((1..).map(|n| suffixed(path, &format!("old.{n}"))))
            .find(|aside| !aside.exists())
            .expect("an endless range");
        replace(path, &aside, || create_like(path, &old))?;
    }
    Ok(())
}

/// Frees `.1`. Only the files before the first gap move, so a rotation that
/// failed after this and is tried again drops no further file.
fn shift(path: &Path, kept: u32) -> io::Result<()> {
    let free = (1..kept)
        .find(|n| !numbered(path, *n).exists())
        .unwrap_or(kept);
    for n in (1..free).rev() {
        fs::rename(numbered(path, n), numbered(path, n + 1))?;
    }
    Ok(())
}

/// Moves the log to `aside`, and back when no new one can be created.
fn replace(path: &Path, aside: &Path, create: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
    fs::rename(path, aside)?;
    create().inspect_err(|_| {
        let _ = fs::rename(aside, path);
    })
}

fn create_like(path: &Path, old: &fs::Metadata) -> io::Result<()> {
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(old.mode())
        .open(path)?;
    // The umask may have narrowed the mode above.
    let _ = file.set_permissions(old.permissions());
    Ok(())
}

fn append_to(path: &Path) -> io::Result<File> {
    OpenOptions::new().create(true).append(true).open(path)
}

fn parent(path: &Path) -> &Path {
    path.parent().unwrap_or(Path::new("."))
}

fn numbered(path: &Path, n: u32) -> PathBuf {
    suffixed(path, &n.to_string())
}

fn suffixed(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".");
    name.push(suffix);
    name.into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn chmod(path: &Path, mode: u32) {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    struct Dir(PathBuf);

    impl Dir {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("nebula-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            Self(dir)
        }

        fn log(&self) -> PathBuf {
            self.0.join("daemon.log")
        }

        fn files(&self) -> Vec<(String, String)> {
            let mut files: Vec<_> = fs::read_dir(&self.0)
                .unwrap()
                .map(|entry| entry.unwrap())
                .map(|entry| {
                    (
                        entry.file_name().into_string().unwrap(),
                        fs::read_to_string(entry.path()).unwrap(),
                    )
                })
                .collect();
            files.sort();
            files
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn owned(files: &[(&str, &str)]) -> Vec<(String, String)> {
        files
            .iter()
            .map(|(name, text)| (name.to_string(), text.to_string()))
            .collect()
    }

    #[test]
    fn a_full_log_moves_down_the_numbered_files_and_the_oldest_goes() {
        let dir = Dir::new("rotate");
        let mut log = RotatingLog::open(dir.log(), 10, 2).unwrap();
        for line in ["one..\n", "2..\n", "three\n", "four.\n", "five.\n"] {
            log.write_all(line.as_bytes()).unwrap();
        }
        assert_eq!(
            dir.files(),
            owned(&[
                ("daemon.log", "five.\n"),
                ("daemon.log.1", "four.\n"),
                ("daemon.log.2", "three\n"),
            ])
        );
    }

    #[test]
    fn a_log_from_before_the_limit_is_kept_whole_through_every_rotation() {
        let dir = Dir::new("legacy");
        fs::create_dir_all(&dir.0).unwrap();
        let legacy = "a log written with no limit\n";
        fs::write(dir.log(), legacy).unwrap();
        let mut log = RotatingLog::open(dir.log(), 10, 1).unwrap();
        for _ in 0..5 {
            log.write_all(b"line..\n").unwrap();
        }
        assert_eq!(
            dir.files(),
            owned(&[
                ("daemon.log", "line..\n"),
                ("daemon.log.1", "line..\n"),
                ("daemon.log.old", legacy),
            ])
        );
    }

    #[test]
    fn a_full_log_that_cannot_be_moved_still_opens_and_takes_lines() {
        let dir = Dir::new("rotate-stuck");
        fs::create_dir_all(&dir.0).unwrap();
        fs::write(dir.log(), "full......\n").unwrap();
        chmod(&dir.0, 0o555);
        let opened = RotatingLog::open(dir.log(), 10, 2);
        let written = opened.and_then(|mut log| log.write_all(b"next\n"));
        chmod(&dir.0, 0o755);
        written.unwrap();
        assert_eq!(dir.files(), owned(&[("daemon.log", "full......\nnext\n")]));
    }

    #[test]
    fn a_log_that_outgrew_the_limit_while_running_is_numbered_not_set_aside() {
        let dir = Dir::new("rotate-late");
        let mut log = RotatingLog::open(dir.log(), 10, 2).unwrap();
        chmod(&dir.0, 0o555);
        for _ in 0..3 {
            log.write_all(b"stuck....\n").unwrap();
        }
        chmod(&dir.0, 0o755);
        log.write_all(b"free\n").unwrap();
        assert_eq!(
            dir.files(),
            owned(&[
                ("daemon.log", "free\n"),
                ("daemon.log.1", "stuck....\nstuck....\nstuck....\n"),
            ])
        );
    }

    #[test]
    fn a_log_from_before_the_limit_that_could_not_move_at_startup_is_never_numbered() {
        let dir = Dir::new("rotate-late-aside");
        fs::create_dir_all(&dir.0).unwrap();
        let before = "written before the limit\n";
        fs::write(dir.log(), before).unwrap();
        chmod(&dir.0, 0o555);
        let mut log = RotatingLog::open(dir.log(), 10, 2).unwrap();
        log.write_all(b"stuck\n").unwrap();
        chmod(&dir.0, 0o755);
        for _ in 0..5 {
            log.write_all(b"free....\n").unwrap();
        }
        let kept = fs::read_to_string(suffixed(&dir.log(), "old")).unwrap();
        assert_eq!(kept, format!("{before}stuck\n"));
    }

    #[test]
    fn a_log_whose_successor_cannot_be_created_comes_back() {
        let dir = Dir::new("rotate-nospace");
        fs::create_dir_all(&dir.0).unwrap();
        fs::write(dir.log(), "current\n").unwrap();
        fs::write(numbered(&dir.log(), 1), "newer\n").unwrap();
        fs::write(numbered(&dir.log(), 2), "older\n").unwrap();
        for _ in 0..3 {
            shift(&dir.log(), 3).unwrap();
            let full = || Err(io::ErrorKind::StorageFull.into());
            replace(&dir.log(), &numbered(&dir.log(), 1), full).unwrap_err();
        }
        assert_eq!(
            dir.files(),
            owned(&[
                ("daemon.log", "current\n"),
                ("daemon.log.2", "newer\n"),
                ("daemon.log.3", "older\n"),
            ])
        );
    }

    #[test]
    fn a_new_log_keeps_the_permissions_of_the_one_it_replaces() {
        for mode in [0o600, 0o666] {
            let dir = Dir::new(&format!("rotate-mode-{mode:o}"));
            let mut log = RotatingLog::open(dir.log(), 10, 2).unwrap();
            chmod(&dir.log(), mode);
            log.write_all(b"one......\n").unwrap();
            log.write_all(b"two......\n").unwrap();
            assert_eq!(dir.files().len(), 2);
            let now = fs::metadata(dir.log()).unwrap().permissions().mode();
            assert_eq!(now & 0o777, mode);
        }
    }

    #[test]
    fn a_panic_after_a_rotation_lands_in_the_current_log() {
        let dir = Dir::new("rotate-panic");
        crate::crashlog::install_panic_hook(dir.log());
        let mut log = RotatingLog::open(dir.log(), 1000, 2).unwrap();
        log.write_all(&[b'a'; 900]).unwrap();
        log.write_all(&[b'b'; 900]).unwrap();
        let _ = std::thread::spawn(|| panic!("after-the-rotation")).join();
        let files = dir.files();
        assert_eq!(files[0].0, "daemon.log");
        assert!(files[0].1.contains("after-the-rotation"), "{files:?}");
        assert_eq!(files[1], ("daemon.log.1".into(), "a".repeat(900)));
    }

    #[test]
    fn two_writers_of_one_log_lose_no_line() {
        let dir = Dir::new("rotate-pair");
        std::thread::scope(|scope| {
            for writer in ["a", "b"] {
                let path = dir.log();
                scope.spawn(move || {
                    let mut log = RotatingLog::open(path, 200, 1000).unwrap();
                    for n in 0..500 {
                        log.write_all(format!("{writer}{n}\n").as_bytes()).unwrap();
                    }
                });
            }
        });
        let files = dir.files();
        assert!(files.len() > 10, "{} files", files.len());
        let mut lines: Vec<&str> = files.iter().flat_map(|(_, text)| text.lines()).collect();
        let mut expected: Vec<String> = ["a", "b"]
            .iter()
            .flat_map(|writer| (0..500).map(move |n| format!("{writer}{n}")))
            .collect();
        lines.sort();
        expected.sort();
        assert_eq!(lines, expected);
    }
}
