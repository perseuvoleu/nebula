#!/usr/bin/env bash
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
if [ "$#" -eq 0 ]; then
  set -- "$here/docker-compose.yml"
fi

exec python3 - "$@" <<'PY'
import ipaddress
import re
import sys

ENV_DEFAULT_RE = re.compile(r"^\$\{[A-Za-z_][A-Za-z0-9_]*:-?(.*)\}$")
ENV_NODEF_RE = re.compile(r"^\$(\{[A-Za-z_][A-Za-z0-9_]*\}|[A-Za-z_][A-Za-z0-9_]*)$")


def strip_comment_and_quotes(raw: str) -> str:
    in_quote = None
    out = []
    for ch in raw:
        if in_quote:
            if ch == in_quote:
                in_quote = None
            out.append(ch)
        else:
            if ch in ("'", '"'):
                in_quote = ch
                out.append(ch)
            elif ch == "#":
                break
            else:
                out.append(ch)
    s = "".join(out).strip()
    if len(s) >= 2 and s[0] == s[-1] and s[0] in ("'", '"'):
        s = s[1:-1]
    return s.strip()


def split_port_spec(spec: str) -> list[str]:
    parts = []
    cur = []
    brace_depth = 0
    bracket_depth = 0
    i = 0
    while i < len(spec):
        ch = spec[i]
        if ch == "$" and i + 1 < len(spec) and spec[i + 1] == "{":
            brace_depth += 1
            cur.append("${")
            i += 2
            continue
        if ch == "}" and brace_depth > 0:
            brace_depth -= 1
            cur.append(ch)
            i += 1
            continue
        if ch == "[" and brace_depth == 0:
            bracket_depth += 1
            cur.append(ch)
            i += 1
            continue
        if ch == "]" and bracket_depth > 0:
            bracket_depth -= 1
            cur.append(ch)
            i += 1
            continue
        if ch == ":" and brace_depth == 0 and bracket_depth == 0:
            parts.append("".join(cur))
            cur = []
            i += 1
            continue
        cur.append(ch)
        i += 1
    parts.append("".join(cur))
    return parts


def validate_host_ip(host_ip: str) -> str | None:
    if not host_ip:
        return "empty host IP"
    m = ENV_DEFAULT_RE.match(host_ip)
    if m:
        host_ip = m.group(1).strip()
        if not host_ip:
            return "env var default host IP is empty"
    elif ENV_NODEF_RE.match(host_ip):
        return f"env var {host_ip} has no explicit default host IP"

    candidate = host_ip
    if candidate.startswith("[") and candidate.endswith("]"):
        candidate = candidate[1:-1]

    try:
        ip = ipaddress.ip_address(candidate)
    except ValueError:
        return f"not a valid host IP: {host_ip!r}"

    if ip.is_unspecified:
        return f"wildcard bind {host_ip!r} is forbidden"
    return None


def check_short_entry(path: str, lineno: int, raw: str) -> str | None:
    spec = strip_comment_and_quotes(raw)
    if not spec:
        return f"{path}:{lineno}: empty ports entry"
    spec_no_proto = re.sub(r"/(tcp|udp|sctp)$", "", spec)
    parts = split_port_spec(spec_no_proto)
    if len(parts) < 3:
        return f"{path}:{lineno}: missing explicit host IP in {spec!r}"
    err = validate_host_ip(parts[0])
    if err:
        return f"{path}:{lineno}: {err} in {spec!r}"
    return None


def check_file(path: str) -> tuple[int, list[str]]:
    try:
        with open(path, encoding="utf-8") as fh:
            lines = fh.readlines()
    except OSError as exc:
        return 2, [f"{path}: {exc}"]

    errors: list[str] = []
    i = 0
    n = len(lines)
    while i < n:
        line = lines[i]
        stripped = line.lstrip(" ")
        indent = len(line) - len(stripped)
        if stripped.startswith("#") or not stripped.strip():
            i += 1
            continue

        m = re.match(r"^ports\s*:\s*(.*)$", stripped)
        if not m:
            i += 1
            continue

        rest = m.group(1).strip()
        if rest.startswith("["):
            inner = rest.split("#", 1)[0].strip()
            if inner.startswith("[") and inner.endswith("]"):
                inner = inner[1:-1].strip()
                if inner:
                    for item in inner.split(","):
                        err = check_short_entry(path, i + 1, item)
                        if err:
                            errors.append(err)
            i += 1
            continue

        ports_indent = indent
        i += 1
        while i < n:
            cur = lines[i]
            cur_stripped = cur.lstrip(" ")
            cur_indent = len(cur) - len(cur_stripped)
            if not cur_stripped.strip() or cur_stripped.startswith("#"):
                i += 1
                continue
            if cur_indent <= ports_indent:
                break

            if cur_stripped.startswith("- "):
                item_indent = cur_indent
                item_lineno = i + 1
                after_dash = cur_stripped[2:].strip()
                kv = re.match(r"^([A-Za-z_][A-Za-z0-9_]*)\s*:\s*(.*)$", after_dash)
                if kv and not (after_dash.startswith('"') or after_dash.startswith("'")):
                    fields = {kv.group(1): strip_comment_and_quotes(kv.group(2))}
                    i += 1
                    while i < n:
                        sub = lines[i]
                        sub_stripped = sub.lstrip(" ")
                        sub_indent = len(sub) - len(sub_stripped)
                        if not sub_stripped.strip() or sub_stripped.startswith("#"):
                            i += 1
                            continue
                        if sub_indent <= item_indent:
                            break
                        sub_kv = re.match(r"^([A-Za-z_][A-Za-z0-9_]*)\s*:\s*(.*)$", sub_stripped)
                        if sub_kv:
                            fields[sub_kv.group(1)] = strip_comment_and_quotes(sub_kv.group(2))
                        i += 1
                    if "host_ip" not in fields:
                        errors.append(f"{path}:{item_lineno}: long-syntax port missing host_ip")
                    else:
                        err = validate_host_ip(fields["host_ip"])
                        if err:
                            errors.append(f"{path}:{item_lineno}: {err} in host_ip")
                    continue

                err = check_short_entry(path, item_lineno, after_dash)
                if err:
                    errors.append(err)
            i += 1

    return (1 if errors else 0), errors


exit_code = 0
for file_path in sys.argv[1:]:
    code, errs = check_file(file_path)
    for err in errs:
        print(err, file=sys.stderr)
    if code == 2:
        exit_code = 2
    elif code == 1 and exit_code == 0:
        exit_code = 1

sys.exit(exit_code)
PY
