#!/usr/bin/env bash
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
repo_root=$(cd "$here/../.." && pwd)

"$here/check-binds.sh" --env-file "${INFISICAL_ENV_FILE:-$HOME/.config/infisical/infisical.env}"

INFISICAL_URL="${INFISICAL_URL:-http://127.0.0.1:8080}"
OUT_FILE="${OUT_FILE:-$repo_root/.scratch/fleet-infra/infisical-local.env}"
ADMIN_EMAIL="${ADMIN_EMAIL:-admin@nebula.local}"
ORG_NAME="${ORG_NAME:-nebula-local}"
PROJECT_NAME="${PROJECT_NAME:-nebula-local}"
PROJECT_ENV="${PROJECT_ENV:-dev}"
SECRET_PATH="${SECRET_PATH:-/}"
SECRET_NAME="${SECRET_NAME:-NEBULA_SMOKE_SECRET}"
IDENTITY_NAME="${IDENTITY_NAME:-nebula-local-daemon}"

exec env \
  INFISICAL_URL="$INFISICAL_URL" \
  OUT_FILE="$OUT_FILE" \
  ADMIN_EMAIL="$ADMIN_EMAIL" \
  ORG_NAME="$ORG_NAME" \
  PROJECT_NAME="$PROJECT_NAME" \
  PROJECT_ENV="$PROJECT_ENV" \
  SECRET_PATH="$SECRET_PATH" \
  SECRET_NAME="$SECRET_NAME" \
  IDENTITY_NAME="$IDENTITY_NAME" \
  python3 - <<'PY'
import json
import os
import secrets
import sys
import time
import urllib.error
import urllib.parse
import urllib.request

BASE = os.environ["INFISICAL_URL"].rstrip("/")
OUT_FILE = os.environ["OUT_FILE"]
ADMIN_EMAIL = os.environ["ADMIN_EMAIL"]
ORG_NAME = os.environ["ORG_NAME"]
PROJECT_NAME = os.environ["PROJECT_NAME"]
PROJECT_ENV = os.environ["PROJECT_ENV"]
SECRET_PATH = os.environ["SECRET_PATH"]
SECRET_NAME = os.environ["SECRET_NAME"]
IDENTITY_NAME = os.environ["IDENTITY_NAME"]

parsed = urllib.parse.urlparse(BASE)
if parsed.hostname not in ("127.0.0.1", "localhost", "::1") and os.environ.get("ALLOW_NON_LOOPBACK") != "1":
    sys.exit(f"refusing non-loopback INFISICAL_URL={BASE!r} (set ALLOW_NON_LOOPBACK=1 to override)")


def request(method: str, path: str, payload: dict | None = None, token: str | None = None) -> tuple[int, dict]:
    headers = {"Accept": "application/json"}
    data = None
    if payload is not None:
        headers["Content-Type"] = "application/json"
        data = json.dumps(payload).encode("utf-8")
    if token is not None:
        headers["Authorization"] = f"Bearer {token}"
    req = urllib.request.Request(f"{BASE}{path}", data=data, headers=headers, method=method)
    try:
        with urllib.request.urlopen(req, timeout=10) as resp:
            raw = resp.read().decode("utf-8")
            return resp.status, (json.loads(raw) if raw else {})
    except urllib.error.HTTPError as exc:
        raw = exc.read().decode("utf-8", errors="replace")
        try:
            body = json.loads(raw) if raw else {}
        except json.JSONDecodeError:
            body = {"raw": raw}
        return exc.code, body


def read_env_file(path: str) -> dict[str, str]:
    vals: dict[str, str] = {}
    with open(path, encoding="utf-8") as fh:
        for line in fh:
            line = line.strip()
            if not line or line.startswith("#") or "=" not in line:
                continue
            k, v = line.split("=", 1)
            vals[k.strip()] = v.strip()
    return vals


def write_env_file_0600(path: str, entries: list[tuple[str, str]]) -> None:
    parent = os.path.dirname(os.path.abspath(path))
    os.makedirs(parent, exist_ok=True)
    tmp_path = f"{path}.tmp.{os.getpid()}"
    fd = os.open(tmp_path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as fh:
            for k, v in entries:
                fh.write(f"{k}={v}\n")
        os.chmod(tmp_path, 0o600)
        os.replace(tmp_path, path)
    except Exception:
        if os.path.exists(tmp_path):
            os.unlink(tmp_path)
        raise


def wait_for_status() -> None:
    deadline = time.time() + 60
    last_err = None
    while time.time() < deadline:
        try:
            code, _ = request("GET", "/api/status")
            if code == 200:
                return
            last_err = f"HTTP {code}"
        except Exception as exc:
            last_err = str(exc)
        time.sleep(1)
    sys.exit(f"Infisical not ready at {BASE}/api/status: {last_err}")


def extract_bootstrap_token(body: dict) -> str:
    ident = body.get("identity") or {}
    creds = ident.get("credentials") or {}
    tok = creds.get("token") or ident.get("token") or body.get("token")
    if not tok:
        sys.exit(f"bootstrap response missing admin token (keys: {sorted(body.keys())})")
    return tok


wait_for_status()

admin_password = f"Nebula!{secrets.token_hex(12)}9aA"
code, boot = request(
    "POST",
    "/api/v1/admin/bootstrap",
    {"email": ADMIN_EMAIL, "password": admin_password, "organization": ORG_NAME},
)

if code not in (200, 201):
    if os.path.isfile(OUT_FILE):
        existing = read_env_file(OUT_FILE)
        cid = existing.get("INFISICAL_UNIVERSAL_AUTH_CLIENT_ID")
        csec = existing.get("INFISICAL_UNIVERSAL_AUTH_CLIENT_SECRET")
        if cid and csec:
            lcode, _ = request("POST", "/api/v1/auth/universal-auth/login", {"clientId": cid, "clientSecret": csec})
            if lcode == 200:
                print(f"already bootstrapped; existing creds verified (login HTTP {lcode}) at {OUT_FILE}")
                sys.exit(0)
    msg = boot.get("message") or boot.get("error") or f"HTTP {code}"
    sys.exit(f"admin bootstrap failed (HTTP {code}: {msg}); reset with 'docker compose down -v' for a fresh stack")

admin_token = extract_bootstrap_token(boot)
org_id = (boot.get("organization") or {}).get("id")
if not org_id:
    sys.exit("bootstrap response missing organization.id")

code, proj_body = request(
    "POST",
    "/api/v1/projects",
    {"projectName": PROJECT_NAME, "type": "secret-manager", "shouldCreateDefaultEnvs": True},
    token=admin_token,
)
if code not in (200, 201):
    sys.exit(f"create project failed (HTTP {code}: {proj_body.get('message', proj_body)})")
project = proj_body.get("project") or proj_body
project_id = project.get("id")
if not project_id:
    sys.exit("create project response missing project.id")

existing_envs = {e.get("slug") for e in project.get("environments", [])}
if PROJECT_ENV not in existing_envs:
    code, env_body = request(
        "POST",
        f"/api/v1/projects/{project_id}/environments",
        {"name": PROJECT_ENV, "slug": PROJECT_ENV},
        token=admin_token,
    )
    if code not in (200, 201):
        sys.exit(f"create environment {PROJECT_ENV} failed (HTTP {code}: {env_body.get('message', env_body)})")

secret_value = f"nebula_smoke_{secrets.token_hex(12)}"
code, sec_body = request(
    "POST",
    f"/api/v3/secrets/raw/{urllib.parse.quote(SECRET_NAME, safe='')}",
    {
        "workspaceId": project_id,
        "environment": PROJECT_ENV,
        "secretPath": SECRET_PATH,
        "secretValue": secret_value,
        "type": "shared",
    },
    token=admin_token,
)
if code not in (200, 201):
    sys.exit(f"create secret {SECRET_NAME} failed (HTTP {code}: {sec_body.get('message', sec_body)})")

code, ident_body = request(
    "POST",
    "/api/v1/identities",
    {"name": IDENTITY_NAME, "organizationId": org_id, "role": "no-access"},
    token=admin_token,
)
if code not in (200, 201):
    sys.exit(f"create identity failed (HTTP {code}: {ident_body.get('message', ident_body)})")
identity_id = (ident_body.get("identity") or ident_body).get("id")
if not identity_id:
    sys.exit("create identity response missing identity.id")

code, ua_body = request(
    "POST",
    f"/api/v1/auth/universal-auth/identities/{identity_id}",
    {},
    token=admin_token,
)
if code not in (200, 201):
    sys.exit(f"attach universal-auth failed (HTTP {code}: {ua_body.get('message', ua_body)})")
client_id = (ua_body.get("identityUniversalAuth") or ua_body).get("clientId")
if not client_id:
    sys.exit("attach universal-auth response missing clientId")

code, cs_body = request(
    "POST",
    f"/api/v1/auth/universal-auth/identities/{identity_id}/client-secrets",
    {"description": "nebula-local-bootstrap", "numUsesLimit": 0, "ttl": 0},
    token=admin_token,
)
if code not in (200, 201):
    sys.exit(f"create client secret failed (HTTP {code}: {cs_body.get('message', cs_body)})")
client_secret = cs_body.get("clientSecret")
if not client_secret:
    sys.exit("create client secret response missing clientSecret")

code, mem_body = request(
    "POST",
    f"/api/v1/projects/{project_id}/memberships/identities/{identity_id}",
    {"role": "viewer"},
    token=admin_token,
)
if code not in (200, 201):
    sys.exit(f"grant project membership failed (HTTP {code}: {mem_body.get('message', mem_body)})")

write_env_file_0600(
    OUT_FILE,
    [
        ("INFISICAL_SITE_URL", BASE),
        ("INFISICAL_PROJECT_ID", project_id),
        ("INFISICAL_ENV", PROJECT_ENV),
        ("INFISICAL_SECRET_PATH", SECRET_PATH),
        ("INFISICAL_SECRET_NAME", SECRET_NAME),
        ("INFISICAL_UNIVERSAL_AUTH_CLIENT_ID", client_id),
        ("INFISICAL_UNIVERSAL_AUTH_CLIENT_SECRET", client_secret),
    ],
)

login_code, login_body = request(
    "POST",
    "/api/v1/auth/universal-auth/login",
    {"clientId": client_id, "clientSecret": client_secret},
)
if login_code != 200 or not login_body.get("accessToken"):
    sys.exit(f"universal-auth verification login failed (HTTP {login_code})")

query = urllib.parse.urlencode(
    {"workspaceId": project_id, "environment": PROJECT_ENV, "secretPath": SECRET_PATH}
)
read_code, read_body = request("GET", f"/api/v3/secrets/raw?{query}", token=login_body["accessToken"])
if read_code != 200:
    sys.exit(f"secret read verification failed (HTTP {read_code})")
names = [s.get("secretKey") for s in read_body.get("secrets", [])]
if SECRET_NAME not in names:
    sys.exit(f"secret {SECRET_NAME} not returned by project read (got keys: {names})")

probe_code, probe_body = request(
    "POST",
    "/api/v1/projects",
    {"projectName": "nebula-priv-probe", "type": "secret-manager"},
    token=login_body["accessToken"],
)
if probe_code in (200, 201):
    probe_id = (probe_body.get("project") or probe_body).get("id")
    if probe_id:
        request("DELETE", f"/api/v1/projects/{probe_id}", token=login_body["accessToken"])
    sys.exit(f"identity is over-privileged: POST /api/v1/projects succeeded (HTTP {probe_code})")
if probe_code != 403:
    sys.exit(f"unexpected response to POST /api/v1/projects probe (HTTP {probe_code})")

print(
    f"bootstrapped {BASE}: project={PROJECT_NAME} ({project_id}), env={PROJECT_ENV}, "
    f"secret={SECRET_NAME} (len={len(secret_value)}), login=HTTP {login_code}, read=HTTP {read_code}, "
    f"create_project_probe=HTTP {probe_code}, creds={OUT_FILE} (mode 0600)"
)
PY
