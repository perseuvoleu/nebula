pub mod kitty;
pub mod progress;
pub mod protocols;
pub mod redact;
pub mod render;
pub mod ring;

use anyhow::{Context, Result};
use nebula_core::SessionRef;
use portable_pty::{native_pty_system, ChildKiller, CommandBuilder, MasterPty, PtySize};
use ring::ScrollbackRing;
use std::io::{Read, Write};
use std::sync::{Arc, Mutex};
use tokio::sync::{broadcast, mpsc};

const RING_CAPACITY: usize = 1024 * 1024;
/// Flush coalesced output at this size…
const COALESCE_BYTES: usize = 8 * 1024;
/// …or this long after the first pending byte, whichever comes first. A hard
/// deadline (not a quiet-gap timer): a child streaming continuously in small
/// chunks must still flush on time, or output arrives in laggy 8KB lumps.
const COALESCE_HOLD: std::time::Duration = std::time::Duration::from_millis(5);
/// Reader thread → pump channel bound; blocking_send gives natural
/// backpressure against a fire-hosing child.
const READER_CHANNEL_BOUND: usize = 64;
/// After the polite SIGHUP, how long the child gets to exit before its whole
/// process group is SIGKILLed.
const KILL_GRACE: std::time::Duration = std::time::Duration::from_secs(3);
const SIGKILL_SETTLE: std::time::Duration = std::time::Duration::from_secs(2);
/// How long a primary switch waits for the PTY children it stopped to exit:
/// [`KILL_GRACE`] for the hangup, then time for the SIGKILL to land. A child
/// still present then makes the switch refuse.
pub const STOP_DEADLINE: std::time::Duration = KILL_GRACE.saturating_add(SIGKILL_SETTLE);
/// What a tty in line mode queues before it drops input: MAX_CANON on macOS,
/// the smallest such limit among the supported platforms.
const LINE_MODE_INPUT_MAX: usize = 1024;

/// Broadcast to attached clients (and, later, the status machine).
#[derive(Clone, Debug)]
pub enum PtyEvent {
    Output {
        seq: u64,
        data: Vec<u8>,
    },
    Exited {
        exit_code: Option<i32>,
    },
    /// The child pushed/popped kitty keyboard flags; clients re-encode keys.
    KittyFlags {
        flags: u8,
    },
    /// The child's OSC 9;4 progress state flipped. For agent CLIs this is a
    /// busy/idle edge the status machine trusts — notably it is the *only*
    /// end-of-turn signal after the user cancels, which fires no hook.
    Progress {
        busy: bool,
    },
    /// The child's protocol state (OSC 7501, OSC 7577) changed; read it off the session.
    Protocol(protocols::ProtocolChange),
}

enum ReaderMsg {
    Data(Vec<u8>),
    Eof { exit_code: Option<i32> },
}

pub struct PtySession {
    pub sref: SessionRef,
    pub(crate) submission: tokio::sync::Mutex<()>,
    pub(crate) feedback_interrupted: std::sync::atomic::AtomicBool,
    pub(crate) last_client_input_at: std::sync::atomic::AtomicI64,
    /// Number of client Input frames received over this PTY's lifetime.
    pub(crate) client_input_count: std::sync::atomic::AtomicU64,
    writer: Mutex<Box<dyn Write + Send>>,
    master: Mutex<Box<dyn MasterPty + Send>>,
    killer: Mutex<Box<dyn ChildKiller + Send + Sync>>,
    /// Child pid: drives the SIGHUP → SIGKILL escalation (the child is its
    /// PTY session's leader — portable-pty does setsid — so pgid == pid)
    /// and the metrics modal's process-tree sums.
    pub child_pid: Option<u32>,
    pub ring: Mutex<ScrollbackRing>,
    pub events: broadcast::Sender<PtyEvent>,
    /// Last applied size, for the attach-time SIGWINCH jiggle.
    last_size: Mutex<(u16, u16)>,
    /// Kitty keyboard negotiation state, fed by the pump from live output.
    kitty: Mutex<kitty::KittyScanner>,
    /// OSC protocol state (9;4 busy/idle, 7501 status), likewise fed from live output.
    protocols: Mutex<protocols::Protocols>,
    killed: std::sync::atomic::AtomicBool,
}

pub(crate) struct ScreenUpdates<'a> {
    pty: &'a PtySession,
    seq: u64,
    parser: vt100::Parser,
}

impl ScreenUpdates<'_> {
    /// Apply new output to the visible screen and return it only when changed.
    pub(crate) fn changed(&mut self) -> Option<&vt100::Screen> {
        let (cols, rows) = self.pty.size();
        let size_changed = self.parser.screen().size() != (rows, cols);
        let ring = self.pty.ring.lock().unwrap();
        if self.seq == ring.end_seq() && !size_changed {
            return None;
        }
        let (base, bytes) = ring.snapshot_from(Some(self.seq));
        let missed_output = base != self.seq;
        self.seq = ring.end_seq();
        drop(ring);
        if missed_output {
            self.parser = vt100::Parser::new(rows, cols, 0);
        } else if size_changed {
            self.parser.screen_mut().set_size(rows, cols);
        }
        self.parser.process(&bytes);
        Some(self.parser.screen())
    }
}

pub struct SpawnSpec {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: std::path::PathBuf,
    /// Extra env vars (NEBULA_* for agents). Plain terminals get none.
    pub env: Vec<(String, String)>,
    /// Env var names to scrub from the inherited environment.
    pub scrub_env: Vec<String>,
    /// Masks injected secret values in the output before the ring sees it.
    pub redactor: Option<redact::Redactor>,
    pub cols: u16,
    pub rows: u16,
}

impl PtySession {
    /// Spawn the child in a fresh PTY and start its reader thread + pump task.
    pub fn spawn(sref: SessionRef, spec: SpawnSpec) -> Result<Arc<Self>> {
        Self::spawn_watched(sref, spec).map(|(session, _)| session)
    }

    /// Returns a receiver subscribed before the pump publishes its first event.
    pub(crate) fn spawn_watched(
        sref: SessionRef,
        spec: SpawnSpec,
    ) -> Result<(Arc<Self>, broadcast::Receiver<PtyEvent>)> {
        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows: spec.rows,
                cols: spec.cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .context("openpty")?;

        let mut cmd = CommandBuilder::new(&spec.program);
        cmd.args(&spec.args);
        cmd.cwd(&spec.cwd);
        cmd.env("TERM", "xterm-256color");
        for name in &spec.scrub_env {
            cmd.env_remove(name);
        }
        for (k, v) in &spec.env {
            cmd.env(k, v);
        }
        cmd.env_remove("OSC7577_TOKEN");
        let resume_token = gets_resume_token(&sref, unsafe { nix::libc::geteuid() })
            .then(protocols::resume::ResumeToken::generate);
        let mut redactor = spec.redactor;
        if let Some(token) = &resume_token {
            cmd.env("OSC7577_TOKEN", token.env_value());
            let pair = [("OSC7577_TOKEN".to_string(), token.env_value().to_string())];
            match redactor.as_mut() {
                Some(r) => r.extend(&pair),
                None => redactor = redact::Redactor::new(&pair),
            }
        }

        let child = pair
            .slave
            .spawn_command(cmd)
            .context("spawn child in pty")?;
        drop(pair.slave);

        let killer = child.clone_killer();
        let child_pid = child.process_id();
        let reader = pair.master.try_clone_reader().context("clone pty reader")?;
        let writer = pair.master.take_writer().context("take pty writer")?;

        let (events, receiver) = broadcast::channel(256);
        let session = Arc::new(Self {
            sref,
            submission: tokio::sync::Mutex::new(()),
            writer: Mutex::new(writer),
            master: Mutex::new(pair.master),
            killer: Mutex::new(killer),
            child_pid,
            ring: Mutex::new(ScrollbackRing::new(RING_CAPACITY)),
            events,
            last_size: Mutex::new((spec.cols, spec.rows)),
            kitty: Mutex::new(kitty::KittyScanner::new()),
            protocols: Mutex::new(protocols::Protocols::new(resume_token)),
            feedback_interrupted: false.into(),
            last_client_input_at: i64::MIN.into(),
            client_input_count: 0.into(),
            killed: std::sync::atomic::AtomicBool::new(false),
        });

        let (tx, rx) = mpsc::channel::<ReaderMsg>(READER_CHANNEL_BOUND);
        spawn_reader_thread(reader, child, tx);
        tokio::spawn(pump(session.clone(), redactor, rx));
        Ok((session, receiver))
    }

    pub fn write_input(&self, data: &[u8]) -> Result<()> {
        let mut w = self.writer.lock().unwrap();
        w.write_all(data)?;
        w.flush()?;
        Ok(())
    }

    /// [`Self::write_input`] for a caller that reports delivery. A tty in
    /// line mode takes the write and silently drops what overflows its input
    /// queue, so input that long is refused instead.
    pub fn write_input_whole(&self, data: &[u8]) -> Result<()> {
        use nix::sys::termios::LocalFlags;
        let line_mode = self
            .master
            .lock()
            .unwrap()
            .get_termios()
            .is_some_and(|t| t.local_flags.bits() & LocalFlags::ICANON.bits() != 0);
        if line_mode && data.len() >= LINE_MODE_INPUT_MAX {
            anyhow::bail!(
                "the session's terminal is in line mode (its CLI is not reading keys yet) and would drop input past {LINE_MODE_INPUT_MAX} bytes; nothing was sent"
            );
        }
        self.write_input(data)
    }

    pub fn resize(&self, cols: u16, rows: u16) -> Result<()> {
        let master = self.master.lock().unwrap();
        master.resize(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        })?;
        *self.last_size.lock().unwrap() = (cols, rows);
        Ok(())
    }

    /// Resize on attach. The kernel only delivers SIGWINCH on a *change*, so
    /// when the requested size equals the current one, jiggle (rows-1 then
    /// back) to force a full-screen repaint — the dtach trick.
    pub fn resize_with_jiggle(&self, cols: u16, rows: u16) -> Result<()> {
        let same = { *self.last_size.lock().unwrap() == (cols, rows) };
        if same && rows > 1 {
            let master = self.master.lock().unwrap();
            master.resize(PtySize {
                rows: rows - 1,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })?;
            master.resize(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })?;
            Ok(())
        } else {
            self.resize(cols, rows)
        }
    }

    /// SIGHUP the child, then SIGKILL its whole process group if it hasn't
    /// exited within [`KILL_GRACE`]. The group kill also reaps grandchildren
    /// that would otherwise hold the slave fd open (no EOF → reader thread,
    /// pump task, and the 1MB ring all pinned forever).
    /// The caller can join the watchdog to wait for exit or escalation.
    pub fn kill(&self) -> Option<std::thread::JoinHandle<()>> {
        if self.killed.swap(true, std::sync::atomic::Ordering::SeqCst) {
            return None;
        }
        // Subscribe before signalling so an immediate exit can't be missed.
        let mut rx = self.events.subscribe();
        let _ = self.killer.lock().unwrap().kill();
        let pid = self.child_pid?;
        let sref = self.sref.clone();
        // Watchdog on a plain thread: it must not hold the session Arc (that
        // would pin the ring), and it outlives any tokio context `kill` was
        // called from.
        let watchdog = std::thread::Builder::new()
            .name("pty-kill-watchdog".into())
            .stack_size(64 * 1024)
            .spawn(move || {
                let deadline = std::time::Instant::now() + KILL_GRACE;
                let nix_pid = nix::unistd::Pid::from_raw(pid as i32);
                while std::time::Instant::now() < deadline {
                    use tokio::sync::broadcast::error::TryRecvError;
                    match rx.try_recv() {
                        Ok(PtyEvent::Exited { .. }) | Err(TryRecvError::Closed) => return,
                        Ok(_) | Err(TryRecvError::Lagged(_)) => continue,
                        Err(TryRecvError::Empty) => {}
                    }
                    // Reaped (ESRCH) strictly precedes the Exited broadcast,
                    // so this also covers an Exited lost to channel lag.
                    if nix::sys::signal::kill(nix_pid, None).is_err() {
                        return;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
                tracing::warn!(session = ?sref, pid, "child ignored SIGHUP — SIGKILLing its process group");
                let _ = nix::sys::signal::killpg(nix_pid, nix::sys::signal::Signal::SIGKILL);
            })
            .expect("spawn pty kill watchdog");
        Some(watchdog)
    }

    /// A kill was requested. The process may still be running.
    pub fn was_killed(&self) -> bool {
        self.killed.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Ring snapshot for attach replay: (base_seq, bytes).
    pub fn snapshot(&self, from_seq: Option<u64>) -> (u64, Vec<u8>) {
        self.ring.lock().unwrap().snapshot_from(from_seq)
    }

    pub(crate) fn end_seq(&self) -> u64 {
        self.ring.lock().unwrap().end_seq()
    }

    /// Follow the visible screen from the retained PTY output.
    pub(crate) fn screen_updates(&self) -> ScreenUpdates<'_> {
        let (cols, rows) = self.size();
        ScreenUpdates {
            pty: self,
            seq: 0,
            parser: vt100::Parser::new(rows, cols, 0),
        }
    }

    /// Last applied PTY size (cols, rows) — the grid ReadSession renders at.
    pub fn size(&self) -> (u16, u16) {
        *self.last_size.lock().unwrap()
    }

    /// The child's current kitty keyboard flags (0 = legacy).
    pub fn kitty_flags(&self) -> u8 {
        self.kitty.lock().unwrap().flags()
    }

    /// The child's advertised OSC 9;4 busy state, or `None` if it never
    /// advertised one (a CLI without a progress bar, or one not started yet).
    pub fn progress_busy(&self) -> Option<bool> {
        self.protocols.lock().unwrap().busy()
    }

    /// The child's OSC 7501 status, or `None` while it holds no record.
    pub fn program_status(&self) -> Option<protocols::status::StatusView> {
        self.protocols.lock().unwrap().status_view()
    }

    /// Drains and returns queued OSC 7577 reports verified against this PTY's
    /// token. A returned `VerifiedReport` may carry a rejected `body` and has
    /// not yet been process-tree or trust-table checked.
    pub fn take_resume_reports(&self) -> Vec<protocols::resume::VerifiedReport> {
        self.protocols.lock().unwrap().take_resume_reports()
    }
}

/// PTY reads are blocking → dedicated thread per session. After EOF it reaps
/// the child to get the exit code.
fn spawn_reader_thread(
    mut reader: Box<dyn Read + Send>,
    mut child: Box<dyn portable_pty::Child + Send + Sync>,
    tx: mpsc::Sender<ReaderMsg>,
) {
    std::thread::Builder::new()
        .name("pty-reader".into())
        .stack_size(256 * 1024)
        .spawn(move || {
            let mut buf = [0u8; 16 * 1024];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if tx
                            .blocking_send(ReaderMsg::Data(buf[..n].to_vec()))
                            .is_err()
                        {
                            break;
                        }
                    }
                }
            }
            let exit_code = child.wait().ok().map(|st| st.exit_code() as i32);
            let _ = tx.blocking_send(ReaderMsg::Eof { exit_code });
        })
        .expect("spawn pty reader thread");
}

/// Drains the reader channel: append to the ring (always — detach is free),
/// coalesce bursts, broadcast to whoever is attached.
async fn pump(
    session: Arc<PtySession>,
    mut redactor: Option<redact::Redactor>,
    mut rx: mpsc::Receiver<ReaderMsg>,
) {
    let mut pending: Vec<u8> = Vec::new();

    let emit_output = |session: &PtySession, output: Vec<u8>| {
        if output.is_empty() {
            return;
        }
        let seq = session.ring.lock().unwrap().append(&output);
        let _ = session.events.send(PtyEvent::Output { seq, data: output });
    };

    let finish_redactor = |session: &PtySession, redactor: &mut Option<redact::Redactor>| {
        if let Some(held) = redactor.as_mut().map(redact::Redactor::finish) {
            emit_output(session, held);
        }
    };

    let flush = |session: &PtySession,
                 pending: &mut Vec<u8>,
                 redactor: &mut Option<redact::Redactor>,
                 release_short_held: bool| {
        if pending.is_empty() {
            return;
        }
        let effects = session
            .protocols
            .lock()
            .unwrap()
            .feed(pending, crate::board::now_ms());
        if !effects.reply.is_empty() {
            if let Err(e) = session.write_input(&effects.reply) {
                tracing::warn!(error = %e, "OSC 7501 reply write failed");
            }
        }
        // Kitty keyboard negotiation rides in the output stream; nothing else
        // would ever answer the child's queries (tmux does the same).
        let actions = session.kitty.lock().unwrap().feed(pending);
        if !actions.reply.is_empty() {
            if let Err(e) = session.write_input(&actions.reply) {
                tracing::warn!(error = %e, "kitty/DA reply write failed");
            }
        }
        let raw = std::mem::take(pending);
        let mut output = match redactor.as_mut() {
            Some(r) => r.feed(&raw),
            None => raw,
        };
        if release_short_held {
            if let Some(r) = redactor.as_mut() {
                output.extend(r.flush_short_held());
            }
        }
        emit_output(session, output);
        if let Some(flags) = actions.flags_changed {
            tracing::debug!(session = ?session.sref, flags, "child kitty flags changed");
            let _ = session.events.send(PtyEvent::KittyFlags { flags });
        }
        if let Some(busy) = effects.busy_edge {
            tracing::debug!(session = ?session.sref, busy, "child progress state changed");
            let _ = session.events.send(PtyEvent::Progress { busy });
        }
        if effects.change.any() {
            let _ = session.events.send(PtyEvent::Protocol(effects.change));
        }
    };

    'outer: loop {
        if pending.is_empty() {
            let msg = if redactor
                .as_ref()
                .is_some_and(redact::Redactor::has_short_held)
            {
                match tokio::time::timeout(COALESCE_HOLD, rx.recv()).await {
                    Ok(msg) => msg,
                    Err(_) => {
                        if let Some(r) = redactor.as_mut() {
                            emit_output(&session, r.flush_short_held());
                        }
                        continue;
                    }
                }
            } else {
                rx.recv().await
            };
            match msg {
                Some(ReaderMsg::Data(d)) => pending.extend_from_slice(&d),
                Some(ReaderMsg::Eof { exit_code }) => {
                    finish_redactor(&session, &mut redactor);
                    let _ = session.events.send(PtyEvent::Exited { exit_code });
                    break;
                }
                None => {
                    finish_redactor(&session, &mut redactor);
                    break;
                }
            }
        }
        // Coalesce until the deadline or the size cap; the deadline is fixed
        // at the first pending byte so continuous streams still flush on time.
        let deadline = tokio::time::Instant::now() + COALESCE_HOLD;
        let mut timed_out = false;
        while pending.len() < COALESCE_BYTES {
            tokio::select! {
                msg = rx.recv() => match msg {
                    Some(ReaderMsg::Data(d)) => pending.extend_from_slice(&d),
                    Some(ReaderMsg::Eof { exit_code }) => {
                        flush(&session, &mut pending, &mut redactor, false);
                        finish_redactor(&session, &mut redactor);
                        let _ = session.events.send(PtyEvent::Exited { exit_code });
                        break 'outer;
                    }
                    None => {
                        flush(&session, &mut pending, &mut redactor, false);
                        finish_redactor(&session, &mut redactor);
                        break 'outer;
                    }
                },
                _ = tokio::time::sleep_until(deadline) => {
                    timed_out = true;
                    break;
                }
            }
        }
        flush(&session, &mut pending, &mut redactor, timed_out);
    }
    tracing::info!(session = ?session.sref, "pty pump ended");
}

fn gets_resume_token(sref: &SessionRef, euid: nix::libc::uid_t) -> bool {
    matches!(sref, SessionRef::Terminal(_)) && euid != 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn skip_if_root(test_name: &str) -> bool {
        if unsafe { nix::libc::geteuid() } == 0 {
            eprintln!("skipping {test_name}: running as root (euid 0 disables OSC7577_TOKEN)");
            return true;
        }
        false
    }

    async fn read_env_in_pty(
        sref: SessionRef,
        var: &'static str,
        daemon_val: Option<&str>,
    ) -> String {
        let dir = tempfile::tempdir().unwrap();
        let out_file = dir.path().join("val");
        let script = format!("printf '%s' \"${{{var}:-}}\" > {}", out_file.display());
        let (_session, mut events) = {
            let _guard = daemon_val.map(|val| crate::test_env::EnvGuard::set(var, val));
            let _lock = daemon_val.is_none().then(crate::test_env::lock);
            PtySession::spawn_watched(
                sref,
                SpawnSpec {
                    program: "/bin/sh".into(),
                    args: vec!["-c".into(), script],
                    cwd: std::env::temp_dir(),
                    env: Vec::new(),
                    scrub_env: Vec::new(),
                    redactor: None,
                    cols: 80,
                    rows: 24,
                },
            )
            .unwrap()
        };
        while !matches!(events.recv().await, Ok(PtyEvent::Exited { .. })) {}
        std::fs::read_to_string(&out_file).unwrap()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_ring_holds_the_key_where_the_child_printed_an_injected_value() {
        let value = "injected-value-0123456789";
        let script =
            "printf 'v=injected-val'; sleep 0.2; printf 'ue-0123456789 end\\n'".to_string();
        let (session, mut events) = PtySession::spawn_watched(
            SessionRef::Terminal(nebula_core::TerminalId("redact".into())),
            SpawnSpec {
                program: "/bin/sh".into(),
                args: vec!["-c".into(), script],
                cwd: std::env::temp_dir(),
                env: Vec::new(),
                scrub_env: Vec::new(),
                redactor: redact::Redactor::new(&[("API_KEY".into(), value.into())]),
                cols: 80,
                rows: 24,
            },
        )
        .unwrap();
        while !matches!(events.recv().await, Ok(PtyEvent::Exited { .. })) {}
        let (_, bytes) = session.snapshot(None);
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("v=[REDACTED:API_KEY] end"), "{text:?}");
        assert!(!text.contains("0123456789"), "{text:?}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn terminal_ptys_get_unique_32_char_tokens_and_agent_ptys_get_none() {
        if skip_if_root("terminal_ptys_get_unique_32_char_tokens_and_agent_ptys_get_none") {
            return;
        }
        let t1 = read_env_in_pty(
            SessionRef::Terminal(nebula_core::TerminalId("t1".into())),
            "OSC7577_TOKEN",
            None,
        )
        .await;
        let t2 = read_env_in_pty(
            SessionRef::Terminal(nebula_core::TerminalId("t2".into())),
            "OSC7577_TOKEN",
            None,
        )
        .await;
        let agent = read_env_in_pty(
            SessionRef::Agent(nebula_core::AgentId("a1".into())),
            "OSC7577_TOKEN",
            None,
        )
        .await;

        assert_eq!(t1.len(), 32, "terminal 1 token: {t1:?}");
        assert_eq!(t2.len(), 32, "terminal 2 token: {t2:?}");
        assert_ne!(t1, t2, "two terminals must not share a token");
        assert!(
            agent.is_empty(),
            "agent PTY must not receive a token: {agent:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn daemon_side_osc7577_token_does_not_leak_into_terminal_or_agent_pty() {
        if skip_if_root("daemon_side_osc7577_token_does_not_leak_into_terminal_or_agent_pty") {
            return;
        }
        let term_val = read_env_in_pty(
            SessionRef::Terminal(nebula_core::TerminalId("leak-t".into())),
            "OSC7577_TOKEN",
            Some("leak"),
        )
        .await;
        let agent_val = read_env_in_pty(
            SessionRef::Agent(nebula_core::AgentId("leak-a".into())),
            "OSC7577_TOKEN",
            Some("leak"),
        )
        .await;

        assert_ne!(term_val, "leak", "terminal leaked daemon token");
        assert_ne!(agent_val, "leak", "agent leaked daemon token");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn terminal_pty_queues_valid_7577_report_and_ignores_stale_report() {
        if skip_if_root("terminal_pty_queues_valid_7577_report_and_ignores_stale_report") {
            return;
        }

        let script = "stty -echo; \
                      sha256_hex() { if command -v shasum >/dev/null 2>&1; then shasum -a 256 | awk '{print $1}'; else sha256sum | awk '{print $1}'; fi; }; \
                      printf 'READY\\n'; \
                      while IFS= read -r prefix; do \
                          [ \"$prefix\" = QUIT ] && break; \
                          mac=$(printf '%s:%s' \"$prefix\" \"$OSC7577_TOKEN\" | sha256_hex); \
                          printf '\\033]7577;%s:mac=%s\\033\\\\' \"$prefix\" \"$mac\"; \
                      done";
        let (session, mut events) = {
            let _lock = crate::test_env::lock();
            PtySession::spawn_watched(
                SessionRef::Terminal(nebula_core::TerminalId("gate".into())),
                SpawnSpec {
                    program: "/bin/sh".into(),
                    args: vec!["-c".into(), script.into()],
                    cwd: std::env::temp_dir(),
                    env: Vec::new(),
                    scrub_env: Vec::new(),
                    redactor: None,
                    cols: 80,
                    rows: 24,
                },
            )
            .unwrap()
        };

        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let (_, bytes) = session.snapshot(None);
                if String::from_utf8_lossy(&bytes).contains("READY") {
                    return;
                }
                let _ = events.recv().await;
            }
        })
        .await
        .expect("timed out waiting for shell ready");

        let now_secs = (crate::board::now_ms() / 1000) as u64;
        session
            .write_input(format!("pid=42:time={now_secs}:argv=cGk=\n").as_bytes())
            .unwrap();

        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(PtyEvent::Protocol(change)) = events.recv().await {
                    if change.resume {
                        return;
                    }
                }
            }
        })
        .await
        .expect("timed out waiting for PtyEvent::Protocol");

        let reports = session.take_resume_reports();
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].pid, Some(42));
        assert_eq!(
            reports[0].body,
            Ok(protocols::resume::ReportBody::Argv {
                argv: vec!["pi".into()],
                cwd: None,
            })
        );

        let stale_secs = now_secs - 61;
        session
            .write_input(format!("pid=42:time={stale_secs}:argv=cGk=\nQUIT\n").as_bytes())
            .unwrap();
        while !matches!(events.recv().await, Ok(PtyEvent::Exited { .. })) {}
        assert!(session.take_resume_reports().is_empty());
    }

    #[test]
    fn gets_resume_token_only_for_non_root_terminals() {
        let term = SessionRef::Terminal(nebula_core::TerminalId("t1".into()));
        let agent = SessionRef::Agent(nebula_core::AgentId("a1".into()));
        assert!(gets_resume_token(&term, 1000));
        assert!(!gets_resume_token(&term, 0));
        assert!(!gets_resume_token(&agent, 1000));
        assert!(!gets_resume_token(&agent, 0));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn terminal_pty_redacts_its_own_token_even_without_vault_redactor() {
        if skip_if_root("terminal_pty_redacts_its_own_token_even_without_vault_redactor") {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let token_file = dir.path().join("tok");
        let vault_secret = "vault-secret-0123456789";

        for (id, redactor) in [
            ("redact-tok-novault", None),
            (
                "redact-tok-vault",
                redact::Redactor::new(&[("API_KEY".into(), vault_secret.into())]),
            ),
        ] {
            let script = format!(
                "printf '%s' \"$OSC7577_TOKEN\" > {}; printf 'tok=%s vault=%s\\n' \"$OSC7577_TOKEN\" '{vault_secret}'",
                token_file.display()
            );
            let has_vault = redactor.is_some();
            let (session, mut events) = PtySession::spawn_watched(
                SessionRef::Terminal(nebula_core::TerminalId(id.into())),
                SpawnSpec {
                    program: "/bin/sh".into(),
                    args: vec!["-c".into(), script],
                    cwd: std::env::temp_dir(),
                    env: Vec::new(),
                    scrub_env: Vec::new(),
                    redactor,
                    cols: 80,
                    rows: 24,
                },
            )
            .unwrap();

            let mut streamed = Vec::new();
            loop {
                match events.recv().await {
                    Ok(PtyEvent::Output { data, .. }) => streamed.extend_from_slice(&data),
                    Ok(PtyEvent::Exited { .. }) | Err(_) => break,
                    Ok(_) => {}
                }
            }

            let token = std::fs::read_to_string(&token_file).unwrap();
            assert_eq!(token.len(), 32, "{id}: expected 32-char token");

            let (_, snapshot) = session.snapshot(None);
            for (label, bytes) in [("stream", &streamed), ("snapshot", &snapshot)] {
                let text = String::from_utf8_lossy(bytes);
                assert!(
                    !text.contains(&token),
                    "{id} ({label}): token leaked into PTY output: {text:?}"
                );
                assert!(
                    text.contains("tok=[REDACTED:OSC7577_TOKEN]"),
                    "{id} ({label}): missing redaction marker in {text:?}"
                );
                if has_vault {
                    assert!(
                        !text.contains(vault_secret),
                        "{id} ({label}): vault secret leaked: {text:?}"
                    );
                    assert!(
                        text.contains("vault=[REDACTED:API_KEY]"),
                        "{id} ({label}): missing vault redaction marker in {text:?}"
                    );
                }
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn terminal_pty_flushes_held_token_prefix_byte_within_coalesce_deadline() {
        if skip_if_root("terminal_pty_flushes_held_token_prefix_byte_within_coalesce_deadline") {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let token_file = dir.path().join("tok");
        let script = format!(
            "printf '%s' \"$OSC7577_TOKEN\" > {}; printf 'X%.1s' \"$OSC7577_TOKEN\"; sleep 3",
            token_file.display()
        );
        let (session, mut events) = PtySession::spawn_watched(
            SessionRef::Terminal(nebula_core::TerminalId("flush-prefix".into())),
            SpawnSpec {
                program: "/bin/sh".into(),
                args: vec!["-c".into(), script],
                cwd: std::env::temp_dir(),
                env: Vec::new(),
                scrub_env: Vec::new(),
                redactor: None,
                cols: 80,
                rows: 24,
            },
        )
        .unwrap();

        let arrived = tokio::time::timeout(Duration::from_millis(500), async {
            loop {
                if let Ok(token) = std::fs::read_to_string(&token_file) {
                    if token.len() == 32 {
                        let expected = format!("X{}", &token[..1]);
                        let (_, bytes) = session.snapshot(None);
                        if String::from_utf8_lossy(&bytes).contains(&expected) {
                            return;
                        }
                    }
                }
                let _ = tokio::time::timeout(Duration::from_millis(20), events.recv()).await;
            }
        })
        .await;

        let (_, snapshot) = session.snapshot(None);
        if let Some(watchdog) = session.kill() {
            let _ = tokio::task::spawn_blocking(move || watchdog.join()).await;
        }
        arrived.unwrap_or_else(|_| {
            panic!(
                "held token-prefix byte did not reach ring within deadline; ring={:?}",
                String::from_utf8_lossy(&snapshot)
            )
        });
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn da1_query_ending_in_held_redactor_byte_is_answered_without_more_output() {
        let dir = tempfile::tempdir().unwrap();
        let reply_file = dir.path().join("da1");
        let script = format!(
            "stty -echo -icanon min 1 time 0; printf '\\033[c'; dd bs=5 count=1 2>/dev/null > {}",
            reply_file.display()
        );
        let (session, mut events) = PtySession::spawn_watched(
            SessionRef::Terminal(nebula_core::TerminalId("da1-held".into())),
            SpawnSpec {
                program: "/bin/sh".into(),
                args: vec!["-c".into(), script],
                cwd: std::env::temp_dir(),
                env: Vec::new(),
                scrub_env: Vec::new(),
                redactor: redact::Redactor::new(&[("SECRET".into(), "c-secret-0123456789".into())]),
                cols: 80,
                rows: 24,
            },
        )
        .unwrap();

        let exited = tokio::time::timeout(Duration::from_secs(2), async {
            while !matches!(events.recv().await, Ok(PtyEvent::Exited { .. })) {}
        })
        .await;

        if exited.is_err() {
            if let Some(watchdog) = session.kill() {
                let _ = tokio::task::spawn_blocking(move || watchdog.join()).await;
            }
            panic!("DA1 query ending in held byte was not answered without more output");
        }
        assert_eq!(std::fs::read(&reply_file).unwrap(), b"\x1b[?6c");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn terminal_pty_queues_signed_7577_report_with_base64_token_argv() {
        if skip_if_root("terminal_pty_queues_signed_7577_report_with_base64_token_argv") {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let token_file = dir.path().join("tok");
        let now_secs = (crate::board::now_ms() / 1000) as u64;
        let script = format!(
            "printf '%s' \"$OSC7577_TOKEN\" > {}; \
             sha256_hex() {{ if command -v shasum >/dev/null 2>&1; then shasum -a 256 | awk '{{print $1}}'; else sha256sum | awk '{{print $1}}'; fi; }}; \
             b64_tok=$(printf '%s' \"$OSC7577_TOKEN\" | base64 | tr -d '\\r\\n'); \
             prefix=\"pid=42:time={now_secs}:argv=cGk=,$b64_tok\"; \
             mac=$(printf '%s:%s' \"$prefix\" \"$OSC7577_TOKEN\" | sha256_hex); \
             printf '\\033]7577;%s:mac=%s\\033\\\\' \"$prefix\" \"$mac\"",
            token_file.display()
        );
        let (session, mut events) = {
            let _lock = crate::test_env::lock();
            PtySession::spawn_watched(
                SessionRef::Terminal(nebula_core::TerminalId("b64-7577".into())),
                SpawnSpec {
                    program: "/bin/sh".into(),
                    args: vec!["-c".into(), script],
                    cwd: std::env::temp_dir(),
                    env: Vec::new(),
                    scrub_env: Vec::new(),
                    redactor: None,
                    cols: 80,
                    rows: 24,
                },
            )
            .unwrap()
        };

        while !matches!(events.recv().await, Ok(PtyEvent::Exited { .. })) {}

        let token = std::fs::read_to_string(&token_file).unwrap();
        let reports = session.take_resume_reports();
        assert_eq!(
            reports.len(),
            1,
            "signed 7577 report with base64(token) in argv was dropped"
        );
        assert_eq!(reports[0].pid, Some(42));
        assert_eq!(
            reports[0].body,
            Ok(protocols::resume::ReportBody::Argv {
                argv: vec!["pi".into(), token.clone()],
                cwd: None,
            })
        );

        let (_, snapshot) = session.snapshot(None);
        let text = String::from_utf8_lossy(&snapshot);
        assert!(!text.contains(&token), "token leaked into ring: {text:?}");
        assert!(
            text.contains("[REDACTED:OSC7577_TOKEN]"),
            "base64(token) in output was not redacted: {text:?}"
        );
    }
}
