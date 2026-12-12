//! Session env from a secrets vault (self-hosted Infisical). See docs/specs/secrets.md.

use crate::pty::redact::Redactor;
use anyhow::{bail, Context, Result};
use serde::Deserialize;
use std::collections::HashMap;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// The whole vault round trip (login + fetch) a spawn waits for.
const FETCH_BUDGET: Duration = Duration::from_secs(5);
const CLIENT_ID_VAR: &str = "INFISICAL_UNIVERSAL_AUTH_CLIENT_ID";
const CLIENT_SECRET_VAR: &str = "INFISICAL_UNIVERSAL_AUTH_CLIENT_SECRET";
/// Every daemon env var with this prefix is vault bootstrap material.
const BOOTSTRAP_PREFIX: &str = "INFISICAL_";

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct SecretsConfig {
    pub enabled: bool,
    pub provider: String,
    pub site_url: String,
    pub identity_file: Option<PathBuf>,
    pub projects: HashMap<String, ProjectSecrets>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ProjectSecrets {
    pub project_id: String,
    pub environment: String,
    #[serde(default = "root_path")]
    pub path: String,
}

fn root_path() -> String {
    "/".into()
}

/// What a spawn adds to its `SpawnSpec`. Empty while the vault is off; once
/// on, every spawn scrubs the bootstrap vars and a mapped project gets its env.
#[derive(Default)]
pub struct Injection {
    pub env: Vec<(String, String)>,
    pub scrub_env: Vec<String>,
    pub redactor: Option<Redactor>,
}

pub fn for_project(cfg: &SecretsConfig, project: Option<&str>) -> Injection {
    if !cfg.enabled {
        return Injection::default();
    }
    let scrub_env = std::env::vars_os()
        .filter_map(|(name, _)| name.into_string().ok())
        .filter(|name| name.starts_with(BOOTSTRAP_PREFIX))
        .collect();
    let Some((project, mapping)) = project.and_then(|name| Some((name, cfg.projects.get(name)?)))
    else {
        return Injection {
            scrub_env,
            ..Injection::default()
        };
    };
    let env = match fetch(cfg, mapping) {
        Ok(env) => {
            let keys: Vec<&str> = env.iter().map(|(k, _)| k.as_str()).collect();
            tracing::info!(project, ?keys, "injecting vault env");
            env
        }
        Err(e) => {
            tracing::warn!(project, error = %format_args!("{e:#}"), "vault fetch failed; spawning without vault env");
            Vec::new()
        }
    };
    Injection {
        redactor: Redactor::new(&env),
        env,
        scrub_env,
    }
}

fn fetch(cfg: &SecretsConfig, mapping: &ProjectSecrets) -> Result<Vec<(String, String)>> {
    if cfg.provider != "infisical" {
        bail!("unknown secrets provider {:?}", cfg.provider);
    }
    let deadline = Instant::now() + FETCH_BUDGET;
    let site = cfg.site_url.trim_end_matches('/');
    let (client_id, client_secret) = identity(cfg.identity_file.as_deref())?;
    let token = access_token(site, &client_id, &client_secret, deadline)?;
    let listed = curl(
        &[
            ("url", format!("{site}/api/v4/secrets")),
            ("get", String::new()),
            (
                "data-urlencode",
                format!("projectId={}", mapping.project_id),
            ),
            (
                "data-urlencode",
                format!("environment={}", mapping.environment),
            ),
            ("data-urlencode", format!("secretPath={}", mapping.path)),
            ("header", format!("Authorization: Bearer {token}")),
        ],
        deadline,
    );
    let listed = match listed {
        Ok(listed) => listed,
        Err(e) => {
            TOKENS
                .lock()
                .unwrap()
                .get_or_insert_default()
                .remove(&(site.to_string(), client_id));
            return Err(e.context("list secrets"));
        }
    };
    let listed: Listed = serde_json::from_value(listed)
        .ok()
        .context("list secrets: unexpected response shape")?;
    let mut env = HashMap::new();
    let own = listed.secrets;
    for secret in listed
        .imports
        .into_iter()
        .flat_map(|i| i.secrets)
        .chain(own)
    {
        if !secret.secret_value_hidden {
            env.insert(secret.secret_key, secret.secret_value);
        }
    }
    Ok(env.into_iter().collect())
}

#[derive(Deserialize)]
struct Listed {
    secrets: Vec<Secret>,
    #[serde(default)]
    imports: Vec<Imported>,
}

#[derive(Deserialize)]
struct Imported {
    secrets: Vec<Secret>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Secret {
    secret_key: String,
    secret_value: String,
    #[serde(default)]
    secret_value_hidden: bool,
}

/// Universal Auth credentials: the daemon's env first, else the identity
/// file (`KEY=VALUE` lines with the same two names), which must be private.
fn identity(file: Option<&Path>) -> Result<(String, String)> {
    if let (Ok(id), Ok(secret)) = (
        std::env::var(CLIENT_ID_VAR),
        std::env::var(CLIENT_SECRET_VAR),
    ) {
        return Ok((id, secret));
    }
    let path = file.context("no machine identity: set INFISICAL_UNIVERSAL_AUTH_CLIENT_ID/_SECRET or secrets.identity_file")?;
    let mode = std::fs::metadata(path)
        .with_context(|| format!("identity file {}", path.display()))?
        .permissions()
        .mode();
    if mode & 0o077 != 0 {
        bail!(
            "identity file {} is readable by group or other (mode {:o}); chmod 600 it",
            path.display(),
            mode & 0o777
        );
    }
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("identity file {}", path.display()))?;
    let value = |name: &str| {
        raw.lines()
            .find_map(|line| line.trim().strip_prefix(name)?.strip_prefix('='))
            .map(|v| v.trim().to_string())
            .with_context(|| format!("identity file {} lacks {name}", path.display()))
    };
    Ok((value(CLIENT_ID_VAR)?, value(CLIENT_SECRET_VAR)?))
}

type TokenKey = (String, String);
static TOKENS: Mutex<Option<HashMap<TokenKey, (String, Instant)>>> = Mutex::new(None);

fn access_token(
    site: &str,
    client_id: &str,
    client_secret: &str,
    deadline: Instant,
) -> Result<String> {
    let key = (site.to_string(), client_id.to_string());
    if let Some((token, expires)) = TOKENS.lock().unwrap().get_or_insert_default().get(&key) {
        if Instant::now() < *expires {
            return Ok(token.clone());
        }
    }
    let body = serde_json::json!({"clientId": client_id, "clientSecret": client_secret});
    let reply = curl(
        &[
            ("url", format!("{site}/api/v1/auth/universal-auth/login")),
            ("header", "Content-Type: application/json".into()),
            ("data-raw", body.to_string()),
        ],
        deadline,
    )
    .context("universal-auth login")?;
    let (Some(token), Some(expires_in)) =
        (reply["accessToken"].as_str(), reply["expiresIn"].as_u64())
    else {
        bail!("universal-auth login: unexpected response shape");
    };
    let lifetime = Duration::from_secs(expires_in).saturating_sub(Duration::from_secs(60));
    TOKENS
        .lock()
        .unwrap()
        .get_or_insert_default()
        .insert(key, (token.to_string(), Instant::now() + lifetime));
    Ok(token.to_string())
}

/// One request through `curl`, which brings TLS the workspace lacks. Options
/// go in as a config on stdin, so no credential shows in the process list.
fn curl(options: &[(&str, String)], deadline: Instant) -> Result<serde_json::Value> {
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        bail!("timed out");
    }
    let mut config = String::new();
    for (name, value) in options {
        let value = value.replace('\\', "\\\\").replace('"', "\\\"");
        config.push_str(&format!("{name} = \"{value}\"\n"));
    }
    let mut child = Command::new("curl")
        .args([
            "--silent",
            "--show-error",
            "--fail",
            "--config",
            "-",
            "--max-time",
        ])
        .arg(format!("{:.3}", left.as_secs_f64()))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("run curl")?;
    child.stdin.take().unwrap().write_all(config.as_bytes())?;
    let out = child.wait_with_output().context("run curl")?;
    if !out.status.success() {
        bail!("{}", String::from_utf8_lossy(&out.stderr).trim());
    }
    serde_json::from_slice(&out.stdout)
        .ok()
        .context("response is not JSON")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read as _};
    use std::net::TcpListener;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::{Arc, Mutex};

    #[derive(Debug, Clone)]
    struct Seen {
        line: String,
        authorization: Option<String>,
        body: String,
    }

    struct FakeInfisical {
        url: String,
        seen: Arc<Mutex<Vec<Seen>>>,
    }

    impl FakeInfisical {
        fn start() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let seen = Arc::new(Mutex::new(Vec::new()));
            let log = seen.clone();
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    let Ok(mut stream) = stream else { return };
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    let (mut length, mut authorization) = (0, None);
                    loop {
                        let mut header = String::new();
                        reader.read_line(&mut header).unwrap();
                        let header = header.trim_end();
                        if header.is_empty() {
                            break;
                        }
                        let (name, value) = header.split_once(": ").unwrap();
                        match name.to_ascii_lowercase().as_str() {
                            "content-length" => length = value.parse().unwrap(),
                            "authorization" => authorization = Some(value.to_string()),
                            _ => {}
                        }
                    }
                    let mut body = vec![0; length];
                    reader.read_exact(&mut body).unwrap();
                    let line = line.trim_end().to_string();
                    let reply = if line.starts_with("POST /api/v1/auth/universal-auth/login ") {
                        r#"{"accessToken":"tok-1","expiresIn":7200,"accessTokenMaxTTL":43200,"tokenType":"Bearer"}"#
                    } else if line.starts_with("GET /api/v4/secrets?") {
                        r#"{"secrets":[{"secretKey":"DB_URL","secretValue":"postgres://u:pw@db/app"},{"secretKey":"SHARED","secretValue":"from-own-path"}],
                            "imports":[{"secretPath":"/","environment":"dev","secrets":[{"secretKey":"SHARED","secretValue":"from-import"},{"secretKey":"IMPORTED","secretValue":"imported-value-1"}]}]}"#
                    } else {
                        ""
                    };
                    log.lock().unwrap().push(Seen {
                        line,
                        authorization,
                        body: String::from_utf8(body).unwrap(),
                    });
                    let status = if reply.is_empty() {
                        "404 Not Found"
                    } else {
                        "200 OK"
                    };
                    let _ = write!(
                        stream,
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                        reply.len()
                    );
                }
            });
            Self { url, seen }
        }

        fn seen(&self) -> Vec<Seen> {
            self.seen.lock().unwrap().clone()
        }
    }

    fn identity_file(dir: &Path, mode: u32) -> PathBuf {
        let path = dir.join("identity");
        std::fs::write(
            &path,
            "INFISICAL_UNIVERSAL_AUTH_CLIENT_ID=client-abc\nINFISICAL_UNIVERSAL_AUTH_CLIENT_SECRET=secret-xyz\n",
        )
        .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        path
    }

    fn config(site_url: &str, identity: &Path, enabled: bool) -> SecretsConfig {
        serde_json::from_value(serde_json::json!({
            "enabled": enabled,
            "provider": "infisical",
            "site_url": site_url,
            "identity_file": identity,
            "projects": {"repo": {"project_id": "proj 1", "environment": "dev", "path": "/app"}},
        }))
        .unwrap()
    }

    fn query_of(request_line: &str) -> HashMap<String, String> {
        let target = request_line.split(' ').nth(1).unwrap();
        let query = target.split_once('?').unwrap().1;
        let decode = |s: &str| {
            let s = s.replace('+', " ");
            let mut out = Vec::new();
            let mut bytes = s.bytes();
            while let Some(b) = bytes.next() {
                if b == b'%' {
                    let hex: String = bytes.by_ref().take(2).map(char::from).collect();
                    out.push(u8::from_str_radix(&hex, 16).unwrap());
                } else {
                    out.push(b);
                }
            }
            String::from_utf8(out).unwrap()
        };
        query
            .split('&')
            .map(|pair| {
                let (k, v) = pair.split_once('=').unwrap();
                (decode(k), decode(v))
            })
            .collect()
    }

    fn env_of(injection: &Injection) -> Vec<(String, String)> {
        let mut env = injection.env.clone();
        env.sort();
        env
    }

    #[test]
    fn a_mapped_project_gets_its_vault_env_through_one_cached_login() {
        let server = FakeInfisical::start();
        let dir = tempfile::tempdir().unwrap();
        let cfg = config(&server.url, &identity_file(dir.path(), 0o600), true);

        let first = for_project(&cfg, Some("repo"));
        let second = for_project(&cfg, Some("repo"));

        let expected = vec![
            ("DB_URL".to_string(), "postgres://u:pw@db/app".to_string()),
            ("IMPORTED".to_string(), "imported-value-1".to_string()),
            ("SHARED".to_string(), "from-own-path".to_string()),
        ];
        assert_eq!(env_of(&first), expected);
        assert_eq!(env_of(&second), expected);
        assert!(first.redactor.is_some());
        let seen = server.seen();
        let logins: Vec<_> = seen.iter().filter(|s| s.line.starts_with("POST")).collect();
        assert_eq!(logins.len(), 1, "the access token is cached: {seen:?}");
        let login: serde_json::Value = serde_json::from_str(&logins[0].body).unwrap();
        assert_eq!(login["clientId"], "client-abc");
        assert_eq!(login["clientSecret"], "secret-xyz");
        let fetches: Vec<_> = seen.iter().filter(|s| s.line.starts_with("GET")).collect();
        assert_eq!(fetches.len(), 2);
        assert_eq!(fetches[0].authorization.as_deref(), Some("Bearer tok-1"));
        assert_eq!(
            query_of(&fetches[0].line),
            HashMap::from([
                ("projectId".to_string(), "proj 1".to_string()),
                ("environment".to_string(), "dev".to_string()),
                ("secretPath".to_string(), "/app".to_string()),
            ])
        );
    }

    #[test]
    fn an_identity_file_readable_by_group_is_refused_before_any_request() {
        let server = FakeInfisical::start();
        let dir = tempfile::tempdir().unwrap();
        let cfg = config(&server.url, &identity_file(dir.path(), 0o640), true);

        let injection = for_project(&cfg, Some("repo"));

        assert!(injection.env.is_empty());
        assert!(server.seen().is_empty());
    }

    #[test]
    fn an_unreachable_vault_still_spawns_without_injected_values() {
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let dir = tempfile::tempdir().unwrap();
        let cfg = config(
            &format!("http://127.0.0.1:{port}"),
            &identity_file(dir.path(), 0o600),
            true,
        );

        let injection = for_project(&cfg, Some("repo"));

        assert!(injection.env.is_empty());
        assert!(injection.redactor.is_none());
    }

    #[test]
    fn flag_off_changes_nothing_and_an_unmapped_project_only_loses_the_bootstrap_vars() {
        std::env::set_var("INFISICAL_NEBULA_SCRUB_PROBE", "bootstrap");
        let server = FakeInfisical::start();
        let dir = tempfile::tempdir().unwrap();
        let identity = identity_file(dir.path(), 0o600);

        for cfg in [
            config(&server.url, &identity, false),
            SecretsConfig::default(),
        ] {
            let injection = for_project(&cfg, Some("repo"));
            assert!(injection.env.is_empty());
            assert!(injection.scrub_env.is_empty());
            assert!(injection.redactor.is_none());
        }
        let enabled = config(&server.url, &identity, true);
        for project in [Some("other"), None] {
            let injection = for_project(&enabled, project);
            assert!(injection.env.is_empty());
            assert!(injection.redactor.is_none());
            assert!(
                injection
                    .scrub_env
                    .contains(&"INFISICAL_NEBULA_SCRUB_PROBE".to_string()),
                "{project:?}: {:?}",
                injection.scrub_env
            );
        }
        assert!(server.seen().is_empty());
    }
}
