//! `nebula inbox`: everything that waits on the user, in one feed. Sessions in
//! `needs_feedback` come first, the longest wait on top, each with the end of
//! its screen; cards an agent proposed follow.

use crate::board_cli::{connect, exchange, request, ScopeFlags, REQ, REREADS};
use crate::ipc;
use anyhow::{bail, Context, Result};
use nebula_core::board::{BoardOp, BoardPage, BoardPoll, BoardRead, BoardResult, Refusal};
use nebula_core::codec::{read_frame, write_frame};
use nebula_core::{Agent, AgentId, AgentStatus, ClientRequest, Project, ServerEvent, Worktree};
use std::collections::HashMap;
use std::time::Duration;

/// How long one read may hold the feed up; what is missing by then is left out.
const READ_LIMIT: Duration = Duration::from_secs(5);
/// The part of a waiting screen that reads as the question.
const ASK_LINES: usize = 14;
const ASK_CHARS: usize = 900;
/// Screen lines asked for, since blank and border lines are dropped after.
const SCREEN_LINES: usize = 40;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Session,
    Proposal,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize)]
struct CardLink {
    id: String,
    #[serde(rename = "ref")]
    label: String,
    title: String,
    project: Option<String>,
}

#[derive(Debug, PartialEq, serde::Serialize)]
struct Item {
    kind: Kind,
    /// The session's or the card's id; with `since` it names one wait.
    id: String,
    title: String,
    project: Option<String>,
    host: String,
    /// Epoch ms: the status change of a session, the creation of a proposal.
    since: i64,
    agent: Option<&'static str>,
    worktree: Option<String>,
    card: Option<CardLink>,
    /// The end of the session's screen; None when it could not be read.
    ask: Option<String>,
    /// The `--project` value that reaches the session through this daemon;
    /// None for a proposal and for a session only the board knows of.
    selector: Option<String>,
}

#[derive(serde::Serialize)]
struct Inbox {
    items: Vec<Item>,
    /// Why proposals and other hosts' sessions are missing, when they are.
    board_error: Option<String>,
}

/// Prints the feed as JSON (`json`) or one line per item. No `projects` means
/// every project; without `board` only this daemon's sessions are listed.
pub async fn run(projects: Vec<String>, board: bool, json: bool) -> Result<()> {
    let sessions = async {
        let mut conn = connect().await?;
        let (projects, worktrees, agents) = ipc::subscribe_snapshot(&mut conn).await?;
        let waiting: Vec<&AgentId> = agents.iter().filter(|a| waits(a)).map(|a| &a.id).collect();
        let asks = read_screens(&mut conn, &waiting).await;
        anyhow::Ok((projects, worktrees, agents, asks))
    };
    let cards = async {
        match board {
            true => tokio::time::timeout(READ_LIMIT, read_board())
                .await
                .unwrap_or_else(|_| bail!("the board did not answer in {READ_LIMIT:?}"))
                .map(Some),
            false => Ok(None),
        }
    };
    let (sessions, cards) = tokio::join!(sessions, cards);
    let (all, worktrees, agents, asks) = sessions?;
    let (cards, board_error) = match cards {
        Ok(cards) => (cards.unwrap_or_default(), None),
        Err(why) => (Vec::new(), Some(format!("{why:#}"))),
    };
    let mut items = feed(&all, &worktrees, &agents, asks, &cards);
    if !projects.is_empty() {
        items.retain(|i| i.project.as_ref().is_some_and(|p| projects.contains(p)));
    }
    let inbox = Inbox { items, board_error };
    if json {
        println!("{}", serde_json::to_string(&inbox)?);
        return Ok(());
    }
    if let Some(why) = &inbox.board_error {
        eprintln!("nebula: no cards in this list: {why}");
    }
    if inbox.items.is_empty() {
        println!("nothing waits on you");
    }
    for item in &inbox.items {
        println!(
            "{:?} {} {} [{}] since {}",
            item.kind,
            item.id,
            item.title,
            item.project.as_deref().unwrap_or("home"),
            item.since
        );
    }
    Ok(())
}

/// `nebula agent approve`: the approval key for one session, sent only while
/// its status is still the one stamped `expected_status_at`.
pub async fn approve(id: String, expected_status_at: i64) -> Result<()> {
    let mut conn = connect().await?;
    let sent = exchange(
        &mut conn,
        ClientRequest::ApproveSession {
            req_id: REQ,
            id: AgentId(id.clone()),
            expected_status_at,
        },
    )
    .await;
    if let Err(why) = sent {
        if crate::board_cli::outcome_unknown(&why) {
            bail!(Refusal::OutcomeUnknown.message(format!("{why:#}")));
        }
        return Err(why);
    }
    println!("{}", serde_json::json!({"id": id, "approved": true}));
    Ok(())
}

fn waits(agent: &Agent) -> bool {
    agent.status == AgentStatus::NeedsFeedback && agent.alive && !agent.archived
}

/// The screens of `waiting`, asked for all at once. A session whose screen
/// does not come within the limit is simply absent.
async fn read_screens(conn: &mut ipc::Connection, waiting: &[&AgentId]) -> HashMap<String, String> {
    let mut asks = HashMap::new();
    let read = async {
        for (i, id) in waiting.iter().enumerate() {
            let read = ClientRequest::ReadSession {
                req_id: i as u64,
                session: nebula_core::SessionRef::Agent((*id).clone()),
                lines: Some(SCREEN_LINES),
            };
            write_frame(&mut conn.stream, &read).await?;
        }
        let mut open = waiting.len();
        while open > 0 {
            let event = read_frame::<ServerEvent, _>(&mut conn.stream)
                .await?
                .context("the daemon closed the connection")?;
            match event {
                ServerEvent::SessionText { req_id, text, .. } => {
                    if let (Some(id), Some(ask)) = (waiting.get(req_id as usize), ask_of(&text)) {
                        asks.insert(id.to_string(), ask);
                    }
                }
                ServerEvent::Error {
                    req_id: Some(_), ..
                } => {}
                _ => continue,
            }
            open -= 1;
        }
        anyhow::Ok(())
    };
    let _ = tokio::time::timeout(READ_LIMIT, read).await;
    asks
}

/// The last lines of `screen` that hold words, without the borders around them.
fn ask_of(screen: &str) -> Option<String> {
    let border = |c: char| ('\u{2500}'..='\u{259f}').contains(&c);
    let lines: Vec<&str> = screen
        .lines()
        .map(|line| line.trim_matches(border).trim_end())
        .filter(|line| line.chars().any(char::is_alphanumeric))
        .collect();
    let text = lines[lines.len().saturating_sub(ASK_LINES)..].join("\n");
    let cut = text.chars().count().saturating_sub(ASK_CHARS);
    let text: String = text.chars().skip(cut).collect();
    (!text.is_empty()).then_some(text)
}

async fn read_board() -> Result<Vec<BoardPage>> {
    let mut conn = connect().await?;
    let mut pages = Vec::new();
    let mut page = None;
    let mut rereads = 0;
    loop {
        let read = BoardOp::Read(BoardRead::Board {
            scope: ScopeFlags::default().scope(None),
            since: None,
            away_since: None,
            page: page.take(),
        });
        match request(&mut conn, read).await {
            Ok(BoardResult::Board(BoardPoll::Board { board, next, .. })) => {
                pages.push(board);
                match next {
                    Some(next) => page = Some(next),
                    None => return Ok(pages),
                }
            }
            Ok(other) => bail!("the board answered a board read with {other:?}"),
            Err(why)
                if !pages.is_empty()
                    && rereads < REREADS
                    && Refusal::of(&why.to_string()) == Some(Refusal::Conflict) =>
            {
                rereads += 1;
                pages.clear();
            }
            Err(why) => return Err(why),
        }
    }
}

fn feed(
    projects: &[Project],
    worktrees: &[Worktree],
    agents: &[Agent],
    mut asks: HashMap<String, String>,
    board: &[BoardPage],
) -> Vec<Item> {
    let here = nebula_core::host::hostname();
    let cards: HashMap<&str, _> = board
        .iter()
        .flat_map(|page| &page.cards)
        .map(|card| (card.id.as_str(), card))
        .collect();
    let link = |id: &str| {
        cards.get(id).map(|card| CardLink {
            id: card.id.to_string(),
            label: card.label.clone(),
            title: card.title.clone(),
            project: card.project.clone(),
        })
    };
    let known: std::collections::HashSet<&str> = agents.iter().map(|a| a.id.as_str()).collect();
    let mut items: Vec<Item> = agents
        .iter()
        .filter(|a| waits(a))
        .filter_map(|a| {
            let worktree = worktrees.iter().find(|w| w.id == a.worktree_id)?;
            let project = projects.iter().find(|p| p.id == worktree.project_id)?;
            Some(Item {
                kind: Kind::Session,
                id: a.id.to_string(),
                title: a.name.clone(),
                project: Some(project.name.clone()),
                host: project.host.clone().unwrap_or_else(|| here.clone()),
                since: a.status_changed_at,
                agent: Some(a.kind.as_str()),
                worktree: Some(worktree.branch.clone()),
                card: a.card_id.as_ref().and_then(|id| link(id.as_str())),
                ask: asks.remove(a.id.as_str()),
                selector: Some(match &project.host {
                    Some(host) => format!("{}@{host}", project.name),
                    None => project.name.clone(),
                }),
            })
        })
        .collect();
    // Every page repeats the whole needs_you list.
    let far = board.first().into_iter().flat_map(|page| &page.needs_you);
    items.extend(
        far.filter(|w| !known.contains(w.id.as_str()))
            .map(|w| Item {
                kind: Kind::Session,
                id: w.id.to_string(),
                title: w.name.clone(),
                project: cards.get(w.card.as_str()).and_then(|c| c.project.clone()),
                host: w.host.clone(),
                since: w.status_changed_at,
                agent: None,
                worktree: None,
                card: link(w.card.as_str()),
                ask: None,
                selector: None,
            }),
    );
    let proposed = board.iter().flat_map(|page| &page.cards);
    items.extend(
        proposed
            .filter(|c| c.proposed && !c.archived)
            .map(|c| Item {
                kind: Kind::Proposal,
                id: c.id.to_string(),
                title: c.title.clone(),
                project: c.project.clone(),
                host: c.created_by.host.clone(),
                since: c.created_at,
                agent: None,
                worktree: None,
                card: link(c.id.as_str()),
                ask: None,
                selector: None,
            }),
    );
    // A blocked session costs time on every minute it waits; a proposal does not.
    items.sort_by(|a, b| {
        (a.kind == Kind::Proposal, a.since, &a.id).cmp(&(b.kind == Kind::Proposal, b.since, &b.id))
    });
    items
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_ask_is_the_end_of_the_screen_without_borders_or_blanks() {
        let screen = "old output\n\n╭──────────╮\n│ Bash command │\n│   rm -rf build │\n╰──────────╯\n\n Do you want to proceed?\n ❯ 1. Yes\n   2. No\n\n";
        assert_eq!(
            ask_of(screen).unwrap(),
            "old output\n Bash command\n   rm -rf build\n Do you want to proceed?\n ❯ 1. Yes\n   2. No"
        );
        assert_eq!(ask_of("\n ─────\n  \n"), None);
    }

    #[test]
    fn an_ask_keeps_the_newest_text_when_the_screen_is_long() {
        let screen: String = (0..60)
            .map(|i| format!("{i} {}\n", "ș".repeat(200)))
            .collect();
        let ask = ask_of(&screen).unwrap();
        assert_eq!(ask.chars().count(), ASK_CHARS);
        assert!(ask.contains("\n59 ") && !ask.contains("\n50 "));
    }
}
