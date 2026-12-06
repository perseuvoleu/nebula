//! The RAG view tab: the selected project's `nebula rag` notes, read through
//! the CLI in the project's checkout so the RAG app is picked the same way
//! an agent there gets it (its git origin).

use std::path::Path;

#[derive(Debug, Clone, PartialEq, serde::Deserialize)]
pub struct RagNote {
    pub id: i64,
    pub ws: String,
    pub title: String,
    pub body: String,
    /// Unix seconds.
    pub created: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub enum RagList {
    Loading,
    Loaded(Vec<RagNote>),
    Failed(String),
}

/// The project's own notes: the CLI's default scope adds `shared`, which
/// every project would repeat.
pub fn parse(json: &str) -> Result<Vec<RagNote>, String> {
    let notes: Vec<RagNote> = serde_json::from_str(json).map_err(|e| e.to_string())?;
    Ok(notes
        .into_iter()
        .filter(|n| n.ws.starts_with("apps/"))
        .collect())
}

pub fn load(checkout: &Path) -> RagList {
    // Without an origin the CLI has no app to scope to and lists every
    // app's notes.
    let origin = std::process::Command::new("git")
        .args(["remote", "get-url", "origin"])
        .current_dir(checkout)
        .output();
    if !origin.is_ok_and(|o| o.status.success()) {
        return RagList::Failed("this project has no git origin, so no RAG app".into());
    }
    let exe = std::env::current_exe().unwrap_or_else(|_| "nebula".into());
    let out = std::process::Command::new(exe)
        .args(["rag", "note", "list", "--json"])
        .current_dir(checkout)
        .stdin(std::process::Stdio::null())
        .output();
    match out {
        Ok(o) if o.status.success() => match parse(&String::from_utf8_lossy(&o.stdout)) {
            Ok(notes) => RagList::Loaded(notes),
            Err(e) => RagList::Failed(format!("unreadable answer: {e}")),
        },
        Ok(o) => RagList::Failed(
            String::from_utf8_lossy(&o.stderr)
                .lines()
                .last()
                .unwrap_or("nebula rag failed")
                .to_string(),
        ),
        Err(e) => RagList::Failed(e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_the_projects_notes_and_drops_shared() {
        let json = r#"[
            {"id":2,"ws":"apps/nebula/notes","title":"tabs","body":"b","source":"x","created":10,"updated":10,"deleted_at":null},
            {"id":1,"ws":"shared/notes","title":"s","body":"b","source":"x","created":5,"updated":5,"deleted_at":null}
        ]"#;
        let notes = parse(json).unwrap();
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].title, "tabs");
    }
}
