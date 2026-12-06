//! The PROJECTS header's switch for one local oMLX model: OFF unloads it
//! from oMLX, ON loads it under oMLX's own memory guard. Every state the
//! chip shows is what oMLX's admin API reported; nothing here starts or stops
//! the server, and Pi sessions are never touched.
//!
//! All file and network work runs off the UI loop ([run]). The admin key is
//! read from oMLX's settings inside that job, sent only to 127.0.0.1, and
//! never stored or logged. Only an explicit ON may start a stopped oMLX
//! (`omlx-cli start`); polling just reads.

use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde::Deserialize;

use crate::config::{env_var, PiNamedModel};

/// A Pi registry model served by the local oMLX.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    /// Pi-qualified, as `local_model` stores it (`omlx/<id>`).
    pub model: String,
    /// The id oMLX knows it by.
    pub id: String,
    pub label: String,
}

impl Target {
    /// The switch's text: the registry name's first word ("Qwen3.8").
    pub fn short(&self) -> &str {
        self.label.split_whitespace().next().unwrap_or(&self.id)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Power {
    /// Nothing answers on oMLX's port.
    Offline,
    Off,
    Loading,
    On,
    /// oMLX accepted the unload and is still letting go of the model.
    Unloading,
    /// OFF was refused: the model is serving a prompt. Only an unload's
    /// answer; [Switch::land] keeps the chip ON.
    Answering,
    Failed(String),
}

/// What the switch controls. `None` (no oMLX model in Pi's registry, or
/// no oMLX install) draws no chip; `Several` asks once which one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pick {
    None,
    One(Target),
    Several(Vec<Target>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    pub pick: Pick,
    /// Set only for `Pick::One`.
    pub power: Option<Power>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Job {
    Status,
    Load,
    Unload,
}

/// Status polls while the model is changing state, and while idle.
const POLL_BUSY: Duration = Duration::from_secs(2);
const POLL_IDLE: Duration = Duration::from_secs(10);
/// How long a 202 unload keeps showing "unloading" while oMLX still
/// reports the model loaded.
const UNLOAD_GRACE: Duration = Duration::from_secs(120);

/// The UI side: the last snapshot, the action in flight, and the poll clock.
#[derive(Debug, Default)]
pub struct Switch {
    /// None until the first status answer: no chip before oMLX was asked.
    pub snapshot: Option<Snapshot>,
    pub action: Option<Job>,
    pub polling: bool,
    pub next_poll: Option<Instant>,
    unloading_until: Option<Instant>,
    /// A poll landed during the load in flight, so the chip shows oMLX's
    /// answer instead of a blind LOADING.
    load_polled: bool,
    pub tx: Option<tokio::sync::mpsc::UnboundedSender<(Job, Snapshot)>>,
}

impl Switch {
    /// The power the chip shows: an action in flight wins over the snapshot.
    pub fn shown(&self) -> Option<Power> {
        match self.action {
            Some(Job::Load) if self.load_polled => self.snapshot.as_ref()?.power.clone(),
            Some(Job::Load) => Some(Power::Loading),
            Some(Job::Unload) => Some(Power::Unloading),
            _ => self.snapshot.as_ref()?.power.clone(),
        }
    }

    pub fn target(&self) -> Option<&Target> {
        match &self.snapshot.as_ref()?.pick {
            Pick::One(t) => Some(t),
            _ => None,
        }
    }

    /// Polls keep running through a load, which can take minutes.
    pub fn poll_due(&self, now: Instant) -> bool {
        self.action != Some(Job::Unload) && !self.polling && self.next_poll.is_none_or(|t| now >= t)
    }

    /// Mark `job` as running.
    pub fn start(&mut self, job: Job) {
        match job {
            Job::Status => self.polling = true,
            _ => {
                self.action = Some(job);
                self.load_polled = false;
            }
        }
    }

    /// Land a job's answer; returns the flash an action's outcome earns.
    pub fn land(&mut self, job: Job, mut snap: Snapshot, now: Instant) -> Option<String> {
        if job == Job::Status {
            self.polling = false;
            if self.action == Some(Job::Load) {
                // OFF may predate oMLX taking the load; anything else is news.
                if snap.power != Some(Power::Off) {
                    self.load_polled = true;
                    self.next_poll = Some(now + POLL_BUSY);
                    self.snapshot = Some(snap);
                }
                return None;
            }
            if self.action.is_some() {
                // A poll that raced an action describes the world before it.
                return None;
            }
            if snap.power == Some(Power::On) && self.unloading_until.is_some_and(|t| now < t) {
                snap.power = Some(Power::Unloading);
            }
        } else {
            self.action = None;
        }
        let answering = snap.power == Some(Power::Answering);
        if answering {
            snap.power = Some(Power::On);
        }
        self.unloading_until = match (&snap.power, job) {
            (Some(Power::Unloading), Job::Unload) => Some(now + UNLOAD_GRACE),
            (Some(Power::Unloading), Job::Status) => self.unloading_until,
            _ => None,
        };
        let busy = matches!(snap.power, Some(Power::Loading | Power::Unloading));
        self.next_poll = Some(now + if busy { POLL_BUSY } else { POLL_IDLE });
        let flash = match (&snap.pick, &snap.power, job) {
            (_, _, Job::Status) => None,
            (Pick::One(t), _, Job::Unload) if answering => {
                format!("{} is answering; click OFF after it finishes", t.short()).into()
            }
            (Pick::One(t), Some(Power::Loading), Job::Unload) => Some(still_loading(t.short())),
            (Pick::One(t), Some(p), _) => Some(match p {
                Power::On => format!("{} on", t.short()),
                Power::Off => format!("{} off, memory freed", t.short()),
                Power::Loading => format!("{} is loading", t.short()),
                Power::Unloading => format!(
                    "{}: a request that started just now was stopped; unloading",
                    t.short()
                ),
                Power::Answering => unreachable!("land turns it into On"),
                Power::Offline => "oMLX is not running".to_string(),
                Power::Failed(why) => format!("{}: {why}", t.short()),
            }),
            _ => None,
        };
        self.snapshot = Some(snap);
        flash
    }
}

/// The answer to OFF while the model loads: oMLX refuses to unload it then.
pub fn still_loading(short: &str) -> String {
    format!("{short} is still loading; click OFF when ON")
}

/// Which registry model the switch drives: the configured one when oMLX
/// serves it, else the only oMLX model, else a choice.
pub fn pick(models: &[PiNamedModel], port: u16, configured: &str) -> Pick {
    let local: Vec<Target> = models
        .iter()
        .filter(|m| m.base_url.as_deref().and_then(loopback_port) == Some(port))
        .map(|m| Target {
            model: m.model.clone(),
            id: m.id.clone(),
            label: m.label.clone(),
        })
        .collect();
    if let Some(t) = local.iter().find(|t| t.model == configured) {
        return Pick::One(t.clone());
    }
    match local.len() {
        0 => Pick::None,
        1 => Pick::One(local[0].clone()),
        _ => Pick::Several(local),
    }
}

/// The port of an `http://` URL on this machine; None for any other host.
fn loopback_port(url: &str) -> Option<u16> {
    let rest = url.strip_prefix("http://")?;
    let authority = rest.split('/').next()?;
    let (host, port) = match authority.strip_prefix('[') {
        Some(v6) => {
            let (host, after) = v6.split_once(']')?;
            (host, after.strip_prefix(':'))
        }
        None => match authority.rsplit_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (authority, None),
        },
    };
    if !matches!(host, "127.0.0.1" | "localhost" | "::1") {
        return None;
    }
    match port {
        Some(p) => p.parse().ok(),
        None => Some(80),
    }
}

#[derive(Deserialize, Default)]
struct OmlxSettings {
    #[serde(default)]
    server: OmlxServer,
    #[serde(default)]
    auth: OmlxAuth,
}

#[derive(Deserialize, Default)]
struct OmlxServer {
    port: Option<u16>,
}

#[derive(Deserialize, Default)]
struct OmlxAuth {
    api_key: Option<String>,
}

/// oMLX's data dir: the app's `base-path` bootstrap, else `~/.omlx`.
fn omlx_base() -> Option<PathBuf> {
    let home = PathBuf::from(env_var("HOME")?);
    let bootstrap = home.join("Library/Application Support/oMLX/base-path");
    if let Ok(text) = std::fs::read_to_string(bootstrap) {
        let line = text.lines().next().unwrap_or("").trim();
        if !line.is_empty() {
            return Some(PathBuf::from(line));
        }
    }
    Some(home.join(".omlx"))
}

/// The app-managed CLI that starts oMLX in the background.
/// `NEBULA_OMLX_CLI` overrides it; tests get no default, so none can start
/// the real server.
fn omlx_cli() -> Option<String> {
    let configured = env_var("NEBULA_OMLX_CLI");
    #[cfg(not(test))]
    let configured =
        configured.or_else(|| Some("/Applications/oMLX.app/Contents/MacOS/omlx-cli".into()));
    configured
}

/// `omlx-cli start`, which waits (up to 35 s) for the server to answer.
async fn cold_start() -> bool {
    let Some(cli) = omlx_cli() else {
        return false;
    };
    let status = tokio::process::Command::new(cli)
        .args(["start", "--timeout", "35"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .status();
    matches!(
        tokio::time::timeout(Duration::from_secs(60), status).await,
        Ok(Ok(s)) if s.success()
    )
}

/// One job: resolve the target, then ask or tell oMLX. Spawn it off the UI
/// loop.
pub async fn run(job: Job, configured: &str) -> Snapshot {
    let nothing = Snapshot {
        pick: Pick::None,
        power: None,
    };
    let Some(base) = omlx_base() else {
        return nothing;
    };
    let Ok(text) = std::fs::read_to_string(base.join("settings.json")) else {
        return nothing;
    };
    let settings: OmlxSettings = serde_json::from_str(&text).unwrap_or_default();
    let port = settings.server.port.unwrap_or(8000);
    let pick = pick(&crate::config::pi_named_models(), port, configured);
    let Pick::One(target) = &pick else {
        return Snapshot { pick, power: None };
    };
    let admin = Admin {
        port,
        key: settings.auth.api_key.unwrap_or_default(),
    };
    let power = match job {
        Job::Status => admin.status(&target.id).await,
        Job::Load => admin.load(&target.id).await,
        Job::Unload => admin.unload(&target.id).await,
    };
    Snapshot {
        pick,
        power: Some(power),
    }
}

struct Admin {
    port: u16,
    key: String,
}

/// Why an exchange produced no response.
enum Net {
    /// Nothing listens on the port.
    Down,
    /// Connected, but no answer in time.
    Slow,
}

#[derive(Deserialize)]
struct ModelList<M = ModelState> {
    #[serde(default = "Vec::new")]
    models: Vec<M>,
}

#[derive(Deserialize)]
struct Activity {
    active_models: ModelList<Busy>,
}

#[derive(Deserialize)]
struct Busy {
    id: String,
    #[serde(default)]
    is_loading: bool,
    #[serde(default)]
    active_requests: u64,
    #[serde(default)]
    waiting_requests: u64,
}

#[derive(Deserialize)]
struct ModelState {
    id: String,
    #[serde(default)]
    loaded: bool,
    #[serde(default)]
    is_loading: bool,
}

fn too_slow() -> Power {
    Power::Failed("oMLX did not answer in time".into())
}

impl Admin {
    async fn status(&self, id: &str) -> Power {
        let (code, body) = match self
            .call("GET", "/admin/api/models", Duration::from_secs(5))
            .await
        {
            Ok(answer) => answer,
            Err(Net::Down) => return Power::Offline,
            Err(Net::Slow) => return too_slow(),
        };
        match code {
            200 => match serde_json::from_slice::<ModelList>(&body) {
                Ok(list) => match list.models.iter().find(|m| m.id == id) {
                    Some(m) if m.is_loading => Power::Loading,
                    Some(m) if m.loaded => Power::On,
                    Some(_) => Power::Off,
                    None => Power::Failed("oMLX does not list this model".into()),
                },
                Err(_) => Power::Failed("unreadable oMLX model list".into()),
            },
            503 => Power::Offline,
            _ => refused(code, &body),
        }
    }

    /// Load under oMLX's memory guard; a stopped oMLX is started first,
    /// since ON is the explicit ask for this model to run.
    async fn load(&self, id: &str) -> Power {
        let path = format!("/admin/api/models/{}/load", encode(id));
        // A cold load of a large model takes a while; oMLX answers when done.
        let wait = Duration::from_secs(600);
        let mut answer = self.call("POST", &path, wait).await;
        if matches!(answer, Err(Net::Down)) {
            if !cold_start().await {
                return Power::Offline;
            }
            for _ in 0..20 {
                answer = self.call("POST", &path, wait).await;
                if !matches!(answer, Err(Net::Down)) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        }
        let (code, body) = match answer {
            Ok(answer) => answer,
            Err(Net::Down) => return Power::Offline,
            Err(Net::Slow) => return too_slow(),
        };
        match code {
            200 => self.status(id).await,
            409 => Power::Loading,
            507 => Power::Failed("does not fit in memory right now".into()),
            _ => refused(code, &body),
        }
    }

    /// What the model is doing right now: oMLX's unload aborts every
    /// running request, so OFF must not reach it while one runs. None means
    /// idle; an unreadable answer refuses too.
    async fn busy(&self, id: &str) -> Option<Power> {
        let (code, body) = match self
            .call("GET", "/admin/api/activity", Duration::from_secs(5))
            .await
        {
            Ok(answer) => answer,
            Err(Net::Down) => return Some(Power::Offline),
            Err(Net::Slow) => return Some(too_slow()),
        };
        if code != 200 {
            return Some(refused(code, &body));
        }
        let Ok(activity) = serde_json::from_slice::<Activity>(&body) else {
            return Some(Power::Failed("unreadable oMLX activity".into()));
        };
        match activity.active_models.models.iter().find(|m| m.id == id) {
            Some(m) if m.is_loading => Some(Power::Loading),
            Some(m) if m.active_requests + m.waiting_requests > 0 => Some(Power::Answering),
            _ => None,
        }
    }

    async fn unload(&self, id: &str) -> Power {
        if let Some(busy) = self.busy(id).await {
            return busy;
        }
        let path = format!("/admin/api/models/{}/unload", encode(id));
        let (code, body) = match self.call("POST", &path, Duration::from_secs(60)).await {
            Ok(answer) => answer,
            Err(Net::Down) => return Power::Offline,
            Err(Net::Slow) => return too_slow(),
        };
        match code {
            200 | 400 => self.status(id).await,
            202 => Power::Unloading,
            409 => Power::Loading,
            _ => refused(code, &body),
        }
    }

    /// One HTTP/1.1 exchange with 127.0.0.1.
    async fn call(
        &self,
        method: &str,
        path: &str,
        timeout: Duration,
    ) -> Result<(u16, Vec<u8>), Net> {
        use http_body_util::{BodyExt, Full, Limited};
        use hyper::body::Bytes;
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, self.port));
        let stream = tokio::time::timeout(
            Duration::from_millis(500),
            tokio::net::TcpStream::connect(addr),
        )
        .await
        .map_err(|_| Net::Down)?
        .map_err(|_| Net::Down)?;
        let exchange = async {
            let (mut sender, conn) =
                hyper::client::conn::http1::handshake(hyper_util::rt::TokioIo::new(stream))
                    .await
                    .ok()?;
            tokio::spawn(async move {
                let _ = conn.await;
            });
            let mut req = hyper::Request::builder()
                .method(method)
                .uri(path)
                .header("host", format!("127.0.0.1:{}", self.port))
                .header("accept", "application/json");
            if !self.key.is_empty() {
                req = req.header("authorization", format!("Bearer {}", self.key));
            }
            let body = if method == "POST" {
                req = req.header("content-type", "application/json");
                Bytes::from_static(b"{}")
            } else {
                Bytes::new()
            };
            let resp = sender
                .send_request(req.body(Full::new(body)).ok()?)
                .await
                .ok()?;
            let code = resp.status().as_u16();
            let bytes = Limited::new(resp.into_body(), 16 << 20)
                .collect()
                .await
                .ok()?
                .to_bytes();
            Some((code, bytes.to_vec()))
        };
        match tokio::time::timeout(timeout, exchange).await {
            Ok(Some(answer)) => Ok(answer),
            Ok(None) => Err(Net::Down),
            Err(_) => Err(Net::Slow),
        }
    }
}

/// A short reason from oMLX's `{"detail": ..}` error body, never the whole body.
fn refused(code: u16, body: &[u8]) -> Power {
    if code == 401 || code == 403 {
        return Power::Failed("oMLX refused the admin key".into());
    }
    let detail = serde_json::from_slice::<serde_json::Value>(body)
        .ok()
        .and_then(|v| v.get("detail")?.as_str().map(str::to_owned))
        .unwrap_or_else(|| format!("oMLX answered {code}"));
    let line: String = detail
        .lines()
        .next()
        .unwrap_or("")
        .chars()
        .take(80)
        .collect();
    Power::Failed(line)
}

fn encode(segment: &str) -> String {
    segment
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::path::Path;
    use std::sync::{Arc, Mutex};

    fn model(provider: &str, id: &str, label: &str, base_url: &str) -> PiNamedModel {
        PiNamedModel {
            label: label.into(),
            model: format!("{provider}/{id}"),
            id: id.into(),
            base_url: Some(base_url.into()),
        }
    }

    #[test]
    fn the_target_is_unambiguous_and_only_ever_local() {
        let inkling = model(
            "omlx",
            "Inkling",
            "Inkling 2 Mini local",
            "http://127.0.0.1:8000/v1",
        );
        let qwen = model(
            "omlx",
            "Qwen",
            "Qwen3.8 27B + Pi LoRA local",
            "http://localhost:8000/v1",
        );
        let lan = model("box", "Far", "Far", "http://192.168.1.5:8000/v1");
        let other_port = model("lm", "Other", "Other", "http://127.0.0.1:1234/v1");
        let all = [inkling, qwen, lan, other_port];
        let Pick::Several(choices) = pick(&all, 8000, "") else {
            panic!("two oMLX models and no setting ask which one");
        };
        assert_eq!(
            choices.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
            ["Inkling", "Qwen"]
        );
        assert!(matches!(pick(&all, 8000, "omlx/Qwen"), Pick::One(t) if t.id == "Qwen"));
        assert!(matches!(pick(&all[1..], 8000, ""), Pick::One(t) if t.id == "Qwen"));
        assert_eq!(
            pick(&all[2..], 8000, "box/Far"),
            Pick::None,
            "never a non-loopback host"
        );
        assert_eq!(loopback_port("http://[::1]:9000/v1"), Some(9000));
        assert_eq!(loopback_port("https://127.0.0.1:8000/v1"), None);
    }

    #[derive(Clone, Default)]
    struct Seen(Arc<Mutex<Vec<String>>>);

    /// A fake oMLX on `listener`: answers each connection with the next
    /// scripted response and records "METHOD path auth=.. body=..".
    fn serve(listener: TcpListener, script: Vec<(u16, &'static str)>) -> Seen {
        let seen = Seen::default();
        let log = seen.clone();
        std::thread::spawn(move || {
            for (code, body) in script {
                let Ok((mut s, _)) = listener.accept() else {
                    return;
                };
                let mut req = Vec::new();
                let mut buf = [0u8; 4096];
                while !String::from_utf8_lossy(&req).contains("\r\n\r\n") {
                    let n = s.read(&mut buf).unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    req.extend_from_slice(&buf[..n]);
                }
                let text = String::from_utf8_lossy(&req).to_ascii_lowercase();
                if text.contains("content-length: 2") && !text.ends_with("{}") {
                    let n = s.read(&mut buf).unwrap_or(0);
                    req.extend_from_slice(&buf[..n]);
                }
                let text = String::from_utf8_lossy(&req).to_string();
                let line = text
                    .lines()
                    .next()
                    .unwrap_or("")
                    .trim_end_matches(" HTTP/1.1")
                    .to_string();
                let auth = text
                    .to_ascii_lowercase()
                    .contains("authorization: bearer k-test\r\n");
                log.0.lock().unwrap().push(format!(
                    "{line} auth={auth} body={}",
                    text.ends_with("\r\n\r\n{}")
                ));
                let _ = write!(
                    s,
                    "HTTP/1.1 {code} X\r\ncontent-type: application/json\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        seen
    }

    fn fake_omlx(script: Vec<(u16, &'static str)>) -> (u16, Seen) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        (port, serve(listener, script))
    }

    /// A home dir holding oMLX's settings and Pi's registry, both read
    /// through the same lookups the installed TUI uses.
    fn home_for(home: &Path, port: u16, omlx_dir: &Path) {
        std::fs::create_dir_all(omlx_dir).unwrap();
        std::fs::write(
            omlx_dir.join("settings.json"),
            serde_json::json!({"server": {"port": port}, "auth": {"api_key": "k-test"}})
                .to_string(),
        )
        .unwrap();
        let pi = home.join(".pi/agent");
        std::fs::create_dir_all(&pi).unwrap();
        std::fs::write(
            pi.join("models.json"),
            serde_json::json!({"providers": {"omlx": {
                "baseUrl": format!("http://127.0.0.1:{port}/v1"),
                "apiKey": format!("!touch {}", home.join("evaluated").display()),
                "models": [
                    {"id": "Inkling-2-Mini-oQ4e-mtp", "name": "Inkling 2 Mini local"},
                    {"id": "Qwen3.8-27B-oQ4e-mtp", "name": "Qwen3.8 27B + Pi LoRA local"}
                ]
            }}})
            .to_string(),
        )
        .unwrap();
    }

    fn rt() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    const QWEN: &str = "omlx/Qwen3.8-27B-oQ4e-mtp";
    const OFF: &str = r#"{"models":[{"id":"Inkling-2-Mini-oQ4e-mtp","loaded":true},{"id":"Qwen3.8-27B-oQ4e-mtp","loaded":false}]}"#;
    const IDLE: &str = r#"{"active_models":{"models":[{"id":"Inkling-2-Mini-oQ4e-mtp","active_requests":2},{"id":"Qwen3.8-27B-oQ4e-mtp","active_requests":0,"waiting_requests":0}]}}"#;
    const ON: &str = r#"{"models":[{"id":"Inkling-2-Mini-oQ4e-mtp","loaded":true},{"id":"Qwen3.8-27B-oQ4e-mtp","loaded":true}]}"#;

    #[test]
    fn on_loads_and_off_unloads_only_the_target_reporting_what_omlx_says() {
        let (port, seen) = fake_omlx(vec![
            (200, OFF),
            (200, r#"{"status":"ok"}"#),
            (200, ON),
            (200, IDLE),
            (202, r#"{"status":"unloading"}"#),
            (200, IDLE),
            (200, r#"{"status":"ok"}"#),
            (200, OFF),
        ]);
        let home = tempfile::tempdir().unwrap();
        let custom = home.path().join("omlx-data");
        home_for(home.path(), port, &custom);
        let bootstrap = home.path().join("Library/Application Support/oMLX");
        std::fs::create_dir_all(&bootstrap).unwrap();
        std::fs::write(
            bootstrap.join("base-path"),
            format!("{}\n", custom.display()),
        )
        .unwrap();
        let home_s = home.path().to_str().unwrap();
        crate::config::with_env(&[("HOME", home_s)], || {
            let rt = rt();
            let power = |job| rt.block_on(run(job, QWEN)).power;
            assert_eq!(power(Job::Status), Some(Power::Off), "discovery only reads");
            assert_eq!(
                power(Job::Load),
                Some(Power::On),
                "on = oMLX confirms loaded"
            );
            assert_eq!(
                power(Job::Unload),
                Some(Power::Unloading),
                "a prompt that slipped in after the check: 202"
            );
            assert_eq!(
                power(Job::Unload),
                Some(Power::Off),
                "off = oMLX confirms unloaded"
            );
        });
        assert_eq!(
            *seen.0.lock().unwrap(),
            [
                "GET /admin/api/models auth=true body=false",
                "POST /admin/api/models/Qwen3.8-27B-oQ4e-mtp/load auth=true body=true",
                "GET /admin/api/models auth=true body=false",
                "GET /admin/api/activity auth=true body=false",
                "POST /admin/api/models/Qwen3.8-27B-oQ4e-mtp/unload auth=true body=true",
                "GET /admin/api/activity auth=true body=false",
                "POST /admin/api/models/Qwen3.8-27B-oQ4e-mtp/unload auth=true body=true",
                "GET /admin/api/models auth=true body=false",
            ],
            "every call targets Qwen; Inkling, loaded, is left alone"
        );
        assert!(
            !home.path().join("evaluated").exists(),
            "Pi's apiKey command never runs"
        );
    }

    #[test]
    fn explicit_on_cold_starts_a_stopped_omlx_and_polling_never_does() {
        let reserved = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = reserved.local_addr().unwrap().port();
        drop(reserved);
        let home = tempfile::tempdir().unwrap();
        home_for(home.path(), port, &home.path().join(".omlx"));
        let started = home.path().join("started");
        let cli = home.path().join("omlx-cli");
        std::fs::write(
            &cli,
            format!("#!/bin/sh\necho \"$@\" >> '{}'\n", started.display()),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();
        let home_s = home.path().to_str().unwrap();
        let cli_s = cli.to_str().unwrap();
        let rt = rt();
        crate::config::with_env(&[("HOME", home_s), ("NEBULA_OMLX_CLI", cli_s)], || {
            assert_eq!(
                rt.block_on(run(Job::Status, QWEN)).power,
                Some(Power::Offline)
            );
            assert_eq!(
                rt.block_on(run(Job::Unload, QWEN)).power,
                Some(Power::Offline)
            );
        });
        assert!(!started.exists(), "status and OFF never start oMLX");

        let watch = started.clone();
        std::thread::spawn(move || {
            while !watch.exists() {
                std::thread::sleep(Duration::from_millis(20));
            }
            let listener = TcpListener::bind(("127.0.0.1", port)).unwrap();
            serve(listener, vec![(200, r#"{"status":"ok"}"#), (200, ON)]);
        });
        crate::config::with_env(&[("HOME", home_s), ("NEBULA_OMLX_CLI", cli_s)], || {
            assert_eq!(rt.block_on(run(Job::Load, QWEN)).power, Some(Power::On));
        });
        assert_eq!(
            std::fs::read_to_string(&started).unwrap(),
            "start --timeout 35\n"
        );
    }

    #[test]
    fn refusals_and_memory_pressure_read_as_short_states() {
        let (port, _) = fake_omlx(vec![
            (507, r#"{"detail":"Insufficient memory: needs 18 GB"}"#),
            (401, r#"{"detail":"Admin authentication required"}"#),
            (
                500,
                r#"{"detail":"boom\nTraceback (most recent call last): secret"}"#,
            ),
        ]);
        let home = tempfile::tempdir().unwrap();
        home_for(home.path(), port, &home.path().join(".omlx"));
        crate::config::with_env(&[("HOME", home.path().to_str().unwrap())], || {
            let rt = rt();
            assert_eq!(
                rt.block_on(run(Job::Load, QWEN)).power,
                Some(Power::Failed("does not fit in memory right now".into()))
            );
            assert_eq!(
                rt.block_on(run(Job::Status, QWEN)).power,
                Some(Power::Failed("oMLX refused the admin key".into()))
            );
            assert_eq!(
                rt.block_on(run(Job::Load, QWEN)).power,
                Some(Power::Failed("boom".into()))
            );
        });
    }

    #[test]
    fn a_busy_unload_keeps_reading_unloading_until_omlx_lets_go() {
        let target = Target {
            model: QWEN.into(),
            id: "Qwen".into(),
            label: "Qwen3.8 27B".into(),
        };
        let snap = |power| Snapshot {
            pick: Pick::One(target.clone()),
            power: Some(power),
        };
        let now = Instant::now();
        let mut sw = Switch::default();
        sw.start(Job::Unload);
        assert_eq!(sw.shown(), Some(Power::Unloading));
        assert!(!sw.poll_due(now), "no poll races an action");
        let flash = sw.land(Job::Unload, snap(Power::Unloading), now);
        assert_eq!(
            flash.as_deref(),
            Some("Qwen3.8: a request that started just now was stopped; unloading")
        );
        sw.start(Job::Status);
        sw.land(Job::Status, snap(Power::On), now + Duration::from_secs(3));
        assert_eq!(
            sw.shown(),
            Some(Power::Unloading),
            "still loaded mid-unload"
        );
        sw.start(Job::Status);
        sw.land(Job::Status, snap(Power::Off), now + Duration::from_secs(5));
        assert_eq!(sw.shown(), Some(Power::Off));
        sw.start(Job::Status);
        sw.land(Job::Status, snap(Power::On), now + Duration::from_secs(9));
        assert_eq!(
            sw.shown(),
            Some(Power::On),
            "a new prompt's normal load shows as on"
        );
    }

    #[test]
    fn off_never_unloads_a_model_that_is_answering_or_loading() {
        let (port, seen) = fake_omlx(vec![
            (
                200,
                r#"{"active_models":{"models":[{"id":"Qwen3.8-27B-oQ4e-mtp","active_requests":1}]}}"#,
            ),
            (
                200,
                r#"{"active_models":{"models":[{"id":"Qwen3.8-27B-oQ4e-mtp","waiting_requests":1}]}}"#,
            ),
            (
                200,
                r#"{"active_models":{"models":[{"id":"Qwen3.8-27B-oQ4e-mtp","is_loading":true}]}}"#,
            ),
            (404, r#"{"detail":"Not Found"}"#),
        ]);
        let home = tempfile::tempdir().unwrap();
        home_for(home.path(), port, &home.path().join(".omlx"));
        crate::config::with_env(&[("HOME", home.path().to_str().unwrap())], || {
            let rt = rt();
            let power = || rt.block_on(run(Job::Unload, QWEN)).power;
            assert_eq!(power(), Some(Power::Answering), "generating");
            assert_eq!(power(), Some(Power::Answering), "queued");
            assert_eq!(power(), Some(Power::Loading));
            assert_eq!(
                power(),
                Some(Power::Failed("Not Found".into())),
                "activity unknown: no unload"
            );
        });
        assert!(
            seen.0
                .lock()
                .unwrap()
                .iter()
                .all(|l| l.starts_with("GET /admin/api/activity")),
            "no unload was sent: {:?}",
            seen.0.lock().unwrap()
        );

        let target = Target {
            model: QWEN.into(),
            id: "Qwen".into(),
            label: "Qwen3.8 27B".into(),
        };
        let snap = |power| Snapshot {
            pick: Pick::One(target.clone()),
            power: Some(power),
        };
        let now = Instant::now();
        let mut sw = Switch::default();
        sw.start(Job::Unload);
        let flash = sw.land(Job::Unload, snap(Power::Answering), now);
        assert_eq!(
            flash.as_deref(),
            Some("Qwen3.8 is answering; click OFF after it finishes")
        );
        assert_eq!(sw.shown(), Some(Power::On), "the chip stays ON");
        sw.start(Job::Unload);
        let flash = sw.land(Job::Unload, snap(Power::Loading), now);
        assert_eq!(
            flash.as_deref(),
            Some("Qwen3.8 is still loading; click OFF when ON")
        );
    }

    #[test]
    fn a_long_load_keeps_reading_what_omlx_reports() {
        let target = Target {
            model: QWEN.into(),
            id: "Qwen".into(),
            label: "Qwen3.8 27B".into(),
        };
        let snap = |power| Snapshot {
            pick: Pick::One(target.clone()),
            power: Some(power),
        };
        let now = Instant::now();
        let mut sw = Switch::default();
        sw.land(Job::Status, snap(Power::Off), now);
        sw.start(Job::Load);
        assert_eq!(sw.shown(), Some(Power::Loading));
        let later = now + Duration::from_secs(30);
        assert!(sw.poll_due(later), "polls go on during a load");
        sw.start(Job::Status);
        sw.land(Job::Status, snap(Power::Off), later);
        assert_eq!(
            sw.shown(),
            Some(Power::Loading),
            "OFF from before oMLX took the load"
        );
        sw.start(Job::Status);
        sw.land(Job::Status, snap(Power::Loading), later);
        assert!(!sw.poll_due(later));
        assert!(sw.poll_due(later + POLL_BUSY));
        sw.start(Job::Status);
        sw.land(Job::Status, snap(Power::Offline), later + POLL_BUSY);
        assert_eq!(sw.shown(), Some(Power::Offline), "oMLX went away mid-load");
        sw.start(Job::Unload);
        assert!(
            !sw.poll_due(later + POLL_IDLE * 10),
            "no poll races an unload"
        );
    }
}
