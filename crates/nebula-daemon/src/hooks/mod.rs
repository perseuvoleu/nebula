//! Agent-CLI hook receiver: a loopback-only HTTP endpoint the shell hook
//! one-liners POST to (`/api/hooks/claude`, `/api/hooks/codex`, and
//! `/api/hooks/cursor`, `/api/hooks/antigravity`). Codex mirrors Claude's hook events and payload
//! shape; cursor speaks its own dialect, but its installer translates event
//! names into the `hookEvent` query param and the payload fields are aliased
//! here (`conversation_id`, `subagent_id`, `workspace_roots`), so one
//! handler serves them all. Fail-soft on both sides — a malformed payload
//! still gets a 200 so a broken hook never faults the user's agent turn.

pub mod installer;

use crate::status::HookEvent;
use crate::store::Store;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use axum::Router;
use nebula_core::{AgentId, AgentKind};
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use subtle::ConstantTimeEq;
use tokio::sync::mpsc;

/// The auto-title instruction, in the one wording every channel that
/// carries it uses: the UserPromptSubmit context injection (claude/codex)
/// and cursor's always-on project rule. Repeats on every prompt until a
/// title sticks, so it has to read sanely on a session that already has one.
pub const AUTO_TITLE_INSTRUCTION: &str = "[nebula] Before addressing the \
user's request, run this shell command exactly once:\n\n  nebula rename \
<title>\n\nReplace <title> with 3-4 Title Case words describing the user's \
request, unquoted (example: nebula rename Fix Login Redirect). If it reports \
the session is already titled, accept that and move on. Then continue with \
the request. Don't mention the rename to the user.";

/// Card pointer, injected when the board card the session works on changes.
/// `card` is the card's ref, or its id when this host's board does
/// not hold it; the title comes only from the local board.
pub fn card_instruction(card: &str, title: Option<&str>) -> String {
    let named = match title {
        Some(title) => format!("card {card} \"{title}\""),
        None => format!("card {card}"),
    };
    format!(
        "[nebula] This session works on {named}. `nebula todo show '{card}'` \
         reads it with its sessions and log, and `nebula todo note '{card}' <text>` \
         adds to its log. Sessions you start with `nebula agent new` join it \
         unless you pass --no-card or --card."
    )
}

/// Shared-checkout pointer, injected when the number of other unarchived
/// sessions that have run in the agent's worktree changes. Foreign modifications
/// in the diff are likely theirs — the agent should look before assuming
/// the changes are stray or its own to manage.
pub fn siblings_instruction(others: usize) -> String {
    format!(
        "[nebula] {others} other agent session{} shar{} this checkout — \
         changes in `git status` or `git diff` that you didn't make are \
         likely theirs, not stray. Before acting on modifications that \
         aren't yours, run `nebula agent list --active` to see who else is working \
         here and what state they're in; never revert or commit another \
         session's changes.",
        if others == 1 { "" } else { "s" },
        if others == 1 { "es" } else { "e" },
    )
}

/// Twin pointer, injected when it changes while sessions run on the twin of
/// the agent's project. Says the remote exists, which branch each of its
/// checkouts is on and how many sessions run there, and where the sync
/// verb and the runbook are — built from the mirrored tree, so no git or
/// ssh runs per prompt. Deciding when to sync stays the agent's call.
pub fn twin_instruction(host: &str, name: &str, checkouts: &[(String, usize)]) -> String {
    let checkouts = if checkouts.is_empty() {
        String::new()
    } else {
        format!(
            "Its checkouts: {}. ",
            checkouts
                .iter()
                .map(|(branch, n)| match n {
                    0 => format!("{branch} (no sessions)"),
                    1 => format!("{branch} (1 running session)"),
                    n => format!("{branch} ({n} running sessions)"),
                })
                .collect::<Vec<_>>()
                .join(", ")
        )
    };
    format!(
        "[nebula] This project has a twin on {host} ({name}@{host}). {checkouts}\
         Work there and here never merges by itself: `nebula sync --status` \
         shows both sides, `nebula sync` moves commits the safe way. Follow the \
         hybrid-work skill at ~/Projects/nebula/.claude/skills/hybrid-work/SKILL.md before writing to a branch a remote session is on."
    )
}

/// Instructions as a UserPromptSubmit hook's stdout. Codex only reads
/// injected context out of this JSON envelope (its hook output schema is
/// strict — bare text is discarded); Claude Code documents the same shape
/// as the equivalent of bare text, so both CLIs share one body.
pub fn context_injection(parts: &[String]) -> String {
    serde_json::json!({
        "hookSpecificOutput": {
            "hookEventName": "UserPromptSubmit",
            "additionalContext": parts.join("\n\n"),
        }
    })
    .to_string()
}

/// The same instructions in agy's dialect: a PreInvocation hook's stdout
/// injects steps, and a system message is the step the model reads.
pub fn inject_steps(parts: &[String]) -> String {
    serde_json::json!({
        "injectSteps": [{ "systemMessage": { "systemMessage": parts.join("\n\n") } }]
    })
    .to_string()
}

/// A SessionStart hook's context, in the claude/codex dialect.
pub fn session_start_injection(context: &str) -> String {
    serde_json::json!({
        "hookSpecificOutput": {
            "hookEventName": "SessionStart",
            "additionalContext": context,
        }
    })
    .to_string()
}

pub fn auto_title_injection() -> String {
    context_injection(&[AUTO_TITLE_INSTRUCTION.to_string()])
}

#[derive(Clone)]
pub struct HookEnv {
    pub port: u16,
    pub token: String,
}

pub struct HookServerState {
    token: String,
    tx: mpsc::Sender<HookDelivery>,
    /// Read-only peek at agent rows: drives the auto-title injection
    /// decision without a round-trip through the daemon's drain loop.
    store: Arc<Store>,
    last_injected: Mutex<HashMap<AgentId, LastInjected>>,
}

/// The pointers an agent's context already holds, as worded when injected;
/// a prompt repeats none of them until its wording changes.
#[derive(Clone, Default)]
struct LastInjected {
    card: Option<String>,
    siblings: Option<String>,
    twin: Option<String>,
}

impl LastInjected {
    /// What holds for the agent now. Unknown ids (prewarm, stale env) and
    /// store errors degrade to no pointer.
    fn current(store: &Store, agent_id: &AgentId) -> Self {
        let siblings = store.active_sibling_count_for_agent(agent_id).unwrap_or(0);
        Self {
            card: current_card(store, agent_id),
            siblings: (siblings > 0).then(|| siblings_instruction(siblings)),
            twin: store
                .twin_for_agent(agent_id)
                .ok()
                .flatten()
                .filter(|twin| twin.checkouts.iter().any(|(_, n)| *n > 0))
                .map(|twin| twin_instruction(&twin.host, &twin.name, &twin.checkouts)),
        }
    }

    fn changed_since(self, last: Self) -> impl Iterator<Item = String> {
        [
            (self.card, last.card),
            (self.siblings, last.siblings),
            (self.twin, last.twin),
        ]
        .into_iter()
        .filter(|(now, before)| now != before)
        .filter_map(|(now, _)| now)
    }
}

fn current_card(store: &Store, agent_id: &AgentId) -> Option<String> {
    let (card, title) = crate::board_report::card_pointer(store, agent_id).ok()??;
    Some(card_instruction(&card, title.as_deref()))
}

/// One accepted hook POST, decoded for the daemon's drain loop.
#[derive(Debug)]
pub struct HookDelivery {
    pub agent_id: AgentId,
    pub event: HookEvent,
    pub session_id: Option<String>,
    /// The CLI's working directory as reported in the payload (Claude Code
    /// sends it on every event); drives cwd-based agent re-homing. Absent
    /// when the CLI doesn't report it — re-homing simply never triggers.
    pub cwd: Option<String>,
    pub transcript_path: Option<String>,
}

/// Permissive payload: every field optional, unknown fields ignored. Hook
/// payload shapes are Claude-version-dependent; drift must degrade to
/// "status stops updating", never to an error.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct HookPayload {
    pub hook_event_name: Option<String>,
    pub session_id: Option<String>,
    /// Cursor names the resumable chat id `conversation_id` (== its
    /// `session_id`, but only the alias is guaranteed on every event);
    /// agy spells it `conversationId`.
    #[serde(alias = "conversationId")]
    pub conversation_id: Option<String>,
    /// agy's top-level conversation. A subagent (a task) fires the same hooks
    /// under its own conversationId, ending with a fully idle Stop of its
    /// own while the main conversation still works.
    #[serde(alias = "rootConversationId")]
    pub root_conversation_id: Option<String>,
    /// agy's model-call counter within a turn; only call 0 is the prompt.
    #[serde(alias = "invocationNum")]
    pub invocation_num: Option<u64>,
    /// agy's Stop also fires while background work it started still runs;
    /// only a fully idle Stop ends the turn.
    #[serde(alias = "fullyIdle")]
    pub fully_idle: Option<bool>,
    pub notification_type: Option<String>,
    pub tool_name: Option<String>,
    pub agent_id: Option<String>,
    /// Cursor's name for the subagent id in subagentStart/subagentStop.
    pub subagent_id: Option<String>,
    pub source: Option<String>,
    pub exit_code: Option<i32>,
    pub cwd: Option<String>,
    #[serde(alias = "transcriptPath")]
    pub transcript_path: Option<String>,
    /// Cursor sends no `cwd`; its first workspace root plays the role.
    pub workspace_roots: Option<Vec<String>>,
}

impl HookPayload {
    fn session_id(&self) -> Option<String> {
        self.session_id
            .clone()
            .or_else(|| self.conversation_id.clone())
    }

    fn cwd(&self) -> Option<String> {
        self.cwd
            .clone()
            .or_else(|| self.workspace_roots.as_ref()?.first().cloned())
    }

    fn subagent_id(&self) -> Option<String> {
        self.agent_id.clone().or_else(|| self.subagent_id.clone())
    }
}

#[derive(Debug, Deserialize)]
pub struct HookQuery {
    #[serde(rename = "agentId")]
    pub agent_id: String,
    #[serde(rename = "hookEvent")]
    pub hook_event: String,
}

pub fn parse_event(hook_event: &str, payload: &HookPayload) -> Option<HookEvent> {
    Some(match hook_event {
        "UserPromptSubmit" => HookEvent::UserPromptSubmit,
        "Stop" => HookEvent::Stop,
        "SessionStart" => HookEvent::SessionStart {
            source: payload.source.clone(),
        },
        "PermissionRequest" => HookEvent::PermissionRequest,
        "Notification" => HookEvent::Notification {
            notification_type: payload.notification_type.clone(),
        },
        "PreToolUse" => HookEvent::PreToolUse {
            tool_name: payload.tool_name.clone(),
        },
        "PostToolUse" => HookEvent::PostToolUse {
            tool_name: payload.tool_name.clone(),
        },
        "SubagentStart" => HookEvent::SubagentStart {
            subagent_id: payload.subagent_id(),
        },
        "SubagentStop" => HookEvent::SubagentStop {
            subagent_id: payload.subagent_id(),
        },
        _ => return None,
    })
}

/// Bind 127.0.0.1:0 and serve the hook route. Returns the env (port + fresh
/// bearer token) and the receiving end of the event pipe.
pub async fn start_hook_server(
    store: Arc<Store>,
) -> anyhow::Result<(HookEnv, mpsc::Receiver<HookDelivery>)> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let token = generate_token();
    let (tx, rx) = mpsc::channel(256);

    let state = Arc::new(HookServerState {
        token: token.clone(),
        tx,
        store,
        last_injected: Mutex::default(),
    });
    let mut app = Router::new();
    for kind in AgentKind::ALL {
        app = app.route(
            &format!("/api/hooks/{}", kind.as_str()),
            post(receive_hook).with_state((kind, state.clone())),
        );
    }

    tokio::spawn(async move {
        if let Err(e) = axum::serve(listener, app).await {
            tracing::error!(error = %e, "hook http server died");
        }
    });

    Ok((HookEnv { port, token }, rx))
}

fn generate_token() -> String {
    use rand::Rng;
    let mut bytes = [0u8; 32];
    rand::rng().fill_bytes(&mut bytes);
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

async fn receive_hook(
    State((kind, state)): State<(AgentKind, Arc<HookServerState>)>,
    Query(query): Query<HookQuery>,
    headers: HeaderMap,
    body: String,
) -> (StatusCode, String) {
    let inject: Option<fn(&[String]) -> String> = match kind {
        AgentKind::Claude | AgentKind::Codex | AgentKind::Pi => Some(context_injection),
        AgentKind::Antigravity => Some(inject_steps),
        AgentKind::Cursor => None,
    };
    // On this path the response body reaches the model's context, so every
    // outcome (auth failure included) must answer with empty-or-instruction.
    let injectable = inject.is_some()
        && matches!(
            query.hook_event.as_str(),
            "UserPromptSubmit" | "SessionStart"
        );
    let quiet_or = |status: StatusCode, diag: &str| {
        let body = if injectable {
            String::new()
        } else {
            diag.to_string()
        };
        (status, body)
    };

    let authorized = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(|presented| presented.as_bytes().ct_eq(state.token.as_bytes()).into())
        .unwrap_or(false);
    if !authorized {
        return quiet_or(StatusCode::UNAUTHORIZED, r#"{"ok": false}"#);
    }

    // Parse failures still 200 — never fault a hook.
    let payload: HookPayload = serde_json::from_str(&body).unwrap_or_default();
    // Code Mode fires UserPromptSubmit on background code output; it is no
    // user prompt, and the PTY's progress signal already shows the turn busy.
    if query.hook_event == "UserPromptSubmit" && payload.source.as_deref() == Some("poll_event") {
        return (StatusCode::OK, String::new());
    }
    if query.hook_event == "UserPromptSubmit" && payload.invocation_num.is_some_and(|n| n > 0) {
        return (StatusCode::OK, String::new());
    }
    if query.hook_event == "Stop" && payload.fully_idle == Some(false) {
        return (StatusCode::OK, String::new());
    }
    if payload
        .root_conversation_id
        .as_ref()
        .is_some_and(|root| !root.is_empty() && payload.conversation_id.as_ref() != Some(root))
    {
        return (StatusCode::OK, String::new());
    }
    let agent_id = AgentId(query.agent_id.clone());
    match state.store.get_agent(&agent_id) {
        Ok(Some(agent)) if agent.kind != kind => return (StatusCode::OK, String::new()),
        Err(_) => return quiet_or(StatusCode::OK, r#"{"ok": false}"#),
        _ => {}
    }
    let Some(event) = parse_event(&query.hook_event, &payload) else {
        return quiet_or(StatusCode::OK, r#"{"ok": false}"#);
    };
    tracing::debug!(agent = %agent_id, event = ?event, "hook received");
    // A subagent's tool traffic reports the payload's cwd too, but that is
    // the Task's position, not the session's — an isolated subagent working
    // in a scratch checkout must never drag the row out from under the
    // conversation. Only foreground payloads carry a cwd onward.
    let cwd = payload.cwd().filter(|_| payload.subagent_id().is_none());
    let transcript_path = payload
        .transcript_path
        .clone()
        .filter(|p| !p.is_empty() && payload.subagent_id().is_none());
    let _ = state
        .tx
        .send(HookDelivery {
            agent_id: agent_id.clone(),
            event,
            session_id: payload.session_id(),
            cwd,
            transcript_path,
        })
        .await;

    if injectable && query.hook_event == "SessionStart" {
        // Only the claude and codex hooks hand this body to the model; pi and
        // agy drop it and need the card on the prompt.
        let reads_body = matches!(kind, AgentKind::Claude | AgentKind::Codex);
        let card = reads_body
            .then(|| current_card(&state.store, &agent_id))
            .flatten();
        let body = card
            .as_deref()
            .map(session_start_injection)
            .unwrap_or_default();
        // A start may follow a clear or a compaction, so nothing injected
        // before it counts.
        state.last_injected.lock().unwrap().insert(
            agent_id,
            LastInjected {
                card,
                ..Default::default()
            },
        );
        return (StatusCode::OK, body);
    }
    if let Some(inject) = inject.filter(|_| injectable) {
        // The titling instruction repeats while the session is untitled; the
        // pointers go in only when they differ from the last prompt's.
        let mut parts = Vec::new();
        if state
            .store
            .agent_auto_title_pending(&agent_id)
            .unwrap_or(false)
        {
            parts.push(AUTO_TITLE_INSTRUCTION.to_string());
        }
        let current = LastInjected::current(&state.store, &agent_id);
        let last = state
            .last_injected
            .lock()
            .unwrap()
            .insert(agent_id, current.clone())
            .unwrap_or_default();
        parts.extend(current.changed_since(last));
        let body = if parts.is_empty() {
            String::new()
        } else {
            inject(&parts)
        };
        return (StatusCode::OK, body);
    }
    (StatusCode::OK, r#"{"ok": true}"#.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use nebula_core::{Agent, AgentKind, AgentStatus, Project, ProjectId, Worktree, WorktreeId};

    /// Minimal raw HTTP/1.1 POST (Connection: close), so the real response
    /// body — what the hook one-liner pipes to the CLI's stdout — is under
    /// test, not a re-implementation of the handler's logic.
    async fn http_post(port: u16, path_query: &str, token: &str, body: &str) -> (u16, String) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        let req = format!(
            "POST {path_query} HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {token}\r\n\
             Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        s.write_all(req.as_bytes()).await.unwrap();
        let mut buf = Vec::new();
        s.read_to_end(&mut buf).await.unwrap();
        let text = String::from_utf8_lossy(&buf).to_string();
        let status: u16 = text.split_whitespace().nth(1).unwrap().parse().unwrap();
        let body = text
            .split_once("\r\n\r\n")
            .map(|(_, b)| b.to_string())
            .unwrap_or_default();
        (status, body)
    }

    fn seeded_store() -> Arc<Store> {
        seed(Store::open_in_memory().unwrap())
    }

    fn seed(store: Store) -> Arc<Store> {
        let store = Arc::new(store);
        store
            .insert_project(&Project {
                workspace_id: Default::default(),
                id: ProjectId("p1".into()),
                name: "p".into(),
                repo_path: "/tmp/p".into(),
                sort_order: 0,
                divider_after: false,
                divider_label: None,
                divider_before: false,
                divider_before_label: None,
                host: None,
            })
            .unwrap();
        store
            .insert_worktree(&Worktree {
                id: WorktreeId("w1".into()),
                project_id: ProjectId("p1".into()),
                path: "/tmp/p".into(),
                branch: "main".into(),
                is_main: true,
                created_from: None,
                pinned: false,
                for_branch: false,
                sort_order: 0,
            })
            .unwrap();
        let agent = |id: &str| Agent {
            id: AgentId(id.into()),
            worktree_id: WorktreeId("w1".into()),
            name: "agent-1".into(),
            status: AgentStatus::Fresh,
            archived: false,
            archived_at: 0,
            pinned: false,
            kind: AgentKind::Claude,
            model: None,
            effort: None,
            session_id: None,
            sort_order: 0,
            status_changed_at: 0,
            alive: false,
            branch: None,
            spawned_by: None,
            writer: false,
            card_id: None,
            role: None,
            dispatch_id: None,
            program_msg: None,
            code_mode_off: false,
        };
        store
            .insert_agent_for_spawn(&agent("pending"), true, None)
            .unwrap();
        store.insert_agent(&agent("titled")).unwrap();
        for (kind, id) in [
            (AgentKind::Antigravity, "agy"),
            (AgentKind::Codex, "codex"),
            (AgentKind::Cursor, "cursor"),
            (AgentKind::Pi, "pi"),
        ] {
            store
                .insert_agent_for_spawn(&Agent { kind, ..agent(id) }, true, None)
                .unwrap();
        }
        store
    }

    async fn recv_soon(rx: &mut tokio::sync::mpsc::Receiver<HookDelivery>) -> HookDelivery {
        tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
            .await
            .expect("a hook delivery")
            .unwrap()
    }

    #[tokio::test]
    async fn user_prompt_submit_injects_title_instruction_only_while_pending() {
        let store = seeded_store();
        let (env, mut rx) = start_hook_server(store.clone()).await.unwrap();
        let payload = r#"{"session_id":"s1"}"#;

        // Untitled session: the instruction rides the response body (and the
        // status delivery still flows).
        let (status, body) = http_post(
            env.port,
            "/api/hooks/claude?agentId=pending&hookEvent=UserPromptSubmit",
            &env.token,
            payload,
        )
        .await;
        assert_eq!(status, 200);
        // The instruction rides codex's strict JSON envelope, which claude
        // reads as the documented equivalent of bare text.
        assert_eq!(body, auto_title_injection());
        assert!(body.contains("hookSpecificOutput"), "envelope: {body}");
        assert!(body.contains("nebula rename"), "instruction: {body}");
        let delivery = rx.recv().await.unwrap();
        assert_eq!(delivery.agent_id.as_str(), "pending");
        assert_eq!(delivery.event, HookEvent::UserPromptSubmit);

        // Codex shares the injectable dialect.
        let (_, body) = http_post(
            env.port,
            "/api/hooks/codex?agentId=codex&hookEvent=UserPromptSubmit",
            &env.token,
            payload,
        )
        .await;
        assert_eq!(body, auto_title_injection());

        // Titled session: strictly empty — anything else would leak into
        // the model's context.
        let (status, body) = http_post(
            env.port,
            "/api/hooks/claude?agentId=titled&hookEvent=UserPromptSubmit",
            &env.token,
            payload,
        )
        .await;
        assert_eq!((status, body.as_str()), (200, ""));

        // Unknown agent (prewarm/stale env): same silence.
        let (_, body) = http_post(
            env.port,
            "/api/hooks/claude?agentId=ghost&hookEvent=UserPromptSubmit",
            &env.token,
            payload,
        )
        .await;
        assert_eq!(body, "");

        // Other events keep their diagnostic body (discarded by the hooks).
        let (_, body) = http_post(
            env.port,
            "/api/hooks/claude?agentId=pending&hookEvent=Stop",
            &env.token,
            payload,
        )
        .await;
        assert_eq!(body, r#"{"ok": true}"#);

        // Cursor's dialect can't inject — no instruction even while pending.
        let (_, body) = http_post(
            env.port,
            "/api/hooks/cursor?agentId=cursor&hookEvent=UserPromptSubmit",
            &env.token,
            payload,
        )
        .await;
        assert_eq!(body, r#"{"ok": true}"#);

        // Bad token on the injectable path: 401 and an EMPTY body, so a
        // misconfigured hook can't inject diagnostics as context.
        let (status, body) = http_post(
            env.port,
            "/api/hooks/claude?agentId=pending&hookEvent=UserPromptSubmit",
            "wrong-token",
            payload,
        )
        .await;
        assert_eq!((status, body.as_str()), (401, ""));
    }

    #[tokio::test]
    async fn antigravity_payloads_drive_a_turn_and_carry_injected_steps() {
        use crate::status::{AgentStatusMachine, Effect};
        let store = seeded_store();
        let (env, mut rx) = start_hook_server(store.clone()).await.unwrap();
        let post = |event: &'static str, body: &'static str| {
            let token = env.token.clone();
            async move {
                http_post(
                    env.port,
                    &format!("/api/hooks/antigravity?agentId=agy&hookEvent={event}"),
                    &token,
                    body,
                )
                .await
            }
        };
        let conversation = "f10f4382-10cb-4663-abfc-d3bfc069a0cf";

        post(
            "SessionStart",
            include_str!("fixtures/agy_session_start.json"),
        )
        .await;
        let (status, body) = post(
            "UserPromptSubmit",
            include_str!("fixtures/agy_pre_invocation_first.json"),
        )
        .await;
        assert_eq!(status, 200);
        let body: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(
            body["injectSteps"][0]["systemMessage"]["systemMessage"],
            AUTO_TITLE_INSTRUCTION
        );
        let (status, body) = post(
            "UserPromptSubmit",
            include_str!("fixtures/agy_pre_invocation_later.json"),
        )
        .await;
        assert_eq!((status, body.as_str()), (200, ""));
        post("Stop", include_str!("fixtures/agy_stop.json")).await;

        let mut machine =
            AgentStatusMachine::for_kind(AgentStatus::Fresh, None, AgentKind::Antigravity);
        let mut effects = Vec::new();
        let mut events = Vec::new();
        for _ in 0..3 {
            let d = rx.recv().await.unwrap();
            assert_eq!(d.session_id.as_deref(), Some(conversation));
            assert_eq!(d.cwd.as_deref(), Some("/work/repo"));
            events.push(d.event.clone());
            effects.extend(machine.handle(
                d.event,
                d.session_id.as_deref(),
                std::time::Instant::now(),
            ));
        }
        assert_eq!(
            events,
            vec![
                HookEvent::SessionStart { source: None },
                HookEvent::UserPromptSubmit,
                HookEvent::Stop
            ]
        );
        assert_eq!(
            effects,
            vec![
                Effect::SaveSessionId(conversation.into()),
                Effect::SetStatus(AgentStatus::Running),
                Effect::SetStatus(AgentStatus::Finished),
            ]
        );
    }

    #[tokio::test]
    async fn agy_run_inside_another_kinds_session_leaves_that_session_alone() {
        let store = seeded_store();
        let (env, mut rx) = start_hook_server(store.clone()).await.unwrap();
        let agy = |event: &'static str, body: &'static str| {
            let token = env.token.clone();
            async move {
                http_post(
                    env.port,
                    &format!("/api/hooks/antigravity?agentId=pending&hookEvent={event}"),
                    &token,
                    body,
                )
                .await
            }
        };

        agy(
            "SessionStart",
            include_str!("fixtures/agy_session_start.json"),
        )
        .await;
        let (status, body) = agy(
            "UserPromptSubmit",
            include_str!("fixtures/agy_pre_invocation_first.json"),
        )
        .await;
        assert_eq!((status, body.as_str()), (200, ""));
        agy("Stop", include_str!("fixtures/agy_stop.json")).await;
        http_post(
            env.port,
            "/api/hooks/claude?agentId=pending&hookEvent=Stop",
            &env.token,
            r#"{"session_id":"claude-own"}"#,
        )
        .await;

        let first = recv_soon(&mut rx).await;
        assert_eq!(
            (first.event, first.session_id.as_deref()),
            (HookEvent::Stop, Some("claude-own")),
            "a nested agy's hook reached the claude row"
        );
    }

    #[tokio::test]
    async fn nested_pi_hooks_leave_the_claude_turn_to_its_owner() {
        let (env, mut rx) = start_hook_server(seeded_store()).await.unwrap();
        for event in ["SessionStart", "UserPromptSubmit", "Stop"] {
            let (status, body) = http_post(
                env.port,
                &format!("/api/hooks/pi?agentId=pending&hookEvent={event}"),
                &env.token,
                r#"{"session_id":"nested","cwd":"/nested"}"#,
            )
            .await;
            assert_eq!(status, 200);
            if event != "Stop" {
                assert!(body.is_empty(), "nested Pi received context on {event}");
            }
        }
        http_post(
            env.port,
            "/api/hooks/claude?agentId=pending&hookEvent=Stop",
            &env.token,
            r#"{"session_id":"owner"}"#,
        )
        .await;
        let first = recv_soon(&mut rx).await;
        assert_eq!(
            (first.event, first.session_id.as_deref()),
            (HookEvent::Stop, Some("owner"))
        );

        let (status, body) = http_post(
            env.port,
            "/api/hooks/pi?agentId=pi&hookEvent=UserPromptSubmit",
            &env.token,
            r#"{"session_id":"pi-own"}"#,
        )
        .await;
        assert_eq!(status, 200);
        assert!(!body.is_empty(), "the Pi worker should receive context");
        let delivery = recv_soon(&mut rx).await;
        assert_eq!(
            (delivery.event, delivery.session_id.as_deref()),
            (HookEvent::UserPromptSubmit, Some("pi-own"))
        );
    }

    #[tokio::test]
    async fn agy_subagent_stop_leaves_the_main_turn_running() {
        use crate::status::{AgentStatusMachine, Effect};
        let store = seeded_store();
        let (env, mut rx) = start_hook_server(store.clone()).await.unwrap();
        let main = "f10f4382-10cb-4663-abfc-d3bfc069a0cf";
        for (event, body) in [
            (
                "SessionStart",
                include_str!("fixtures/agy_session_start.json"),
            ),
            (
                "UserPromptSubmit",
                include_str!("fixtures/agy_pre_invocation_first.json"),
            ),
            (
                "SessionStart",
                include_str!("fixtures/agy_subagent_session_start.json"),
            ),
            (
                "UserPromptSubmit",
                include_str!("fixtures/agy_subagent_pre_invocation_first.json"),
            ),
            ("Stop", include_str!("fixtures/agy_subagent_stop.json")),
            ("Stop", include_str!("fixtures/agy_stop.json")),
        ] {
            let (status, _) = http_post(
                env.port,
                &format!("/api/hooks/antigravity?agentId=agy&hookEvent={event}"),
                &env.token,
                body,
            )
            .await;
            assert_eq!(status, 200);
        }

        let mut machine =
            AgentStatusMachine::for_kind(AgentStatus::Fresh, None, AgentKind::Antigravity);
        let mut effects = Vec::new();
        let mut delivered = Vec::new();
        for _ in 0..3 {
            let d = recv_soon(&mut rx).await;
            delivered.push((d.event.clone(), d.session_id.clone()));
            effects.extend(machine.handle(
                d.event,
                d.session_id.as_deref(),
                std::time::Instant::now(),
            ));
        }
        assert_eq!(
            delivered,
            vec![
                (HookEvent::SessionStart { source: None }, Some(main.into())),
                (HookEvent::UserPromptSubmit, Some(main.into())),
                (HookEvent::Stop, Some(main.into())),
            ],
            "a subagent's hooks reached the worker's status"
        );
        assert!(rx.try_recv().is_err(), "a subagent hook was delivered");
        assert_eq!(
            effects,
            vec![
                Effect::SaveSessionId(main.into()),
                Effect::SetStatus(AgentStatus::Running),
                Effect::SetStatus(AgentStatus::Finished),
            ]
        );
    }

    #[tokio::test]
    async fn agy_main_conversation_with_its_own_or_an_empty_root_is_delivered() {
        let (env, mut rx) = start_hook_server(seeded_store()).await.unwrap();
        let main = "f10f4382-10cb-4663-abfc-d3bfc069a0cf";
        for root in [main, ""] {
            let mut body: serde_json::Value =
                serde_json::from_str(include_str!("fixtures/agy_stop.json")).unwrap();
            body["rootConversationId"] = root.into();
            http_post(
                env.port,
                "/api/hooks/antigravity?agentId=agy&hookEvent=Stop",
                &env.token,
                &body.to_string(),
            )
            .await;
            let d = recv_soon(&mut rx).await;
            assert_eq!(
                (d.event, d.session_id.as_deref()),
                (HookEvent::Stop, Some(main)),
                "rootConversationId {root:?} dropped the main conversation's Stop"
            );
        }
    }

    #[tokio::test]
    async fn agy_stop_with_background_work_running_does_not_end_the_turn() {
        let store = seeded_store();
        let (env, mut rx) = start_hook_server(store.clone()).await.unwrap();
        let busy_stop = include_str!("fixtures/agy_stop.json")
            .replace(r#""fullyIdle": true"#, r#""fullyIdle": false"#);
        assert_ne!(busy_stop, include_str!("fixtures/agy_stop.json"));
        for (event, body) in [
            ("Stop", busy_stop.as_str()),
            ("Stop", include_str!("fixtures/agy_stop.json")),
        ] {
            http_post(
                env.port,
                &format!("/api/hooks/antigravity?agentId=agy&hookEvent={event}"),
                &env.token,
                body,
            )
            .await;
        }

        assert_eq!(recv_soon(&mut rx).await.event, HookEvent::Stop);
        assert!(
            rx.try_recv().is_err(),
            "the Stop with background work still running was delivered"
        );
    }

    #[tokio::test]
    async fn code_mode_poll_event_prompt_is_answered_empty_and_not_delivered() {
        let store = seeded_store();
        let (env, mut rx) = start_hook_server(store.clone()).await.unwrap();

        let (status, body) = http_post(
            env.port,
            "/api/hooks/claude?agentId=pending&hookEvent=UserPromptSubmit",
            &env.token,
            r#"{"session_id":"s1","source":"poll_event"}"#,
        )
        .await;
        assert_eq!((status, body.as_str()), (200, ""));

        http_post(
            env.port,
            "/api/hooks/claude?agentId=pending&hookEvent=Stop",
            &env.token,
            r#"{"session_id":"s1"}"#,
        )
        .await;
        let first = rx.recv().await.unwrap();
        assert_eq!(first.event, HookEvent::Stop, "poll_event was delivered");

        let (_, body) = http_post(
            env.port,
            "/api/hooks/claude?agentId=pending&hookEvent=UserPromptSubmit",
            &env.token,
            r#"{"session_id":"s1","source":"user"}"#,
        )
        .await;
        assert_eq!(body, auto_title_injection());
        assert_eq!(rx.recv().await.unwrap().event, HookEvent::UserPromptSubmit);
    }

    /// The shared-checkout pointer rides UserPromptSubmit while another
    /// unarchived session on the same worktree has run; fresh and archived
    /// siblings stay silent.
    #[tokio::test]
    async fn user_prompt_submit_injects_siblings_pointer_when_shared() {
        let store = seeded_store();
        let (env, _rx) = start_hook_server(store.clone()).await.unwrap();
        let payload = r#"{"session_id":"s1"}"#;
        let post = |port, token: String| async move {
            http_post(
                port,
                "/api/hooks/claude?agentId=titled&hookEvent=UserPromptSubmit",
                &token,
                payload,
            )
            .await
        };

        // Sibling still fresh: silence — it has produced no changes yet.
        let (_, body) = post(env.port, env.token.clone()).await;
        assert_eq!(body, "");

        // Sibling has run: the pointer appears.
        store
            .set_agent_status(&AgentId("pending".into()), AgentStatus::Running)
            .unwrap();
        let (status, body) = post(env.port, env.token.clone()).await;
        assert_eq!(status, 200);
        assert_eq!(body, context_injection(&[siblings_instruction(1)]));
        assert!(body.contains("nebula agent list"), "cli pointer: {body}");

        // Archived sibling: silence again.
        store
            .set_agent_archived(&AgentId("pending".into()), true)
            .unwrap();
        let (_, body) = post(env.port, env.token.clone()).await;
        assert_eq!(body, "");
    }

    fn add_card(store: &Store, title: &str) -> nebula_core::board::Card {
        use nebula_core::board::{Author, BoardOp, BoardResult, CardDraft, Stage};
        let draft = CardDraft {
            id: nebula_core::TodoId::generate(),
            title: title.into(),
            project: Some("p".into()),
            stage: Stage::Backlog,
            proposed: false,
            created_by: Author {
                host: "here".into(),
                agent: None,
                name: "user".into(),
            },
            checkout: None,
        };
        let Ok(BoardResult::Card(card)) =
            crate::board::serve(store, &Default::default(), BoardOp::AddCard(draft))
        else {
            panic!("the local board added no card");
        };
        card
    }

    fn insert_carded(store: &Store, id: &str, card: &nebula_core::TodoId) {
        let titled = store.get_agent(&AgentId("titled".into())).unwrap().unwrap();
        store
            .insert_agent(&Agent {
                id: AgentId(id.into()),
                card_id: Some(card.clone()),
                ..titled
            })
            .unwrap();
    }

    async fn hook(env: &HookEnv, agent: &str, event: &str) -> String {
        http_post(
            env.port,
            &format!("/api/hooks/claude?agentId={agent}&hookEvent={event}"),
            &env.token,
            r#"{"session_id":"s1"}"#,
        )
        .await
        .1
    }

    #[tokio::test]
    async fn hook_card_pointer() {
        let store = seeded_store();
        let (env, _rx) = start_hook_server(store.clone()).await.unwrap();
        let card = add_card(&store, "Keep verification results");
        let far_card = nebula_core::TodoId::generate();
        insert_carded(&store, "carded", &card.id);
        insert_carded(&store, "far", &far_card);

        let carded = hook(&env, "carded", "UserPromptSubmit").await;
        assert!(carded.contains("nebula todo show '#1'"), "{carded}");
        assert!(carded.contains("nebula todo note '#1'"), "{carded}");
        assert!(carded.contains("Keep verification results"), "{carded}");
        let far = hook(&env, "far", "UserPromptSubmit").await;
        assert!(
            far.contains(&format!("nebula todo show '{far_card}'")),
            "{far}"
        );
        assert!(
            far.contains(&format!("nebula todo note '{far_card}'")),
            "{far}"
        );
        assert_eq!(
            hook(&env, "titled", "UserPromptSubmit").await,
            "",
            "an uncarded session gets no pointer"
        );

        let started: serde_json::Value =
            serde_json::from_str(&hook(&env, "carded", "SessionStart").await).unwrap();
        assert_eq!(
            started["hookSpecificOutput"]["hookEventName"],
            "SessionStart"
        );
        let context = started["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap();
        assert!(
            context.contains("card #1 \"Keep verification results\""),
            "{context}"
        );
        assert!(context.contains("nebula todo show '#1'"), "{context}");
        assert_eq!(
            hook(&env, "titled", "SessionStart").await,
            "",
            "an uncarded session starts with no pointer"
        );
    }

    #[tokio::test]
    async fn hook_card_pointer_reads_past_a_held_write_lock() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nebula.db");
        let store = seed(Store::open(&path).unwrap());
        let card = add_card(&store, "Keep verification results");
        insert_carded(&store, "carded", &card.id);
        let (env, _rx) = start_hook_server(store.clone()).await.unwrap();
        let writer = rusqlite::Connection::open(&path).unwrap();
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();

        let carded = hook(&env, "carded", "UserPromptSubmit").await;
        writer.execute_batch("ROLLBACK").unwrap();
        assert!(carded.contains("nebula todo show '#1'"), "{carded}");
    }

    #[test]
    fn twin_instruction_counts_sessions_per_checkout() {
        let one = twin_instruction("findl", "p", &[("main".into(), 1)]);
        assert!(one.contains("twin on findl (p@findl)"), "{one}");
        assert!(
            one.contains("Its checkouts: main (1 running session)."),
            "{one}"
        );
        assert!(one.contains("nebula sync --status"), "{one}");
        assert!(one.contains("hybrid-work skill"), "{one}");
        let many = twin_instruction("findl", "p", &[("main".into(), 2), ("fix-login".into(), 0)]);
        assert!(
            many.contains("Its checkouts: main (2 running sessions), fix-login (no sessions)."),
            "{many}"
        );
        let none = twin_instruction("findl", "p", &[]);
        assert!(
            none.contains("twin on findl (p@findl). Work there"),
            "{none}"
        );
    }

    fn add_sibling(store: &Store, id: &str) {
        let titled = store.get_agent(&AgentId("titled".into())).unwrap().unwrap();
        store
            .insert_agent(&Agent {
                id: AgentId(id.into()),
                status: AgentStatus::Running,
                ..titled
            })
            .unwrap();
    }

    fn add_twin_project(store: &Store) {
        store
            .insert_project(&Project {
                workspace_id: Default::default(),
                id: ProjectId("t1".into()),
                name: "p".into(),
                repo_path: "/home/me/p".into(),
                sort_order: 1,
                divider_after: false,
                divider_label: None,
                divider_before: false,
                divider_before_label: None,
                host: Some("findl".into()),
            })
            .unwrap();
    }

    fn add_twin_checkout(store: &Store) {
        store
            .insert_worktree(&Worktree {
                id: WorktreeId("tw1".into()),
                project_id: ProjectId("t1".into()),
                path: "/home/me/p".into(),
                branch: "main".into(),
                is_main: true,
                created_from: None,
                pinned: false,
                for_branch: false,
                sort_order: 0,
            })
            .unwrap();
    }

    fn add_twin_session(store: &Store) {
        let titled = store.get_agent(&AgentId("titled".into())).unwrap().unwrap();
        store
            .insert_agent(&Agent {
                id: AgentId("remote".into()),
                worktree_id: WorktreeId("tw1".into()),
                status: AgentStatus::Running,
                ..titled
            })
            .unwrap();
    }

    #[tokio::test]
    async fn an_unchanged_prompt_repeats_no_pointer() {
        let store = seeded_store();
        let card = add_card(&store, "Keep verification results");
        insert_carded(&store, "carded", &card.id);
        add_sibling(&store, "sibling");
        add_twin_project(&store);
        add_twin_checkout(&store);
        add_twin_session(&store);
        let (env, _rx) = start_hook_server(store.clone()).await.unwrap();

        assert_eq!(
            hook(&env, "carded", "UserPromptSubmit").await,
            context_injection(&[
                card_instruction("#1", Some("Keep verification results")),
                siblings_instruction(1),
                twin_instruction("findl", "p", &[("main".into(), 1)]),
            ])
        );
        assert_eq!(hook(&env, "carded", "UserPromptSubmit").await, "");
    }

    #[tokio::test]
    async fn the_title_instruction_repeats_without_the_pointers() {
        let store = seeded_store();
        add_sibling(&store, "sibling");
        let (env, _rx) = start_hook_server(store.clone()).await.unwrap();

        assert_eq!(
            hook(&env, "pending", "UserPromptSubmit").await,
            context_injection(&[AUTO_TITLE_INSTRUCTION.into(), siblings_instruction(1)])
        );
        assert_eq!(
            hook(&env, "pending", "UserPromptSubmit").await,
            auto_title_injection()
        );
    }

    #[tokio::test]
    async fn a_changed_sibling_count_is_injected_again() {
        let store = seeded_store();
        let (env, _rx) = start_hook_server(store.clone()).await.unwrap();
        let archive = |id: &str, archived| {
            store
                .set_agent_archived(&AgentId(id.into()), archived)
                .unwrap()
        };
        let pointer = |others| context_injection(&[siblings_instruction(others)]);

        add_sibling(&store, "a");
        assert_eq!(hook(&env, "titled", "UserPromptSubmit").await, pointer(1));
        add_sibling(&store, "b");
        assert_eq!(hook(&env, "titled", "UserPromptSubmit").await, pointer(2));
        assert_eq!(hook(&env, "titled", "UserPromptSubmit").await, "");

        archive("a", true);
        archive("b", true);
        assert_eq!(hook(&env, "titled", "UserPromptSubmit").await, "");
        archive("a", false);
        assert_eq!(hook(&env, "titled", "UserPromptSubmit").await, pointer(1));
    }

    #[tokio::test]
    async fn twin_pointer_waits_for_a_running_session_and_is_sent_once() {
        let store = seeded_store();
        let (env, _rx) = start_hook_server(store.clone()).await.unwrap();

        add_twin_project(&store);
        assert_eq!(hook(&env, "titled", "UserPromptSubmit").await, "");
        add_twin_checkout(&store);
        assert_eq!(hook(&env, "titled", "UserPromptSubmit").await, "");

        add_twin_session(&store);
        assert_eq!(
            hook(&env, "titled", "UserPromptSubmit").await,
            context_injection(&[twin_instruction("findl", "p", &[("main".into(), 1)])])
        );
        assert_eq!(hook(&env, "titled", "UserPromptSubmit").await, "");
    }

    #[tokio::test]
    async fn session_start_card_is_not_repeated_on_the_first_prompt() {
        let store = seeded_store();
        let card = add_card(&store, "Keep verification results");
        insert_carded(&store, "carded", &card.id);
        let (env, _rx) = start_hook_server(store.clone()).await.unwrap();

        let started = hook(&env, "carded", "SessionStart").await;
        assert!(started.contains("nebula todo show '#1'"), "{started}");
        assert_eq!(hook(&env, "carded", "UserPromptSubmit").await, "");
    }

    #[tokio::test]
    async fn session_start_forgets_the_pointers_of_the_context_before_it() {
        let store = seeded_store();
        add_sibling(&store, "sibling");
        let (env, _rx) = start_hook_server(store.clone()).await.unwrap();
        let pointer = context_injection(&[siblings_instruction(1)]);

        assert_eq!(hook(&env, "titled", "UserPromptSubmit").await, pointer);
        assert_eq!(hook(&env, "titled", "SessionStart").await, "");
        assert_eq!(hook(&env, "titled", "UserPromptSubmit").await, pointer);
    }

    #[tokio::test]
    async fn clis_that_drop_the_session_start_body_get_the_card_on_the_prompt() {
        let store = seeded_store();
        let card = add_card(&store, "Keep verification results");
        let titled = store.get_agent(&AgentId("titled".into())).unwrap().unwrap();
        let (env, _rx) = start_hook_server(store.clone()).await.unwrap();

        for kind in [AgentKind::Pi, AgentKind::Antigravity] {
            let id = format!("carded-{}", kind.as_str());
            store
                .insert_agent(&Agent {
                    id: AgentId(id.clone()),
                    kind,
                    card_id: Some(card.id.clone()),
                    ..titled.clone()
                })
                .unwrap();
            let post = |event: &'static str| {
                let path = format!(
                    "/api/hooks/{}?agentId={id}&hookEvent={event}",
                    kind.as_str()
                );
                let env = env.clone();
                async move { http_post(env.port, &path, &env.token, "{}").await.1 }
            };
            assert_eq!(post("SessionStart").await, "");
            let prompt = post("UserPromptSubmit").await;
            assert!(prompt.contains("nebula todo show '#1'"), "{prompt}");
            assert_eq!(post("UserPromptSubmit").await, "");
        }
    }

    /// The twin pointer rides UserPromptSubmit for an agent whose project
    /// has a same-named project on a host; it lists the host's checkouts
    /// with their unarchived session counts. An untwinned project's agent
    /// gets nothing.
    #[tokio::test]
    async fn user_prompt_submit_injects_twin_pointer_when_twinned() {
        let store = seeded_store();
        let (env, _rx) = start_hook_server(store.clone()).await.unwrap();
        let payload = r#"{"session_id":"s1"}"#;
        let post = |port, token: String, agent: &'static str| async move {
            http_post(
                port,
                &format!("/api/hooks/claude?agentId={agent}&hookEvent=UserPromptSubmit"),
                &token,
                payload,
            )
            .await
        };

        // No twin yet: silence.
        let (_, body) = post(env.port, env.token.clone(), "titled").await;
        assert_eq!(body, "");

        // The twin: same name, same workspace, on findl, with two mirrored
        // checkouts — main carries one live and one archived session.
        add_twin_project(&store);
        let worktree = |id: &str, branch: &str, is_main: bool| Worktree {
            id: WorktreeId(id.into()),
            project_id: ProjectId("t1".into()),
            path: format!("/home/me/p-{branch}").into(),
            branch: branch.into(),
            is_main,
            created_from: None,
            pinned: false,
            for_branch: false,
            sort_order: 0,
        };
        store
            .insert_worktree(&worktree("tw1", "main", true))
            .unwrap();
        store
            .insert_worktree(&worktree("tw2", "fix-login", false))
            .unwrap();
        let remote_agent = |id: &str, wt: &str, archived: bool| Agent {
            id: AgentId(id.into()),
            worktree_id: WorktreeId(wt.into()),
            name: "remote".into(),
            status: AgentStatus::Running,
            archived,
            archived_at: 0,
            pinned: false,
            kind: AgentKind::Claude,
            model: None,
            effort: None,
            session_id: None,
            sort_order: 0,
            status_changed_at: 0,
            alive: true,
            branch: None,
            spawned_by: None,
            writer: false,
            card_id: None,
            role: None,
            dispatch_id: None,
            program_msg: None,
            code_mode_off: false,
        };
        store
            .insert_agent(&remote_agent("r1", "tw1", false))
            .unwrap();
        store
            .insert_agent(&remote_agent("r2", "tw1", true))
            .unwrap();

        let (status, body) = post(env.port, env.token.clone(), "titled").await;
        assert_eq!(status, 200);
        assert_eq!(
            body,
            context_injection(&[twin_instruction(
                "findl",
                "p",
                &[("main".into(), 1), ("fix-login".into(), 0)]
            )])
        );
        assert!(body.contains("nebula sync"), "cli pointer: {body}");

        // An agent on an untwinned project stays silent.
        store
            .insert_project(&Project {
                workspace_id: Default::default(),
                id: ProjectId("q1".into()),
                name: "q".into(),
                repo_path: "/tmp/q".into(),
                sort_order: 2,
                divider_after: false,
                divider_label: None,
                divider_before: false,
                divider_before_label: None,
                host: None,
            })
            .unwrap();
        store
            .insert_worktree(&Worktree {
                id: WorktreeId("qw1".into()),
                project_id: ProjectId("q1".into()),
                path: "/tmp/q".into(),
                branch: "main".into(),
                is_main: true,
                created_from: None,
                pinned: false,
                for_branch: false,
                sort_order: 0,
            })
            .unwrap();
        store
            .insert_agent(&Agent {
                worktree_id: WorktreeId("qw1".into()),
                ..remote_agent("lonely", "qw1", false)
            })
            .unwrap();
        let (_, body) = post(env.port, env.token.clone(), "lonely").await;
        assert_eq!(body, "");

        // The host's own agent sees nothing new: its project is the local
        // one there, and the laptop is not in its tree.
        let (_, body) = post(env.port, env.token.clone(), "r1").await;
        assert_eq!(body, "");
    }

    #[tokio::test]
    async fn bash_tool_use_carries_cwd_but_subagent_traffic_does_not() {
        let store = seeded_store();
        let (env, mut rx) = start_hook_server(store).await.unwrap();

        // The mid-turn position signal: a Bash call that just `cd`ed into a
        // fresh worktree, long before the turn's Stop.
        let (status, _) = http_post(
            env.port,
            "/api/hooks/claude?agentId=titled&hookEvent=PostToolUse",
            &env.token,
            r#"{"session_id":"s1","tool_name":"Bash","cwd":"/w/feat"}"#,
        )
        .await;
        assert_eq!(status, 200);
        let delivery = rx.recv().await.unwrap();
        assert_eq!(delivery.cwd.as_deref(), Some("/w/feat"));
        assert_eq!(
            delivery.event,
            HookEvent::PostToolUse {
                tool_name: Some("Bash".into())
            }
        );

        // Same event from a Task subagent (claude stamps `agent_id` on
        // subagent tool traffic): the status delivery still flows, but the
        // cwd is dropped so an isolated subagent can't re-home the row.
        let (status, _) = http_post(
            env.port,
            "/api/hooks/claude?agentId=titled&hookEvent=PostToolUse",
            &env.token,
            r#"{"session_id":"s1","tool_name":"Bash","cwd":"/w/scratch","agent_id":"sub-1"}"#,
        )
        .await;
        assert_eq!(status, 200);
        let delivery = rx.recv().await.unwrap();
        assert!(delivery.cwd.is_none(), "subagent cwd: {:?}", delivery.cwd);
    }

    #[test]
    fn payload_parses_cwd_and_tolerates_unknown_fields() {
        let payload: HookPayload = serde_json::from_str(
            r#"{"session_id":"s1","cwd":"/w/feat","transcript_path":"/x.jsonl","novel":1}"#,
        )
        .unwrap();
        assert_eq!(payload.cwd.as_deref(), Some("/w/feat"));
        assert_eq!(payload.session_id.as_deref(), Some("s1"));
        // Absent cwd stays None (codex/cursor payloads may not send it).
        let payload: HookPayload = serde_json::from_str(r#"{"session_id":"s1"}"#).unwrap();
        assert!(payload.cwd.is_none());
    }

    #[test]
    fn cursor_payload_aliases_map_to_claude_fields() {
        // Real cursor-agent payload shape: conversation_id + workspace_roots,
        // no cwd; session_id happens to be present too but the aliases must
        // carry the day when it is not.
        let payload: HookPayload = serde_json::from_str(
            r#"{"conversation_id":"c1","workspace_roots":["/w/feat","/w/extra"],
                "hook_event_name":"stop","status":"completed"}"#,
        )
        .unwrap();
        assert_eq!(payload.session_id().as_deref(), Some("c1"));
        assert_eq!(payload.cwd().as_deref(), Some("/w/feat"));
        // Explicit session_id wins over the alias.
        let payload: HookPayload =
            serde_json::from_str(r#"{"session_id":"s1","conversation_id":"c1"}"#).unwrap();
        assert_eq!(payload.session_id().as_deref(), Some("s1"));
        // subagent_id alias feeds the SubagentStart/Stop events.
        let payload: HookPayload =
            serde_json::from_str(r#"{"subagent_id":"sub-1","conversation_id":"c1"}"#).unwrap();
        assert_eq!(payload.subagent_id().as_deref(), Some("sub-1"));
        match parse_event("SubagentStart", &payload) {
            Some(HookEvent::SubagentStart { subagent_id }) => {
                assert_eq!(subagent_id.as_deref(), Some("sub-1"));
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }
}
