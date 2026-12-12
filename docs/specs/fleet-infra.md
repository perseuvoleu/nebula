# Fleet infra (as built)

Status: built 2026-12-12 on two local integration branches, not pushed and not deployed. `fleet-infra-rust` (from `main`) holds the nebula side; `fleet-infra-web` (from `grok-mcp`) holds Nebula Home (`web/server`). Every ticket, 06 (`checkout ff`) and 14 (sync endpoint) included, is on its integration branch.

## Problem

Measured before the work (research synthesis, 2026-12-12):

- No host bootstrap. A host lived in three hand-edited places (the remote-projects skill table, `~/.ssh/config`, the tailnet), and each repo needed a manual clone and deploy key per host.
- Sync was one laptop-driven verb. The skills check hashed ~37 MB per host (3.0-3.4 s), `git pull` ran sequentially over 43 checkouts on leaseweb, and `.env` files travelled as tar over ssh and drifted.
- Secrets were files: tar'd `.env` files, `~/.config/*.env` on each box, Keychain items only the laptop could read. No inventory, no rotation.
- Nebula Home polled the CLI over ssh every 4-5 s (fleet) and received full listings of up to 1.5 MB. The daemon protocol is push, but the web layer did not use it, and no push notification fired on a status change.

## Components

| Part | Where | Branch |
|---|---|---|
| `nebula events --follow --json` (C1), `agent list --active` | `crates/nebula/src/main.rs` (`Command::Events`), `crates/nebula-tui/src/lib.rs` (`run_events`), `crates/nebula-tui/src/ipc.rs` (`Watch`, `stream_deltas`) | rust |
| Vault env injection, scrub, redaction | `crates/nebula-daemon/src/secrets.rs`, `crates/nebula-daemon/src/pty/redact.rs`, `crates/nebula-daemon/src/pty/mod.rs`, `crates/nebula-daemon/src/registry.rs` (`vault_injection`) | rust |
| Self-hosted Infisical stack, bind lint, local bootstrap | `deploy/infisical/` (`docker-compose.yml`, `check-binds.sh`, `bootstrap-local.sh`, `README.md`) | rust |
| `nebula host add` / `host list` | `crates/nebula/src/host.rs`, `scripts/ts-mint-authkey.sh`, `scripts/host-add-e2e.sh` | rust |
| Parallel remote sync, ssh ControlMaster, skills stamp | `crates/nebula-tui/src/remote_cli.rs`, `crates/nebula-core/src/remote.rs` (`ssh_batch_opts`), `scripts/sync-skills.sh` | rust |
| `nebula checkout ff` (C2) | `crates/nebula-tui/src/checkout_ff.rs` | `fleet-infra-06` |
| Host streams, projection, transition push | `web/server/src/host-streams.ts`, `fleet.ts`, `notify.ts` (`notifyTransitions`), `index.ts` (`/api/v1/events`) | web |
| R2 credential broker | `web/server/src/broker.ts`, `access.ts`, `db.ts` (`broker_requests`), `mcp.ts`, `web/server.py` (push subscribe gate) | web |
| Host registry (C3) | `web/server/src/db.ts` (`hosts`), `term.ts` (`mergeHosts`), `index.ts`, `mcp.ts` (`hosts_list`), `web/shared/src/index.ts` | web |
| Webhook, poller, fan-out | `web/server/src/sync.ts`, `index.ts` | `fleet-infra-14` |

## Contracts

### C1. Events stream

`nebula events --follow --json [--active] [--project <p>|--all]` subscribes to the local daemon (Hello + Subscribe, as the relay does) and prints JSON Lines, flushed per line. Without `--follow` it prints the snapshot line and exits. `agent watch` is gone, with no alias.

- `{"type":"snapshot","version":…,"agents":[…],"worktrees":[…]}`: rows come from the same serializer as `agent list --all` and `worktree list --all`.
- `{"type":"agent","agent":<row>}`, `{"type":"worktree","worktree":<row>}` on every upsert.
- `{"type":"status","id":…,"status":…,"changed_at":<epoch ms>}` on a status change.
- `{"type":"removed","id":…}` on removal, for every shown child when a worktree or project is removed, and under `--active` when an agent is archived.
- `{"type":"ping","at":<epoch ms>}` every 15 s.
- Every line has a `type`; readers ignore types they do not know (OSC 7501 status events will join this stream).
- Exit 0 on stdin EOF or SIGPIPE, non-zero when the daemon link drops.

`nebula agent list [--all] --active` prints the same rows minus archived ones.

### C2. `nebula checkout ff [--repo <name|url>] [--skills] --json`

Runs on one host against its own daemon's checkouts. A checkout whose origin matches `--repo` (project name, or the same repository in any URL form; all when omitted) is fast-forwarded with `git fetch` + `git merge --ff-only @{u}` only when it is idle (no non-archived session or terminal tab on it that is alive, running or needs_feedback), clean (`git status --porcelain --untracked-files=no` empty) and on a branch with an upstream. Prints one object:

`{"host":…,"results":[{"project","path","branch","outcome":"fast_forwarded|up_to_date|refused","from","to","reason"}]}`

Reasons: `dirty`, `busy:<session name>`, `diverged`, `detached`, `no_upstream`, `fetch_failed: <msg>`; the branch adds `missing` and `merge_failed: <msg>`. Exit 0 even when rows are refused, non-zero only when the daemon is unreachable. Fetches run once per git common dir, at most 4 checkouts at a time, with BatchMode ssh and a 60 s timeout. `--skills` adds a row for the perseu-stack checkout (config `skills_repo`, else `~/Projects/perseu-stack`, then `~/perseu-stack`); after a fast-forward it runs whichever of `bin/link-skills`, `bin/install-core`, `bin/install-hooks` exist.

### C3. Host registry API

Bearer auth like the other `/api/v1` routes.

- `PUT /api/v1/hosts/:alias` with `{"ssh", "tailnet_name"?, "os"?, "arch"?, "role"?, "tags"?, "nebula_version"?, "projects"?}`: idempotent upsert; returns the row with `added_at` (kept) and `updated_at` (moves). Alias matches `^[a-z0-9][a-z0-9-]{0,63}$`.
- `GET /api/v1/hosts` returns `{"hosts":[row…]}` plus `items`, the merged fleet host list existing callers read.
- `DELETE /api/v1/hosts/:alias`.

## Secrets

The daemon side is documented in [secrets.md](secrets.md): Infisical fetch at spawn, `INFISICAL_*` scrub from every child whether the vault is on or off, PTY redaction, limits. The `.env` copy (`envfiles`, including the tar push) stays as the fallback.

The vault itself is `deploy/infisical/`: Infisical, PostgreSQL and Redis, where only Infisical publishes a port, as `${INFISICAL_BIND:-127.0.0.1}:${INFISICAL_PORT:-8080}:8080`. The stack's env file (`ENCRYPTION_KEY`, `AUTH_SECRET`, `POSTGRES_PASSWORD`) lives outside the repo, by default `~/.config/infisical/infisical.env`, so `envfiles` never copies it to worktrees or twins; compose and `check-binds.sh` take it with `--env-file`. `check-binds.sh` renders the compose model (`docker compose config --format json`), refuses a `.env` beside the compose file, and refuses a published port whose host IP is missing or outside loopback (`127.0.0.0/8`, `::1`) and the tailnet (`100.64.0.0/10`, `fd7a:115c:a1e0::/48`). `bootstrap-local.sh` creates a local admin, project, `dev` environment, one secret and a Universal Auth identity with the `no-access` org role, and writes its credentials to a 0600 file. The README covers the tailnet bind on leaseweb, `age` backups of `ENCRYPTION_KEY`/`AUTH_SECRET`, and one machine identity per host.

### R2 broker

An agent asks Nebula Home for short-lived R2 credentials; the parent token never leaves the server.

1. `POST /api/v1/broker/r2` (bearer) or MCP `r2_credentials_request` creates a `broker_requests` row (bucket, prefix, permission, ttl, reason) and sends a web push whose link is `/broker/r2/<id>?a=<code>`. The code is random per request, stored only as a hash, and returned by no API, MCP or log line.
2. The owner opens the one-tap page and approves or denies. Approve and deny need the bearer, the matching code, and a Cloudflare Access JWT from `Cf-Access-Jwt-Assertion`: RS256 against the team JWKS, `iss`, `aud` containing the configured AUD, `exp`/`nbf`, and an `email` claim equal to the owner email. A service token (no email) or a request reaching the port directly cannot approve. Unset AUD or owner email refuses approve, deny and push subscribe.
3. On approval the server calls `POST /accounts/{account_id}/r2/temp-access-credentials` with the approved bucket, prefix, permission and `ttlSeconds`.
4. `GET /api/v1/broker/r2/:id` or MCP `r2_credentials_claim` returns the temp credentials on the first read after approval, then status `claimed` and never again.

Refused: a bucket outside the allowlist, a prefix escaping its allowed prefix (a bare `uploads` does not pass rule `uploads/`), a TTL over the cap (default 3600 s), write on a read-only bucket. Pending requests expire after 10 min.

Push subscriptions use the same owner check: `/api/v1/push/subscribe` and `/api/push/subscribe` require the owner JWT, and the Python gateway accepts a subscribe only with an `X-Nebula-Push-Subscribe-Hmac` signed by the Bun server.

## Hosts

`nebula host add <alias> --ssh <dest> [--ts-authkey-file <f> | --ts-oauth-client-file <f> --ts-tags <tags>] [--registry <url>] [--role ..] [--tags ..] [--dry-run]` probes the target once over BatchMode ssh, then runs four steps, each printing `<step>: done|skipped|failed: <reason>` and stopping at the first failure:

1. tailscale: skipped when logged in; else install and `tailscale up --auth-key=file:<0600 tmp> --ssh --hostname=<alias>`. The key reaches the host on ssh stdin, never argv. With an OAuth client file, `scripts/ts-mint-authkey.sh` mints a one-off, preauthorized, tagged key that expires in 600 s.
2. nebula: skipped when the host runs the latest release; else runs `install.sh`.
3. mise: skipped when present; else the official installer.
4. registry: `PUT /api/v1/hosts/<alias>` (C3) with os, arch, version and tailnet name read from the host. Always runs.

Installers are downloaded to a temp file before `sh` runs them, so a failed download fails the step. `--dry-run` probes and prints the plan only. `nebula host list [--json]` reads `GET /api/v1/hosts`. The remote-projects skill now names the registry as the host source.

In Nebula Home, registry rows define the known hosts and their ssh destination; `tailscale status --json` still decides online (matched by name or Tailscale IP). A registry host absent from tailscale is listed offline; an empty registry gives exactly the tailscale-only list. MCP `hosts_list` reads it.

## Sync

### Laptop-driven sync (faster)

- `nebula remote <host> sync` runs the git step over checkouts 8 at a time, output in checkout order; `nebula remote <h1,h2,..> sync` runs hosts in parallel.
- `ssh_batch_opts()` adds `ControlMaster=auto`, `ControlPath=/tmp/nebula-ssh-<uid>/%C`, `ControlPersist=60`, and only when that dir is a real directory owned by the caller with mode 0700 (re-checked on every call); otherwise plain BatchMode options. The relay keeps `ControlPath=none`.
- `scripts/sync-skills.sh` writes `~/.agents/.sync-stamp` on the host after a successful sync (digest of path, size and mtime of every rsynced file). `--check` compares it with one ssh call and prints `differ: 0` or `differ: stale`; `--check --deep` keeps the full content cksum. `remote status` reads the stamp.

### Event-driven fast-forward (`fleet-infra-14`)

- `POST /api/v1/hooks/github` is exempt from bearer auth. It verifies `X-Hub-Signature-256` (HMAC-SHA256 over the raw body, constant-time): 503 when no secret is configured, 401 on a bad or missing signature, 204 for non-push events, 202 for an accepted push.
- Poller: off unless repos are configured; runs `git ls-remote <url> refs/heads/*` every 60 s by default and triggers once per head change (the first read is the baseline).
- Fan-out: every online host (registry, else tailscale) runs `nebula checkout ff --repo <name> --json` locally or over ssh, in parallel, with a 30 s default timeout. A host whose binary lacks the verb gets an `unsupported` row. A push to perseu-stack runs `checkout ff --repo perseu-stack --skills --json`.
- One run per repo at a time; a push during a run schedules exactly one rerun. `GET /api/v1/sync/last` returns the last run per repo. One web push, counts and names only, fires when a row is refused or a host failed.

## Real-time, phase A

- `HostStreams` keeps one `nebula events --follow --json --active --all` per online host (spawned locally, over ssh with the fleet's ssh options remotely) and folds it into a per-host projection of agents and worktrees. Reconnect backoff is 2 s to 30 s; a ping gap over 45 s kills the stream; a binary without the verb falls back to the poll and the stream is retried every 10 min.
- `Fleet` answers listings from the projection while the stream is live, else from the old poll, which passes `--active` once the host's stream has spoken. Archived rows are left out unless `archived=true` is asked, which always polls.
- `agent_wait` (MCP and `POST /api/v1/agents/wait`) wakes on a matching transition; a dropped stream, offline host or reconnect snapshot makes it re-check and fall back to `nebula agent wait` for the remaining time. `/api/v1/events` sends `event: fleet` frames as changes arrive.
- `notifyTransitions` sends one web push per move into `finished` or `needs_feedback`: owner rows only (not mirrors), not for (re)connect snapshots, not for archived rows, de-duplicated per agent and status. Title `<name> <status>`, body `project@host`.
- Measured on a vn instance (reports/e2e-verify.md): `GET /api/v1/agents` answered in under 1 ms after the first call; an agent wait returned 1 ms after the daemon's `finished` timestamp.

## Configuration (names only)

| Where | Names |
|---|---|
| Daemon `config.json` | `secrets.enabled`, `secrets.provider`, `secrets.site_url`, `secrets.identity_file`, `secrets.projects.<name>.{project_id, environment, path}` (see secrets.md) |
| Daemon env | `INFISICAL_UNIVERSAL_AUTH_CLIENT_ID`, `INFISICAL_UNIVERSAL_AUTH_CLIENT_SECRET` |
| TUI config (`fleet-infra-06`) | `skills_repo` |
| Infisical env file (`~/.config/infisical/infisical.env`, `--env-file`) | `INFISICAL_BIND`, `INFISICAL_PORT`, `SITE_URL`, `ENCRYPTION_KEY`, `AUTH_SECRET`, `POSTGRES_PASSWORD` |
| `nebula host` | `NH_API_URL`, `NH_API_TOKEN` (env, then `~/.config/nebula-home.env`), `NEBULA_RELEASE_VERSION`, `NEBULA_INSTALL_URL`, `NEBULA_MISE_INSTALL_URL`; OAuth client file keys `TS_OAUTH_CLIENT_ID`, `TS_OAUTH_CLIENT_SECRET` |
| Nebula Home streams and push | `NH_HOST_STREAMS` (`0` disables streams), `NOTIFY_TRANSITIONS` (`0` disables transition pushes) |
| Broker | `R2_BROKER_CF_ACCOUNT_ID` (or `CF_ACCOUNT_ID`), `R2_BROKER_CF_API_TOKEN`, `R2_BROKER_PARENT_ACCESS_KEY_ID`, `R2_BROKER_ALLOWLIST`, `R2_BROKER_MAX_TTL_SECONDS`, `R2_BROKER_CF_API_BASE` |
| Owner check | `CF_ACCESS_AUD`, `CF_ACCESS_OWNER_EMAIL`, `CF_ACCESS_CERTS_URL`, `NEBULA_WEB_PUSH_SUBSCRIBE_SECRET` (Bun and gateway) |
| Sync (`fleet-infra-14`) | `NH_GITHUB_WEBHOOK_SECRET`, `NH_SYNC_POLL_REPOS`, `NH_SYNC_POLL_INTERVAL_S`, `NH_SYNC_TIMEOUT_MS`, `NH_SYNC_SKILLS_REPO` |

Deploy steps the code does not do: set `NEBULA_WEB_PUSH_SUBSCRIBE_SECRET` in both the Bun and gateway environments, set `CF_ACCESS_AUD` and `CF_ACCESS_OWNER_EMAIL`, and purge push subscriptions saved before the owner check (the gateway store `NEBULA_WEB_PUSH_STORE` and the `push_subscriptions` table).

## Deferred

- Phase B bus: NATS + JetStream on leaseweb (tailnet only, NKey per host), daemons publishing state and handling commands; only if phase A hits its limits (more than ~6 hosts, or the laptop must push outbound).
- Tailscale ACL and tag policy, Cloudflare Access bypass rules, moving the findl tunnels (findl ends 2027-01-02), migrating real secrets into the vault, deleting the `.env` tar path, Agent37 enrolment, any deploy.

## Known limits and follow-ups

- Agent CLIs write their own JSONL transcripts outside the PTY; injected values the agent reads are not redacted there. Values under 8 bytes and transformed values are not masked (secrets.md).
- The vault fetch blocks a Tokio worker up to 5 s per spawn; values with `\r`, `\n` or `\0` are not rejected before the curl config.
- `check-binds.sh` does not see `docker-compose.override.yml` (a bare `docker compose up` does), lets `network_mode: host` through, and exits 1, the finding code, when docker or a recent python is missing.
- `host add`: alias not validated at the CLI, `--ts-tags` not tied to the OAuth flag, `~/.cargo/bin` not on the probe PATH.
- Remote sync does not warm one ssh master before fanning out; `SSH_BATCH_OPTS` is still public beside `ssh_batch_opts()`.
- `checkout ff`: a failed `--skills` install step is not printed in text mode; a `git status` error reads as `dirty`.
- Streams: a non-object JSON line stalls the reader up to the 45 s ping gap; a failed SSE write leaks its listener. Remote streams, reconnect and the unsupported fallback were not run against real hosts.
- Broker: a double approve mints twice; the approve page is inline HTML outside `web/app`; an unknown JWKS `kid` refetches with no cooldown; the comma-form allowlist is untested and defaults to read-only.
- Registry: the local machine can be listed twice; the host-source expression exists twice in `index.ts`.
- Sync endpoint: a persistent poll error is not logged; the parallel fan-out test does not assert parallelism.
