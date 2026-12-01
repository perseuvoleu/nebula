#!/usr/bin/env python3
"""Deterministic stand-in for the `nebula` CLI at the gateway's external boundary.

State lives in $FAKE_NEBULA_STATE: agents.json, worktrees.json, sends.log, behaviour, a Pi
agent dir (`pi/`) with synthetic session files, and board.json (cards, their sessions,
artifacts and log, decisions) seeded from the golden board fixtures. Tests mutate these files
to simulate the host.
"""
import fcntl
import json
import os
import socket
import sys
import time
import uuid
from pathlib import Path

STATE = Path(os.environ["FAKE_NEBULA_STATE"])
DECISION_PAGE = 2
CHOICES = {"claude": (["default", "fable", "opus", "sonnet", "haiku"], ["default", "low", "medium", "high", "xhigh", "max"]),
           "pi": (["default", "gpt-5.5"], ["default", "low", "high"])}


def load(name):
    return json.loads((STATE / name).read_text())


def save(name, data):
    temporary = STATE / f".{name}.{os.getpid()}"
    temporary.write_text(json.dumps(data, indent=1))
    os.replace(temporary, STATE / name)


def arg(flag, args):
    for index, item in enumerate(args):
        if item == flag:
            return args[index + 1]
        if item.startswith(flag + "="):
            return item.split("=", 1)[1]
    return None


def options(args):
    return args[:args.index("--")] if "--" in args else args


def positionals(args):
    if "--" in args:
        return args[args.index("--") + 1:]
    return [a for a in args if not a.startswith("--")]


def session_file(agent):
    from test_pi_history import session_dir_for  # synthetic fixture helpers, no private data
    directory = session_dir_for(STATE / "pi", agent["path"])
    hits = list(directory.glob(f"*_{agent['session_id']}.jsonl")) if agent.get("session_id") else []
    return hits[0] if hits else None


def named(agent, ref):
    return ref in (agent["name"], agent["id"])


def claude_turn(agent, text):
    """Persist a sent prompt and a canned reply where the gateway's Claude adapter reads them."""
    import re
    directory = STATE / "claude" / "projects" / re.sub(r"[^a-zA-Z0-9]", "-", os.path.realpath(agent["path"]))
    directory.mkdir(parents=True, exist_ok=True)
    sid, stamp = agent["session_id"], time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())
    with open(directory / f"{sid}.jsonl", "a") as handle:
        for role, body in (("user", text), ("assistant", [{"type": "text", "text": f"Am primit: {text}"}])):
            handle.write(json.dumps({"type": role, "uuid": uuid.uuid4().hex, "sessionId": sid, "cwd": agent["path"],
                                     "timestamp": stamp, "message": {"role": role, "content": body}}) + "\n")


def append(agent, entry):
    path = session_file(agent)
    entries = [json.loads(l) for l in path.read_text().splitlines() if l.strip()]
    entry = {"type": "message", "id": uuid.uuid4().hex[:8], "parentId": entries[-1]["id"] if len(entries) > 1 else None,
             "timestamp": time.strftime("%Y-%m-%dT%H:%M:%S.000Z", time.gmtime()), "message": entry}
    with open(path, "a") as handle:
        handle.write(json.dumps(entry) + "\n")


def scoped(card, args):
    projects = [a.split("=", 1)[1] for a in args if a.startswith("--project=")]
    if card["project"] is None:
        return "--include-home" in args
    return "--all" in args or card["project"] in projects


def find_card(board, ref, args):
    number = ref.lstrip("#").split("@")[0]
    card = next((c for c in board["cards"] if c["id"] == ref or (number.isdigit() and c["number"] == int(number))), None)
    return card if card and scoped(card, args) else None


def waiting(board, cards):
    return [{"host": s["host"], "id": s["id"], "name": s["name"], "card": c["id"], "status_changed_at": s["status_changed_at"]}
            for c in cards for s in board["details"].get(c["id"], {}).get("sessions", []) if s["status"] == "needs_feedback"]


def away(board, cards, args):
    since = arg("--away-since", args)
    if since is None:
        return {"finished": [], "needs_you": [], "decisions": []}
    after = lambda event: event["at"] > int(since)
    ids = {c["id"] for c in cards}
    names = {(s["host"], s["id"]): s["name"] for s in waiting(board, cards)}
    return {"finished": [e["id"] for e in board["away"]["finished"] if after(e) and e["id"] in ids],
            "needs_you": [{"host": e["host"], "id": e["id"], "name": names[e["host"], e["id"]], "card": e["card"],
                           "status_changed_at": e["status_changed_at"]} for e in board["away"]["needs_you"]
                          if after(e) and (e["host"], e["id"]) in names],
            "decisions": [d["id"] for d in board["decisions"] if d["created_at"] > int(since) and scoped(d, args)]}


def with_cleared(card, board):
    done = {c["ref"] for c in board["cards"] if c["stage"] == "done" or c["archived"]}
    return {**card, "cleared_blockers": [r for r in card["blocked_by"] if r in done]}


def board_command(verb, args, board):
    """One `todo`/`decision` verb against board.json; returns (exit code, output)."""
    flags = lambda name: arg(name, options(args))
    values = positionals(args)
    args = options(args)
    version = f"{board['board_id']}.{board['version']}"
    if verb == ("todo", "board"):
        if (STATE / "behaviour").exists() and (STATE / "behaviour").read_text().strip() == "fail":
            return 3, "board host unreachable"
        if flags("--since") == version:
            return 0, {"version": version, "unchanged": True}
        cards = [with_cleared(c, board) for c in board["cards"] if scoped(c, args) and not c["archived"]]
        hosts = [{**h, "checkouts": [c for c in h["checkouts"] if scoped(c, args)]} for h in board["hosts"]]
        return 0, {"version": version, "board": {"cards": cards, "hosts": hosts, "needs_you": waiting(board, cards),
                                                   "away": away(board, cards, args)}, "next": None}
    if verb == ("decision", "list"):
        query = (flags("--query") or "").lower()
        items = [d for d in board["decisions"] if scoped(d, args) and query in (d["title"] + d["content"]["body"]).lower()]
        start = int(flags("--page").rsplit("@", 1)[1]) if flags("--page") else 0
        end = start + DECISION_PAGE
        return 0, {"items": items[start:end], "next": f"{version}@{end}" if end < len(items) else None}
    if verb == ("decision", "add"):
        card = find_card(board, flags("--card"), ["--all", "--include-home"]) if flags("--card") else None
        decision = {"id": f"01JG{len(board['decisions']) + 100:022d}", "kind": "decision", "title": values[0],
                    "card": flags("--card"), "project": card["project"] if card else flags("--project"), "session": None, "checkout": None,
                    "content": {"body": flags("--why") or ""}, "meta": {}, "created_at": int(time.time() * 1000)}
        board["decisions"].insert(0, decision)
        return 0, decision
    if verb == ("todo", "add"):
        number = max((c["number"] for c in board["cards"]), default=0) + 1
        card = {"id": flags("--id") or f"01JD{number:022d}", "number": number, "ref": f"#{number}",
                "title": values[0], "stage": flags("--stage") or "backlog", "project": flags("--project"),
                "proposed": "--propose" in args, "archived": False,
                "created_by": {"host": "fake", "agent": None, "name": "web"}, "checkout": None, "blocked_by": [],
                "cleared_blockers": [], "created_at": int(time.time() * 1000), "updated_at": int(time.time() * 1000)}
        existing = next((c for c in board["cards"] if c["id"] == card["id"]), None)
        if existing:
            return 0, existing
        board["cards"].append(card)
        return 0, card
    card = find_card(board, values[0] if values else "", ["--all", "--include-home"])
    if card is None:
        return 5, "no such card"
    if verb == ("todo", "show"):
        if not scoped(card, args):
            return 5, "no such card"
        detail = board["details"].get(card["id"], {"sessions": [], "artifacts": [], "log": []})
        decisions = [d for d in board["decisions"] if d["card"] == card["id"]]
        return 0, {**card, **detail, "artifacts": detail["artifacts"] + decisions}
    if verb == ("todo", "move"):
        if flags("--expect") not in (None, card["stage"]):
            return 6, "card moved meanwhile"
        card["stage"], card["updated_at"] = values[1], int(time.time() * 1000)
    elif verb == ("todo", "edit"):
        card["title"], card["project"] = flags("--title") or card["title"], flags("--project") or card["project"]
    elif verb == ("todo", "note"):
        board["details"].setdefault(card["id"], {"sessions": [], "artifacts": [], "log": []})["log"].append(
            {"id": f"01JH{time.time_ns():022d}"[:26], "card": card["id"], "text": values[1],
             "author": {"host": "fake", "agent": None, "name": "web"}, "created_at": int(time.time() * 1000)})
    elif verb[1] in {"archive", "dismiss"}:
        card["archived"] = True
    elif verb == ("todo", "accept"):
        card["proposed"] = False
    elif verb[1] in {"block", "unblock"}:
        by = find_card(board, flags("--by"), ["--all", "--include-home"])
        if by is None or by["id"] == card["id"]:
            return 6, "cannot block on that card"
        card["blocked_by"] = [r for r in card["blocked_by"] if r != by["ref"]] + ([by["ref"]] if verb[1] == "block" else [])
    elif verb == ("todo", "run"):
        with open(STATE / "sends.log", "a") as handle:
            handle.write(json.dumps({"run": card["ref"], **{k: flags(f"--{k}") for k in ("role", "kind", "host", "worktree")}}) + "\n")
        card["stage"] = "doing"
        return 0, {"dispatch": flags("--dispatch") or f"01JE{time.time_ns():022d}"[:26], "state": "started",
                   "session": {"host": flags("--host"), "id": "01JF0000000000000000000002"}, "card": card["id"]}
    elif verb == ("todo", "approve"):
        session = next((s for s in board["details"].get(card["id"], {}).get("sessions", []) if s["id"] == flags("--session")), None)
        if session is None or str(session["status_changed_at"]) != flags("--expected-status-at"):
            return 6, "the session changed meanwhile"
        with open(STATE / "sends.log", "a") as handle:
            handle.write(json.dumps({"approve": session["id"], "card": card["ref"]}) + "\n")
        return 0, {"dispatch": None, "state": "started", "session": {"host": session["host"], "id": session["id"]}, "card": card["id"]}
    else:
        return 2, f"unsupported fake board verb: {verb}"
    return 0, card


def main(argv):
    sys.path.insert(0, str(Path(__file__).resolve().parent.parent))
    command = tuple(argv[:2])
    project = arg("--project", options(argv))
    agents = load("agents.json")
    behaviour = (STATE / "behaviour").read_text().strip() if (STATE / "behaviour").exists() else "ok"
    if argv[0] == "-C":  # read-only git checks through the harness-only PATH shim
        trees = load("worktrees.json")
        primary = next(w for w in trees if w["path"] == argv[1])
        if "for-each-ref" in argv:
            print("\n".join(w["branch"] for w in trees if w["project"] == primary["project"]))
        elif "status" in argv:
            print("")
        else:
            return 2
    elif command == ("agent", "list"):
        print(json.dumps([a for a in agents if "--all" in argv or a["project"] == project]))  # rows carry session_id, as on this branch
    elif command == ("agent", "show"):
        name = positionals(argv[2:])[0]
        hits = [a for a in agents if a["project"] == project and named(a, name) and not a["archived"]]
        if len(hits) != 1:
            print(f'no agent named "{name}" in {project}', file=sys.stderr)
            return 1
        models, efforts = CHOICES.get(hits[0]["kind"], ([], []))
        print(json.dumps({"model": None, "effort": None, "alive": True, **hits[0], "model_choices": models, "effort_choices": efforts}))
    elif command == ("agent", "restart"):
        name = positionals(argv[2:])[0]
        agent = next(a for a in agents if a["project"] == project and named(a, name) and not a["archived"])
        if agent["status"] == "running" and (arg("--model", options(argv)) or arg("--effort", options(argv))):
            print(f"{name} is running — switch its model once the turn finishes", file=sys.stderr)
            return 1
        for key in ("model", "effort"):
            value = arg(f"--{key}", options(argv))
            if value is not None:
                agent[key] = None if value == "default" else value
        agent["alive"] = True
        save("agents.json", agents)
        with open(STATE / "sends.log", "a") as handle:
            handle.write(json.dumps({"restart": name, "model": arg("--model", options(argv)), "effort": arg("--effort", options(argv))}) + "\n")
    elif command == ("agent", "unarchive"):
        name = positionals(argv[2:])[0]
        agent = next((a for a in agents if a["project"] == project and a["name"] == name and a["archived"]), None)
        if agent is None:
            print("no such archived session", file=sys.stderr)
            return 1
        agent["archived"] = False
        save("agents.json", agents)
        with open(STATE / "sends.log", "a") as handle:
            handle.write(json.dumps({"unarchive": name}) + "\n")
        print(json.dumps({"ok": True}))
    elif command == ("agent", "read"):
        name = positionals(argv[2:])[0]
        count = int((STATE / "output-lines").read_text()) if (STATE / "output-lines").exists() else 40
        lines = [f"$ terminal snapshot for {name}"] + [f"line {i}: build step {i} ok" for i in range(1, count)]
        if (STATE / "output.txt").exists():
            lines = (STATE / "output.txt").read_text().splitlines()
        agent = next((a for a in agents if a["project"] == project and named(a, name)), {})
        if agent.get("read_error"):
            print(agent["read_error"], file=sys.stderr)
            return 1
        if agent.get("alive") is False:
            lines = ["[nebula] session not running — last screen saved when it stopped:"] + lines
        print("\n".join(lines[-int(arg("--lines", argv) or len(lines)):]))
    elif command in {("agent", "key"), ("agent", "delete-id")}:
        values = positionals(argv[2:])
        hits = [a for a in agents if a["id"] == values[0] and a["project"] == project and not a["archived"]]
        with open(STATE / "sends.log", "a") as handle:
            handle.write(json.dumps({"action": command[1], "id": values[0], "key": values[1] if len(values) > 1 else ""}) + "\n")
        if not hits or behaviour == "fail":
            print("Session unavailable or PTY closed", file=sys.stderr)
            return 1
        if behaviour == "hang": time.sleep(30)
        if command[1] == "delete-id": save("agents.json", [a for a in agents if a["id"] != values[0]])
        print(json.dumps({"ok": True}))
    elif command == ("worktree", "delete-safe"):
        id, branch, path = positionals(argv[2:])
        trees = load("worktrees.json")
        tree = next((w for w in trees if w.get("id") == id and w["project"] == project), None)
        reason = None
        if not tree or tree["branch"] != branch or tree["path"] != path: reason = "Checkout changed"
        elif tree["is_main"] or branch in {"main", "master"}: reason = "Protected checkout"
        elif any(a["path"] == path for a in agents): reason = "Sessions still exist"
        elif tree.get("dirty"): reason = "Dirty checkout"
        elif tree.get("unmerged"): reason = "Unmerged commits"
        elif behaviour == "fail": reason = "Checkout unavailable"
        if reason:
            print(reason, file=sys.stderr)
            return 1
        if "--check" not in argv:
            save("worktrees.json", [w for w in trees if w.get("id") != id])
            with open(STATE / "sends.log", "a") as handle: handle.write(json.dumps({"action": "delete-safe", "id": id}) + "\n")
        print(json.dumps({"ok": True}))
    elif command == ("agent", "send"):
        name, text = [a for a in positionals(argv[2:]) if a != "--paste"][:2]
        agent = next(a for a in agents if a["project"] == project and named(a, name))
        if agent.get("alive") is False:
            print(f'"{name}" holds no live PTY (status: {agent["status"]})', file=sys.stderr)
            return 1
        with open(STATE / "sends.log", "a") as handle:
            handle.write(json.dumps({"name": name, "text": text}) + "\n")
        if behaviour == "fail":
            print("agent send failed: PTY closed", file=sys.stderr)
            return 1
        if behaviour == "hang":
            time.sleep(30)
        if agent["kind"] == "claude" and agent.get("session_id"):
            claude_turn(agent, text)
        # "silent": the PTY accepted the text but Pi has not persisted a user entry (yet).
        if agent["kind"] == "pi" and session_file(agent) and behaviour != "silent":
            append(agent, {"role": "user", "content": text, "timestamp": int(time.time() * 1000)})
        agent["status"] = "running"
        save("agents.json", agents)
        print(json.dumps({"ok": True}))
    elif command == ("agent", "new"):
        name, kind, prompt = arg("--name", argv), arg("--kind", argv), arg("--prompt", argv)
        selector = arg("--worktree", argv)
        trees = [w for w in load("worktrees.json") if w["project"] == project]
        tree = next(w for w in trees if w["branch"] == selector or Path(w["path"]).name == selector
                    or (selector in {"root", "primary"} and w["is_main"]))
        sid = str(uuid.uuid4())
        row = {"id": f"new-{uuid.uuid4().hex[:6]}", "name": name, "kind": kind, "status": "running", "project": project,
               "worktree": tree["branch"], "path": tree["path"], "archived": False, "session_id": sid if kind == "pi" else None}
        agents.append(row)
        save("agents.json", agents)
        if arg("--card", argv):
            board = load("board.json")
            card = find_card(board, arg("--card", argv), ["--all", "--include-home"])
            board["details"].setdefault(card["id"], {"sessions": [], "artifacts": [], "log": []})["sessions"].append(
                {"host": socket.gethostname().split(".")[0], "id": row["id"], "name": name, "role": "worker", "kind": kind,
                 "status": "running", "status_changed_at": int(time.time() * 1000), "writer": False, "alive": True, "stale": False})
            save("board.json", board)
        if kind == "pi":
            from test_pi_history import assistant, user, write_session
            write_session(STATE / "pi", tree["path"], sid,
                          [user("n1", None, prompt), assistant("n2", "n1", [{"type": "text", "text": "Am început sarcina."}])])
        with open(STATE / "sends.log", "a") as handle:
            handle.write(json.dumps({"new": name, "kind": kind, "text": prompt, "card": arg("--card", argv)}) + "\n")
        print(json.dumps({"ok": True, "id": row["id"]}))
    elif argv[0] == "add":
        path = os.path.realpath(argv[1])
        trees = load("worktrees.json")
        if not any(w["path"] == path for w in trees):
            trees.append({"id": f"wt-{uuid.uuid4().hex[:8]}", "path": path, "branch": "main", "is_main": True,
                          "project": Path(path).name, "pinned": False, "created_from": None})
            save("worktrees.json", trees)
        print(f"added {path}")
    elif command == ("worktree", "new") or argv[0] == "switch":
        name, base = positionals(argv)[-1], arg("--from", argv)
        trees = load("worktrees.json")
        primary = next(w for w in trees if w["project"] == project and w["is_main"])
        if argv[0] == "switch":
            primary["branch"] = name
            row = primary
        else:
            row = {"id": f"wt-{uuid.uuid4().hex[:8]}", "path": f"/srv/{project}-worktrees/{name}", "branch": name, "is_main": False,
                   "project": project, "created_from": base}
            trees.append(row)
        save("worktrees.json", trees)
        print(json.dumps({**row, "created": True}))
    elif argv[0] == "open":
        if behaviour == "fail":
            print("ssh: connect to host timed out", file=sys.stderr)
            return 3
        print(json.dumps({"landed": "tui", "tui_pid": 1, "id": arg("--session", argv), "name": "worker",
                          "project": "nebula", "host": arg("--on", argv), "focused": True}))
    elif argv[0] in {"todo", "decision"}:
        with open(STATE / "board.lock", "w") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            board = load("board.json")
            before = json.dumps(board)
            code, output = board_command(command, argv[2:], board)
            if json.dumps(board) != before:
                board["version"] += 1
                save("board.json", board)
        if code:
            print(output, file=sys.stderr)
            return code
        print(json.dumps(output))
    elif command == ("worktree", "list"):
        trees = [w for w in load("worktrees.json") if "--all" in argv or w["project"] == project] if (STATE / "worktrees.json").exists() else []
        for tree in trees:
            tree["sessions"] = [{"name": a["name"], "kind": a["kind"], "status": a["status"], "alive": True}
                                for a in agents if a["path"] == tree["path"] and not a["archived"]]
        print(json.dumps(trees))
    else:
        print(f"unsupported fake command: {argv}", file=sys.stderr)
        return 2
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
