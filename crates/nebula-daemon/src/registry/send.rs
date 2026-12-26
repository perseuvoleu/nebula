//! `nebula agent send`: types a message into the agent CLI's empty input
//! box, presses Enter once, and reports sent only on evidence the CLI took
//! it. Every judgement reads the box off the screen, so a draft the reader
//! sees is never typed into or submitted. An input box the reader does not
//! recognize gets the message and one Enter, reported unconfirmed unless the
//! CLI shows it took it; text already in such a box is invisible to the
//! daemon and is submitted with the message. Any client input from the
//! moment the send's keys settle (an attached TUI, `agent key`) makes the
//! input no longer this send's: no further write, no confirmation, nothing
//! left to resubmit.

use super::{epoch_ms, has_prompt, menu::Left, Daemon};
use crate::pty::{PendingSend, PtySession};
use anyhow::Context;
use nebula_core::{Agent, AgentId, AgentKind, AgentStatus, SendText};
use std::sync::atomic::Ordering::Relaxed;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;

/// How long a send may wait to start typing: for the submission lock, and
/// for a user's keys to settle.
pub(crate) const QUEUE_WAIT: Duration = Duration::from_secs(10);
/// How long after a client's last key the screen is trusted to show it.
const KEYS_SETTLE_MS: i64 = 300;
/// How long the input may take to show the typed message.
const SHOWN_WAIT: Duration = Duration::from_secs(2);
/// The pause between the input showing the text and Enter. Codex reads an
/// Enter that follows a burst of typed keys within ~120 ms as part of a
/// paste and keeps the message in its composer.
const ENTER_SETTLE: Duration = Duration::from_millis(150);
/// How long the CLI gets to show it took the message.
const TAKEN_WAIT: Duration = Duration::from_secs(5);

/// Why a send is not reported sent. The text before the first colon is
/// stable: the CLI turns it into an exit code and the web matches on it.
#[derive(Debug, thiserror::Error)]
pub(crate) enum NotSent {
    /// Nothing was typed or pressed: the input holds other text, a user is
    /// typing, or the send could not start in time.
    #[error("input busy: {0}")]
    InputBusy(&'static str),
    /// A resubmit found no unconfirmed message of this send in the input;
    /// nothing was pressed.
    #[error("nothing pending: {0}")]
    NothingPending(&'static str),
    /// The message was typed, and the CLI showed no sign it took it.
    #[error("unconfirmed: {0}")]
    Unconfirmed(&'static str),
    /// The session could not take input: its PTY ended, or it is archived.
    #[error("failed: {0:#}")]
    Failed(anyhow::Error),
}

/// What the agent CLI's input box holds, or `None` when no box is
/// recognized. Each row's whitespace runs read as one space; rows join with
/// `\n`, since a CLI may break a line inside a word, and empty rows
/// inside the box stay. Dim placeholder text and Codex's Braille idle
/// animation are not input.
///
/// A box between two horizontal rules (Claude, Codex, Pi) is read whole,
/// from the rule above to the rule below. Pi draws no prompt marker, so in
/// its editor a leading `>` or `❯` is the user's text. Without rules, the box starts at
/// the prompt marker (`❯`, `›`, a shell's `$`) at or above the cursor and
/// ends at a blank row, a rule or another prompt. A CLI that hides the
/// terminal cursor and parks it elsewhere (Pi) is found by the reverse-video
/// cell it draws as its own cursor. With no box found, a menu in its place
/// ([`blocking_menu`]) or a selectable one
/// anywhere on screen (`› 1. Update now`) reads as other text, so a send
/// never presses Enter on a menu option. A menu needs a selection pointer
/// (`❯`, `›`) or a highlighted marker: Codex's `>` drawn cyan, or dim
/// under NO_COLOR beside an unmarked option row. A quoted Markdown list in
/// the output (`> 1. One`) marks every row, so it is not one.
pub(crate) fn read_draft(screen: &vt100::Screen, kind: AgentKind) -> Option<String> {
    let (rows, cols) = screen.size();
    let lines: Vec<String> = (0..rows)
        .map(|row| input_cells(screen, row, cols))
        .collect();
    let drawn: Vec<String> = screen.rows(0, cols).collect();
    let rule = |row: u16| is_rule(&drawn[usize::from(row)]);
    let blank = |row: u16| lines[usize::from(row)].trim().is_empty();
    let ruled = |row: u16| -> Option<String> {
        if rule(row) {
            return None;
        }
        let top = (0..row).rev().find(|&r| rule(r))?;
        let bottom = (row + 1..rows).find(|&r| rule(r))?;
        let first = &lines[usize::from(top + 1)];
        let first = match kind != AgentKind::Pi && has_prompt(first) {
            true => after_prompt(first)?,
            false => first.clone(),
        };
        Some(join(std::iter::once(first).chain(
            (top + 2..bottom).map(|r| lines[usize::from(r)].clone()),
        )))
    };
    let (cursor, cursor_col) = screen.cursor_position();
    let prompted = |row: u16| -> Option<String> {
        if rule(row) || (blank(row) && cursor_col == 0) {
            return None;
        }
        let mut top = row;
        let first = loop {
            if let Some(input) = after_prompt(&lines[usize::from(top)]) {
                break input;
            }
            if top == 0 || blank(top - 1) || rule(top - 1) {
                return None;
            }
            top -= 1;
        };
        let mut bottom = row;
        while bottom + 1 < rows
            && !blank(bottom + 1)
            && !rule(bottom + 1)
            && after_prompt(&lines[usize::from(bottom + 1)]).is_none()
        {
            bottom += 1;
        }
        Some(join(std::iter::once(first).chain(
            (top + 1..=bottom).map(|r| lines[usize::from(r)].clone()),
        )))
    };
    ruled(cursor)
        .or_else(|| prompted(cursor))
        .or_else(|| {
            (0..rows)
                .rev()
                .filter(|&row| {
                    (0..cols).any(|col| screen.cell(row, col).is_some_and(|c| c.inverse()))
                })
                .find_map(ruled)
        })
        .or_else(|| blocking_menu(screen))
        .or_else(|| {
            let menu = drawn.iter().any(|row| numbered(row.trim_start()));
            drawn.iter().enumerate().find_map(|(at, row)| {
                let marker = row.len() - row.trim_start().len();
                let highlighted = screen.cell(at as u16, marker as u16).is_some_and(|c| {
                    c.inverse() || c.fgcolor() != vt100::Color::Default || (c.dim() && menu)
                });
                let pointer = row.trim_start().starts_with(['❯', '›']) || highlighted;
                let option = normalize(&after_prompt(row).filter(|_| has_prompt(row) && pointer)?);
                numbered(&option).then_some(option)
            })
        })
}

/// The selected option of a menu that took the input box's place, so the CLI
/// waits on it. Codex, Antigravity and Claude draw these alike: a selection
/// pointer on one option and none on the option beside it, a key hint naming
/// Enter on the last row, and the terminal cursor hidden. Their input box
/// has a rule below it, so a menu quoted in the output above one, or typed
/// into it, is not a menu.
pub(super) fn blocking_menu(screen: &vt100::Screen) -> Option<String> {
    if !screen.hide_cursor() {
        return None;
    }
    let rows: Vec<String> = screen.rows(0, screen.size().1).collect();
    let hint = rows.iter().rposition(|row| !row.trim().is_empty())?;
    let names_enter = rows[hint]
        .split(|c: char| !c.is_alphanumeric())
        .any(|word| word.eq_ignore_ascii_case("enter"));
    let at = rows.iter().rposition(|row| has_prompt(row))?;
    if !names_enter || at >= hint || rows[at..].iter().any(|row| is_rule(row)) {
        return None;
    }
    let option = after_prompt(&rows[at])?;
    let indent = |row: &str| row.chars().take_while(|c| c.is_whitespace()).count();
    let column = indent(&rows[at]) + 1 + indent(&option);
    let option = normalize(&option);
    let unselected = |row: &String| !has_prompt(row) && !row.trim().is_empty();
    let beside = match numbered(&option) {
        true => rows[..hint]
            .iter()
            .any(|row| unselected(row) && indent(row) == column && numbered(row.trim_start())),
        false => [at.checked_sub(1), Some(at + 1).filter(|&row| row < hint)]
            .into_iter()
            .flatten()
            .any(|row| unselected(&rows[row]) && indent(&rows[row]) >= column),
    };
    (beside && !option.is_empty()).then_some(option)
}

/// A horizontal rule, which the CLIs draw around their input box.
fn is_rule(row: &str) -> bool {
    let row = row.trim();
    row.chars().count() >= 3 && row.chars().all(|c| matches!(c, '─' | '━' | '═'))
}

/// A menu option row: `2. Sign in with Device Code`.
fn numbered(row: &str) -> bool {
    row.split_once(". ")
        .is_some_and(|(number, _)| !number.is_empty() && number.chars().all(|c| c.is_ascii_digit()))
}

fn join(rows: impl Iterator<Item = String>) -> String {
    rows.map(|row| normalize(&row))
        .collect::<Vec<_>>()
        .join("\n")
        .trim_matches('\n')
        .to_owned()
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

/// The input shows this message: its text, where each row break stands for
/// a space or for nothing (a CLI may break a long path mid-word), or, for a
/// paste, the lone placeholder a CLI draws for it (`[Pasted text #1 +2 lines]`,
/// `[Pasted Content 1200 chars]`), which can only be this send's since the
/// input was empty before it.
fn shows(draft: &str, text: &SendText) -> bool {
    let chip = matches!(text, SendText::Pasted(_))
        && draft
            .strip_prefix('[')
            .and_then(|d| d.strip_suffix(']'))
            .is_some_and(|inner| {
                inner.to_lowercase().starts_with("paste") && !inner.contains(['[', ']', '\n'])
            });
    let want = normalize(text.text());
    let mut rest = want.as_str();
    for (i, row) in draft.split('\n').filter(|r| !r.is_empty()).enumerate() {
        if i > 0 {
            rest = rest.strip_prefix(' ').unwrap_or(rest);
        }
        match rest.strip_prefix(row) {
            Some(after) => rest = after,
            None => return chip,
        }
    }
    chip || (rest.is_empty() && !want.is_empty())
}

/// Whether the input holds just `line` or nothing; `None` for any other
/// text and for an input that is not recognized.
pub(super) fn left_in_input(screen: &vt100::Screen, kind: AgentKind, line: &str) -> Option<Left> {
    match read_draft(screen, kind)?.as_str() {
        "" => Some(Left::Nothing),
        draft => shows(draft, &SendText::Typed(line.to_owned())).then_some(Left::Line),
    }
}

/// What a send owns the input at: the client input generation it started
/// on, and the CLI it reads the input of.
#[derive(Clone, Copy)]
struct Owner {
    generation: u64,
    kind: AgentKind,
}

/// Which write of a send is being checked: before typing nothing is lost by
/// stopping, after typing the message stays in the input unconfirmed.
#[derive(Clone, Copy, PartialEq)]
enum Write {
    Text,
    Enter,
}

impl Daemon {
    /// `nebula agent send`. A send types only into an empty input, or into
    /// one the reader does not recognize, and presses Enter once; a resubmit
    /// never types, and presses Enter only on this message left unconfirmed by
    /// an earlier send and still unchanged in the input. Nothing is typed
    /// after `deadline`.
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
        let kind = self
            .store
            .get_agent(id)
            .map_err(NotSent::Failed)?
            .map_or(AgentKind::Claude, |a| a.kind);
        let baseline = self.settled_keys(pty, deadline).await?;
        let mut screens = pty.screen_updates();
        let draft = screens.changed().and_then(|s| read_draft(s, kind));
        let pending = {
            let mut slot = pty.pending_send.lock().unwrap();
            if slot
                .as_ref()
                .is_some_and(|p| p.generation != baseline || draft.as_ref() != Some(&p.draft))
            {
                *slot = None;
            }
            match slot.as_ref().is_some_and(|p| resubmit && &p.text == text) {
                true => slot.take(),
                false => None,
            }
        };
        let shown = if resubmit {
            let Some(pending) = pending else {
                return Err(NotSent::NothingPending(
                    "no unconfirmed send of this message waits unchanged in the input; nothing was pressed",
                ));
            };
            Some(pending.draft)
        } else {
            match draft.as_deref() {
                Some("") | None => {}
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
            }
            if Instant::now() >= deadline {
                return Err(NotSent::InputBusy(
                    "the send's deadline passed before typing; nothing was typed",
                ));
            }
            self.write_owned(id, pty, &text.bytes(), baseline, Write::Text)?;
            let shown = match draft {
                None => None,
                Some(_) => Some(
                    tokio::time::timeout(SHOWN_WAIT, async {
                        loop {
                            if let Some(d) = screens.changed().and_then(|s| read_draft(s, kind)) {
                                if shows(&d, text) {
                                    return d;
                                }
                            }
                            tokio::time::sleep(Duration::from_millis(25)).await;
                        }
                    })
                    .await
                    .map_err(|_| {
                        NotSent::Unconfirmed(
                            "the input never showed the message; no Enter was pressed",
                        )
                    })?,
                ),
            };
            tokio::time::sleep(ENTER_SETTLE).await;
            shown
        };
        let mut current = shown.clone();
        let outcome = self
            .enter_message(
                id,
                pty,
                &mut screens,
                &mut current,
                shown.as_deref(),
                Owner {
                    generation: baseline,
                    kind,
                },
            )
            .await;
        if let (Err(NotSent::Unconfirmed(_)), Some(shown)) = (&outcome, shown) {
            if let Some(screen) = screens.changed() {
                current = read_draft(screen, kind);
            }
            let _delivery = self.status_delivery.lock().unwrap();
            if current.as_ref() == Some(&shown)
                && pty.client_input_count.load(Relaxed) == baseline
                && pty.client_writes.load(Relaxed) == 0
            {
                *pty.pending_send.lock().unwrap() = Some(PendingSend {
                    text: text.clone(),
                    draft: shown,
                    generation: baseline,
                });
            }
        }
        outcome
    }

    /// Waits until no client key is being written and the last one is old
    /// enough to be on screen, and returns the client input count the send
    /// then owns the input at.
    async fn settled_keys(&self, pty: &PtySession, deadline: Instant) -> Result<u64, NotSent> {
        loop {
            {
                let _delivery = self.status_delivery.lock().unwrap();
                let last = pty.last_client_input_at.load(Relaxed);
                if pty.client_writes.load(Relaxed) == 0
                    && epoch_ms().saturating_sub(last) >= KEYS_SETTLE_MS
                {
                    return Ok(pty.client_input_count.load(Relaxed));
                }
            }
            if Instant::now() >= deadline {
                return Err(NotSent::InputBusy(
                    "someone kept typing into the session; nothing was typed",
                ));
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    /// Presses Enter on `shown`, the input this send left (`None` when the
    /// box was not recognized), and waits for the CLI to take it: the input
    /// read empty, a turn started, or a prompt hook.
    async fn enter_message(
        &self,
        id: &AgentId,
        pty: &Arc<PtySession>,
        screens: &mut crate::pty::ScreenUpdates<'_>,
        current: &mut Option<String>,
        shown: Option<&str>,
        owner: Owner,
    ) -> Result<(), NotSent> {
        if let Some(shown) = shown {
            if let Some(screen) = screens.changed() {
                *current = read_draft(screen, owner.kind);
            }
            if current.as_deref() != Some(shown) {
                return Err(NotSent::Unconfirmed(
                    "the input changed before the Enter; no Enter was pressed",
                ));
            }
        }
        let mut prompts = self.collect_events.subscribe();
        let before = self.write_owned(id, pty, b"\r", owner.generation, Write::Enter)?;
        let taken = async {
            loop {
                if pty.client_input_count.load(Relaxed) != owner.generation {
                    return Err(NotSent::Unconfirmed(
                        "someone typed into the session before the CLI showed it took the message",
                    ));
                }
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
                    *current = read_draft(screen, owner.kind);
                    if current.as_deref() == Some("") {
                        return Ok(());
                    }
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        };
        let outcome = tokio::time::timeout(TAKEN_WAIT, taken)
            .await
            .unwrap_or(Err(NotSent::Unconfirmed(match shown {
                Some(_) => "the CLI showed no sign it took the message",
                None => "the input box was not recognized and the CLI showed no sign it took the message; Enter was pressed once",
            })));
        match outcome {
            Ok(()) if pty.client_input_count.load(Relaxed) != owner.generation => {
                Err(NotSent::Unconfirmed(
                    "someone typed into the session before the CLI showed it took the message",
                ))
            }
            outcome => outcome,
        }
    }

    /// Writes `data` only while the input is still this send's: no client
    /// input since `baseline` and none being written, and no feedback prompt
    /// since the send started. Client input and feedback take
    /// `status_delivery` too, so neither slips in between the check and the
    /// write.
    fn write_owned(
        &self,
        id: &AgentId,
        pty: &Arc<PtySession>,
        data: &[u8],
        baseline: u64,
        write: Write,
    ) -> Result<Agent, NotSent> {
        let failed = |e: anyhow::Error| NotSent::Failed(e);
        let lost = |why: &'static str| match write {
            Write::Text => NotSent::InputBusy(why),
            Write::Enter => NotSent::Unconfirmed(why),
        };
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
        if pty.client_input_count.load(Relaxed) != baseline || pty.client_writes.load(Relaxed) > 0 {
            return Err(lost(match write {
                Write::Text => "someone typed into the session; nothing was typed",
                Write::Enter => "someone typed into the session; no Enter was pressed",
            }));
        }
        if pty.feedback_interrupted.load(Relaxed) {
            return Err(lost(match write {
                Write::Text => "the session asked for feedback; nothing was typed",
                Write::Enter => "the session asked for feedback; no Enter was pressed",
            }));
        }
        if pty.menu_on_screen() {
            return Err(lost(match write {
                Write::Text => "a menu holds the session's screen; nothing was typed",
                Write::Enter => "a menu holds the session's screen; no Enter was pressed",
            }));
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
        assert_eq!(
            read_draft(codex.screen(), AgentKind::Claude).as_deref(),
            Some("")
        );
        let claude = screen("\u{2500}\u{2500}\u{2500}\r\n\u{276f} \x1b[2mTry \"fix lint errors\"\x1b[0m\r\n\u{2500}\u{2500}\u{2500}\x1b[2;3H");
        assert_eq!(
            read_draft(claude.screen(), AgentKind::Claude).as_deref(),
            Some("")
        );
    }

    #[test]
    fn a_draft_reads_whole_across_the_rows_a_cli_wraps_it_onto() {
        let codex = screen("\u{203a} word0 word1 word2\r\n  word3 tail-end");
        assert_eq!(
            read_draft(codex.screen(), AgentKind::Claude).as_deref(),
            Some("word0 word1 word2\nword3 tail-end")
        );
        let pi = screen("\u{2500}\u{2500}\u{2500}\u{2500}\r\nword0 word1 word2\r\nword3 tail-end\r\n\u{2500}\u{2500}\u{2500}\u{2500}\x1b[3;15H");
        assert_eq!(
            read_draft(pi.screen(), AgentKind::Pi).as_deref(),
            Some("word0 word1 word2\nword3 tail-end")
        );
        let empty_pi = screen(
            "\u{2500}\u{2500}\u{2500}\u{2500}\r\n\r\n\u{2500}\u{2500}\u{2500}\u{2500}\x1b[2;1H",
        );
        assert_eq!(
            read_draft(empty_pi.screen(), AgentKind::Pi).as_deref(),
            Some("")
        );
    }

    #[test]
    fn codex_keeping_an_enter_as_a_new_line_still_shows_the_same_draft() {
        let kept = screen("\u{203a} say only OK\r\n  ");
        assert_eq!(
            read_draft(kept.screen(), AgentKind::Claude).as_deref(),
            Some("say only OK")
        );
    }

    #[test]
    fn a_shell_running_the_submitted_line_has_no_input_box() {
        let running = screen("sh-3.2$ sleep 5\r\n");
        assert_eq!(read_draft(running.screen(), AgentKind::Claude), None);
        let back = screen("sh-3.2$ status?\r\nsh: status?: command not found\r\nsh-3.2$ ");
        assert_eq!(
            read_draft(back.screen(), AgentKind::Claude).as_deref(),
            Some("")
        );
    }

    #[test]
    fn a_menu_or_another_draft_is_not_this_message() {
        let menu = screen("\u{276f} 1. Yes\r\n  2. No\x1b[1;3H");
        assert_eq!(
            read_draft(menu.screen(), AgentKind::Claude).as_deref(),
            Some("1. Yes\n2. No")
        );
        let other = screen("\u{203a} do not deploy");
        let draft = read_draft(other.screen(), AgentKind::Claude).unwrap();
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

    /// The hidden terminal cursor moved off the editor, onto the rule below
    /// it; Pi's own reverse-video cursor still marks the editor.
    const PARKED: &str = "\x1b[21;1H\x1b[?25l";

    /// Pi 1.4.0 with fresh settings, as the reviewer and an isolated nebula
    /// ran it: the editor's rules are drawn dim. Idle up to
    /// `FRESH_IDLE`, then `hello there` typed.
    const PI_FRESH: &[u8] = include_bytes!("fixtures/pi-1.4.0-fresh.bin");
    const FRESH_IDLE: usize = 7401;

    #[test]
    fn idle_pi_under_its_update_banner_reads_as_an_empty_input() {
        assert_eq!(
            read_draft(pi(PI_IDLE, "").screen(), AgentKind::Pi).as_deref(),
            Some("")
        );
        assert_eq!(
            read_draft(pi(PI_IDLE, PARKED).screen(), AgentKind::Pi).as_deref(),
            Some("")
        );
        let typed = read_draft(pi(PI_TYPED, PARKED).screen(), AgentKind::Pi).unwrap();
        assert!(shows(&typed, &SendText::Typed("hello there".into())));
        let mut fresh = vt100::Parser::new(24, 80, 0);
        fresh.process(&PI_FRESH[..FRESH_IDLE]);
        assert_eq!(
            read_draft(fresh.screen(), AgentKind::Pi).as_deref(),
            Some("")
        );
        fresh.process(&PI_FRESH[FRESH_IDLE..]);
        let typed = read_draft(fresh.screen(), AgentKind::Pi).unwrap();
        assert!(shows(&typed, &SendText::Typed("hello there".into())));
    }

    #[test]
    fn a_draft_reads_whole_across_its_empty_rows() {
        let pasted = read_draft(pi(PI.len(), PARKED).screen(), AgentKind::Pi).unwrap();
        assert!(shows(
            &pasted,
            &SendText::Pasted("hello thereline one\n\nline three".into())
        ));
        let foreign = screen("\u{2500}\u{2500}\u{2500}\r\n\u{276f} \r\n\r\n  foreign draft\r\n\u{2500}\u{2500}\u{2500}\x1b[2;3H");
        let draft = read_draft(foreign.screen(), AgentKind::Claude).unwrap();
        assert!(draft.contains("foreign draft"), "{draft:?}");
        let paragraphs = screen("\u{2500}\u{2500}\u{2500}\r\n\u{276f} first part\r\n\r\n  second part\r\n\u{2500}\u{2500}\u{2500}\x1b[4;14H");
        let draft = read_draft(paragraphs.screen(), AgentKind::Claude).unwrap();
        assert!(shows(
            &draft,
            &SendText::Pasted("first part\n\nsecond part".into())
        ));
    }

    #[test]
    fn a_numbered_menu_away_from_the_cursor_is_not_an_empty_input() {
        let update = screen("  Update available \u{b7} 0.177.3 -> 0.177.4\r\n \r\n\u{203a} 1. Update now\r\n  2. Skip\r\n  3. Skip until next version\r\n \r\n  enter continue \u{b7} esc skip\x1b[?25l");
        let draft = read_draft(update.screen(), AgentKind::Claude);
        assert!(
            draft
                .as_deref()
                .is_some_and(|d| d.contains("1. Update now")),
            "{draft:?}"
        );
        let mut sign_in = vt100::Parser::new(24, 80, 0);
        sign_in.process(include_bytes!("fixtures/codex-0.177.4-sign-in.bin"));
        let draft = read_draft(sign_in.screen(), AgentKind::Claude);
        assert!(
            draft.as_deref().is_some_and(|d| d.contains("1. Sign in")),
            "{draft:?}"
        );
        let mut no_color = vt100::Parser::new(24, 80, 0);
        no_color.process(include_bytes!(
            "fixtures/codex-0.177.4-sign-in-no-color.bin"
        ));
        let draft = read_draft(no_color.screen(), AgentKind::Codex);
        assert!(
            draft.as_deref().is_some_and(|d| d.contains("1. Sign in")),
            "{draft:?}"
        );
    }

    #[test]
    fn a_pi_draft_keeps_a_leading_quote_mark_since_pi_draws_no_prompt_marker() {
        let quoted = screen("\u{2500}\u{2500}\u{2500}\r\n> quoted instruction\r\n\u{2500}\u{2500}\u{2500}\x1b[2;21H");
        let draft = read_draft(quoted.screen(), AgentKind::Pi).unwrap();
        assert!(shows(
            &draft,
            &SendText::Typed("> quoted instruction".into())
        ));
        let foreign = screen("\u{2500}\u{2500}\u{2500}\r\n> \r\n\u{2500}\u{2500}\u{2500}\x1b[2;3H");
        assert_eq!(
            read_draft(foreign.screen(), AgentKind::Pi).as_deref(),
            Some(">")
        );
        let claude =
            screen("\u{2500}\u{2500}\u{2500}\r\n\u{276f} \r\n\u{2500}\u{2500}\u{2500}\x1b[2;3H");
        assert_eq!(
            read_draft(claude.screen(), AgentKind::Claude).as_deref(),
            Some("")
        );
    }

    #[test]
    fn a_quoted_list_in_the_output_is_not_a_menu() {
        let quoted = screen("> 1. One\r\n> 2. Two\r\n\r\ninput: ");
        assert_eq!(read_draft(quoted.screen(), AgentKind::Codex), None);
        let dim = screen("\x1b[2m> 1. One\r\n> 2. Two\x1b[22m\r\n\r\ninput: ");
        assert_eq!(read_draft(dim.screen(), AgentKind::Codex), None);
    }

    /// The real start-up menus, as their PTY wrote them at 80x24.
    fn real_menus() -> [(&'static str, &'static [u8], &'static str); 5] {
        [
            (
                "codex update",
                include_bytes!("fixtures/codex-0.177.1-update.bin"),
                "1. Update now",
            ),
            (
                "codex sign-in",
                include_bytes!("fixtures/codex-0.177.4-sign-in.bin"),
                "1. Sign in with ChatGPT",
            ),
            (
                "codex sign-in, NO_COLOR",
                include_bytes!("fixtures/codex-0.177.4-sign-in-no-color.bin"),
                "1. Sign in with ChatGPT",
            ),
            (
                "antigravity sign-in",
                include_bytes!("fixtures/antigravity-1.6.4-sign-in.bin"),
                "1. Continue with Google",
            ),
            (
                "claude folder trust",
                include_bytes!("fixtures/claude-2.1.358-trust.bin"),
                "No, exit",
            ),
        ]
    }

    #[test]
    fn a_menu_that_replaced_the_input_box_blocks_the_session() {
        for (name, bytes, selected) in real_menus() {
            let mut parser = vt100::Parser::new(24, 80, 0);
            parser.process(bytes);
            let menu = blocking_menu(parser.screen());
            assert!(
                menu.as_deref().is_some_and(|m| m.starts_with(selected)),
                "{name}: {menu:?}\n{}",
                parser.screen().contents()
            );
            let draft = read_draft(parser.screen(), AgentKind::Codex);
            assert!(
                draft.is_some_and(|d| !d.is_empty()),
                "{name}: a send types into it"
            );
        }
    }

    #[test]
    fn menu_text_beside_an_input_box_blocks_nothing() {
        let rule = "\u{2500}".repeat(20);
        let screens = [
            (
                "a numbered list in a reply",
                format!("\u{2022} Steps:\r\n  1. One\r\n  2. Two\r\n{rule}\r\n\u{203a} \r\n{rule}\r\n  enter to send\x1b[?25l"),
            ),
            (
                "a quoted menu in a reply",
                format!("  \u{203a} 1. Update now\r\n    2. Skip\r\n\r\n  enter continue\r\n{rule}\r\n\u{203a} \r\n{rule}\r\n  enter to send\x1b[?25l"),
            ),
            (
                "a quoted menu with nothing below it",
                "  \u{203a} 1. Update now\r\n    2. Skip\r\n\r\n  enter continue".into(),
            ),
            (
                "a list typed into the input",
                format!("{rule}\r\n\u{276f} 1. One\r\n  2. Two\r\n{rule}\r\n  enter to send\x1b[?25l"),
            ),
            (
                "a quoted Markdown list",
                "> 1. One\r\n> 2. Two\r\n\r\n  enter to send\x1b[?25l".into(),
            ),
        ];
        for (name, bytes) in screens {
            assert_eq!(blocking_menu(screen(&bytes).screen()), None, "{name}");
        }
    }

    #[test]
    fn a_token_the_cli_breaks_across_rows_still_shows_the_message() {
        let wrapped = screen("\u{2500}\u{2500}\u{2500}\r\n\u{276f} Read /Users/someone/Projects/very/long/pa\r\n  th/prompt.md and act on it\r\n\u{2500}\u{2500}\u{2500}\x1b[3;29H");
        let draft = read_draft(wrapped.screen(), AgentKind::Claude).unwrap();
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
        let queued_in_relay = crate::relay::PROGRESS_TIMEOUT;
        let relay_gives_up = crate::relay::PROGRESS_TIMEOUT * 3;
        let send = QUEUE_WAIT + SHOWN_WAIT + ENTER_SETTLE + TAKEN_WAIT;
        assert!(queued_in_relay + send < relay_gives_up);
    }
}
