use nebula_core::heartbeat::{CheckpointState, HeartbeatReport, Queue};
use nebula_core::AgentStatus;
use std::io::{self, BufRead};
use std::path::Path;
use std::sync::RwLock;

/// Local heartbeat observations shared with status clients.
#[derive(Default)]
pub struct Heartbeat {
    latest: RwLock<HeartbeatReport>,
}

impl Heartbeat {
    /// Snapshot of the last completed pass.
    pub fn report(&self) -> HeartbeatReport {
        self.latest.read().unwrap().clone()
    }
}

#[derive(Default, Debug)]
struct Header {
    queue: Option<Queue>,
    session: Option<String>,
    reason: Option<String>,
    warnings: Vec<String>,
}

fn queue_line(line: &str) -> Option<&str> {
    line.strip_prefix("# ")
        .unwrap_or(line)
        .strip_prefix("Queue:")
}

fn read_header(path: &Path) -> io::Result<Option<Header>> {
    let file = std::fs::File::open(path)?;
    let mut lines = io::BufReader::new(file).lines().take(10);
    let first = lines.next().transpose()?.unwrap_or_default();
    let mut h = Header::default();
    let Some(value) = queue_line(first.trim_end()) else {
        for line in lines {
            if queue_line(&line?).is_some() {
                h.reason = Some("Queue not on line 1".into());
                return Ok(Some(h));
            }
        }
        return Ok(None);
    };
    let value = value.trim_start_matches(' ');
    let end = value
        .find(|c: char| !c.is_alphanumeric() && c != '_')
        .unwrap_or(value.len());
    h.queue = Some(match &value[..end] {
        "open" => Queue::Open,
        "blocked" => Queue::Blocked,
        "done" => Queue::Done,
        "closed" => {
            h.warnings.push("use done".into());
            Queue::Done
        }
        _ => {
            h.reason = Some(format!("unknown Queue value: {value}"));
            return Ok(Some(h));
        }
    });
    if end < value.len() {
        h.warnings.push("trailing text".into());
    }
    if h.queue == Some(Queue::Open) {
        let line = lines.next().transpose()?.unwrap_or_default();
        h.session = line
            .strip_prefix("Session:")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from);
        if h.session.is_none() {
            let key = if line.trim().is_empty() {
                "empty"
            } else if line.starts_with('#') {
                "heading"
            } else {
                line.split_inclusive(':').next().unwrap_or(&line)
            };
            h.reason = Some(format!("line 2 is {key}; expected Session: <name or id>"));
        }
    }
    Ok(Some(h))
}

fn classify(
    archived: bool,
    stale: bool,
    status: AgentStatus,
    screen: Option<&str>,
) -> CheckpointState {
    use CheckpointState as S;
    if archived {
        return S::Abandoned;
    }
    if stale {
        return S::Stale;
    }
    let Some(screen) = screen else { return S::Dead };
    match status {
        AgentStatus::NeedsFeedback => return S::NeedsFeedback,
        AgentStatus::Running => return S::Busy,
        _ => {}
    }
    for line in screen
        .lines()
        .rev()
        .take(40)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .take(15)
    {
        let prompt = line.trim_start_matches(|c: char| !c.is_alphanumeric());
        if line.contains("esc to interrupt")
            || ["Working", "Thinking", "Steering"].iter().any(|word| {
                prompt
                    .strip_prefix(word)
                    .is_some_and(|rest| !rest.starts_with(char::is_alphanumeric))
            })
        {
            return S::Busy;
        }
        let error = line.trim_start_matches(|c: char| c.is_whitespace() || "⎿●⏺".contains(c));
        if error.starts_with("API Error")
            || error.to_ascii_lowercase().starts_with("connection error")
        {
            return S::ApiError;
        }
        if error
            .split_once("Error")
            .is_some_and(|(lead, _)| lead.chars().all(|c| c.is_ascii_alphabetic() || c == ' '))
        {
            return S::Idle;
        }
    }
    S::Idle
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_queue_state_uses_liveness_and_current_prompt() {
        use AgentStatus::{Finished, NeedsFeedback, Running};
        use CheckpointState as S;
        let old_error = format!("API Error: old\n{}> ", "output\n".repeat(15));
        for (archived, stale, status, screen, expected) in [
            (true, true, Finished, None, S::Abandoned),
            (false, true, Finished, None, S::Stale),
            (false, false, Running, None, S::Dead),
            (
                false,
                false,
                NeedsFeedback,
                Some("Working"),
                S::NeedsFeedback,
            ),
            (false, false, Running, Some("> "), S::Busy),
            (
                false,
                false,
                Finished,
                Some("API Error: old\nWorking (12s)"),
                S::Busy,
            ),
            (false, false, Finished, Some("● Thinking…"), S::Busy),
            (false, false, Finished, Some("Steering"), S::Busy),
            (false, false, Finished, Some("esc to interrupt"), S::Busy),
            (
                false,
                false,
                Finished,
                Some(" ⎿ API Error: overloaded\n> "),
                S::ApiError,
            ),
            (
                false,
                false,
                Finished,
                Some("Connection error: timed out"),
                S::ApiError,
            ),
            (false, false, Finished, Some(&old_error), S::Idle),
            (
                false,
                false,
                Finished,
                Some("API Error: old\nError: build failed"),
                S::Idle,
            ),
            (
                false,
                false,
                Finished,
                Some("The API Error banner was fixed"),
                S::Idle,
            ),
        ] {
            assert_eq!(
                classify(archived, stale, status, screen),
                expected,
                "{status:?} {screen:?}"
            );
        }
    }

    #[test]
    fn checkpoint_headers_use_the_first_two_lines() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("orchestration.md");
        let read = |s: &str| {
            std::fs::write(&file, s).unwrap();
            read_header(&file).unwrap()
        };
        let open = read("# Queue: open (pending)\r\nSession: Build Lead\r\n").unwrap();
        assert_eq!(open.queue, Some(Queue::Open));
        assert_eq!(open.session.as_deref(), Some("Build Lead"));
        assert!(!open.warnings.is_empty());
        let closed = read("Queue: closed").unwrap();
        assert_eq!(closed.queue, Some(Queue::Done));
        assert!(!closed.warnings.is_empty());
        assert_eq!(read("Queue: blocked").unwrap().queue, Some(Queue::Blocked));
        for key in ["Host:", "Path:", "# heading", ""] {
            let input = format!("Queue: open\n{key}\nSession: wrong");
            let h = read(&input).unwrap();
            assert!(h.session.is_none());
            let diagnostic = h.reason.unwrap();
            let kind = match key {
                "" => "empty",
                "# heading" => "heading",
                key => key,
            };
            assert!(diagnostic.contains(kind), "{diagnostic}");
        }
        assert!(read("Queue: opened").unwrap().reason.is_some());
        assert!(read("heading\nQueue: open").unwrap().reason.is_some());
        assert!(read(&format!("{}Queue: done", "text\n".repeat(10))).is_none());
    }
}
