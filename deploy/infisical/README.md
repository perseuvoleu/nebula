# Self-Hosted Infisical

Docker Compose stack for Nebula's central secrets vault (Infisical + PostgreSQL + Redis). Only the `infisical` container publishes a port, and `check-binds.sh` enforces that it binds to loopback (`127.0.0.0/8`, `::1`) or a Tailscale address (`100.64.0.0/10`, `fd7a:115c:a1e0::/48`).

The stack's env file holds `ENCRYPTION_KEY`, `AUTH_SECRET` and `POSTGRES_PASSWORD`. It lives outside the repository, by default `~/.config/infisical/infisical.env`, because nebula copies a checkout's git-ignored `.env` files to new worktrees and remote twins. Every `docker compose` and `check-binds.sh` call takes it with `--env-file`; `check-binds.sh` refuses a `.env` beside the compose file. The commands below assume:

```bash
ENV_FILE=~/.config/infisical/infisical.env
```

## Tailnet Bind on `leaseweb`

1. Copy `.env.example` to `$ENV_FILE` with mode `0600` and populate the generated keys:
   ```bash
   umask 077
   mkdir -p "$(dirname "$ENV_FILE")"
   cp .env.example "$ENV_FILE"
   ```
2. Set `INFISICAL_BIND` to the host's Tailscale IPv4 address (`tailscale ip -4`) and set `SITE_URL` to match (or the Cloudflare Access HTTPS hostname if exposed via tunnel):
   ```bash
   INFISICAL_BIND=100.x.y.z
   INFISICAL_PORT=8080
   SITE_URL=http://100.x.y.z:8080
   ```
3. Verify the compose file before starting:
   ```bash
   ./check-binds.sh --env-file "$ENV_FILE" docker-compose.yml
   docker compose --env-file "$ENV_FILE" up -d
   ```
4. Confirm the host socket is bound only to the tailnet IP (never `0.0.0.0` or `::`):
   ```bash
   ss -tlnp | grep 8080
   curl -s "http://${INFISICAL_BIND}:8080/api/status"
   ```

## Backing Up `ENCRYPTION_KEY` and `AUTH_SECRET` with `age`

Losing `ENCRYPTION_KEY` makes every encrypted secret in PostgreSQL unrecoverable. Back up the keys off-host encrypted with `age`:

```bash
grep -E '^(ENCRYPTION_KEY|AUTH_SECRET|POSTGRES_PASSWORD)=' "$ENV_FILE" \
  | age -r "$(cat ~/.config/age/key.pub)" -o infisical-keys.env.age
```

Store `infisical-keys.env.age` in a separate backup location (not only on the host running Infisical). To restore on a fresh host:

```bash
age -d -i ~/.config/age/key.txt infisical-keys.env.age
```

Also schedule regular logical PostgreSQL backups (`docker compose --env-file "$ENV_FILE" exec -T postgres pg_dump -U infisical infisical | age -r ... > infisical-db.sql.age`).

## Machine Identities (One per Host)

Create one Universal Auth machine identity per Nebula host (for example `host-leaseweb`, `host-macbook-pro`, `vm-<name>`) rather than sharing credentials across machines:

- Assign the identity the `no-access` organization role so a leaked host credential cannot create projects or read organization-wide resources.
- Grant each host identity only the projects it actually runs (typically `viewer` role for read-only secret injection).
- Store the host's `INFISICAL_UNIVERSAL_AUTH_CLIENT_ID` and `INFISICAL_UNIVERSAL_AUTH_CLIENT_SECRET` in a mode-`0600` file referenced by Nebula's daemon config (or in the daemon's environment; Nebula scrubs `INFISICAL_*` before spawning agent PTYs).
- Revoke a compromised or retired host by deleting its machine identity or client secret without affecting other hosts.

## Project and Environment Layout

This layout matches Nebula daemon's secret provider config (ticket 02):

- **Daemon config:** `secrets.enabled = true`, `secrets.provider = "infisical"`, `secrets.site_url = "http://<bind>:8080"`.
- **Per-project mapping:** `{ "project_id": "<uuid>", "environment": "<slug>", "path": "/" }`.
- **Projects:** one Infisical project per Nebula repository (for example `nebula`, `fleto`, `nebula-local` for local testing).
- **Environments:** use `dev` for local bootstrap/testing, and `local`, `leaseweb`, `vm`, `prod` as needed per host tier.
- **Paths:** `/` by default, or `/<service>` when a monorepo needs separate secret sets.

## Upgrading

1. Back up the database before changing the image tag:
   ```bash
   docker compose --env-file "$ENV_FILE" exec -T postgres pg_dump -U "${POSTGRES_USER:-infisical}" "${POSTGRES_DB:-infisical}" > backup.sql
   ```
2. Update the default tag in `docker-compose.yml` (or set `INFISICAL_IMAGE` in `$ENV_FILE`).
3. Pull and recreate:
   ```bash
   docker compose --env-file "$ENV_FILE" pull infisical
   docker compose --env-file "$ENV_FILE" up -d
   ```
4. Check health and migrations:
   ```bash
   curl -s "http://${INFISICAL_BIND:-127.0.0.1}:${INFISICAL_PORT:-8080}/api/status"
   docker compose --env-file "$ENV_FILE" logs --tail=50 infisical
   ```

## Local End-to-End Test Stack

```bash
docker compose --env-file "$ENV_FILE" -f deploy/infisical/docker-compose.yml up -d
INFISICAL_ENV_FILE="$ENV_FILE" deploy/infisical/bootstrap-local.sh
```

`bootstrap-local.sh` runs `check-binds.sh` against `$INFISICAL_ENV_FILE` (default `~/.config/infisical/infisical.env`), verifies the stack on `127.0.0.1:8080`, initializes the admin account, creates a `nebula-local` project with one secret in `dev`, creates a Universal Auth machine identity with access to that project, and writes its credentials to a mode-`0600` file under `.scratch/fleet-infra/infisical-local.env`.

To tear down the local stack and remove its volumes:

```bash
docker compose --env-file "$ENV_FILE" -f deploy/infisical/docker-compose.yml down -v
```
