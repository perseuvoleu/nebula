//! OSC 9;4 progress scanner — the busy/idle signal nebula reads straight
//! off the agent's output stream.
//!
//! Why this exists: Claude Code fires no hook when the user cancels a turn
//! (`Stop` is documented as "does not run if the stoppage occurred due to a
//! user interrupt"), and the `idle_prompt` notification that normally
//! un-sticks such a turn is gated on 60s of quiet AND on the user not having
//! touched the keyboard since the last message — pressing escape is touching
//! the keyboard, so after a cancel it never arrives at all. The status
//! machine had no way back out of `running`.
//!
//! It does, however, drive the terminal progress bar (`terminalProgressBarEnabled`,
//! on by default), and that IS emitted on cancel. Verified against Claude
//! Code 2.1.241 by capturing raw PTY bytes:
//!
//! | moment                       | sequence         |
//! |------------------------------|------------------|
//! | startup, parked at the input | `ESC ] 9;4;0; BEL` |
//! | prompt submitted             | `ESC ] 9;4;3; BEL` |
//! | permission prompt open       | *stays* `3`      |
//! | turn ends (Stop fires)       | `ESC ] 9;4;0; BEL` |
//! | turn cancelled with escape   | `ESC ] 9;4;0; BEL`, ~0.4s, no hook |
//!
//! The permission-prompt row is the important one: the window title flips to
//! the idle glyph while the prompt waits, but the progress state does not, so
//! this signal cannot green out an agent that genuinely needs feedback.
//!
//! States follow the ConEmu/Windows-Terminal convention: 0 removes the
//! progress bar, 1/2/3/4 are normal/error/indeterminate/paused. Anything
//! that isn't 0 counts as busy.

/// Busy state of an OSC 9 body (after `9;`): `4;<state>` or
/// `4;<state>;<percent>`. `None` for anything else.
pub fn parse_9_4(body: &[u8]) -> Option<bool> {
    let rest = body.strip_prefix(b"4;")?;
    // An empty state is a no-op rather than a guess.
    let state = rest.split(|&b| b == b';').next().unwrap_or(b"");
    if state.is_empty() || !state.iter().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(state.iter().any(|&b| b != b'0'))
}
