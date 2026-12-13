//! `nebula agent send`: types a message into the agent CLI's empty input
//! box, presses Enter once the box shows exactly that message, and reports
//! sent only on evidence the CLI took it. Every judgement reads the box off
//! the screen, so a draft that is not this send's is never typed into or
//! submitted.

use super::{has_prompt, Daemon};
use crate::pty::{PendingSend, PtySession};
use anyhow::Context;
use nebula_core::{Agent, AgentId, AgentStatus, SendText};
use std::sync::atomic::Ordering::Relaxed;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;

/// How long a send may wait for the submission lock: well inside the
/// CLI's 60 s reply timeout, so a send the CLI gave up on never types.
pub(crate) const QUEUE_WAIT: Duration = Duration::from_secs(40);
/// How long the input may take to show the typed message.
const SHOWN_WAIT: Duration = Duration::from_secs(2);
/// The pause between the input showing the text and Enter. Codex reads an
/// Enter that follows a burst of typed keys within ~120 ms as part of a
/// paste and keeps the message in its composer.
const ENTER_SETTLE: Duration = Duration::from_millis(150);
/// A CLI that repainted the message unchanged this long after the Enter
/// kept the Enter as text, and gets one more.
const ENTER_AGAIN_AFTER: Duration = Duration::from_millis(1500);
/// How long the CLI gets to show it took the message.
const TAKEN_WAIT: Duration = Duration::from_secs(5);

/// Why a send is not reported sent. The text before the first colon is
/// stable: the CLI turns it into an exit code and the web matches on it.
#[derive(Debug, thiserror::Error)]
pub(crate) enum NotSent {
    /// Nothing was typed or pressed: the input holds other text, or no
    /// input box was found.
    #[error("input busy: {0}")]
    InputBusy(&'static str),
    /// A resubmit found no unconfirmed message of this send in the input;
    /// nothing was pressed.
    #[error("nothing pending: {0}")]
    NothingPending(&'static str),
    /// The message was typed, and the CLI showed no sign it took it.
    #[error("unconfirmed: {0}")]
    Unconfirmed(&'static str),
    #[error("failed: {0:#}")]
    Failed(anyhow::Error),
}

/// What the agent CLI's input box holds, read around the cursor. The box
/// starts at a prompt marker (Claude's `❯`, Codex's `›`, a shell's `$`) or
/// below a horizontal rule (Pi), and runs down to a blank row, a rule or
/// another prompt. Dim placeholder text and Codex's Braille idle animation
/// are not input. Whitespace runs read as one space, since a CLI wraps a
/// long message at word boundaries. `None` when no box holds the cursor.
pub(crate) fn read_draft(screen: &vt100::Screen) -> Option<String> {
    let (rows, cols) = screen.size();
    let (cursor, cursor_col) = screen.cursor_position();
    let lines: Vec<String> = (0..rows)
        .map(|row| input_cells(screen, row, cols))
        .collect();
    let blank = |row: u16| lines[usize::from(row)].trim().is_empty();
    let rule = |row: u16| {
        let text = lines[usize::from(row)].trim();
        text.chars().count() >= 3 && text.chars().all(|c| matches!(c, '─' | '━' | '═'))
    };
    if rule(cursor) {
        return None;
    }
    if blank(cursor) && cursor_col == 0 {
        let ruled = cursor > 0 && rule(cursor - 1) && cursor + 1 < rows && rule(cursor + 1);
        return ruled.then(String::new);
    }
    let mut top = cursor;
    let input = loop {
        if let Some(input) = after_prompt(&lines[usize::from(top)]) {
            break Some(input);
        }
        if top == 0 || blank(top - 1) {
            return None;
        }
        if rule(top - 1) {
            break None;
        }
        top -= 1;
    };
    let mut bottom = cursor;
    while bottom + 1 < rows
        && !blank(bottom + 1)
        && !rule(bottom + 1)
        && after_prompt(&lines[usize::from(bottom + 1)]).is_none()
    {
        bottom += 1;
    }
    if input.is_none() && !(bottom + 1 < rows && rule(bottom + 1)) {
        return None;
    }
    let mut draft = input.unwrap_or_else(|| lines[usize::from(top)].clone());
    for row in top + 1..=bottom {
        if !screen.row_wrapped(row - 1) {
            draft.push(' ');
        }
        draft.push_str(&lines[usize::from(row)]);
    }
    Some(normalize(&draft))
}

fn input_cells(screen: &vt100::Screen, row: u16, cols: u16) -> String {
    (0..cols)
        .filter_map(|col| screen.cell(row, col))
        .filter(|cell| !cell.is_wide_continuation())
        .map(|cell| {
            let text = cell.contents();
            let decoration = text.chars().all(|c| ('\u{2800}'..='\u{28ff}').contains(&c));
            match text.is_empty() || cell.dim() || decoration {
                true => " ",
                false => text,
            }
        })
        .collect()
}

/// The input on a prompt row, after its marker.
fn after_prompt(row: &str) -> Option<String> {
    if has_prompt(row) {
        let marker = row.trim_start().chars().next()?;
        return Some(row.trim_start()[marker.len_utf8()..].to_owned());
    }
    let word = row.split_whitespace().next()?;
    let rest = &row[row.find(word)? + word.len()..];
    (word.ends_with(['$', '#', '%']) && (rest.is_empty() || rest.starts_with(char::is_whitespace)))
        .then(|| rest.to_owned())
}

fn normalize(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The input shows this message: its exact text, or the placeholder a CLI
/// draws for a paste (`[Pasted text #1 +2 lines]`, `[Pasted Content 1200 chars]`),
/// which can only be this send's since the input was empty before it.
fn shows(draft: &str, text: &SendText) -> bool {
    let chip = draft
        .strip_prefix('[')
        .and_then(|d| d.strip_suffix(']'))
        .is_some_and(|inner| {
            inner.to_lowercase().starts_with("paste") && !inner.contains(['[', ']'])
        });
    draft == normalize(text.text()) || chip
}

impl Daemon {
    /// `nebula agent send`. A send types only into an empty input and
    /// presses Enter only while the input shows exactly its message; a
    /// resubmit never types, and presses Enter only on this message left
    /// unconfirmed by an earlier send and still unchanged in the input. A
    /// send still waiting for the submission lock at `deadline` gives up.
    pub(crate) async fn submit_message(
        &self,
        id: &AgentId,
        pty: &Arc<PtySession>,
        text: &SendText,
        resubmit: bool,
        deadline: Instant,
    ) -> Result<(), NotSent> {
        text.validate()
            .map_err(|why| NotSent::Failed(anyhow::anyhow!(why)))?;
        let Ok(_submission) = tokio::time::timeout_at(deadline, pty.submission.lock()).await else {
            return Err(NotSent::InputBusy(
                "another submission held the session past this send's deadline; nothing was typed",
            ));
        };
        pty.feedback_interrupted.store(false, Relaxed);
        let mut screens = pty.screen_updates();
        let draft = screens.changed().and_then(read_draft);
        let pending = {
            let mut slot = pty.pending_send.lock().unwrap();
            if slot
                .as_ref()
                .is_some_and(|p| draft.as_ref() != Some(&p.draft))
            {
                *slot = None;
            }
            match slot.as_ref().is_some_and(|p| resubmit && &p.text == text) {
                true => slot.take(),
                false => None,
            }
        };
        let baseline = pty.client_input_count.load(Relaxed);
        let shown = if resubmit {
            let Some(pending) = pending else {
                return Err(NotSent::NothingPending(
                    "no unconfirmed send of this message waits unchanged in the input; nothing was pressed",
                ));
            };
            pending.draft
        } else {
            match draft.as_deref() {
                Some("") => {}
                Some(_) if pty.pending_send.lock().unwrap().is_some() => {
                    return Err(NotSent::InputBusy(
                        "the input still holds an earlier unconfirmed message; nothing was typed",
                    ));
                }
                Some(_) => {
                    return Err(NotSent::InputBusy(
                        "the input holds other text; nothing was typed",
                    ))
                }
                None => {
                    return Err(NotSent::InputBusy(
                        "no input box found at the cursor; nothing was typed",
                    ))
                }
            }
            self.send_input(id, pty, &text.bytes())?;
            let shown = tokio::time::timeout(SHOWN_WAIT, async {
                loop {
                    if let Some(d) = screens.changed().and_then(read_draft) {
                        if shows(&d, text) {
                            return d;
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
            })
            .await
            .map_err(|_| {
                NotSent::Unconfirmed("the input never showed the message; no Enter was pressed")
            })?;
            tokio::time::sleep(ENTER_SETTLE).await;
            shown
        };
        let mut current = Some(shown.clone());
        let outcome = self
            .enter_message(id, pty, &mut screens, &mut current, &shown, baseline)
            .await;
        if let Err(NotSent::Unconfirmed(_)) = &outcome {
            if let Some(screen) = screens.changed() {
                current = read_draft(screen);
            }
            if current.as_ref() == Some(&shown) {
                *pty.pending_send.lock().unwrap() = Some(PendingSend {
                    text: text.clone(),
                    draft: shown,
                });
            }
        }
        outcome
    }

    /// Presses Enter on `shown`, the input this send left, and waits for the
    /// CLI to take it: the input cleared, a turn started, or a prompt hook.
    async fn enter_message(
        &self,
        id: &AgentId,
        pty: &Arc<PtySession>,
        screens: &mut crate::pty::ScreenUpdates<'_>,
        current: &mut Option<String>,
        shown: &str,
        baseline: u64,
    ) -> Result<(), NotSent> {
        let still_ours = |current: &Option<String>| -> Result<(), NotSent> {
            if pty.client_input_count.load(Relaxed) != baseline {
                return Err(NotSent::Unconfirmed(
                    "someone typed into the session; no Enter was pressed",
                ));
            }
            if pty.feedback_interrupted.load(Relaxed) {
                return Err(NotSent::Unconfirmed(
                    "the session asked for feedback; no Enter was pressed",
                ));
            }
            if current.as_deref() != Some(shown) {
                return Err(NotSent::Unconfirmed(
                    "the input changed before the Enter; no Enter was pressed",
                ));
            }
            Ok(())
        };
        if let Some(screen) = screens.changed() {
            *current = read_draft(screen);
        }
        still_ours(current)?;
        let mut prompts = self.collect_events.subscribe();
        let before = self.send_input(id, pty, b"\r")?;
        let entered = Instant::now();
        let mut repainted = false;
        let mut pressed_again = false;
        let taken = async {
            loop {
                if !self.current_pty(pty) {
                    return Err(NotSent::Failed(anyhow::anyhow!(
                        "the session's PTY ended after the Enter"
                    )));
                }
                let row = self
                    .store
                    .get_agent(id)
                    .map_err(NotSent::Failed)?
                    .context("missing session")
                    .map_err(NotSent::Failed)?;
                if row.status == AgentStatus::Running
                    && (row.status != before.status
                        || row.status_changed_at != before.status_changed_at)
                {
                    return Ok(());
                }
                while let Ok(event) = prompts.try_recv() {
                    if matches!(event, crate::collect::CollectEvent::Prompt(agent) if &agent == id)
                    {
                        return Ok(());
                    }
                }
                if let Some(screen) = screens.changed() {
                    *current = read_draft(screen);
                    if current.as_deref() == Some("") {
                        return Ok(());
                    }
                    repainted |= current.as_deref() == Some(shown);
                }
                if repainted && !pressed_again && entered.elapsed() >= ENTER_AGAIN_AFTER {
                    still_ours(current)?;
                    pressed_again = true;
                    self.send_input(id, pty, b"\r")?;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        };
        tokio::time::timeout(TAKEN_WAIT, taken)
            .await
            .unwrap_or(Err(NotSent::Unconfirmed(
                "the CLI showed no sign it took the message",
            )))
    }

    fn send_input(
        &self,
        id: &AgentId,
        pty: &Arc<PtySession>,
        data: &[u8],
    ) -> Result<Agent, NotSent> {
        let failed = |e: anyhow::Error| NotSent::Failed(e);
        let _delivery = self.status_delivery.lock().unwrap();
        if !self.current_pty(pty) {
            return Err(failed(anyhow::anyhow!("the session's PTY is gone")));
        }
        let row = self
            .store
            .get_agent(id)
            .map_err(failed)?
            .context("missing session")
            .map_err(failed)?;
        if row.archived {
            return Err(failed(anyhow::anyhow!("session archived")));
        }
        pty.type_input(data).map_err(failed)?;
        crate::server::note_submitted(&pty.sref, data);
        Ok(row)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screen(bytes: &str) -> vt100::Parser {
        let mut parser = vt100::Parser::new(12, 60, 0);
        parser.process(bytes.as_bytes());
        parser
    }

    #[test]
    fn a_dim_placeholder_and_codex_idle_animation_read_as_an_empty_input() {
        let codex = screen("\u{2801}   \u{2808}\r\n\x1b[1m\u{203a}\x1b[0m \x1b[2mAsk Codex to do anything\x1b[0m  \x1b[38;5;8m\u{2808}\x1b[39m\r\n  \u{2810}\x1b[2;3H");
        assert_eq!(read_draft(codex.screen()).as_deref(), Some(""));
        let claude = screen("\u{2500}\u{2500}\u{2500}\r\n\u{276f} \x1b[2mTry \"fix lint errors\"\x1b[0m\r\n\u{2500}\u{2500}\u{2500}\x1b[2;3H");
        assert_eq!(read_draft(claude.screen()).as_deref(), Some(""));
    }

    #[test]
    fn a_draft_reads_whole_across_the_rows_a_cli_wraps_it_onto() {
        let codex = screen("\u{203a} word0 word1 word2\r\n  word3 tail-end");
        assert_eq!(
            read_draft(codex.screen()).as_deref(),
            Some("word0 word1 word2 word3 tail-end")
        );
        let pi = screen("\u{2500}\u{2500}\u{2500}\u{2500}\r\nword0 word1 word2\r\nword3 tail-end\r\n\u{2500}\u{2500}\u{2500}\u{2500}\x1b[3;15H");
        assert_eq!(
            read_draft(pi.screen()).as_deref(),
            Some("word0 word1 word2 word3 tail-end")
        );
        let empty_pi = screen(
            "\u{2500}\u{2500}\u{2500}\u{2500}\r\n\r\n\u{2500}\u{2500}\u{2500}\u{2500}\x1b[2;1H",
        );
        assert_eq!(read_draft(empty_pi.screen()).as_deref(), Some(""));
    }

    #[test]
    fn codex_keeping_an_enter_as_a_new_line_still_shows_the_same_draft() {
        let kept = screen("\u{203a} say only OK\r\n  ");
        assert_eq!(read_draft(kept.screen()).as_deref(), Some("say only OK"));
    }

    #[test]
    fn a_shell_running_the_submitted_line_has_no_input_box() {
        let running = screen("sh-3.2$ sleep 5\r\n");
        assert_eq!(read_draft(running.screen()), None);
        let back = screen("sh-3.2$ status?\r\nsh: status?: command not found\r\nsh-3.2$ ");
        assert_eq!(read_draft(back.screen()).as_deref(), Some(""));
    }

    #[test]
    fn a_menu_or_another_draft_is_not_this_message() {
        let menu = screen("\u{276f} 1. Yes\r\n  2. No\x1b[1;3H");
        assert_eq!(read_draft(menu.screen()).as_deref(), Some("1. Yes 2. No"));
        let other = screen("\u{203a} do not deploy");
        let draft = read_draft(other.screen()).unwrap();
        assert!(!shows(&draft, &SendText::Typed("deploy".into())));
        assert!(shows(&draft, &SendText::Typed("do  not deploy".into())));
    }

    #[test]
    fn only_a_lone_paste_placeholder_stands_for_a_paste() {
        let pasted = SendText::Pasted("one\ntwo".into());
        assert!(shows("[Pasted text #1 +2 lines]", &pasted));
        assert!(shows("[Pasted Content 1200 chars]", &pasted));
        assert!(!shows("note [Pasted text #1 +2 lines]", &pasted));
        assert!(!shows("[Pasted text #1] [Pasted text #2]", &pasted));
        assert!(!shows(
            "[Pasted text #1 +2 lines]",
            &SendText::Typed("one".into())
        ));
    }

    /// Pi 1.4.0 at 80x24 under its update banners, as its PTY wrote it:
    /// idle up to `PI_IDLE`, `hello there` typed up to `PI_TYPED`, then a
    /// paste holding an empty paragraph.
    const PI: &[u8] = include_bytes!("fixtures/pi-1.4.0.bin");
    const PI_IDLE: usize = 9129;
    const PI_TYPED: usize = 9269;

    fn pi(end: usize, tail: &str) -> vt100::Parser {
        let mut parser = vt100::Parser::new(24, 80, 0);
        parser.process(&PI[..end]);
        parser.process(tail.as_bytes());
        parser
    }

    /// Where a live Pi left the hidden terminal cursor: on the rule below its
    /// editor.
    const PARKED: &str = "\x1b[21;1H\x1b[?25l";

    #[test]
    fn idle_pi_under_its_update_banner_reads_as_an_empty_input() {
        assert_eq!(read_draft(pi(PI_IDLE, "").screen()).as_deref(), Some(""));
        assert_eq!(
            read_draft(pi(PI_IDLE, PARKED).screen()).as_deref(),
            Some("")
        );
        let typed = read_draft(pi(PI_TYPED, PARKED).screen()).unwrap();
        assert!(shows(&typed, &SendText::Typed("hello there".into())));
    }

    #[test]
    fn a_draft_reads_whole_across_its_empty_rows() {
        let pasted = read_draft(pi(PI.len(), PARKED).screen()).unwrap();
        assert!(shows(
            &pasted,
            &SendText::Pasted("hello thereline one\n\nline three".into())
        ));
        let foreign = screen("\u{2500}\u{2500}\u{2500}\r\n\u{276f} \r\n\r\n  foreign draft\r\n\u{2500}\u{2500}\u{2500}\x1b[2;3H");
        let draft = read_draft(foreign.screen()).unwrap();
        assert!(draft.contains("foreign draft"), "{draft:?}");
        let paragraphs = screen("\u{2500}\u{2500}\u{2500}\r\n\u{276f} first part\r\n\r\n  second part\r\n\u{2500}\u{2500}\u{2500}\x1b[4;14H");
        let draft = read_draft(paragraphs.screen()).unwrap();
        assert!(shows(
            &draft,
            &SendText::Pasted("first part\n\nsecond part".into())
        ));
    }

    #[test]
    fn a_token_the_cli_breaks_across_rows_still_shows_the_message() {
        let wrapped = screen("\u{2500}\u{2500}\u{2500}\r\n\u{276f} Read /Users/someone/Projects/very/long/pa\r\n  th/prompt.md and act on it\r\n\u{2500}\u{2500}\u{2500}\x1b[3;29H");
        let draft = read_draft(wrapped.screen()).unwrap();
        assert!(shows(
            &draft,
            &SendText::Typed(
                "Read /Users/someone/Projects/very/long/path/prompt.md and act on it".into()
            )
        ));
        assert!(!shows(
            &draft,
            &SendText::Typed("Read /Users/someone/Projects/very/long/path/prompt.md".into())
        ));
    }

    #[test]
    fn a_relayed_send_answers_inside_the_relay_request_budget() {
        let relay_queue = Duration::from_secs(10);
        let relay_budget = Duration::from_secs(30);
        assert!(QUEUE_WAIT + SHOWN_WAIT + ENTER_SETTLE + TAKEN_WAIT + relay_queue < relay_budget);
    }
}
