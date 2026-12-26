//! Reports a menu that took over an agent CLI's screen (an update offer, a
//! sign-in, a folder trust), which fires no hook: the session reads
//! `needs_feedback` while it stays, and nothing the daemon types reaches it
//! from the moment it is drawn. Nothing here answers a menu.

use super::send::{blocking_menu, holds_only};
use super::{input_contains, Daemon, Undelivered};
use crate::pty::{PtySession, ScreenFollower};
use crate::status::HookEvent;
use anyhow::{Context, Result};
use nebula_core::{AgentId, AgentKind, SessionRef};
use std::sync::atomic::Ordering::Relaxed;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub(crate) const MENU_POLL: Duration = Duration::from_secs(1);
/// How long a menu stays, with no key from a client, before it counts: a CLI
/// may draw one and move on, and a user at the keyboard needs no alarm.
const MENU_HOLD: Duration = Duration::from_secs(5);
/// How long it is gone before the status recovers: a resize redraws it.
const MENU_GONE: Duration = Duration::from_secs(1);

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

    /// Waits until the menu has stayed off the screen and off the status,
    /// and returns the client input count from then.
    pub(super) async fn menu_gone(&self, id: &AgentId, pty: &Arc<PtySession>) -> Result<u64> {
        let mut gone_since = None;
        loop {
            anyhow::ensure!(!self.shutdown.is_cancelled(), "daemon shutting down");
            anyhow::ensure!(self.current_pty(pty), "session PTY stopped");
            let row = self.store.get_agent(id)?.context("missing session")?;
            anyhow::ensure!(!row.archived, "session archived");
            let input_count = pty.client_input_count.load(Relaxed);
            if pty.menu_on_screen() || self.only_a_menu_holds(id) {
                gone_since = None;
            } else if gone_since.get_or_insert_with(Instant::now).elapsed() >= MENU_GONE {
                return Ok(input_count);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// Whether a line typed before a menu opened is still the whole input.
    /// `false` when the input lost it; an error when other text joined it.
    pub(super) fn line_left_by_menu(
        &self,
        id: &AgentId,
        pty: &PtySession,
        line: &str,
    ) -> Result<bool, Undelivered> {
        let kind = self
            .store
            .get_agent(id)
            .map_err(Undelivered::Enter)?
            .map_or(AgentKind::Claude, |a| a.kind);
        let mut screens = pty.screen_updates();
        let Some(screen) = screens.changed() else {
            return Ok(false);
        };
        if holds_only(screen, kind, line) {
            return Ok(true);
        }
        match input_contains(screen, line) {
            true => Err(Undelivered::Enter(anyhow::anyhow!(
                "client input interrupted the submission"
            ))),
            false => Ok(false),
        }
    }
}
