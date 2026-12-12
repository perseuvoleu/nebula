//! `nebula host add|list`: enrol a machine over ssh (tailnet, nebula, mise,
//! a Nebula Home registry row) and read that registry back.
//!
//! One read-only probe decides which steps already hold, so a second run only
//! re-upserts the registry row. Secrets (the tailnet auth key, the registry
//! token) travel on stdin, never in a spawned process's argv.

use anyhow::{bail, Context, Result};
use nebula_core::remote::{ssh_batch_opts, ssh_quote};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[derive(clap::Args)]
pub struct Args {
    #[command(subcommand)]
    command: HostCommand,
}

#[derive(clap::Subcommand)]
enum HostCommand {
    /// Enrol a machine: join the tailnet, install the release nebula and
    /// mise, upsert its row in the Nebula Home host registry. Idempotent.
    Add {
        /// Registry name of the host (also its tailnet hostname).
        alias: String,
        /// ssh destination (BatchMode, so key auth only).
        #[arg(long)]
        ssh: String,
        /// File holding a Tailscale auth key.
        #[arg(long, conflicts_with = "ts_oauth_client_file")]
        ts_authkey_file: Option<PathBuf>,
        /// File with TS_OAUTH_CLIENT_ID= and TS_OAUTH_CLIENT_SECRET= lines;
        /// a one-off tagged auth key is minted from it.
        #[arg(long, requires = "ts_tags")]
        ts_oauth_client_file: Option<PathBuf>,
        /// Tags for the minted key, comma-separated (e.g. tag:server).
        #[arg(long)]
        ts_tags: Option<String>,
        /// Nebula Home base URL (default: NH_API_URL, as the nh CLI reads it).
        #[arg(long)]
        registry: Option<String>,
        #[arg(long)]
        role: Option<String>,
        /// Registry tags, comma-separated.
        #[arg(long, value_delimiter = ',')]
        tags: Vec<String>,
        /// Print the plan; install, join and register nothing.
        #[arg(long)]
        dry_run: bool,
    },
    /// List the registry's hosts.
    List {
        #[arg(long)]
        registry: Option<String>,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    Tailscale,
    Nebula,
    Mise,
    Registry,
}

impl Step {
    fn name(self) -> &'static str {
        match self {
            Step::Tailscale => "tailscale",
            Step::Nebula => "nebula",
            Step::Mise => "mise",
            Step::Registry => "registry",
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Action {
    Skip,
    Run,
    Blocked(String),
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Probe {
    os: String,
    arch: String,
    nebula_version: Option<String>,
    mise: bool,
    tailscale_running: bool,
    tailnet_name: Option<String>,
}

enum TsAuth {
    None,
    KeyFile(PathBuf),
    OAuth { client_file: PathBuf, tags: String },
}

/// A process to spawn: what argv shows, and what only its stdin carries.
#[derive(Debug)]
struct Invocation {
    program: String,
    args: Vec<String>,
    stdin: Option<String>,
}

const TAILSCALE_INSTALL_URL: &str = "https://tailscale.com/install.sh";
const MISE_INSTALL_URL: &str = "https://mise.run";
const RELEASES_LATEST: &str = "https://github.com/perseuvoleu/nebula/releases/latest";
const DEFAULT_REGISTRY: &str = "http://127.0.0.1:4310";
const MINT_SCRIPT: &str = include_str!("../../../scripts/ts-mint-authkey.sh");
const STATUS_MARKER: &str = "--tailscale-status--";

// The remote scripts run as `sh -c '<script>' nebula-host args…`, so they hold no
// single quote; arguments arrive as positional parameters.
const PROBE: &str = concat!(
    "export PATH=\"$HOME/.local/bin:$PATH\"; ",
    "echo os=$(uname -s); echo arch=$(uname -m); ",
    "echo nebula=$(nebula --version 2>/dev/null); ",
    "if command -v mise >/dev/null 2>&1; then echo mise=yes; else echo mise=no; fi; ",
    "if command -v tailscale >/dev/null 2>&1; then echo tailscale=yes; ",
    "echo --tailscale-status--; tailscale status --json 2>/dev/null; ",
    "else echo tailscale=no; fi; true"
);

// `curl … | sh` exits 0 when the download fails, so the installer is staged in
// a file and only a complete download runs. Expands to a string literal for concat!.
macro_rules! staged_install {
    () => {
        "(i=$(mktemp) && trap \"rm -f $i\" EXIT && curl -fsSL -o \"$i\" \"$1\" && sh \"$i\")"
    };
}

// The key goes from stdin into a 0600 file that `tailscale up` reads via
// `file:`, so it never sits in a process's argv.
const TAILSCALE_UP: &str = concat!(
    "set -e; umask 077; IFS= read -r key; ",
    "s=; [ \"$(id -u)\" = 0 ] || s=\"sudo -n\"; ",
    "command -v tailscale >/dev/null 2>&1 || ",
    staged_install!(),
    "; ",
    "f=$(mktemp); trap \"rm -f $f\" EXIT; printf %s \"$key\" >\"$f\"; key=; ",
    "$s tailscale up --auth-key=\"file:$f\" --ssh --hostname=\"$2\" ${3:+--advertise-tags=\"$3\"}"
);

const INSTALL: &str = concat!(
    "set -e; export PATH=\"$HOME/.local/bin:$PATH\"; ",
    staged_install!()
);

fn parse_probe(out: &str) -> Probe {
    let (fields, status) = out.split_once(STATUS_MARKER).unwrap_or((out, ""));
    let mut probe = Probe::default();
    for line in fields.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim();
        match key {
            "os" => probe.os = value.to_lowercase(),
            "arch" => probe.arch = value.to_string(),
            "nebula" => probe.nebula_version = value.split_whitespace().nth(1).map(str::to_string),
            "mise" => probe.mise = value == "yes",
            _ => {}
        }
    }
    if let Ok(status) = serde_json::from_str::<Value>(status.trim()) {
        probe.tailscale_running = status["BackendState"] == "Running";
        probe.tailnet_name = status["Self"]["DNSName"]
            .as_str()
            .map(|n| n.trim_end_matches('.').to_string())
            .filter(|n| !n.is_empty());
    }
    probe
}

fn plan(probe: &Probe, release: &str, auth: &TsAuth) -> Vec<(Step, Action)> {
    let tailscale = match (probe.tailscale_running, auth) {
        (true, _) => Action::Skip,
        (false, TsAuth::None) => Action::Blocked(
            "not logged in; pass --ts-authkey-file or --ts-oauth-client-file".into(),
        ),
        (false, _) => Action::Run,
    };
    let release = release.trim_start_matches('v');
    let nebula = if probe.nebula_version.as_deref() == Some(release) {
        Action::Skip
    } else {
        Action::Run
    };
    let mise = if probe.mise {
        Action::Skip
    } else {
        Action::Run
    };
    vec![
        (Step::Tailscale, tailscale),
        (Step::Nebula, nebula),
        (Step::Mise, mise),
        (Step::Registry, Action::Run),
    ]
}

fn remote(dest: &str, script: &str, args: &[&str], stdin: Option<String>) -> Invocation {
    let mut line = format!("sh -c '{script}' nebula-host");
    for arg in args {
        line.push(' ');
        line.push_str(&ssh_quote(arg));
    }
    let mut argv: Vec<String> = ssh_batch_opts().iter().map(|s| s.to_string()).collect();
    argv.extend(["--".to_string(), dest.to_string(), line]);
    Invocation {
        program: "ssh".into(),
        args: argv,
        stdin,
    }
}

fn tailscale_up(dest: &str, alias: &str, key: &str, tags: &str) -> Invocation {
    remote(
        dest,
        TAILSCALE_UP,
        &[TAILSCALE_INSTALL_URL, alias, tags],
        Some(format!("{key}\n")),
    )
}

fn mint_key(client_file: &Path, tags: &str) -> Invocation {
    Invocation {
        program: "sh".into(),
        args: vec![
            "-c".into(),
            MINT_SCRIPT.into(),
            "ts-mint-authkey".into(),
            client_file.display().to_string(),
            tags.into(),
        ],
        stdin: None,
    }
}

/// A curl config line, quoted the way curl's config parser unquotes it.
fn curl_config(key: &str, value: &str) -> String {
    let escaped = value.replace('\\', "\\\\").replace('"', "\\\"");
    format!("{key} = \"{escaped}\"\n")
}

fn registry_request(
    method: &str,
    url: &str,
    token: Option<&str>,
    body: Option<&Value>,
) -> Invocation {
    let mut args: Vec<String> = [
        "-sS",
        "--fail-with-body",
        "-w",
        "\n%{http_code}",
        "-X",
        method,
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    if token.is_some() {
        args.extend(["--config".into(), "-".into()]);
    }
    if let Some(body) = body {
        args.extend([
            "-H".into(),
            "content-type: application/json".into(),
            "--data-binary".into(),
            body.to_string(),
        ]);
    }
    args.push(url.into());
    Invocation {
        program: "curl".into(),
        args,
        stdin: token.map(|t| curl_config("header", &format!("authorization: Bearer {t}"))),
    }
}

fn spawn(inv: &Invocation) -> Result<String> {
    let mut child = Command::new(&inv.program)
        .args(&inv.args)
        .stdin(if inv.stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("run {}", inv.program))?;
    if let (Some(input), Some(mut pipe)) = (&inv.stdin, child.stdin.take()) {
        pipe.write_all(input.as_bytes())?;
    }
    let out = child.wait_with_output()?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let why = [stderr.trim(), stdout.trim()]
            .into_iter()
            .find(|s| !s.is_empty())
            .and_then(|s| s.lines().last())
            .unwrap_or("")
            .to_string();
        bail!("{} exited with {}: {why}", inv.program, out.status);
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn release_version() -> Result<String> {
    if let Some(v) = std::env::var("NEBULA_RELEASE_VERSION")
        .ok()
        .filter(|v| !v.is_empty())
    {
        return Ok(v);
    }
    let url = spawn(&Invocation {
        program: "curl".into(),
        args: [
            "-fsSLI",
            "-o",
            "/dev/null",
            "-w",
            "%{url_effective}",
            RELEASES_LATEST,
        ]
        .iter()
        .map(|s| s.to_string())
        .collect(),
        stdin: None,
    })
    .context("look up the latest nebula release")?;
    Ok(url
        .trim()
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .to_string())
}

struct Registry {
    base: String,
    token: Option<String>,
}

impl Registry {
    /// The nh CLI's lookup: the environment, then ~/.config/nebula-home.env.
    fn resolve(flag: Option<String>) -> Registry {
        let file = nh_env_file();
        let lookup = |key: &str| {
            std::env::var(key)
                .ok()
                .filter(|v| !v.is_empty())
                .or_else(|| file.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone()))
                .filter(|v| !v.is_empty())
        };
        let base = flag
            .or_else(|| lookup("NH_API_URL"))
            .unwrap_or_else(|| DEFAULT_REGISTRY.to_string());
        Registry {
            base: base.trim_end_matches('/').to_string(),
            token: lookup("NH_API_TOKEN"),
        }
    }

    fn request(&self, method: &str, path: &str, body: Option<&Value>) -> Result<String> {
        let url = format!("{}/api/v1{path}", self.base);
        let out = spawn(&registry_request(method, &url, self.token.as_deref(), body))
            .with_context(|| format!("{method} {url}"))?;
        let (body, status) = out.rsplit_once('\n').unwrap_or(("", &out));
        if status.len() != 3 || !status.starts_with('2') {
            bail!("{method} {url}: HTTP {status}");
        }
        Ok(body.to_string())
    }

    fn put_host(&self, alias: &str, row: &Value) -> Result<()> {
        let body = self.request("PUT", &format!("/hosts/{alias}"), Some(row))?;
        let saved: HostRow = serde_json::from_str(&body).context("parse the registry's answer")?;
        if saved.alias != alias {
            bail!("the registry answered with host {}", saved.alias);
        }
        Ok(())
    }
}

fn nh_env_file() -> Vec<(String, String)> {
    let Some(home) = std::env::var_os("HOME") else {
        return Vec::new();
    };
    let text = std::fs::read_to_string(Path::new(&home).join(".config/nebula-home.env"))
        .unwrap_or_default();
    text.lines()
        .filter_map(|line| {
            let line = line.trim();
            let line = line.strip_prefix("export ").unwrap_or(line);
            let (k, v) = line.split_once('=')?;
            let v = v.trim();
            let v = ['"', '\'']
                .iter()
                .find_map(|q| v.strip_prefix(*q).and_then(|s| s.strip_suffix(*q)))
                .unwrap_or(v);
            Some((k.trim().to_string(), v.to_string()))
        })
        .collect()
}

struct AddOpts {
    alias: String,
    ssh: String,
    auth: TsAuth,
    registry: Registry,
    role: Option<String>,
    tags: Vec<String>,
    dry_run: bool,
}

fn probe(dest: &str) -> Result<Probe> {
    let out = spawn(&remote(dest, PROBE, &[], None)).with_context(|| format!("probe {dest}"))?;
    Ok(parse_probe(&out))
}

fn auth_key(auth: &TsAuth) -> Result<String> {
    let key = match auth {
        TsAuth::None => bail!("no auth key"),
        TsAuth::KeyFile(path) => {
            std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?
        }
        TsAuth::OAuth { client_file, tags } => spawn(&mint_key(client_file, tags))?,
    };
    let key = key.trim().to_string();
    if key.is_empty() {
        bail!("empty auth key");
    }
    Ok(key)
}

fn run_step(step: Step, opts: &AddOpts) -> Result<()> {
    let installer = |url: &str| spawn(&remote(&opts.ssh, INSTALL, &[url], None)).map(drop);
    match step {
        Step::Tailscale => {
            let tags = match &opts.auth {
                TsAuth::OAuth { tags, .. } => tags.as_str(),
                _ => "",
            };
            let key = auth_key(&opts.auth)?;
            spawn(&tailscale_up(&opts.ssh, &opts.alias, &key, tags)).map(drop)
        }
        Step::Nebula => installer(&crate::upgrade::install_url()),
        Step::Mise => installer(
            &std::env::var("NEBULA_MISE_INSTALL_URL")
                .ok()
                .filter(|u| !u.is_empty())
                .unwrap_or_else(|| MISE_INSTALL_URL.to_string()),
        ),
        Step::Registry => {
            let host = probe(&opts.ssh)?;
            opts.registry.put_host(&opts.alias, &row(opts, &host))
        }
    }
}

fn row(opts: &AddOpts, host: &Probe) -> Value {
    let mut row = Map::new();
    row.insert("ssh".into(), json!(opts.ssh));
    let optional = [
        ("tailnet_name", host.tailnet_name.clone()),
        ("os", Some(host.os.clone()).filter(|s| !s.is_empty())),
        ("arch", Some(host.arch.clone()).filter(|s| !s.is_empty())),
        ("role", opts.role.clone()),
        ("nebula_version", host.nebula_version.clone()),
    ];
    for (key, value) in optional {
        if let Some(value) = value {
            row.insert(key.into(), json!(value));
        }
    }
    if !opts.tags.is_empty() {
        row.insert("tags".into(), json!(opts.tags));
    }
    Value::Object(row)
}

fn add(opts: AddOpts) -> Result<()> {
    let host = probe(&opts.ssh)?;
    let steps = plan(&host, &release_version()?, &opts.auth);
    if opts.dry_run {
        for (step, action) in &steps {
            match (step, action) {
                (Step::Registry, _) => println!(
                    "registry: would PUT {}/api/v1/hosts/{}",
                    opts.registry.base, opts.alias
                ),
                (_, Action::Skip) => println!("{}: skipped", step.name()),
                (_, Action::Run) => println!("{}: would run", step.name()),
                (_, Action::Blocked(why)) => println!("{}: blocked: {why}", step.name()),
            }
        }
        return Ok(());
    }
    for (step, action) in steps {
        let outcome = match action {
            Action::Skip => {
                println!("{}: skipped", step.name());
                continue;
            }
            Action::Blocked(why) => Err(anyhow::anyhow!(why)),
            Action::Run => run_step(step, &opts),
        };
        if let Err(e) = outcome {
            println!("{}: failed: {e:#}", step.name());
            std::process::exit(1);
        }
        println!("{}: done", step.name());
    }
    Ok(())
}

#[derive(Deserialize)]
struct HostRow {
    alias: String,
    ssh: String,
    os: Option<String>,
    arch: Option<String>,
    nebula_version: Option<String>,
    role: Option<String>,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default, rename = "projects")]
    _projects: Vec<String>,
    #[serde(rename = "added_at")]
    _added_at: f64,
    #[serde(rename = "updated_at")]
    _updated_at: f64,
}

#[derive(Deserialize)]
struct HostList {
    hosts: Vec<HostRow>,
}

fn list(registry: Registry, json: bool) -> Result<()> {
    let body = registry.request("GET", "/hosts", None)?;
    let list: HostList = serde_json::from_str(&body).context("parse the host registry")?;
    if json {
        println!("{}", body.trim());
        return Ok(());
    }
    let dash = |v: &Option<String>| v.clone().unwrap_or_else(|| "-".into());
    for h in list.hosts {
        println!(
            "{}\t{}\t{}/{}\t{}\t{}\t{}",
            h.alias,
            h.ssh,
            dash(&h.os),
            dash(&h.arch),
            dash(&h.nebula_version),
            dash(&h.role),
            h.tags.join(",")
        );
    }
    Ok(())
}

pub fn run(args: Args) -> Result<()> {
    match args.command {
        HostCommand::Add {
            alias,
            ssh,
            ts_authkey_file,
            ts_oauth_client_file,
            ts_tags,
            registry,
            role,
            tags,
            dry_run,
        } => {
            let auth = match (ts_authkey_file, ts_oauth_client_file, ts_tags) {
                (Some(file), _, _) => TsAuth::KeyFile(file),
                (_, Some(client_file), Some(tags)) => TsAuth::OAuth { client_file, tags },
                _ => TsAuth::None,
            };
            add(AddOpts {
                alias,
                ssh,
                auth,
                registry: Registry::resolve(registry),
                role,
                tags,
                dry_run,
            })
        }
        HostCommand::List { registry, json } => list(Registry::resolve(registry), json),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "tskey-auth-kSECRET0123456789";

    fn fresh() -> Probe {
        Probe {
            os: "linux".into(),
            arch: "x86_64".into(),
            ..Probe::default()
        }
    }

    fn enrolled() -> Probe {
        Probe {
            nebula_version: Some("0.6.0".into()),
            mise: true,
            tailscale_running: true,
            tailnet_name: Some("test1.example.ts.net".into()),
            ..fresh()
        }
    }

    fn argv(inv: &Invocation) -> String {
        format!("{} {}", inv.program, inv.args.join(" "))
    }

    #[test]
    fn probe_reads_versions_tools_and_tailnet_state() {
        let out = "os=Linux\narch=aarch64\nnebula=nebula 0.6.0 (e62eb68)\nmise=yes\ntailscale=yes\n--tailscale-status--\n{\"BackendState\":\"Running\",\n \"Self\":{\"DNSName\":\"box.tail1.ts.net.\"}}\n";
        assert_eq!(
            parse_probe(out),
            Probe {
                os: "linux".into(),
                arch: "aarch64".into(),
                nebula_version: Some("0.6.0".into()),
                mise: true,
                tailscale_running: true,
                tailnet_name: Some("box.tail1.ts.net".into()),
            }
        );
        let bare = parse_probe("os=Linux\narch=x86_64\nnebula=\nmise=no\ntailscale=no\n");
        assert_eq!(bare.nebula_version, None);
        assert!(!bare.mise && !bare.tailscale_running);
        let logged_out =
            parse_probe("tailscale=yes\n--tailscale-status--\n{\"BackendState\":\"NeedsLogin\"}\n");
        assert!(!logged_out.tailscale_running);
    }

    #[test]
    fn a_fresh_host_runs_every_step() {
        let steps = plan(&fresh(), "v0.6.0", &TsAuth::KeyFile("k".into()));
        assert_eq!(
            steps,
            vec![
                (Step::Tailscale, Action::Run),
                (Step::Nebula, Action::Run),
                (Step::Mise, Action::Run),
                (Step::Registry, Action::Run),
            ]
        );
    }

    #[test]
    fn an_enrolled_host_only_upserts_the_registry_row() {
        let steps = plan(&enrolled(), "v0.6.0", &TsAuth::None);
        assert_eq!(
            steps,
            vec![
                (Step::Tailscale, Action::Skip),
                (Step::Nebula, Action::Skip),
                (Step::Mise, Action::Skip),
                (Step::Registry, Action::Run),
            ]
        );
    }

    #[test]
    fn an_older_nebula_is_reinstalled() {
        let host = Probe {
            nebula_version: Some("0.5.0".into()),
            ..enrolled()
        };
        assert_eq!(
            plan(&host, "v0.6.0", &TsAuth::None)[1],
            (Step::Nebula, Action::Run)
        );
    }

    #[test]
    fn a_logged_out_host_without_a_key_is_blocked() {
        let host = Probe {
            tailscale_running: false,
            ..enrolled()
        };
        assert!(matches!(
            plan(&host, "v0.6.0", &TsAuth::None)[0],
            (Step::Tailscale, Action::Blocked(_))
        ));
    }

    #[test]
    fn the_auth_key_reaches_tailscale_through_stdin_only() {
        let inv = tailscale_up("box", "test1", KEY, "tag:server");
        assert!(!argv(&inv).contains(KEY), "key in argv: {}", argv(&inv));
        assert_eq!(inv.stdin.as_deref(), Some(format!("{KEY}\n").as_str()));
        let remote = inv.args.last().unwrap();
        assert!(
            remote.contains("--auth-key=\"file:$f\""),
            "tailscale up must read the key from a file: {remote}"
        );
    }

    fn run_install(url: &str, tmpdir: &Path) -> std::process::ExitStatus {
        Command::new("sh")
            .args(["-c", INSTALL, "nebula-host", url])
            .env("TMPDIR", tmpdir)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap()
    }

    #[test]
    fn a_failed_installer_download_fails_the_step() {
        let dir = tempfile::tempdir().unwrap();
        let missing = format!("file://{}/missing.sh", dir.path().display());
        assert!(!run_install(&missing, dir.path()).success());
    }

    #[test]
    fn a_downloaded_installer_runs_and_leaves_no_staged_file() {
        let dir = tempfile::tempdir().unwrap();
        let staging = dir.path().join("tmp");
        std::fs::create_dir(&staging).unwrap();
        let marker = dir.path().join("ran");
        let script = dir.path().join("install.sh");
        std::fs::write(&script, format!("touch {}\n", marker.display())).unwrap();
        let url = format!("file://{}", script.display());
        assert!(run_install(&url, &staging).success());
        assert!(marker.exists(), "installer did not run");
        assert_eq!(std::fs::read_dir(&staging).unwrap().count(), 0);
    }

    fn serve_once(status: &str, content_type: &str, body: &str) -> Registry {
        use std::io::Read;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let response = format!(
            "HTTP/1.1 {status}\r\nlocation: /login\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut buf = [0u8; 4096];
            loop {
                let n = conn.read(&mut buf).unwrap();
                request.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&request);
                if let Some((head, rest)) = text.split_once("\r\n\r\n") {
                    let length = head
                        .lines()
                        .find_map(|l| {
                            l.to_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().parse::<usize>().unwrap())
                        })
                        .unwrap_or(0);
                    if rest.len() >= length {
                        break;
                    }
                }
                if n == 0 {
                    break;
                }
            }
            conn.write_all(response.as_bytes()).unwrap();
        });
        Registry { base, token: None }
    }

    const LOGIN_PAGE: &str = "<html><body>Sign in</body></html>";

    #[test]
    fn a_redirected_host_list_fails() {
        let registry = serve_once("302 Found", "text/html", LOGIN_PAGE);
        assert!(list(registry, true).is_err());
    }

    #[test]
    fn a_registration_answered_with_a_page_fails() {
        let registry = serve_once("200 OK", "text/html", LOGIN_PAGE);
        assert!(registry.put_host("box", &json!({"ssh": "box"})).is_err());
    }

    #[test]
    fn a_registration_answered_with_another_hosts_row_fails() {
        let registry = serve_once(
            "200 OK",
            "application/json",
            r#"{"alias":"other","ssh":"other"}"#,
        );
        assert!(registry.put_host("box", &json!({"ssh": "box"})).is_err());
    }

    const SERVER_ROW: &str = r#"{"alias":"box","ssh":"box","tailnet_name":null,"os":"linux","arch":"x86_64","role":null,"tags":[],"nebula_version":"0.21.0","projects":[],"added_at":1765497600000,"updated_at":1765497600000}"#;
    const INCOMPLETE_ROW: &str = r#"{"alias":"box","ssh":"box"}"#;
    const MISTYPED_ROW: &str = r#"{"alias":"box","ssh":"box","tags":[],"projects":3,"added_at":1765497600000,"updated_at":true}"#;

    #[test]
    fn a_registration_answered_with_its_row_succeeds() {
        let registry = serve_once("200 OK", "application/json", SERVER_ROW);
        registry.put_host("box", &json!({"ssh": "box"})).unwrap();
    }

    #[test]
    fn a_registration_answered_with_an_incomplete_or_mistyped_row_fails() {
        for row in [INCOMPLETE_ROW, MISTYPED_ROW] {
            let registry = serve_once("200 OK", "application/json", row);
            assert!(
                registry.put_host("box", &json!({"ssh": "box"})).is_err(),
                "accepted {row}"
            );
        }
    }

    #[test]
    fn a_host_list_in_the_registry_shape_succeeds() {
        let registry = serve_once(
            "200 OK",
            "application/json",
            &format!(r#"{{"hosts":[{SERVER_ROW}]}}"#),
        );
        list(registry, true).unwrap();
    }

    #[test]
    fn a_host_list_with_an_incomplete_or_mistyped_row_fails() {
        for row in [INCOMPLETE_ROW, MISTYPED_ROW] {
            let registry = serve_once(
                "200 OK",
                "application/json",
                &format!(r#"{{"hosts":[{row}]}}"#),
            );
            assert!(list(registry, true).is_err(), "accepted {row}");
        }
    }

    #[test]
    fn the_registry_token_travels_on_stdin() {
        let body = json!({"ssh": "box"});
        let inv = registry_request(
            "PUT",
            "http://127.0.0.1:1/api/v1/hosts/test1",
            Some("tok\"en"),
            Some(&body),
        );
        assert!(!argv(&inv).contains("tok"), "token in argv: {}", argv(&inv));
        assert_eq!(
            inv.stdin.as_deref(),
            Some("header = \"authorization: Bearer tok\\\"en\"\n")
        );
    }
}
