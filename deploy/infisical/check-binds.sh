#!/usr/bin/env bash
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)

exec python3 - "$here/docker-compose.yml" "$@" <<'PY'
import ipaddress
import json
import os
import subprocess
import sys

ALLOWED_NETS = [
    ipaddress.ip_network(net)
    for net in ("127.0.0.0/8", "::1/128", "100.64.0.0/10", "fd7a:115c:a1e0::/48")
]


def parse_args(default_file: str, argv: list[str]) -> tuple[list[str], list[str]]:
    env_files: list[str] = []
    files: list[str] = []
    i = 0
    while i < len(argv):
        arg = argv[i]
        if arg == "--env-file":
            if i + 1 >= len(argv):
                sys.exit("check-binds.sh: --env-file requires a path")
            env_files.append(argv[i + 1])
            i += 2
        elif arg.startswith("--env-file="):
            env_files.append(arg.split("=", 1)[1])
            i += 1
        else:
            files.append(arg)
            i += 1
    if not files:
        files = [default_file]
    return env_files, files


def validate_host_ip(host_ip: object) -> str | None:
    if not isinstance(host_ip, str) or not host_ip.strip():
        return "missing explicit host_ip"
    candidate = host_ip.strip()
    if candidate.startswith("[") and candidate.endswith("]"):
        candidate = candidate[1:-1]
    try:
        ip = ipaddress.ip_address(candidate)
    except ValueError:
        return f"invalid host_ip {host_ip!r}"
    if ip.is_unspecified:
        return f"wildcard bind {host_ip!r} is forbidden"
    if not any(ip in net for net in ALLOWED_NETS):
        return f"bind {host_ip!r} is neither loopback nor tailnet"
    return None


def check_file(path: str, env_files: list[str]) -> tuple[int, list[str]]:
    beside = os.path.join(os.path.dirname(os.path.abspath(path)), ".env")
    if os.path.exists(beside):
        return 1, [f"{beside}: keep the stack's env file outside the repo and pass it with --env-file"]
    cmd = ["docker", "compose"]
    for ef in env_files:
        cmd.extend(["--env-file", ef])
    cmd.extend(["-f", path, "config", "--format", "json"])
    proc = subprocess.run(cmd, capture_output=True, text=True)
    if proc.returncode != 0:
        msg = proc.stderr.strip() or f"docker compose config exited {proc.returncode}"
        return 2, [f"{path}: {msg}"]

    try:
        model = json.loads(proc.stdout)
    except json.JSONDecodeError as exc:
        return 2, [f"{path}: invalid json from docker compose config: {exc}"]

    errors: list[str] = []
    for svc_name, svc in (model.get("services") or {}).items():
        if not isinstance(svc, dict):
            continue
        for port in svc.get("ports") or []:
            if not isinstance(port, dict):
                errors.append(f"{path}: service {svc_name!r} has non-object port entry {port!r}")
                continue
            err = validate_host_ip(port.get("host_ip"))
            if err:
                published = port.get("published", "")
                target = port.get("target", "")
                errors.append(f"{path}: service {svc_name!r} port {published}:{target}: {err}")
    return (1 if errors else 0), errors


env_files, files = parse_args(sys.argv[1], sys.argv[2:])
exit_code = 0
for file_path in files:
    code, errs = check_file(file_path, env_files)
    for err in errs:
        print(err, file=sys.stderr)
    if code == 2:
        exit_code = 2
    elif code == 1 and exit_code == 0:
        exit_code = 1

sys.exit(exit_code)
PY
