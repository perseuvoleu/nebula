#!/usr/bin/env python3
"""Stand-in for `tailscale` and `ssh` on the bots lane's PATH, so the Bun server sees peer hosts that live in files.

$FAKE_PEERS_DIR holds tailscale.json (what `tailscale status --json` prints), ssh.log (one JSON line per ssh call)
and one directory per reachable peer: state/ (its fake CLI's FAKE_NEBULA_STATE), home/.local/bin/nebula, and an
optional `old-build` file for a peer whose nebula predates `agent show`. Any other host is unreachable (exit 255).
"""
import json
import os
import subprocess
import sys
from pathlib import Path

PEERS = Path(os.environ["FAKE_PEERS_DIR"])


def tailscale(argv):
    if argv[:2] != ["status", "--json"]:
        print(f"unsupported fake tailscale command: {argv}", file=sys.stderr)
        return 2
    print((PEERS / "tailscale.json").read_text())
    return 0


def ssh(argv):
    rest = list(argv)
    while rest and rest[0].startswith("-"):
        flag = rest.pop(0)
        if flag == "--":
            break
        if flag == "-o":
            rest.pop(0)
    host, command = rest[0], " ".join(rest[1:])
    with open(PEERS / "ssh.log", "a") as handle:
        handle.write(json.dumps({"host": host, "command": command}) + "\n")
    peer = PEERS / host
    if not peer.is_dir():
        print(f"ssh: Could not resolve hostname {host}", file=sys.stderr)
        return 255
    if (peer / "old-build").exists() and "'agent' 'show'" in command:
        print("error: unrecognized subcommand 'show'", file=sys.stderr)
        return 2
    env = {"PATH": os.environ["PATH"], "HOME": str(peer / "home"), "FAKE_NEBULA_STATE": str(peer / "state")}
    return subprocess.run(["sh", "-c", command], env=env).returncode


if __name__ == "__main__":
    sys.exit({"tailscale": tailscale, "ssh": ssh}[Path(sys.argv[0]).name](sys.argv[1:]))
