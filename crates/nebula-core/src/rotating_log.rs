//! The daemon's log file, kept to a fixed size. The current log is always the
//! file at the given path, where `crashlog` appends too: a full one moves to
//! `<path>.1`, `.1` to `.2` and so on, and the last of them goes.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

pub const MAX_BYTES: u64 = 10 * 1024 * 1024;
pub const KEPT: u32 = 3;

pub struct RotatingLog {
    path: PathBuf,
    max_bytes: u64,
    kept: u32,
    file: File,
}

impl RotatingLog {
    /// Opens the log at `path`, creating its directory. A file more than twice
    /// `max_bytes` was not written under this limit: it moves to the first free
    /// `<path>.old`, `<path>.old.1`…, which no rotation touches.
    pub fn open(path: PathBuf, max_bytes: u64, kept: u32) -> io::Result<Self> {
        fs::create_dir_all(parent(&path))?;
        let file = open_with_room(&path, max_bytes, kept, 0)?;
        Ok(Self {
            path,
            max_bytes,
            kept,
            file,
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
            if let Ok(file) = open_with_room(&self.path, self.max_bytes, self.kept, incoming) {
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

/// The log at `path`, moved aside first when full. Locks the directory, so two
/// processes never rotate the same log twice.
fn open_with_room(path: &Path, max_bytes: u64, kept: u32, incoming: u64) -> io::Result<File> {
    let dir = File::open(parent(path))?;
    dir.lock()?;
    let len = fs::metadata(path).map_or(0, |m| m.len());
    if len > max_bytes * 2 {
        let aside = std::iter::once(suffixed(path, "old"))
            .chain((1..).map(|n| suffixed(path, &format!("old.{n}"))))
            .find(|aside| !aside.exists())
            .expect("an endless range");
        fs::rename(path, aside)?;
    } else if is_full(len, incoming, max_bytes) {
        for n in (1..kept).rev() {
            match fs::rename(numbered(path, n), numbered(path, n + 1)) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                _ => {}
            }
        }
        fs::rename(path, numbered(path, 1))?;
    }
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
