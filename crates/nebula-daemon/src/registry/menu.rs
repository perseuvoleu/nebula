//! Reports a menu that took over an agent CLI's screen (an update offer, a
//! sign-in, a folder trust), which fires no hook: the session reads
//! `needs_feedback` while it stays. Nothing here answers a menu.

use super::{send::blocking_menu, Daemon};
use crate::pty::{PtySession, ScreenFollower};
use crate::status::HookEvent;
use nebula_core::SessionRef;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub(crate) const MENU_POLL: Duration = Duration::from_secs(1);
/// How long a menu stays before it counts: a CLI may draw one and move on.
const MENU_HOLD: Duration = Duration::from_secs(5);
/// How long it is gone before the status recovers: a resize redraws it.
const MENU_GONE: Duration = Duration::from_secs(1);

/// Follows one PTY's screen and tells when a menu settled on it or left.
pub(crate) struct MenuWatch {
    screen: ScreenFollower,
    drawn: bool,
    reported: bool,
    differs_since: Option<Instant>,
}

impl MenuWatch {
    pub(crate) fn new(cols: u16, rows: u16) -> Self {
        Self {
            screen: ScreenFollower::new(cols, rows),
            drawn: false,
            reported: false,
            differs_since: None,
        }
    }

    fn poll(&mut self, pty: &PtySession, now: Instant) -> Option<bool> {
        if let Some(screen) = self.screen.changed(pty) {
            self.drawn = blocking_menu(screen).is_some();
        }
        self.settle(now)
    }

    /// The new state once `drawn` has differed from the reported one for its hold.
    fn settle(&mut self, now: Instant) -> Option<bool> {
        if self.drawn == self.reported {
            self.differs_since = None;
            return None;
        }
        let since = *self.differs_since.get_or_insert(now);
        let hold = if self.drawn { MENU_HOLD } else { MENU_GONE };
        if now.duration_since(since) < hold {
            return None;
        }
        self.reported = self.drawn;
        self.differs_since = None;
        Some(self.reported)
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
            if let Some(open) = turned {
                tracing::info!(agent = %id, open, "menu on the session's screen");
                self.apply_agent_hook_if(id, HookEvent::Menu { open }, None, || {
                    self.current_pty(&pty)
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn watch(drawn: bool, reported: bool) -> MenuWatch {
        MenuWatch {
            drawn,
            reported,
            ..MenuWatch::new(80, 24)
        }
    }

    #[test]
    fn a_menu_gone_within_moments_is_never_reported() {
        let t0 = Instant::now();
        let mut w = watch(true, false);
        assert_eq!(w.settle(t0), None);
        assert_eq!(w.settle(t0 + MENU_HOLD - Duration::from_millis(1)), None);
        w.drawn = false;
        assert_eq!(w.settle(t0 + MENU_HOLD), None);
        w.drawn = true;
        assert_eq!(w.settle(t0 + MENU_HOLD * 2), None, "the hold starts over");
        assert_eq!(w.settle(t0 + MENU_HOLD * 3), Some(true));
        assert_eq!(w.settle(t0 + MENU_HOLD * 4), None, "reported once");
    }

    #[test]
    fn a_reported_menu_that_is_redrawn_stays_reported() {
        let t0 = Instant::now();
        let mut w = watch(false, true);
        assert_eq!(w.settle(t0), None);
        w.drawn = true;
        assert_eq!(w.settle(t0 + MENU_GONE), None);
        w.drawn = false;
        assert_eq!(w.settle(t0 + MENU_GONE * 2), None);
        assert_eq!(w.settle(t0 + MENU_GONE * 3), Some(false));
    }
}
