pub mod kitty;
pub mod progress;
pub mod protocols;
pub mod redact;
pub mod render;
pub mod ring;

use anyhow::{Context, Result};
use nebula_core::SessionRef;
use nix::errno::Errno;
use nix::fcntl::{fcntl, FcntlArg, OFlag};
use nix::poll::{poll, PollFd, PollFlags, PollTimeout};
use portable_pty::{native_pty_system, ChildKiller, CommandBuilder, MasterPty, PtySize};
use ring::ScrollbackRing;
use std::fs::File;
use std::io::{ErrorKind, Read, Write};
use std::os::fd::{AsFd, BorrowedFd};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::broadcast;

const INPUT_DEADLINE: std::time::Duration = std::time::Duration::from_millis(100);
const RING_CAPACITY: usize = 1024 * 1024;
/// Flush coalesced output at this size…
const COALESCE_BYTES: usize = 8 * 1024;
/// …or this long after the first pending byte, whichever comes first. A hard
/// deadline (not a quiet-gap timer): a child streaming continuously in small
/// chunks must still flush on time, or output arrives in laggy 8KB lumps.
const COALESCE_HOLD: std::time::Duration = std::time::Duration::from_millis(5);
/// Output smaller than this that follows a client's key is taken for its echo
/// and skips the hold. An agent's redraw is larger and stays in one piece.
const ECHO_BYTES: usize = 1024;
/// How soon to retry a reply while a client's frame holds the PTY writer.
const REPLY_RETRY: Duration = Duration::from_millis(5);
/// How many bytes of replies wait for a child that does not read them.
const REPLY_BACKLOG: usize = 64 * 1024;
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

/// Broadcast to attached clients.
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
}

/// What the daemon itself follows. Its own channel, so output wakes only the
/// clients that show it.
#[derive(Clone, Debug)]
pub enum PtySignal {
    Exited {
        exit_code: Option<i32>,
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

pub struct PtySession {
    pub sref: SessionRef,
    pub(crate) submission: tokio::sync::Mutex<()>,
    pub(crate) feedback_interrupted: std::sync::atomic::AtomicBool,
    pub(crate) last_client_input_at: std::sync::atomic::AtomicI64,
    /// Number of client Input frames received over this PTY's lifetime.
    pub(crate) client_input_count: std::sync::atomic::AtomicU64,
    /// The last `nebula agent send` left unconfirmed, as the input showed it.
    pub(crate) pending_send: Mutex<Option<PendingSend>>,
    pub(crate) menu_watch: Mutex<crate::registry::MenuWatch>,
    /// Lines waiting outside the submission lock for the session to be ready;
    /// a heartbeat kick yields to them.
    pub(crate) waiting_senders: std::sync::atomic::AtomicUsize,
    /// Client Input frames still being written: such a frame counts as input
    /// after any status change it straddles.
    pub(crate) client_writes: std::sync::atomic::AtomicUsize,
    io: Arc<File>,
    writer: parking_lot::Mutex<Box<dyn Write + Send>>,
    master: Mutex<Box<dyn MasterPty + Send>>,
    killer: Mutex<Box<dyn ChildKiller + Send + Sync>>,
    /// Child pid: drives the SIGHUP → SIGKILL escalation (the child is its
    /// PTY session's leader — portable-pty does setsid — so pgid == pid)
    /// and the metrics modal's process-tree sums.
    pub child_pid: Option<u32>,
    pub ring: Mutex<ScrollbackRing>,
    /// `None` until the first [`Self::read_text`] that asks for a tail.
    kept_screen: parking_lot::Mutex<Option<KeptScreen>>,
    pub events: broadcast::Sender<PtyEvent>,
    pub signals: broadcast::Sender<PtySignal>,
    /// Last applied size, for the attach-time SIGWINCH jiggle.
    last_size: Mutex<(u16, u16)>,
    /// Kitty keyboard negotiation state, fed by the reader from live output.
    kitty: Mutex<kitty::KittyScanner>,
    /// OSC protocol state (9;4 busy/idle, 7501 status), likewise fed from live output.
    protocols: Mutex<protocols::Protocols>,
    /// The reader's vault patterns, for text decoded after redaction (7501 msg).
    vault: Option<redact::Redactor>,
    killed: std::sync::atomic::AtomicBool,
}

/// Scrollback rows a kept screen holds: with the screen itself, about 0.6 MB
/// for an 80x24 session and 1.7 MB for a 200x60 one.
const KEPT_ROWS: usize = 200;

/// The screen left by the last read, so the next one parses only new output.
struct KeptScreen {
    /// Output below this seq is on the screen.
    seq: u64,
    /// The scrollback never filled up, so every line there is can be read here.
    whole: bool,
    parser: vt100::Parser,
}

/// The visible screen as of the last look, advanced by the output since.
pub(crate) struct ScreenFollower {
    seq: u64,
    parser: vt100::Parser,
}

impl ScreenFollower {
    pub(crate) fn new(cols: u16, rows: u16) -> Self {
        Self {
            seq: 0,
            parser: vt100::Parser::new(rows, cols, 0),
        }
    }

    /// Apply new output to the visible screen and return it only when changed.
    pub(crate) fn changed(&mut self, pty: &PtySession) -> Option<&vt100::Screen> {
        let (cols, rows) = pty.size();
        let size_changed = self.parser.screen().size() != (rows, cols);
        let ring = pty.ring.lock().unwrap();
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

pub(crate) struct ScreenUpdates<'a> {
    pty: &'a PtySession,
    follower: ScreenFollower,
}

impl ScreenUpdates<'_> {
    pub(crate) fn changed(&mut self) -> Option<&vt100::Screen> {
        self.follower.changed(self.pty)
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
    /// Spawn the child in a fresh PTY and start its reader thread.
    pub fn spawn(sref: SessionRef, spec: SpawnSpec) -> Result<Arc<Self>> {
        Self::spawn_watched(sref, spec).map(|(session, _)| session)
    }

    /// Returns a receiver subscribed before the reader publishes its first signal.
    pub(crate) fn spawn_watched(
        sref: SessionRef,
        spec: SpawnSpec,
    ) -> Result<(Arc<Self>, broadcast::Receiver<PtySignal>)> {
        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows: spec.rows,
                cols: spec.cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .context("openpty")?;

        let raw_fd = pair.master.as_raw_fd().context("missing PTY master fd")?;
        // portable-pty owns the master and duplicates its open file description for the writer.
        let fd = unsafe { BorrowedFd::borrow_raw(raw_fd) };
        let io = Arc::new(File::from(fd.try_clone_to_owned()?));
        let flags = OFlag::from_bits_retain(fcntl(&io, FcntlArg::F_GETFL)?);
        fcntl(&io, FcntlArg::F_SETFL(flags | OFlag::O_NONBLOCK))?;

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
        if let Some(token) = &resume_token {
            cmd.env("OSC7577_TOKEN", token.env_value());
        }

        let child = pair
            .slave
            .spawn_command(cmd)
            .context("spawn child in pty")?;
        drop(pair.slave);

        let killer = child.clone_killer();
        let child_pid = child.process_id();
        let writer = pair.master.take_writer().context("take pty writer")?;

        let (signals, receiver) = broadcast::channel(256);
        let session = Arc::new(Self {
            sref,
            submission: tokio::sync::Mutex::new(()),
            io,
            writer: parking_lot::Mutex::new(writer),
            master: Mutex::new(pair.master),
            killer: Mutex::new(killer),
            child_pid,
            ring: Mutex::new(ScrollbackRing::new(RING_CAPACITY)),
            kept_screen: parking_lot::Mutex::new(None),
            events: broadcast::Sender::new(256),
            signals,
            last_size: Mutex::new((spec.cols, spec.rows)),
            kitty: Mutex::new(kitty::KittyScanner::new()),
            protocols: Mutex::new(protocols::Protocols::new(resume_token)),
            vault: spec.redactor.clone(),
            feedback_interrupted: false.into(),
            last_client_input_at: i64::MIN.into(),
            client_input_count: 0.into(),
            pending_send: Mutex::new(None),
            menu_watch: Mutex::new(crate::registry::MenuWatch::new(spec.cols, spec.rows)),
            waiting_senders: 0.into(),
            client_writes: 0.into(),
            killed: std::sync::atomic::AtomicBool::new(false),
        });

        spawn_reader_thread(session.clone(), child, spec.redactor);
        Ok((session, receiver))
    }

    pub fn write_input(&self, data: &[u8]) -> Result<()> {
        write_frame(&mut **self.writer.lock(), &self.io, data, None)
    }

    /// [`Self::write_input`] for a caller that reports delivery. A tty in
    /// line mode takes the write and silently drops what overflows its input
    /// queue, so input that long is refused instead.
    pub fn write_input_whole(&self, data: &[u8]) -> Result<()> {
        self.refuse_line_mode_overflow(data)?;
        self.write_input(data)
    }

    /// [`Self::write_input_whole`] for input the daemon types while holding
    /// `status_delivery`, bounded so a reader that stopped cannot hold that lock.
    pub fn type_input(&self, data: &[u8]) -> Result<()> {
        self.refuse_line_mode_overflow(data)?;
        let deadline = std::time::Instant::now() + INPUT_DEADLINE;
        let mut writer = self
            .writer
            .try_lock_until(deadline)
            .context("PTY writer busy")?;
        write_frame(&mut **writer, &self.io, data, Some(deadline))
    }

    fn refuse_line_mode_overflow(&self, data: &[u8]) -> Result<()> {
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
        Ok(())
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
    /// that would otherwise hold the slave fd open (no EOF → reader thread
    /// and the 1MB ring pinned forever).
    /// The caller can join the watchdog to wait for exit or escalation.
    pub fn kill(&self) -> Option<std::thread::JoinHandle<()>> {
        if self.killed.swap(true, std::sync::atomic::Ordering::SeqCst) {
            return None;
        }
        // Subscribe before signalling so an immediate exit can't be missed.
        let mut rx = self.signals.subscribe();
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
                        Ok(PtySignal::Exited { .. }) | Err(TryRecvError::Closed) => return,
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

    /// The session's grid size and its last `lines` lines, or all it kept.
    pub fn read_text(&self, lines: Option<usize>) -> (u16, u16, String) {
        let (cols, rows) = self.size();
        let text = lines
            .and_then(|lines| self.read_kept_screen(cols, rows, lines))
            .unwrap_or_else(|| {
                let (_, data) = self.snapshot(None);
                render::ring_to_text(&data, cols, rows, lines)
            });
        (cols, rows, text)
    }

    /// `None` when the kept screen holds fewer lines than asked for.
    fn read_kept_screen(&self, cols: u16, rows: u16, lines: usize) -> Option<String> {
        let mut slot = self.kept_screen.lock();
        let usable = |kept: &KeptScreen| kept.parser.screen().size() == (rows, cols);
        // Checked before parsing, so a long read never pays for two renders.
        if lines > KEPT_ROWS && !slot.as_ref().is_some_and(|kept| kept.whole && usable(kept)) {
            return None;
        }
        let kept = slot.take().filter(usable);
        let (base, output) = self.snapshot(kept.as_ref().map(|kept| kept.seq));
        let mut kept = kept
            .filter(|kept| kept.seq == base)
            .unwrap_or_else(|| KeptScreen {
                seq: base,
                whole: true,
                parser: vt100::Parser::new(rows, cols, KEPT_ROWS),
            });
        kept.parser.process(&output);
        kept.seq += output.len() as u64;
        let (text, scrollback) = render::last_lines(kept.parser.screen_mut(), Some(lines));
        kept.whole = scrollback < KEPT_ROWS;
        let enough = kept.whole || text.len() >= lines;
        *slot = Some(kept);
        enough.then(|| text.join("\n"))
    }

    pub(crate) fn end_seq(&self) -> u64 {
        self.ring.lock().unwrap().end_seq()
    }

    /// Follow the visible screen from the retained PTY output.
    pub(crate) fn screen_updates(&self) -> ScreenUpdates<'_> {
        let (cols, rows) = self.size();
        ScreenUpdates {
            pty: self,
            follower: ScreenFollower::new(cols, rows),
        }
    }

    /// Whether a menu holds the screen as of the output read so far.
    pub(crate) fn menu_on_screen(&self) -> bool {
        self.menu_watch.lock().unwrap().drawn_on(self)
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
        let mut view = self.protocols.lock().unwrap().status_view()?;
        if let Some(vault) = &self.vault {
            view.msg = view.msg.map(|msg| vault.redact_text(&msg));
        }
        Some(view)
    }

    /// Drains and returns queued OSC 7577 reports verified against this PTY's
    /// token. A returned `VerifiedReport` may carry a rejected `body` and has
    /// not yet been process-tree or trust-table checked.
    pub fn take_resume_reports(&self) -> Vec<protocols::resume::VerifiedReport> {
        self.protocols.lock().unwrap().take_resume_reports()
    }

    /// Answer the child's queries in `pending`, keep it in the ring and send
    /// it to the attached clients.
    fn publish(&self, pending: &mut Vec<u8>, replies: &mut Replies) {
        if pending.is_empty() {
            return;
        }
        let effects = self
            .protocols
            .lock()
            .unwrap()
            .feed(pending, crate::board::now_ms());
        // Kitty keyboard negotiation rides in the output stream; nothing else
        // would ever answer the child's queries (tmux does the same).
        let actions = self.kitty.lock().unwrap().feed(pending);
        replies.send(&effects.reply);
        replies.send(&actions.reply);
        let seq = self.ring.lock().unwrap().append(pending);
        if self.events.receiver_count() == 0 {
            // Whoever subscribes from here on reads these bytes off the ring.
            pending.clear();
        } else {
            let data = std::mem::take(pending);
            let _ = self.events.send(PtyEvent::Output { seq, data });
        }
        if let Some(flags) = actions.flags_changed {
            tracing::debug!(session = ?self.sref, flags, "child kitty flags changed");
            let _ = self.events.send(PtyEvent::KittyFlags { flags });
        }
        if let Some(busy) = effects.busy_edge {
            tracing::debug!(session = ?self.sref, busy, "child progress state changed");
            let _ = self.signals.send(PtySignal::Progress { busy });
        }
        if effects.change.any() {
            let _ = self.signals.send(PtySignal::Protocol(effects.change));
        }
    }
}

/// A sent message the CLI did not take, the input text it showed, and the
/// client input generation it was left at: any client input since makes it
/// no longer this send's.
pub(crate) struct PendingSend {
    pub text: nebula_core::SendText,
    pub draft: String,
    pub generation: u64,
}

/// How much of an input frame the terminal took before the write stopped.
#[derive(Debug, thiserror::Error)]
#[error("PTY input stopped after {sent} of {len} bytes: {reason}")]
pub struct InputStopped {
    pub sent: usize,
    len: usize,
    reason: String,
}

fn write_frame(
    writer: &mut dyn Write,
    io: &File,
    data: &[u8],
    deadline: Option<std::time::Instant>,
) -> Result<()> {
    let mut sent = 0;
    let stopped = |sent, reason: String| InputStopped {
        sent,
        len: data.len(),
        reason,
    };
    while sent < data.len() {
        let timeout = match deadline {
            None => PollTimeout::NONE,
            Some(deadline) => {
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                if remaining.is_zero() {
                    return Err(stopped(sent, "timed out".into()).into());
                }
                PollTimeout::try_from(remaining)?
            }
        };
        match writer.write(&data[sent..]) {
            Ok(0) => return Err(stopped(sent, "PTY closed".into()).into()),
            Ok(n) => sent += n,
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                let mut fd = [PollFd::new(io.as_fd(), PollFlags::POLLOUT)];
                match poll(&mut fd, timeout) {
                    Ok(_) | Err(Errno::EINTR) => {}
                    Err(e) => return Err(stopped(sent, e.to_string()).into()),
                }
            }
            Err(e) => return Err(stopped(sent, e.to_string()).into()),
        }
    }
    Ok(())
}

/// Output read but not yet flushed, and when it has to be.
struct Batch {
    pending: Vec<u8>,
    deadline: Instant,
    /// The first pause in this batch was already checked for a key's echo.
    paused: bool,
    /// Client inputs whose echo went out without the hold.
    answered: u64,
}

impl Batch {
    fn new(typed: u64) -> Self {
        Self {
            pending: Vec::new(),
            deadline: Instant::now(),
            paused: false,
            answered: typed,
        }
    }

    /// Whether the batch is full or has been held long enough.
    fn add(&mut self, data: &[u8], now: Instant) -> bool {
        if self.pending.is_empty() {
            self.deadline = now + COALESCE_HOLD;
            self.paused = false;
        }
        self.pending.extend_from_slice(data);
        self.pending.len() >= COALESCE_BYTES || now >= self.deadline
    }

    /// The child has nothing more to read for now: how much longer to hold
    /// the batch, or `None` when it is empty.
    fn hold(&mut self, typed: u64, now: Instant) -> Option<Duration> {
        if self.pending.is_empty() {
            return None;
        }
        let first_pause = !std::mem::replace(&mut self.paused, true);
        if first_pause && typed != self.answered && self.pending.len() < ECHO_BYTES {
            self.answered = typed;
            return Some(Duration::ZERO);
        }
        Some(self.deadline.saturating_duration_since(now))
    }
}

/// Answers to the child's queries that it has not taken yet. Never waited
/// for: a child blocked on its own output would not read them.
struct Replies<'a> {
    session: &'a PtySession,
    unsent: Vec<u8>,
    /// Replies were dropped since the child last took all it was owed.
    dropping: bool,
    /// Kept while a reply is cut, so no client frame lands inside it.
    writer: Option<parking_lot::MutexGuard<'a, Box<dyn Write + Send>>>,
}

impl Replies<'_> {
    /// `reply` holds whole replies, and it is queued or dropped as one, so
    /// the child never reads part of one.
    fn send(&mut self, reply: &[u8]) {
        if self.unsent.is_empty() || self.unsent.len() + reply.len() <= REPLY_BACKLOG {
            self.unsent.extend_from_slice(reply);
        } else if !std::mem::replace(&mut self.dropping, true) {
            tracing::warn!(session = ?self.session.sref, "child reads no query replies; dropping new ones");
        }
        while !self.unsent.is_empty() {
            if self.writer.is_none() {
                self.writer = self.session.writer.try_lock();
            }
            let Some(writer) = &mut self.writer else {
                return;
            };
            match writer.write(&self.unsent) {
                Ok(n) if n > 0 => drop(self.unsent.drain(..n)),
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) if e.kind() == ErrorKind::WouldBlock => return,
                other => {
                    tracing::warn!(result = ?other, "terminal query reply write failed");
                    self.unsent.clear();
                }
            }
        }
        self.writer = None;
        self.dropping = false;
    }

    /// Wait up to `hold` for output, or for room to send what is unsent.
    fn wait(&mut self, hold: Option<Duration>) -> nix::Result<()> {
        let (events, hold) = match (&self.writer, self.unsent.is_empty()) {
            (_, true) => (PollFlags::POLLIN, hold),
            (Some(_), false) => (PollFlags::POLLIN | PollFlags::POLLOUT, hold),
            (None, false) => (
                PollFlags::POLLIN,
                Some(hold.map_or(REPLY_RETRY, |hold| hold.min(REPLY_RETRY))),
            ),
        };
        // poll counts whole milliseconds; rounding down would spin.
        let timeout = hold.map_or(PollTimeout::NONE, |hold| {
            PollTimeout::try_from(hold.as_micros().div_ceil(1000)).unwrap_or(PollTimeout::MAX)
        });
        let mut fd = [PollFd::new(self.session.io.as_fd(), events)];
        match poll(&mut fd, timeout) {
            Ok(_) | Err(Errno::EINTR) => {}
            Err(e) => return Err(e),
        }
        self.send(&[]);
        Ok(())
    }
}

/// PTY reads are blocking → dedicated thread per session: it batches bursts,
/// appends them to the ring (always — detach is free) and broadcasts them to
/// whoever is attached. After EOF it reaps the child to get the exit code.
/// Redaction runs before anything else sees the output.
fn spawn_reader_thread(
    session: Arc<PtySession>,
    mut child: Box<dyn portable_pty::Child + Send + Sync>,
    mut redactor: Option<redact::Redactor>,
) {
    std::thread::Builder::new()
        .name("pty-reader".into())
        .stack_size(256 * 1024)
        .spawn(move || {
            let typed = || {
                session
                    .client_input_count
                    .load(std::sync::atomic::Ordering::Relaxed)
            };
            let mut batch = Batch::new(typed());
            let mut replies = Replies {
                session: &session,
                unsent: Vec::new(),
                dropping: false,
                writer: None,
            };
            let mut buf = [0u8; 16 * 1024];
            loop {
                match (&*session.io).read(&mut buf) {
                    Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {
                        let hold = batch.hold(typed(), Instant::now());
                        if hold == Some(Duration::ZERO) {
                            session.publish(&mut batch.pending, &mut replies);
                        } else if replies.wait(hold).is_err() {
                            break;
                        }
                    }
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let masked = redactor.as_mut().map(|r| r.feed(&buf[..n]));
                        let data = masked.as_deref().unwrap_or(&buf[..n]);
                        if !data.is_empty() && batch.add(data, Instant::now()) {
                            session.publish(&mut batch.pending, &mut replies);
                        }
                    }
                }
            }
            if let Some(redactor) = &mut redactor {
                batch.pending.extend(redactor.finish());
            }
            session.publish(&mut batch.pending, &mut replies);
            drop(replies);
            let exit_code = child.wait().ok().map(|st| st.exit_code() as i32);
            let _ = session.events.send(PtyEvent::Exited { exit_code });
            let _ = session.signals.send(PtySignal::Exited { exit_code });
            tracing::info!(session = ?session.sref, "pty reader ended");
        })
        .expect("spawn pty reader thread");
}

fn gets_resume_token(sref: &SessionRef, euid: nix::libc::uid_t) -> bool {
    matches!(sref, SessionRef::Terminal(_)) && euid != 0
}

#[cfg(test)]
mod tests {
    use super::*;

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
        while !matches!(events.recv().await, Ok(PtySignal::Exited { .. })) {}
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
        while !matches!(events.recv().await, Ok(PtySignal::Exited { .. })) {}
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

        let mut output = session.events.subscribe();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let (_, bytes) = session.snapshot(None);
                if String::from_utf8_lossy(&bytes).contains("READY") {
                    return;
                }
                let _ = output.recv().await;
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
                if let Ok(PtySignal::Protocol(change)) = events.recv().await {
                    if change.resume {
                        return;
                    }
                }
            }
        })
        .await
        .expect("timed out waiting for PtySignal::Protocol");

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
        while !matches!(events.recv().await, Ok(PtySignal::Exited { .. })) {}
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

        while !matches!(events.recv().await, Ok(PtySignal::Exited { .. })) {}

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
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn terminal_pty_redacts_vault_value_split_across_reads_with_gap() {
        let script = "printf 'V%s' vault-; sleep 0.3; printf '%s\\n' secret-0123456789".to_string();
        let (session, mut events) = PtySession::spawn_watched(
            SessionRef::Terminal(nebula_core::TerminalId("vault-split-gap".into())),
            SpawnSpec {
                program: "/bin/sh".into(),
                args: vec!["-c".into(), script],
                cwd: std::env::temp_dir(),
                env: Vec::new(),
                scrub_env: Vec::new(),
                redactor: redact::Redactor::new(&[(
                    "API_KEY".into(),
                    "vault-secret-0123456789".into(),
                )]),
                cols: 80,
                rows: 24,
            },
        )
        .unwrap();

        while !matches!(events.recv().await, Ok(PtySignal::Exited { .. })) {}

        let (_, snapshot) = session.snapshot(None);
        let text = String::from_utf8_lossy(&snapshot);
        assert!(
            text.contains("V[REDACTED:API_KEY]"),
            "vault value split across reads was not redacted: {text:?}"
        );
        assert!(
            !text.contains("secret-0123456789"),
            "vault value leaked: {text:?}"
        );
    }

    /// The reader's batching on a clock the test moves, so a hold is exact.
    struct BatchRig {
        batch: Batch,
        typed: u64,
        now: Instant,
        written: std::collections::VecDeque<Vec<u8>>,
    }

    impl BatchRig {
        fn new() -> Self {
            Self {
                batch: Batch::new(0),
                typed: 0,
                now: Instant::now(),
                written: Default::default(),
            }
        }

        fn type_key(&mut self) {
            self.typed += 1;
        }

        fn child_writes(&mut self, data: &[u8]) {
            self.written.push_back(data.to_vec());
        }

        /// The reader takes what the child wrote, then `time` passes.
        fn sleep(&mut self, time: Duration) {
            while let Some(data) = self.written.pop_front() {
                assert!(!self.batch.add(&data, self.now), "flushed before the sleep");
            }
            let held = self.batch.hold(self.typed, self.now);
            assert!(held.is_none_or(|held| held > time), "flushed in the sleep");
            self.now += time;
        }

        /// The next message for clients, and how long the reader held it.
        fn next(&mut self) -> (Vec<u8>, Duration) {
            let asked = self.now;
            loop {
                let full = match self.written.pop_front() {
                    Some(data) => self.batch.add(&data, self.now),
                    None => {
                        let hold = self.batch.hold(self.typed, self.now);
                        self.now += hold.expect("expected output");
                        hold == Some(Duration::ZERO)
                    }
                };
                if full {
                    return (std::mem::take(&mut self.batch.pending), self.now - asked);
                }
            }
        }
    }

    #[test]
    fn the_echo_of_a_key_is_sent_without_the_hold() {
        let mut rig = BatchRig::new();
        for key in [b"a", b"b"] {
            rig.type_key();
            rig.child_writes(key);
            assert_eq!(rig.next(), (key.to_vec(), Duration::ZERO));
        }
    }

    #[test]
    fn output_no_key_caused_is_still_batched() {
        let mut rig = BatchRig::new();
        rig.child_writes(b"one ");
        rig.sleep(Duration::from_millis(2));
        rig.child_writes(b"two");
        let (data, held) = rig.next();
        assert_eq!(data, b"one two");
        assert!(held >= Duration::from_millis(3), "{held:?}");
    }

    #[test]
    fn one_key_sends_only_one_message_early() {
        let mut rig = BatchRig::new();
        rig.type_key();
        rig.child_writes(b"echo");
        assert_eq!(rig.next().0, b"echo");
        rig.child_writes(b"more ");
        rig.sleep(Duration::from_millis(2));
        rig.child_writes(b"output");
        assert_eq!(rig.next().0, b"more output");
    }

    /// The next message for clients.
    fn next_output(events: &mut broadcast::Receiver<PtyEvent>) -> Vec<u8> {
        loop {
            if let PtyEvent::Output { data, .. } = events.blocking_recv().unwrap() {
                return data;
            }
        }
    }

    #[test]
    fn the_reader_thread_holds_output_through_a_pause() {
        use std::os::unix::fs::OpenOptionsExt;
        let session = silent_session();
        let tty = session.master.lock().unwrap().tty_name().unwrap();
        let mut child_side = std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(nix::libc::O_NOCTTY)
            .open(tty)
            .unwrap();
        let mut events = session.events.subscribe();
        const ROUNDS: usize = 50;
        let mut messages = 0;
        for _ in 0..ROUNDS {
            let written = Instant::now();
            child_side.write_all(b"one ").unwrap();
            std::thread::sleep(Duration::from_millis(1));
            child_side.write_all(b"two").unwrap();
            let mut data = next_output(&mut events);
            // A busy machine only ever makes this longer.
            let held = written.elapsed();
            assert!(held >= COALESCE_HOLD, "sent after {held:?}");
            messages += 1;
            while data != b"one two" {
                data.extend(next_output(&mut events));
                messages += 1;
            }
        }
        // Two writes further apart than the hold are rightly two messages.
        assert!(messages < 2 * ROUNDS, "no two writes went out as one");
        session.kill();
    }

    #[test]
    fn the_reader_thread_sends_the_echo_of_a_key_without_the_hold() {
        let session = silent_session();
        let mut events = session.events.subscribe();
        const KEYS: usize = 50;
        let early = (0..KEYS)
            .filter(|_| {
                session
                    .client_input_count
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let typed = Instant::now();
                session.type_input(b"k").unwrap();
                assert_eq!(next_output(&mut events), b"k");
                typed.elapsed() < COALESCE_HOLD
            })
            .count();
        // With the hold not one is this early; a busy machine delays some.
        assert!(early >= KEYS / 5, "{early} of {KEYS} came before the hold");
        session.kill();
    }

    #[test]
    fn a_key_during_a_flood_does_not_split_its_batches() {
        let mut rig = BatchRig::new();
        for _ in 0..4 {
            rig.type_key();
            // Small writes already queued behind the first one.
            for _ in 0..32 {
                rig.child_writes(&[b'x'; 256]);
            }
            assert_eq!(rig.next().0.len(), COALESCE_BYTES);
            // One large write with nothing behind it yet.
            rig.child_writes(&[b'x'; 2 * 1024]);
            rig.sleep(Duration::from_millis(2));
            rig.child_writes(&[b'x'; 2 * 1024]);
            assert_eq!(rig.next().0.len(), 4 * 1024);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_query_reply_the_child_cannot_take_yet_does_not_stop_its_output() {
        let dir = tempfile::tempdir().unwrap();
        let script = "stty raw -echo; printf ready; until [ -e go ]; do sleep 0.02; done; \
             printf '\\033[c'; head -c 3000000 /dev/zero | tr '\\0' x; printf flooded; exec cat > received";
        let session = PtySession::spawn(
            SessionRef::Terminal(nebula_core::TerminalId("reply".into())),
            SpawnSpec {
                program: "/bin/sh".into(),
                args: vec!["-c".into(), script.into()],
                cwd: dir.path().into(),
                env: Vec::new(),
                scrub_env: Vec::new(),
                redactor: None,
                cols: 80,
                rows: 24,
            },
        )
        .unwrap();
        let shows = |end: &str| session.snapshot(None).1.ends_with(end.as_bytes());
        let deadline = Instant::now() + Duration::from_secs(20);
        while !shows("ready") {
            assert!(Instant::now() < deadline, "the child never started");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        while session.type_input(b"k").is_ok() {}
        std::fs::write(dir.path().join("go"), "").unwrap();
        while !shows("flooded") {
            assert!(Instant::now() < deadline, "the output stopped at the query");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let received = || std::fs::read(dir.path().join("received")).unwrap_or_default();
        while !received().ends_with(b"k\x1b[?6c") {
            assert!(Instant::now() < deadline, "the reply never arrived");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        session.kill();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_child_that_floods_queries_without_reading_gets_a_bounded_backlog_of_whole_replies() {
        let dir = tempfile::tempdir().unwrap();
        // 100,000 queries are owed 8 MB of answers.
        let script = "stty raw -echo; exec 3<&0; \
             yes \"$(printf '\\033]7501;?\\007')\" | head -n 100000; printf flooded; \
             until [ -e read ]; do sleep 0.02; done; cat <&3 > received & \
             until [ -e ask ]; do sleep 0.02; done; printf '\\033[c'; wait";
        let session = PtySession::spawn(
            SessionRef::Terminal(nebula_core::TerminalId("flood".into())),
            SpawnSpec {
                program: "/bin/sh".into(),
                args: vec!["-c".into(), script.into()],
                cwd: dir.path().into(),
                env: Vec::new(),
                scrub_env: Vec::new(),
                redactor: None,
                cols: 80,
                rows: 24,
            },
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        while !session.snapshot(None).1.ends_with(b"flooded") {
            assert!(Instant::now() < deadline, "the output stopped");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        std::fs::write(dir.path().join("read"), "").unwrap();
        let received = || std::fs::read(dir.path().join("received")).unwrap_or_default();
        let mut backlog = received();
        loop {
            tokio::time::sleep(Duration::from_millis(500)).await;
            let now = received();
            if !now.is_empty() && now.len() == backlog.len() {
                break;
            }
            assert!(Instant::now() < deadline, "the backlog never arrived");
            backlog = now;
        }
        assert!(backlog.len() < 512 * 1024, "{} bytes", backlog.len());
        let whole = backlog
            .chunks(protocols::STATUS_REPLY.len())
            .all(|reply| reply == protocols::STATUS_REPLY);
        assert!(whole, "a reply was cut");

        std::fs::write(dir.path().join("ask"), "").unwrap();
        while received().len() == backlog.len() {
            assert!(Instant::now() < deadline, "replies never resumed");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(received()[backlog.len()..], *b"\x1b[?6c");
        session.kill();
    }

    /// A session whose output the test writes straight into the ring.
    fn silent_session() -> Arc<PtySession> {
        PtySession::spawn(
            SessionRef::Terminal(nebula_core::TerminalId("read".into())),
            SpawnSpec {
                program: "/bin/sleep".into(),
                args: vec!["600".into()],
                cwd: std::env::temp_dir(),
                env: Vec::new(),
                scrub_env: Vec::new(),
                redactor: None,
                cols: 40,
                rows: 10,
            },
        )
        .unwrap()
    }

    fn prints(session: &PtySession, data: &str) {
        session.ring.lock().unwrap().append(data.as_bytes());
    }

    fn numbered(lines: std::ops::Range<usize>) -> String {
        lines
            .map(|n| format!("\x1b[3{}mline {n}\x1b[m\r\n", n % 8))
            .collect()
    }

    /// Every way to ask, against a render of the whole ring.
    fn assert_reads_match_the_ring(session: &PtySession, when: &str) {
        let (_, ring) = session.snapshot(None);
        let (cols, rows) = session.size();
        for lines in [Some(1), Some(9), Some(200), Some(205), Some(1000), None] {
            assert_eq!(
                session.read_text(lines),
                (cols, rows, render::ring_to_text(&ring, cols, rows, lines)),
                "{when}, lines {lines:?}"
            );
        }
    }

    #[tokio::test]
    async fn reads_between_output_match_a_render_of_the_whole_ring() {
        let session = silent_session();
        assert_reads_match_the_ring(&session, "before any output");
        prints(&session, &numbered(0..50));
        assert_reads_match_the_ring(&session, "short history");
        prints(&session, "cut \x1b[3");
        assert_reads_match_the_ring(&session, "inside an escape sequence");
        prints(&session, "1mred\x1b[m \u{1F680}\r\n");
        assert_reads_match_the_ring(&session, "after the sequence ended");
        prints(&session, &numbered(50..2000));
        assert_reads_match_the_ring(&session, "long history");
        prints(&session, &"\r\n".repeat(150));
        assert_reads_match_the_ring(&session, "blank tail");
        prints(&session, "\x1b[?1049h\x1b[Hfull screen");
        assert_reads_match_the_ring(&session, "alternate screen");
        prints(&session, "\x1b[?1049l");
        assert_reads_match_the_ring(&session, "back on the primary screen");
        session.kill();
    }

    #[tokio::test]
    async fn a_read_after_a_resize_shows_the_history_at_the_new_size() {
        let session = silent_session();
        prints(&session, &numbered(0..500));
        prints(&session, &"wide ".repeat(30));
        assert_reads_match_the_ring(&session, "before the resize");
        session.resize(100, 30).unwrap();
        assert_reads_match_the_ring(&session, "wider");
        session.resize(20, 5).unwrap();
        assert_reads_match_the_ring(&session, "narrower");
        session.kill();
    }

    #[tokio::test]
    async fn a_read_catches_up_after_more_output_than_the_ring_holds() {
        let session = silent_session();
        prints(&session, &numbered(0..100));
        assert_reads_match_the_ring(&session, "before the overflow");
        let flood = numbered(100..100_000);
        assert!(flood.len() > RING_CAPACITY);
        prints(&session, &flood);
        assert_reads_match_the_ring(&session, "after the overflow");
        session.kill();
    }

    #[tokio::test]
    async fn a_read_keeps_the_screen_mode_whose_start_left_the_ring() {
        let session = silent_session();
        prints(&session, "\x1b[?1049h");
        for frame in 0..40_000 {
            prints(&session, &format!("\x1b[10;1Hframe {frame} of the view\n"));
            if frame % 1000 == 0 {
                session.read_text(Some(9));
            }
        }
        assert!(session.snapshot(None).0 > 0, "the ring never overflowed");
        let (_, _, text) = session.read_text(Some(50));
        assert_eq!(text.lines().count(), 9, "{text}");
        session.kill();
    }
}
