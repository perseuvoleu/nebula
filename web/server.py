#!/usr/bin/env python3
"""Single-user Nebula mobile gateway. Bind only to loopback behind HTTPS.

Owns authentication, the enabled-project scope, argument-safe Nebula CLI control and the
read-only Pi conversation contract (see pi_history.py). Serves the built React app from
`web/static` through a startup allowlist: no directory listing, no arbitrary file reads.
"""
import base64
import datetime
import hmac
import json
import os
from pathlib import Path
import re
import secrets
import shutil
import socket
import sqlite3
import stat
import subprocess
import sys
import threading
import tempfile
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import parse_qs, quote, unquote, urlsplit

import pi_history
import claude_history
import serverless
import usage

STATIC = Path(__file__).parent / "static"
KINDS = {"pi", "claude", "codex", "cursor"}
ATTEMPT = re.compile(r"[A-Za-z0-9_-]{4,64}")
ROUTE = re.compile(r"/(?:serverless|code|rag|decisions|inbox|c/[A-Za-z0-9._@%-]{1,80}|p/[A-Za-z0-9._@%-]{1,80}(?:/s/[A-Za-z0-9._-]{1,80})?"
                   r"|board(?:/decisions(?:/p/[A-Za-z0-9._@%-]{1,80}|/home)?|(?:/p/[A-Za-z0-9._@%-]{1,80}|/home)?(?:/c/[A-Za-z0-9._@%-]{1,80})?))?/?")
ASSET_TYPES = {".html": "text/html", ".js": "text/javascript", ".css": "text/css", ".svg": "image/svg+xml",
               ".png": "image/png", ".ico": "image/x-icon", ".webmanifest": "application/manifest+json",
               ".json": "application/json", ".woff2": "font/woff2", ".woff": "font/woff", ".txt": "text/plain",
               ".map": "application/json"}
IDENTITY_TTL = 5.0
MAX_IMAGE_B64 = 14_000_000  # 10 MB of image bytes once base64-encoded
IMAGE_MAGIC = ((b"\x89PNG\r\n\x1a\n", "png"), (b"\xff\xd8\xff", "jpg"), (b"GIF87a", "gif"), (b"GIF89a", "gif"), (b"RIFF", "webp"))
TRANSIENT = {502, 503, 504}  # gateway/CLI trouble: reported as an error, not as a capability
PUSH_STATES = {"finished", "needs_feedback"}
ULID = re.compile(r"[0-7][0-9A-HJKMNP-TV-Z]{25}")
BOARD_REF = re.compile(ULID.pattern + r"|#?(?P<number>[0-9]+)(?:@[A-Za-z0-9._-]+)?")
CURSOR = re.compile(r"[A-Za-z0-9]{1,64}\.[0-9]{1,20}")
PAGE = re.compile(CURSOR.pattern + r"@[0-9]{1,20}")
NAME = re.compile(r"[A-Za-z0-9][A-Za-z0-9._-]{0,79}")
STAGES = {"backlog", "next", "doing", "review", "done"}
ROLES = {"worker", "review", "fix", "verify", "research"}
BOARD_EXITS = {3: (503, "Board host unreachable; nothing was sent"),
               4: (504, "Outcome unknown; repeat the same action to finish it"),
               5: (404, "Card not found"), 6: (409, "The card changed; refresh and try again")}
APPROVE_EXITS = {4: BOARD_EXITS[4], 5: (404, "Session no longer available"),
                 6: (409, "The session moved on or shows a menu; nothing was sent")}
SEND_EXITS = {1: (409, "The session did not take the reply; open it"), 2: (409, "Reply refused; nothing was sent"),
              3: (504, "Delivery unconfirmed; open the session before retrying"),
              4: (409, "The session's input is busy; nothing was sent"),
              6: (409, "The session moved on; nothing was sent")}
MAX_REPLY = 1000  # bytes `agent send` types raw; more would arrive as a paste
MAX_DISMISSED = 500
PUSH_WINDOW = 90  # seconds between two pushes; what happens inside is one digest
REMIND_AFTER = (30 * 60, 2 * 3600, 8 * 3600)  # seconds a session waits before each reminder
GRANT_TTL, GRANT_STEP = 3600, 1800
ARTIFACT_TYPES = {**ASSET_TYPES, ".htm": "text/html", ".xhtml": "application/xhtml+xml", ".jpg": "image/jpeg", ".jpeg": "image/jpeg", ".gif": "image/gif",
                  ".webp": "image/webp", ".md": "text/markdown", ".pdf": "application/pdf", ".csv": "text/csv",
                  ".log": "text/plain", ".mp4": "video/mp4", ".webm": "video/webm"}
CSP = ("default-src 'self'; script-src 'self'; style-src 'self'; img-src 'self' data: blob:; connect-src 'self'; "
       "worker-src 'self'; manifest-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'self'")


class Problem(Exception):
    def __init__(self, status, message, extra=None):
        self.status, self.message, self.extra = status, message, extra or {}


def write_private(path, value):
    """Replace a JSON file atomically, readable by this user only."""
    path.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
    descriptor, name = tempfile.mkstemp(prefix=".push-", dir=path.parent)
    temporary = Path(name)
    try:
        with os.fdopen(descriptor, "w") as file:
            json.dump(value, file)
        temporary.replace(path)
    finally:
        temporary.unlink(missing_ok=True)


def wait_key(row):
    """One wait of one session: a later question has another timestamp."""
    return row["id"], row.get("status_changed_at") or 0


def named(names, limit=3):
    return ", ".join(names[:limit]) + (f" +{len(names) - limit}" if len(names) > limit else "")


class PushService:
    """Persistent Web Push subscriptions and grouped agent notifications.

    The first event goes out at once. What follows within `window` seconds is held and leaves as one
    digest, which replaces the previous notification on the device.
    """

    def __init__(self, private_key, subject, storage, *, sender=None, public_key=None, window=PUSH_WINDOW, clock=time.time):
        self.storage = Path(storage)
        self.lock = threading.Lock()
        self.rows = {}  # (project, agent id) -> its row at the last poll
        self.reminded = {}  # (project, agent id) -> (wait key, reminders due so far)
        self.dismissed = set()
        self.queue = {}  # event key -> ("wait" | "finished", (project, agent id)) or ("notice", payload)
        self.window, self.clock, self.sent_at = window, clock, None
        if sender is None:
            try:
                from cryptography.hazmat.primitives import serialization
                from py_vapid import Vapid
                from pywebpush import webpush
                from requests import Session
            except ImportError as error:
                raise ValueError("Web Push dependencies missing; install web/requirements.txt") from error
            key = Path(private_key)
            if not key.is_absolute() or not key.is_file():
                raise ValueError("NEBULA_WEB_VAPID_PRIVATE_KEY must be an absolute existing file")
            vapid = Vapid.from_file(str(key))
            raw = vapid.public_key.public_bytes(serialization.Encoding.X962,
                                                serialization.PublicFormat.UncompressedPoint)
            public_key = base64.urlsafe_b64encode(raw).decode().rstrip("=")
            class PushSession(Session):
                """Send only to the validated provider, without netrc, proxies or redirects."""

                def request(self, method, url, **kwargs):
                    """Prevent a provider redirect from forwarding encrypted payloads elsewhere."""
                    kwargs["allow_redirects"] = False
                    return super().request(method, url, **kwargs)

            transport = PushSession()
            transport.trust_env = False
            sender = lambda subscription, data: webpush(
                subscription_info=subscription, data=json.dumps(data), vapid_private_key=vapid,
                vapid_claims={"sub": subject}, ttl=300, timeout=10, requests_session=transport)
        self.sender, self.public_key = sender, public_key
        if not isinstance(public_key, str) or len(public_key) < 80:
            raise ValueError("Invalid VAPID public key")

    @staticmethod
    def validate(subscription):
        if not isinstance(subscription, dict) or set(subscription) not in ({"endpoint", "keys"}, {"endpoint", "keys", "expirationTime"}):
            raise Problem(400, "Invalid push subscription")
        endpoint, keys = subscription["endpoint"], subscription["keys"]
        try:
            parsed = urlsplit(endpoint) if isinstance(endpoint, str) else None
            hostname = parsed.hostname if parsed else None
            port = parsed.port if parsed else None
        except ValueError:
            parsed, hostname = None, None
        if (parsed is None or parsed.scheme != "https" or not hostname or parsed.username
                or parsed.password or parsed.fragment or port not in (None, 443)
                or hostname not in {"web.push.apple.com", "fcm.googleapis.com", "updates.push.services.mozilla.com"}
                or re.search(r"[\x00-\x20\x7f\\]", endpoint) or len(endpoint) > 4096 or not isinstance(keys, dict)
                or set(keys) != {"p256dh", "auth"}):
            raise Problem(400, "Invalid push subscription")
        for name, minimum in (("p256dh", 40), ("auth", 8)):
            value = keys.get(name)
            if not isinstance(value, str) or not minimum <= len(value) <= 256 or not re.fullmatch(r"[A-Za-z0-9_-]+", value):
                raise Problem(400, "Invalid push subscription")
        return {"endpoint": endpoint, "keys": keys}

    def subscriptions(self):
        try:
            value = json.loads(self.storage.read_text())
        except (OSError, ValueError):
            return []
        if not isinstance(value, list):
            return []
        valid = []
        for subscription in value:
            try:
                valid.append(self.validate(subscription))
            except Problem:
                pass
        return valid

    def save(self, subscriptions):
        write_private(self.storage, subscriptions)

    def subscribe(self, subscription):
        subscription = self.validate(subscription)
        with self.lock:
            subscriptions = [s for s in self.subscriptions()
                             if isinstance(s, dict) and s.get("endpoint") != subscription["endpoint"]]
            subscriptions.append(subscription)
            self.save(subscriptions[-8:])

    def unsubscribe(self, endpoint):
        if not isinstance(endpoint, str) or len(endpoint) > 4096:
            raise Problem(400, "Invalid push endpoint")
        with self.lock:
            subscriptions = [s for s in self.subscriptions()
                             if isinstance(s, dict) and s.get("endpoint") != endpoint]
            self.save(subscriptions)

    def notify(self, payload):
        """Queue a server caller's notification: how many devices got it, or None while it waits for the digest."""
        with self.lock:
            self.queue["notice", *payload.values()] = ("notice", payload)
        return self.flush()

    def flush(self):
        """Send everything queued as one push, unless the last one was under `window` seconds ago."""
        with self.lock:
            now = self.clock()
            if self.sent_at is not None and 0 <= now - self.sent_at < self.window:
                return None
            data = self.digest(list(self.queue.values()))
            self.queue.clear()
            if data is None:
                return None
            self.sent_at = now
        return self.deliver(data)

    def digest(self, events):
        """One payload for `events`, leaving out sessions that were answered or resumed since."""
        waiting = {key: row for key, row in self.rows.items()
                   if row["status"] == "needs_feedback" and wait_key(row) not in self.dismissed}
        asked = [key for kind, key in events if kind == "wait" and key in waiting]
        finished = [key for kind, key in events if kind == "finished" and self.rows.get(key, {}).get("status") == "finished"]
        notices = [payload for kind, payload in events if kind == "notice"]
        if not asked and not finished:
            if len(notices) < 2:
                return notices[0] if notices else None
        elif len(asked) + len(finished) == 1 and not notices and len(waiting) == len(asked):
            (project, session), row = (asked + finished)[0], self.rows[(asked + finished)[0]]
            return {"title": "Nebula", "tag": "nebula-inbox", "badge": len(waiting),
                    "body": f"{row['name']}: " + ("așteaptă răspunsul tău" if asked else "a terminat"),
                    "url": "/inbox" if asked else f"/p/{quote(project, safe='')}/s/{quote(session, safe='')}"}
        oldest = sorted(waiting.values(), key=lambda row: row.get("status_changed_at") or 0)
        groups = [("te așteaptă", [row["name"] for row in oldest]),
                  ("au terminat", [self.rows[key]["name"] for key in finished]),
                  ("mesaje", [payload["title"] for payload in notices])]
        return {"title": "Nebula", "tag": "nebula-inbox", "badge": len(waiting), "url": "/inbox" if waiting else "/code?view=all" if finished else "/",
                "body": " · ".join(f"{len(names)} {label}: {named(names)}" for label, names in groups if names)[:300]}

    def deliver(self, data):
        """Send to every stored subscription, prune expired ones; returns how many accepted it."""
        with self.lock:
            subscriptions = self.subscriptions()
        expired, sent = set(), 0
        for subscription in subscriptions:
            try:
                self.sender(subscription, data)
                sent += 1
            except Exception as error:
                response = getattr(error, "response", None)
                if getattr(response, "status_code", None) in {404, 410}:
                    expired.add(subscription["endpoint"])
                else:
                    print("Nebula Web Push delivery failed", file=sys.stderr, flush=True)
        if expired:
            with self.lock:
                self.save([s for s in self.subscriptions() if s.get("endpoint") not in expired])
        return sent

    def poll(self, gateway):
        with self.lock:
            if not self.subscriptions():
                for state in (self.rows, self.reminded, self.queue):
                    state.clear()
                return
        dismissed = gateway.dismissed()
        for project in gateway.projects:
            try:
                rows = [row for row in gateway.sessions(project) if not row["archived"]]
            except Problem:
                continue
            with self.lock:
                self.dismissed = dismissed
                self.observe(project, rows)
        self.flush()

    def observe(self, project, rows):
        """Queue what changed in one project since the last poll; the first sight of a session is silent."""
        present = {(project, row["id"]): row for row in rows}
        for key, row in present.items():
            previous, status = self.rows.get(key), row["status"]
            self.rows[key] = row
            asked_again = status == "needs_feedback" and previous is not None and wait_key(previous) != wait_key(row)
            if previous is not None and (previous["status"] != status or asked_again) and status in PUSH_STATES:
                self.queue[key] = ("wait" if status == "needs_feedback" else "finished", key)
            if status != "needs_feedback":
                self.reminded.pop(key, None)
                continue
            wait, since = wait_key(row), wait_key(row)[1]
            due = sum(self.clock() - since / 1000 >= age for age in REMIND_AFTER) if since else 0
            known = self.reminded.get(key)
            if known and known[0] == wait and due > known[1]:
                self.queue[key] = ("wait", key)
            self.reminded[key] = (wait, due)
        for key in [key for key in self.rows if key[0] == project and key not in present]:
            del self.rows[key]
            self.reminded.pop(key, None)


class StaticFiles:
    """Startup allowlist of regular files under the build directory (never symlinks, never re-scanned)."""

    def __init__(self, root):
        self.root = Path(root)
        self.files = {}
        if self.root.is_dir():
            for path in sorted(self.root.rglob("*")):
                relative = "/" + path.relative_to(self.root).as_posix()
                if (path.is_file() and not path.is_symlink() and path.suffix in ASSET_TYPES
                        and not any(part.startswith(".") for part in path.relative_to(self.root).parts)):
                    self.files[relative] = (path.read_bytes(), path.suffix)

    def lookup(self, path):
        """(file, mime, cache) for an asset, the app shell for client routes, else None."""
        if path == "/" or (path not in self.files and ROUTE.fullmatch(path)):
            shell = self.files.get("/index.html")
            return (shell[0], "text/html", "no-cache") if shell else None
        file = self.files.get(path)
        if not file:
            return None
        immutable = path.startswith("/assets/") and re.search(r"-[A-Za-z0-9_-]{6,}\.\w+$", path)
        return file[0], ASSET_TYPES[file[1]], "public, max-age=31536000, immutable" if immutable else "no-cache"


class Gateway:
    def __init__(self, token, origin, projects, binary="nebula", static=None, pi_agent_dir=None, db_path=None, *, preview_binary=None, push=None, usage_service, claude_config_dir=None, serverless_runs=None, notify_token=None, board_scope=None, artifacts=None, uploads_dir=None, inbox_store=None):
        if len(token) < 8:
            raise ValueError("NEBULA_WEB_TOKEN must contain at least 8 characters")
        if notify_token and notify_token == token:
            raise ValueError("NEBULA_WEB_NOTIFY_TOKEN must differ from NEBULA_WEB_TOKEN")
        parsed = urlsplit(origin)
        if (parsed.scheme not in {"http", "https"} or not parsed.netloc
                or parsed.path or parsed.query or parsed.fragment or parsed.username):
            raise ValueError("NEBULA_WEB_ORIGIN must be an exact origin without a trailing slash")
        if parsed.scheme != "https" and parsed.hostname not in {"localhost", "127.0.0.1"}:
            raise ValueError("Non-local access requires HTTPS")
        if not projects:
            raise ValueError("NEBULA_WEB_PROJECTS must list at least one project")
        self.token, self.origin, self.host = token, origin, parsed.netloc
        self.projects, self.binary = projects, binary
        # None explicitly disables optional preview discovery; never fall back to the main CLI.
        if preview_binary is not None and (not Path(preview_binary).is_absolute()
                or not Path(preview_binary).is_file() or not os.access(preview_binary, os.X_OK)):
            raise ValueError("NEBULA_WEB_PREVIEW_BINARY must be an absolute executable file")
        self.preview_binary = preview_binary
        self.static = static or StaticFiles(STATIC)
        self.pi_agent_dir = Path(pi_agent_dir) if pi_agent_dir else default_pi_agent_dir()
        self.claude_config_dir = Path(claude_config_dir) if claude_config_dir else Path.home() / ".claude"
        self.db_path = Path(db_path) if db_path else None
        self.hostname = os.environ.get("NEBULA_HOSTNAME") or socket.gethostname().split(".")[0]
        self.slots = threading.BoundedSemaphore(4)
        self.identities = {}  # (project, agent id) -> (native session id | None, reason, expires)
        self.lock = threading.Lock()
        self.checkout_lock = threading.Lock()
        self.push = push
        # None explicitly disables provider reads (e.g. synthetic previews).
        self.usage = usage_service
        self.serverless = serverless_runs
        self.notify_token = notify_token
        self.uploads = Path(uploads_dir) if uploads_dir else Path.home() / ".local/share/nebula/web-uploads"
        self.inbox_store = Path(inbox_store) if inbox_store else None
        self.inbox_lock = threading.Lock()
        self.board_scope = board_scope
        self.artifacts = Path(artifacts) if artifacts else None
        if self.artifacts is not None and (not self.artifacts.is_absolute() or not self.artifacts.is_dir()):
            raise ValueError("NEBULA_WEB_ARTIFACTS must be an absolute existing directory")
        self.artifact_key = secrets.token_bytes(32)

    def run(self, *args, json_output=True, binary=None, exits=None):
        if not self.slots.acquire(blocking=False):
            raise Problem(503, "Gateway busy; try again shortly")
        try:
            # Never inherit the parent agent's identity or pass gateway credentials to CLIs.
            env = {k: v for k, v in os.environ.items()
                   if not k.startswith(("NEBULA_", "MC_", "PI_"))}
            executable = binary or self.binary
            if binary is None and args[:1] == ("preview",):
                if (len(args) != 4 or args[1] != "--project" or args[2] not in self.projects
                        or args[3] != "status" or self.preview_binary is None):
                    raise Problem(503, "Preview status unavailable")
                executable = self.preview_binary
            result = subprocess.run([executable, *args], capture_output=True, text=True,
                                    errors="replace", timeout=20, env=env)
            if result.returncode and exits is not None:
                raise Problem(*exits.get(result.returncode, (502, "Nebula command failed")))
            if result.returncode:
                raise Problem(502, result.stderr.strip()[:2000] or "Nebula command failed")
            return json.loads(result.stdout) if json_output else result.stdout
        except subprocess.TimeoutExpired:
            raise Problem(504, "Nebula timed out. Check sessions before retrying an action.")
        except (OSError, ValueError):
            raise Problem(502, "Cannot read Nebula response; check the gateway installation")
        finally:
            self.slots.release()

    def project(self, value):
        if not isinstance(value, str) or value not in self.projects:
            raise Problem(403, "Project is not enabled")
        return value

    def sessions(self, project):
        return self.run("agent", "list", "--project", project)

    # --- decision inbox --------------------------------------------------------------------

    def dismissed(self):
        """The waits the user put aside, as wait_key() names them."""
        try:
            stored = json.loads(self.inbox_store.read_text()) if self.inbox_store else []
            return {(entry[0], entry[1]) for entry in stored}
        except (OSError, ValueError, TypeError, LookupError):
            return set()

    def set_dismissed(self, wait, hidden):
        if self.inbox_store is None:
            raise Problem(503, "Inbox storage is not configured")
        with self.inbox_lock:
            kept = sorted(self.dismissed() - {wait}, key=lambda entry: entry[1])
            write_private(self.inbox_store, [*kept, *([wait] if hidden else [])][-MAX_DISMISSED:])

    def inbox(self):
        """Everything waiting on the user within this gateway's scope, dismissed waits included and marked."""
        reply = self.run("inbox", "--json", *(() if self.board_scope else ("--no-board",)))
        dismissed, items = self.dismissed(), []
        for item in reply["items"]:
            here = item["selector"] is not None
            if not (item["selector"] in self.projects if here else self.board_scope and self.board_scope.allows(item["project"])):
                continue
            session, card = item["kind"] == "session", item["card"]
            if card and not (self.board_scope and self.board_scope.allows(card["project"])):
                card = None
            items.append({**item, "card": card, "dismissed": session and (item["id"], item["since"]) in dismissed,
                          # An approval is one key press, so it needs the question on screen first.
                          "approvable": not session or (here and bool(item["ask"]))})
        return items, bool(self.board_scope and reply["board_error"])

    def resolve(self, body):
        """Answer one inbox item, only while it is still the wait the user saw."""
        action = field(body, "action", choices={"approve", "reply", "dismiss", "restore"})
        ident, since = field(body, "id", NAME), body.get("since")
        if not isinstance(since, int) or isinstance(since, bool) or not 0 <= since < 2 ** 53:
            raise Problem(400, "Invalid since")
        if action == "restore":
            self.set_dismissed((ident, since), False)
            return {"ok": True}
        text = field(body, "text", limit=MAX_REPLY) if action == "reply" else None
        if text and (len(text.encode()) > MAX_REPLY or not text.isprintable()):
            raise Problem(400, "A reply is one line of at most 1000 bytes")
        item = next((i for i in self.inbox()[0] if (i["id"], i["since"]) == (ident, since)), None)
        if item is None:
            raise Problem(409, "No longer waiting; the inbox was refreshed")
        if item["kind"] == "proposal":
            if action == "reply":
                raise Problem(400, "A proposal is accepted or dismissed")
            self.board("todo", "accept" if action == "approve" else "dismiss", *self.scope().write_argv(), positionals=(ident,))
        elif action == "dismiss":
            self.set_dismissed((ident, since), True)
        elif item["selector"] is None:
            raise Problem(409, "This session runs on another host; open its card")
        elif action == "reply":
            self.run("agent", "send", f"--project={item['selector']}", f"--expected-status-at={since}", "--", ident, text, json_output=False, exits=SEND_EXITS)
        elif not item["approvable"]:
            raise Problem(409, "The question could not be read; open the session")
        else:
            self.run("agent", "approve", f"--expected-status-at={since}", "--", ident, exits=APPROVE_EXITS)
        return {"ok": True}

    def board(self, *args, positionals=(), exits=BOARD_EXITS):
        return self.run(*args, "--json", *(("--", *positionals) if positionals else ()), exits=exits)

    def scope(self):
        if self.board_scope is None:
            raise Problem(503, "Board is not configured")
        return self.board_scope

    def home(self):
        self.scope()
        return "--home"

    def board_project(self, value):
        scope = self.scope()
        if not isinstance(value, str) or not NAME.fullmatch(value) or not scope.allows(value):
            raise Problem(403, "Project is not on this board")
        return value

    def card(self, ref):
        match = BOARD_REF.fullmatch(ref) if isinstance(ref, str) else None
        digits = match and match["number"] and match["number"].lstrip("0")
        if not match or (digits is not None and not (0 < len(digits) <= 20 and int(digits) < 2 ** 64)):
            raise Problem(400, "Invalid card reference")
        card = self.board("todo", "show", *self.scope().argv(), positionals=(ref,))
        for row in card.get("artifacts") or []:
            entry = (row.get("content") or {}).get("entry")
            if isinstance(entry, str) and self.artifact_dir(row.get("id")):
                grant = self.grant(row["id"])
                row["src"], row["expires"] = f"/a/{grant}/{row['id']}/{quote(entry)}", int(grant.partition(".")[0])
        return card

    def card_session(self, card, body):
        session, host = field(body, "session", ULID), field(body, "host", NAME)
        if not any(s.get("id") == session and s.get("host") == host for s in card.get("sessions") or []):
            raise Problem(409, "Session is not on this card; refresh the card")
        return session, host

    def sign(self, artifact_id, expiry):
        digest = hmac.new(self.artifact_key, f"{artifact_id}.{expiry}".encode(), "sha256").digest()
        return base64.urlsafe_b64encode(digest).decode().rstrip("=")

    def grant(self, artifact_id):
        expiry = (int(time.time()) // GRANT_STEP + 2) * GRANT_STEP
        return f"{expiry}.{self.sign(artifact_id, expiry)}"

    def artifact_dir(self, artifact_id):
        if self.artifacts is None or not isinstance(artifact_id, str) or not ULID.fullmatch(artifact_id):
            return None
        root = self.artifacts / artifact_id
        return root if root.is_dir() and not root.is_symlink() else None

    def artifact_file(self, path):
        """Open /a/<grant>/<id>/<path> as (file, size, mime, max-age within the grant); never follows a symlink."""
        parts = path.split("/")
        if len(parts) < 5:
            raise Problem(404, "Not found")
        (expiry, _, mac), artifact_id, names = parts[2].partition("."), parts[3], [unquote(p) for p in parts[4:]]
        now = time.time()
        if (not re.fullmatch(r"[0-9]{1,12}", expiry) or not now < int(expiry) <= now + GRANT_TTL
                or not hmac.compare_digest(mac.encode(), self.sign(artifact_id, int(expiry)).encode())):
            raise Problem(403, "Artifact link expired; reopen it from the board")
        current = self.artifact_dir(artifact_id)
        if current is None or any(n in {"", ".", ".."} or any(c in n for c in "/\\\0") for n in names):
            raise Problem(404, "Not found")
        try:
            descriptor = os.open(current, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
        except OSError:
            raise Problem(404, "Not found")
        try:
            for index, name in enumerate(names):
                directory = os.O_DIRECTORY if index < len(names) - 1 else 0
                parent, descriptor = descriptor, os.open(name, os.O_RDONLY | os.O_NOFOLLOW | directory, dir_fd=descriptor)
                os.close(parent)
        except OSError:
            os.close(descriptor)
            raise Problem(404, "Not found")
        info = os.fstat(descriptor)
        if not stat.S_ISREG(info.st_mode):
            os.close(descriptor)
            raise Problem(404, "Not found")
        return (os.fdopen(descriptor, "rb"), info.st_size, ARTIFACT_TYPES.get(Path(names[-1]).suffix.lower(), "application/octet-stream"),
                min(600, int(int(expiry) - now)))

    def session_row(self, project, session_id, *, by_name=True):
        rows = self.sessions(project)
        row = next((r for r in rows if r["id"] == session_id and not r["archived"]), None)
        if not row:
            raise Problem(404, "Session no longer available")
        # Legacy read/show/send select by name; ID-only controls do not.
        if by_name and sum(r["name"] == row["name"] for r in rows) != 1:
            raise Problem(409, "Duplicate session name; rename it in Nebula first")
        return row

    def session_name(self, project, session_id):
        return self.session_row(project, session_id)["name"]

    # --- native identity -------------------------------------------------------------------

    def native_session_id(self, project, row, detail=None):
        """Stored native session id for a Nebula agent, cached briefly.

        Source order: the `agent show` JSON field `session_id` (CLI ≥ this branch), else a
        read-only lookup of the daemon's SQLite row when NEBULA_WEB_DB is configured.
        """
        key = (project, row["id"])
        with self.lock:
            cached = self.identities.get(key)
            if cached and cached[2] > time.monotonic():
                if cached[1]:
                    raise Problem(409, cached[1])
                return cached[0]
        try:
            detail = detail if detail is not None else self.run("agent", "show", "--project", project, "--", row["name"])
            if detail.get("id") not in (None, row["id"]):
                raise Problem(409, "Session name resolved to a different agent; retry")
            if "session_id" in detail:
                value = detail["session_id"]
            elif self.db_path:
                value = self.db_session_id(row["id"])
            else:
                value = None
            if not value:
                raise Problem(409, "Nebula has not recorded a native session identity for this session yet")
        except Problem as error:
            if error.status in TRANSIENT:
                raise  # busy/timeout/CLI failure: not an identity fact, never cached or "unsupported"
            with self.lock:
                self.identities[key] = (None, error.message, time.monotonic() + IDENTITY_TTL)
            raise
        with self.lock:
            self.identities[key] = (value, None, time.monotonic() + IDENTITY_TTL)
        return value

    def db_session_id(self, agent_id):
        try:
            con = sqlite3.connect(f"file:{self.db_path}?mode=ro", uri=True, timeout=1)
            try:
                columns = {r[1] for r in con.execute("PRAGMA table_info(agents)")}
                column = next((c for c in ("session_id", "claude_session_id") if c in columns), None)
                if column is None or "id" not in columns:
                    raise Problem(500, "Nebula database schema is not recognised; upgrade the gateway")
                found = con.execute(f"select {column} from agents where id = ?", (agent_id,)).fetchone()
            finally:
                con.close()
        except sqlite3.Error:
            raise Problem(502, "Cannot read the Nebula database")
        if found is None:
            raise Problem(404, "Session no longer available")
        return found[0]

    def capabilities(self, row, structured, reason=None):
        return {"structured": structured, "reason": reason, "liveText": False,
                "liveTextReason": "Replies appear as complete records are saved in the agent transcript",
                "tools": structured and row["kind"] == "pi", "send": True, "terminal": True, "kind": row["kind"]}

    def conversation_source(self, project, session_id):
        row = self.session_row(project, session_id)
        if row["kind"] not in {"pi", "claude"}:
            return row, None, None, f"Structured history is only implemented for Pi and Claude; {row['kind']} sessions use terminal output"
        try:
            native = self.native_session_id(project, row)
            path = (claude_history.locate_session_file(self.claude_config_dir, row["path"], native)
                    if row["kind"] == "claude" else
                    pi_history.locate_session_file(self.pi_agent_dir, row["path"], native))
        except Problem as error:
            if error.status in TRANSIENT:
                raise
            return row, None, None, error.message
        except (pi_history.PiHistoryError, claude_history.ClaudeHistoryError) as error:
            return row, None, None, str(error)
        return row, native, path, None

    # --- HTTP verbs ------------------------------------------------------------------------

    def get(self, path, query):
        if path == "/api/usage":
            return self.usage.get() if self.usage else usage.unavailable()
        if path == "/api/serverless/runs":
            if not self.serverless:
                return serverless.unconfigured()
            try:
                return self.serverless.get(query.get("limit", [None])[0])
            except serverless.ServerlessError as error:
                raise Problem(error.status, error.message)
        if path == "/api/projects":
            return {"projects": self.projects, "host": self.hostname}
        if path == "/api/push":
            return {"available": self.push is not None,
                    "publicKey": self.push.public_key if self.push else None}
        if path == "/api/inbox":
            items, partial = self.inbox()
            shown = [item for item in items if not item["dismissed"]]
            return {"items": shown, "hidden": len(items) - len(shown), "partial": partial}
        if path == "/api/board":
            since, away, page = (query.get(k, [None])[0] for k in ("since", "awaySince", "page"))
            if ((since is not None and not CURSOR.fullmatch(since)) or (away is not None and not re.fullmatch(r"[0-9]{1,16}", away))
                    or (page is not None and not PAGE.fullmatch(page))):
                raise Problem(400, "Invalid board cursor")
            return self.board("todo", "board", *self.scope().argv(), *flag("since", since),
                              *flag("away-since", away), *flag("page", page))
        if path.startswith("/api/cards/"):
            return self.card(unquote(path[len("/api/cards/"):]))
        if path == "/api/decisions":
            text, page = (query.get(k, [None])[0] for k in ("query", "page"))
            if text is not None and (len(text) > 200 or "\0" in text):
                raise Problem(400, "Invalid search")
            if page is not None and not PAGE.fullmatch(page):
                raise Problem(400, "Invalid page")
            return self.board("decision", "list", *self.scope().argv(), *flag("query", text),
                              *flag("page", page))
        project = self.project(query.get("project", [None])[0])
        first = {k: v[0] for k, v in query.items()}
        if path == "/api/sessions":
            return {"sessions": [public(r) for r in self.sessions(project) if not r["archived"]]}
        if path == "/api/preview":
            try:
                status = self.run("preview", "--project", project, "status")
            except Problem:
                # CLI stderr may contain private diagnostic details. Never return it here.
                return {"url": None, "phase": None}
            domain = status.get("domain") if isinstance(status, dict) else None
            phase = status.get("phase") if isinstance(status, dict) else None
            # Match the preview policy's DNS-label rules, including its reserved control domain.
            if (not isinstance(phase, str) or phase not in
                    {"running", "stopped", "stale", "recovering", "orphaned_route", "unknown"}
                    or not isinstance(domain, str) or len(domain) > 253 or "." not in domain
                    or domain == "code.possu.dev" or not all(
                        re.fullmatch(r"[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?", label)
                        for label in domain.split("."))):
                return {"url": None, "phase": None}
            return {"url": f"https://{domain}" if phase == "running" else None, "phase": phase}
        if path == "/api/worktrees":
            return {"worktrees": self.run("worktree", "list", "--project", project)}
        if path == "/api/output":
            name = self.session_name(project, first.get("id"))
            lines = first.get("lines", "250")
            if not isinstance(lines, str) or not lines.isdigit() or not 250 <= int(lines) <= 10000:
                raise Problem(400, "Output limit must be between 250 and 10000 lines")
            output = self.run("agent", "read", "--project", project, "--lines", lines, "--", name, json_output=False)
            return {"output": output, "hasMore": len(output.splitlines()) >= int(lines) and int(lines) < 10000}
        if path in {"/api/conversation", "/api/conversation/updates", "/api/conversation/tool"}:
            row, native, file, reason = self.conversation_source(project, first.get("id"))
            adapter = claude_history if row["kind"] == "claude" else pi_history
            row = public(row)
            if reason:
                return {"session": row, "capabilities": self.capabilities(row, False, reason)}
            try:
                if path == "/api/conversation/tool":
                    if adapter is claude_history:
                        raise Problem(404, "Claude tool output is available in the terminal view")
                    call = first.get("call", "")
                    if not re.fullmatch(r"[A-Za-z0-9_.:-]{1,128}", call):
                        raise Problem(400, "Invalid tool call id")
                    return {"session": row, "tool": pi_history.tool_output(file, call)}
                if path == "/api/conversation":
                    limit = first.get("limit", "")
                    snapshot = adapter.snapshot(file, native, int(limit) if limit.isdigit() else None,
                                                   first.get("before"))
                    return {"session": row, "capabilities": self.capabilities(row, True), "snapshot": snapshot}
                cursor = {"generation": first.get("generation"), "leaf": first.get("leaf") or None,
                          "offset": int(first["offset"]) if first.get("offset", "").isdigit() else -1}
                return {"session": row, **adapter.apply_cursor(file, native, cursor)}
            except (pi_history.PiHistoryError, claude_history.ClaudeHistoryError) as error:
                raise Problem(409, str(error))
        raise Problem(404, "Unknown endpoint")

    def create_checkout(self, project, body):
        name, mode = body.get("name"), body.get("mode")
        if (not isinstance(name, str) or not re.fullmatch(r"[a-z0-9]+(?:-[a-z0-9]+)*", name)
                or len(name) > 80 or name in {"main", "master"}):
            raise Problem(400, "Folosește un nume nou: litere mici, cifre și cratime (maxim 80).")
        if not isinstance(mode, str) or mode not in {"branch", "worktree"}:
            raise Problem(400, "Alege Branch sau Worktree")
        # Serialize only creation, not ordinary reads/sends. No mutation retries.
        if not self.checkout_lock.acquire(blocking=False):
            raise Problem(503, "O creare este deja în curs; verifică lista înainte de a reîncerca")
        try:
            trees = self.run("worktree", "list", "--project", project)
            source = next((w for w in trees if w["path"] == body.get("source")), None)
            primary = next((w for w in trees if w["is_main"]), None)
            if not source or not primary:
                raise Problem(400, "Alege un checkout existent din acest proiect")
            if source["branch"] != body.get("base"):
                raise Problem(409, "Branch-ul de bază s-a schimbat; reîncarcă lista")
            if mode == "branch" and any(s.get("alive") for s in primary.get("sessions", [])):
                raise Problem(409, "Checkout-ul principal are sesiuni deschise. Alege Worktree pentru a nu le schimba fișierele.")
            # Read-only Git checks against the daemon-resolved project path, never a user path.
            refs = self.run("-C", primary["path"], "for-each-ref", "--format=%(refname:short)",
                            "refs/heads/", binary="git", json_output=False).splitlines()
            if name in refs:
                raise Problem(409, "Branch-ul există deja; alege un nume nou")
            if mode == "branch" and self.run("-C", primary["path"], "status", "--porcelain",
                                              binary="git", json_output=False).strip():
                raise Problem(409, "Checkout-ul principal are modificări necomise. Alege Worktree.")
            args = ("worktree", "new") if mode == "worktree" else ("switch",)
            created = self.run(*args, "--project", project, f"--from={source['branch']}", "--", name)
            if not isinstance(created, dict) or not isinstance(created.get("path"), str) or not created["path"] or created.get("branch") != name:
                raise Problem(504, "Crearea poate să fi reușit; verifică lista înainte de a reîncerca")
            return {"worktree": {"path": created["path"], "branch": name, "project": project,
                                 "is_main": mode == "branch", "sessions": []}}
        finally:
            self.checkout_lock.release()

    def save_image(self, data):
        """Stores one pasted image where the gateway's agents can read it; the sent message carries its path."""
        if not isinstance(data, str) or len(data) > MAX_IMAGE_B64:
            raise Problem(400, "Imaginea trebuie să aibă cel mult 10 MB")
        try:
            raw = base64.b64decode(data, validate=True)
        except ValueError:
            raise Problem(400, "Imagine invalidă")
        ext = next((ext for magic, ext in IMAGE_MAGIC if raw.startswith(magic)), None)
        if ext == "webp" and raw[8:12] != b"WEBP":
            ext = None
        if ext is None:
            raise Problem(400, "Acceptăm doar PNG, JPEG, GIF sau WebP")
        self.uploads.mkdir(parents=True, exist_ok=True, mode=0o700)
        target = self.uploads / f"{datetime.datetime.now():%Y%m%d-%H%M%S}-{secrets.token_hex(4)}.{ext}"
        fd = os.open(target, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
        with os.fdopen(fd, "wb") as out:
            out.write(raw)
        return str(target)

    def post(self, path, body):
        if path == "/api/notify":
            title, text, tag = body.get("title"), body.get("body"), body.get("tag", "nebula-notify")
            if not all(isinstance(value, str) and 0 < len(value) <= limit
                       for value, limit in ((title, 100), (text, 300), (tag, 64))):
                raise Problem(400, "Expected title (1–100), body (1–300) and optional tag (1–64) strings")
            if not self.push:
                raise Problem(503, "Push notifications are not configured")
            sent = self.push.notify({"title": title, "body": text, "url": "/", "tag": tag})
            return {"sent": 0, "queued": True} if sent is None else {"sent": sent}
        if path == "/api/inbox/resolve":
            return self.resolve(body)
        if path == "/api/push/subscribe":
            if not self.push:
                raise Problem(503, "Push notifications are not configured")
            self.push.subscribe(body.get("subscription"))
            return {"ok": True}
        if path == "/api/push/unsubscribe":
            if self.push:
                self.push.unsubscribe(body.get("endpoint"))
            return {"ok": True}
        if path == "/api/cards":
            stage, card_id = field(body, "stage", choices=STAGES, optional=True), field(body, "id", ULID, optional=True)
            owner = self.home() if body.get("home") is True else f"--project={self.board_project(body.get('project'))}"
            row = self.board("todo", "add", owner, *flag("stage", stage),
                             *(["--propose"] if body.get("propose") is True else []),
                             *flag("id", card_id), positionals=(field(body, "title"),))
            if not self.scope().allows(row.get("project")):
                raise Problem(404, "Card not found")
            return row
        if path == "/api/decisions":
            what, why = field(body, "what", limit=500), field(body, "why", limit=4000, optional=True)
            card = field(body, "card", BOARD_REF, optional=True)
            owner = (f"--card={self.card(card)['id']}" if card else
                     f"--project={self.board_project(body['project'])}" if body.get("project") is not None else self.home())
            return self.board("decision", "add", *flag("why", why), owner,
                              positionals=(what,))
        if path.startswith("/api/cards/"):
            ref, _, verb = path[len("/api/cards/"):].partition("/")
            if verb not in CARD_VERBS:
                raise Problem(404, "Unknown endpoint")
            card = self.card(unquote(ref))
            build, scoped = CARD_VERBS[verb]
            args, positionals, *exits = build(self, card, body)
            if scoped:
                args = (*args, *self.scope().write_argv())
            return self.board(*args, positionals=positionals, exits=exits[0] if exits else BOARD_EXITS)
        project = self.project(body.get("project"))
        if path == "/api/worktrees":
            return self.create_checkout(project, body)
        if path in {"/api/worktrees/check-delete", "/api/worktrees/delete"}:
            trees = self.run("worktree", "list", "--project", project)
            tree = next((w for w in trees if w.get("id") and w["id"] == body.get("id")), None)
            if not tree:
                raise Problem(409, "Checkout unavailable or CLI too old; refresh and check installation")
            if tree["is_main"] or tree["branch"] in {"main", "master"}:
                raise Problem(409, "Primary checkout and main/master are protected")
            if tree["path"] != body.get("path") or tree["branch"] != body.get("branch"):
                raise Problem(409, "Checkout changed; refresh before confirming")
            args = ("--check",) if path.endswith("check-delete") else ()
            self.run("worktree", "delete-safe", "--project", project, *args,
                     "--", tree["id"], tree["branch"], tree["path"])
            return {"ok": True}
        if path == "/api/sessions/delete":
            row = self.session_row(project, body.get("id"), by_name=False)
            self.run("agent", "delete-id", "--project", project, "--", row["id"])
            return {"ok": True}
        if path == "/api/key":
            key = body.get("key")
            if not isinstance(key, str) or key not in {"Up", "Down", "Left", "Right", "Enter", "Escape", "Tab"}:
                raise Problem(400, "Unsupported terminal key")
            row = self.session_row(project, body.get("id"), by_name=False)
            self.run("agent", "key", "--project", project, "--", row["id"], key)
            return {"ok": True}
        if path == "/api/upload":
            return {"path": self.save_image(body.get("data"))}
        text = body.get("text")
        if not isinstance(text, str) or not text.strip() or len(text) > 16000 or "\0" in text:
            raise Problem(400, "Message must contain 1–16000 characters without NUL")
        if path == "/api/send":
            attempt = body.get("attempt", "")
            if not isinstance(attempt, str) or not ATTEMPT.fullmatch(attempt):
                raise Problem(400, "Delivery attempt id is required")
            name = self.session_name(project, body.get("id"))
            self.run("agent", "send", "--project", project, "--", name, text, json_output=False)
            return {"ok": True, "attempt": attempt,
                    "acceptedAt": datetime.datetime.now(datetime.timezone.utc).isoformat()}
        if path == "/api/new":
            kind, worktree = body.get("kind"), body.get("worktree")
            if not isinstance(kind, str) or kind not in KINDS:
                raise Problem(400, "Unknown agent kind")
            trees = self.run("worktree", "list", "--project", project)
            selected = next((w for w in trees if w["path"] == worktree), None)
            if not isinstance(worktree, str) or selected is None:
                raise Problem(400, "Choose an existing checkout")
            selector = None
            for candidate in [selected["branch"], Path(worktree).name, "primary"]:
                hits = [w for w in trees if w["branch"] == candidate
                        or Path(w["path"]).name == candidate
                        or (candidate in {"root", "primary"} and w["is_main"])]
                if candidate and len(hits) == 1 and hits[0]["path"] == worktree:
                    selector = candidate
                    break
            if selector is None:
                raise Problem(409, "Checkout has no unambiguous CLI selector")
            card = field(body, "card", BOARD_REF, optional=True)
            linked = (f"--card={self.card(card)['id']}",) if card else ()
            # Unique names also avoid CLI name-resolution ambiguity on creation.
            name = "Mobile " + secrets.token_hex(6)
            self.run("agent", "new", "--project", project, f"--worktree={selector}",
                     f"--kind={kind}", f"--name={name}", f"--prompt={text}", *linked, json_output=False)
            for attempt in range(3):
                matches = [r for r in self.sessions(project) if r["name"] == name and not r["archived"]]
                if len(matches) == 1:
                    return {"ok": True, "name": name, "id": matches[0]["id"]}
                time.sleep(0.3 * (attempt + 1))
            return {"ok": True, "name": name, "id": None}
        raise Problem(404, "Unknown endpoint")


def public(row):
    """Session row for the browser: native ids stay server-side."""
    return {k: v for k, v in row.items() if k != "session_id"}


def field(body, key, pattern=None, *, choices=None, limit=200, optional=False):
    value = body.get(key)
    if value is None and optional:
        return None
    if (not isinstance(value, str) or not value.strip() or len(value) > limit or "\0" in value
            or (choices is not None and value not in choices) or (pattern is not None and not pattern.fullmatch(value))):
        raise Problem(400, f"Invalid {key}")
    return value


def flag(name, value):
    return (f"--{name}={value}",) if value else ()


def git_branch(value):
    """A branch name `git check-ref-format --branch` accepts."""
    parts = value.split("/")
    if (value.startswith("-") or value.endswith(".") or value in {"@", "HEAD"} or ".." in value or "@{" in value
            or any(not part or part.startswith(".") or part.endswith(".lock") for part in parts)
            or any(ord(c) < 32 or ord(c) == 127 or c in " ~^:?*[\\" for c in value)):
        raise Problem(400, "Invalid worktree")
    return value


def edit_card(gateway, card, body):
    title = field(body, "title", optional=True)
    project = gateway.board_project(body["project"]) if body.get("project") is not None else None
    if title is None and project is None:
        raise Problem(400, "Nothing to change")
    return ("todo", "edit", *flag("title", title), *flag("project", project)), (card["id"],)


def run_card(gateway, card, body):
    dispatch = field(body, "dispatch", ULID, optional=True)
    return ("todo", "run", f"--role={field(body, 'role', choices=ROLES)}", f"--kind={field(body, 'kind', NAME)}",
            f"--host={field(body, 'host', NAME)}", f"--worktree={git_branch(field(body, 'worktree'))}",
            *flag("dispatch", dispatch)), (card["id"],)


def approve_card(gateway, card, body):
    session, _ = gateway.card_session(card, body)
    at = body.get("expectedStatusAt")
    if not isinstance(at, int) or isinstance(at, bool) or not 0 <= at < 2 ** 53:
        raise Problem(400, "Invalid expectedStatusAt")
    return ("todo", "approve", f"--session={session}", f"--expected-status-at={at}"), (card["id"],)


def open_code(gateway, card, body):
    session, _ = gateway.card_session(card, body)
    on = field(body, "on", NAME)
    command = {"command": f"nebula open --session={session}"}
    unreachable = (409, f"Nebula not reachable on {on}", command)
    no_tui = (409, f"No nebula TUI is running on {on}", command)
    return ("open", f"--session={session}", f"--on={on}"), (), {3: unreachable, 5: no_tui}


def move_card(gateway, card, body):
    expect = field(body, "expect", choices=STAGES, optional=True)
    return ("todo", "move", *flag("expect", expect)), (card["id"], field(body, "stage", choices=STAGES))


def note_card(gateway, card, body):
    return ("todo", "note", f"--id={field(body, 'id', ULID)}"), (card["id"], field(body, "text", limit=16000))


def plain_card(verb):
    return lambda gateway, card, body: (("todo", verb), (card["id"],))


def block_card(verb):
    return lambda gateway, card, body: (
        ("todo", verb, f"--by={gateway.card(field(body, 'by', BOARD_REF))['id']}"), (card["id"],))


CARD_VERBS = {
    "move": (move_card, True),
    "edit": (edit_card, True),
    "note": (note_card, True),
    "archive": (plain_card("archive"), True),
    "accept": (plain_card("accept"), True),
    "dismiss": (plain_card("dismiss"), True),
    "block": (block_card("block"), True),
    "unblock": (block_card("unblock"), True),
    "run": (run_card, True),
    "approve": (approve_card, True),
    "open-code": (open_code, False),
}


def default_pi_agent_dir():
    configured = os.environ.get("NEBULA_WEB_PI_AGENT_DIR") or os.environ.get("PI_CODING_AGENT_DIR")
    return Path(configured) if configured else Path.home() / ".pi" / "agent"


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.0"

    def setup(self):
        super().setup()
        self.connection.settimeout(10)

    def log_message(self, format, *args):
        # No request paths, tokens, message content, or Nebula output in access logs.
        pass

    def reply(self, status, data, content_type="application/json", cache="no-store"):
        if not isinstance(data, bytes):
            data = json.dumps(data).encode()
        self.send_response(status)
        self.send_header("Content-Type", content_type + "; charset=utf-8")
        self.send_header("Content-Length", str(len(data)))
        self.send_header("Cache-Control", cache)
        self.send_header("X-Content-Type-Options", "nosniff")
        self.send_header("Referrer-Policy", "no-referrer")
        self.send_header("Content-Security-Policy", CSP)
        self.end_headers()
        self.wfile.write(data)

    def send_artifact(self, file, size, mime, max_age):
        with file:
            self.send_response(200)
            self.send_header("Content-Type", mime)
            self.send_header("Content-Length", str(size))
            self.send_header("Cache-Control", f"private, max-age={max_age}")
            self.send_header("X-Content-Type-Options", "nosniff")
            self.send_header("Referrer-Policy", "no-referrer")
            # An opaque origin: artifact scripts run but cannot act as the app or read its storage.
            self.send_header("Content-Security-Policy", "sandbox allow-scripts")
            self.end_headers()
            shutil.copyfileobj(file, self.wfile)

    def handle_request(self, method):
        try:
            gateway = self.server.gateway
            if self.headers.get("Host") != gateway.host:
                raise Problem(403, "Invalid host")
            path = urlsplit(self.path).path
            if method == "GET" and path.startswith("/a/"):
                return self.send_artifact(*gateway.artifact_file(path))
            if method == "GET" and not path.startswith("/api/"):
                asset = gateway.static.lookup(path)
                if asset is None:
                    raise Problem(404, "Not found")
                file, mime, cache = asset
                return self.reply(200, file, mime, cache)
            if not path.startswith("/api/"):
                raise Problem(404, "Not found")
            notify = path == "/api/notify"
            token = gateway.notify_token if notify else gateway.token
            if not token or not hmac.compare_digest(self.headers.get("Authorization", "").encode(),
                                                    ("Bearer " + token).encode()):
                raise Problem(401, "Authentication required")
            origin = self.headers.get("Origin")
            if origin is not None and origin != gateway.origin:
                raise Problem(403, "Invalid origin")
            if method == "GET":
                result = gateway.get(path, parse_qs(urlsplit(self.path).query))
            else:
                if origin != gateway.origin and not notify:
                    raise Problem(403, "Origin required")
                if self.headers.get("Content-Type") != "application/json":
                    raise Problem(415, "Expected application/json")
                raw_length = self.headers.get("Content-Length", "")
                limit = MAX_IMAGE_B64 + 1000 if path == "/api/upload" else 100000
                if not re.fullmatch(r"[0-9]{1,8}", raw_length) or not 0 < int(raw_length) <= limit:
                    raise Problem(413, "Invalid request size")
                try:
                    body = json.loads(self.rfile.read(int(raw_length)))
                except (ValueError, UnicodeError):
                    raise Problem(400, "Invalid JSON")
                if not isinstance(body, dict):
                    raise Problem(400, "Expected a JSON object")
                result = gateway.post(path, body)
            self.reply(200, result)
        except Problem as error:
            self.reply(error.status, {"error": error.message, **error.extra})
        except (BrokenPipeError, ConnectionResetError, TimeoutError):
            pass
        except Exception:
            self.reply(500, {"error": "Gateway error; check server configuration"})

    def do_GET(self):
        self.handle_request("GET")

    def do_POST(self):
        self.handle_request("POST")


class BoardScope:
    """The projects the board shows: every one (`projects` None) or the named ones; home cards always belong."""

    def __init__(self, projects=None):
        self.projects = projects

    @classmethod
    def parse(cls, value):
        """NEBULA_WEB_BOARD_PROJECTS: "*" for every project, else comma-separated names; unset disables the board."""
        if value.strip() == "*":
            return cls()
        names = [p.strip() for p in value.split(",") if p.strip()]
        if any(not NAME.fullmatch(name) for name in names):
            raise ValueError("NEBULA_WEB_BOARD_PROJECTS must be * or comma-separated project names")
        return cls(names) if names else None

    def allows(self, project):
        return project is None or self.projects is None or project in self.projects

    def argv(self):
        return (*(("--all",) if self.projects is None else (f"--project={p}" for p in self.projects)), "--include-home")

    def write_argv(self):
        """The scope as write flags, so the daemon refuses an out-of-scope card in its transaction."""
        return (*(f"--scope={p}" for p in self.projects or ["*"]), "--include-home")


def main():
    port = int(os.environ.get("NEBULA_WEB_PORT", "8765"))
    origin = os.environ.get("NEBULA_WEB_ORIGIN", f"http://127.0.0.1:{port}")
    private_key = os.environ.get("NEBULA_WEB_VAPID_PRIVATE_KEY")
    push = PushService(private_key, os.environ.get("NEBULA_WEB_VAPID_SUBJECT", origin),
                       os.environ.get("NEBULA_WEB_PUSH_STORE", str(Path.home() / ".local/share/nebula/web-push.json"))) if private_key else None
    gateway = Gateway(os.environ.get("NEBULA_WEB_TOKEN", ""), origin,
                      [p.strip() for p in os.environ.get("NEBULA_WEB_PROJECTS", "").split(",") if p.strip()],
                      os.environ.get("NEBULA_WEB_BINARY", "nebula"),
                      db_path=os.environ.get("NEBULA_WEB_DB") or None,
                      claude_config_dir=os.environ.get("NEBULA_WEB_CLAUDE_DIR") or os.environ.get("CLAUDE_CONFIG_DIR"),
                      preview_binary=os.environ.get("NEBULA_WEB_PREVIEW_BINARY"), push=push,
                      usage_service=usage.from_environment() if os.environ.get("NEBULA_WEB_USAGE", "1") != "0" else None,
                      serverless_runs=serverless.from_environment(),
                      uploads_dir=os.environ.get("NEBULA_WEB_UPLOADS") or None,
                      notify_token=os.environ.get("NEBULA_WEB_NOTIFY_TOKEN"),
                      board_scope=BoardScope.parse(os.environ.get("NEBULA_WEB_BOARD_PROJECTS", "")),
                      artifacts=os.environ.get("NEBULA_WEB_ARTIFACTS") or None,
                      inbox_store=os.environ.get("NEBULA_WEB_INBOX_STORE") or Path.home() / ".local/share/nebula/web-inbox.json")
    if not gateway.static.files.get("/index.html"):
        raise SystemExit(f"No built app in {gateway.static.root}; run `pnpm --dir web/app build` first")
    server = ThreadingHTTPServer(("127.0.0.1", port), Handler)
    server.gateway = gateway
    if push:
        def monitor():
            while True:
                try:
                    push.poll(gateway)
                except Exception:
                    print("Nebula Web Push monitor failed", file=sys.stderr, flush=True)
                time.sleep(5)
        threading.Thread(target=monitor, name="web-push", daemon=True).start()
    print(f"Nebula web listening on 127.0.0.1:{port}", flush=True)
    server.serve_forever()


if __name__ == "__main__":
    main()
