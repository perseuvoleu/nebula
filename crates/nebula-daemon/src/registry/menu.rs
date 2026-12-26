//! Reports a menu that took over an agent CLI's screen (an update offer, a
//! sign-in, a folder trust), which fires no hook: the session reads
//! `needs_feedback` while it stays, and nothing the daemon types reaches it
//! from the moment it is drawn. Nothing here answers a menu.

use super::send::{blocking_menu, left_in_input, read_draft};
use super::{input_contains, mid_codex_turn, Daemon};
use crate::collect::CollectEvent;
use crate::pty::{PtySession, ScreenFollower};
use crate::status::HookEvent;
use anyhow::{Context, Result};
use nebula_core::{AgentId, AgentStatus, SessionRef};
use std::sync::atomic::Ordering::Relaxed;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::broadcast;

pub(crate) const MENU_POLL: Duration = Duration::from_secs(1);
/// How long a menu stays, with no key from a client, before it counts: a CLI
/// may draw one and move on, and a user at the keyboard needs no alarm.
const MENU_HOLD: Duration = Duration::from_secs(5);
/// How long it is gone before the status recovers: a resize redraws it.
const MENU_GONE: Duration = Duration::from_secs(1);
/// How long after a CLI reports a permission request its menu may take to show.
const MENU_DRAWN: Duration = Duration::from_secs(1);

/// What a menu that opened over a typed line left in the input.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Left {
    Line,
    Nothing,
    /// A prompt went in and took the line with it.
    Submitted,
}

/// Follows one PTY's screen and tells when a menu settled on it or left.
pub(crate) struct MenuWatch {
    screen: ScreenFollower,
    drawn: bool,
    reported: bool,
    differs_since: Option<Instant>,
    client_inputs: u64,
}

impl MenuWatch {
    pub(crate) fn new(cols: u16, rows: u16) -> Self {
        Self {
            screen: ScreenFollower::new(cols, rows),
            drawn: false,
            reported: false,
            differs_since: None,
            client_inputs: 0,
        }
    }

    pub(crate) fn drawn_on(&mut self, pty: &PtySession) -> bool {
        if let Some(screen) = self.screen.changed(pty) {
            self.drawn = blocking_menu(screen).is_some();
        }
        self.drawn
    }

    /// The state to report, once the screen has differed from the reported
    /// one for its hold; offered again until [`Self::report`]ed.
    fn poll(&mut self, pty: &PtySession, now: Instant) -> Option<bool> {
        let drawn = self.drawn_on(pty);
        let client_inputs = pty.client_input_count.load(Relaxed);
        let typed = std::mem::replace(&mut self.client_inputs, client_inputs) != client_inputs;
        if drawn == self.reported {
            self.differs_since = None;
            return None;
        }
        if drawn && typed {
            self.differs_since = None;
        }
        let since = *self.differs_since.get_or_insert(now);
        let hold = if drawn { MENU_HOLD } else { MENU_GONE };
        (now.duration_since(since) >= hold).then_some(drawn)
    }

    fn report(&mut self, open: bool) {
        self.reported = open;
        self.differs_since = None;
    }
}

impl Daemon {
    pub(crate) fn poll_menus(self: &Arc<Self>, now: Instant) {
        let ptys: Vec<Arc<PtySession>> = self.sessions.lock().unwrap().values().cloned().collect();
        for pty in ptys {
            let SessionRef::Agent(id) = &pty.sref else {
                continue;
            };
            let turned = pty.menu_watch.lock().unwrap().poll(&pty, now);
            let Some(open) = turned else {
                continue;
            };
            if self.apply_agent_hook_if(id, HookEvent::Menu { open }, None, || {
                self.current_pty(&pty)
            }) {
                pty.menu_watch.lock().unwrap().report(open);
                tracing::info!(agent = %id, open, "menu on the session's screen");
            }
        }
    }

    /// The session reads `needs_feedback` for a menu, not for its hooks.
    pub(super) fn only_a_menu_holds(&self, id: &AgentId) -> bool {
        self.status_machines
            .lock()
            .unwrap()
            .get(id)
            .is_some_and(|m| m.only_a_menu_holds())
    }

    /// Whether a menu shows now or within moments: a CLI reports a
    /// permission request before it draws it.
    pub(super) async fn menu_opened(&self, pty: &PtySession) -> bool {
        let deadline = Instant::now() + MENU_DRAWN;
        while !pty.menu_on_screen() {
            if Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        true
    }

    /// Waits until the menu is answered and the input has proven, for
    /// `MENU_GONE` without a client key, to hold just `line` or nothing.
    /// Any other input, a user's draft or one that cannot be read, is waited
    /// out. Returns the client input count the proof holds for.
    pub(super) async fn left_by_menu(
        &self,
        id: &AgentId,
        pty: &Arc<PtySession>,
        line: &str,
        codex_until: tokio::time::Instant,
        prompts: &mut broadcast::Receiver<CollectEvent>,
    ) -> Result<(Left, u64)> {
        let mut screens = pty.screen_updates();
        let mut input = None;
        let mut gone = false;
        let mut prompted = false;
        let mut proof: Option<((Left, u64), Instant)> = None;
        loop {
            anyhow::ensure!(!self.shutdown.is_cancelled(), "daemon shutting down");
            anyhow::ensure!(self.current_pty(pty), "session PTY stopped");
            let count = pty.client_input_count.load(Relaxed);
            let interrupted = pty.feedback_interrupted.swap(false, Relaxed);
            let row = self.store.get_agent(id)?.context("missing session")?;
            anyhow::ensure!(!row.archived, "session archived");
            if let Some(screen) = screens.changed() {
                let draft = read_draft(screen, row.kind);
                gone = draft.is_some() && !input_contains(screen, line);
                input = draft.and_then(|draft| left_in_input(&draft, line));
            }
            while let Ok(event) = prompts.try_recv() {
                prompted |= matches!(event, CollectEvent::Prompt(agent) if &agent == id);
            }
            if prompted && gone {
                return Ok((Left::Submitted, count));
            }
            let busy = interrupted
                || row.status == AgentStatus::NeedsFeedback
                || mid_codex_turn(&row, codex_until)
                || pty.menu_on_screen()
                || pty.client_writes.load(Relaxed) > 0;
            proof = match input.filter(|_| !busy).map(|left| (left, count)) {
                Some(now) => match proof {
                    Some((read, since)) if read == now => {
                        if since.elapsed() >= MENU_GONE {
                            return Ok(now);
                        }
                        proof
                    }
                    _ => Some((now, Instant::now())),
                },
                None => None,
            };
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}
