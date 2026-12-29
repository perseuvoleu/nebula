"""The decision inbox and the grouped push, against synthetic rows; no push leaves this process."""
import json
import subprocess
import tempfile
import threading
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

from server import BoardScope, Gateway, Problem, PushService

T0 = 1_800_000_000  # seconds


def wait(ident, since=5, **extra):
    return {"kind": "session", "id": ident, "title": ident, "project": "alpha", "host": "here", "since": since, "agent": "claude",
            "worktree": "main", "card": None, "ask": "Do you want to proceed?", "selector": "alpha", **extra}


def proposal(ident, project=None):
    return wait(ident, kind="proposal", project=project, selector=None, ask=None, agent=None)


class InboxTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.store = Path(tmp.name) / "private" / "inbox.json"
        self.gateway = Gateway("test-token", "http://127.0.0.1:1", ["alpha", "beta@far"], usage_service=None,
                               board_scope=BoardScope(["alpha"]), inbox_store=self.store)
        self.items, self.error, self.calls, self.exit = [], None, [], 0
        patcher = patch("server.subprocess.run", self.cli)
        patcher.start()
        self.addCleanup(patcher.stop)

    def cli(self, argv, **_):
        if argv[1] == "inbox":
            return subprocess.CompletedProcess(argv, 0, json.dumps({"items": self.items, "board_error": self.error}), "")
        self.calls.append(argv[1:])
        return subprocess.CompletedProcess(argv, self.exit, "{}", "private diagnostics")

    def shown(self):
        return [i["id"] for i in self.gateway.get("/api/inbox", {})["items"]]

    def resolve(self, action, ident="a", since=5, **body):
        return self.gateway.post("/api/inbox/resolve", {"action": action, "id": ident, "since": since, **body})

    def refused(self, status, *args, **body):
        with self.assertRaises(Problem) as caught:
            self.resolve(*args, **body)
        self.assertEqual(caught.exception.status, status)
        return caught.exception.message

    def test_the_feed_keeps_the_clis_order_and_only_what_this_gateway_may_show(self):
        self.items = [wait("a"), wait("secret", selector="hidden", project="hidden"), wait("far", selector="beta@far", project="beta"),
                      wait("board-only", selector=None, ask=None), wait("elsewhere", selector=None, project="hidden"),
                      proposal("home"), proposal("other", "hidden")]
        self.assertEqual(self.shown(), ["a", "far", "board-only", "home"])

    def test_a_card_outside_the_board_scope_stays_out_of_its_session(self):
        card = lambda project: {"id": "c", "ref": "#1", "title": "Card", "project": project}
        self.items = [wait("a", card=card("alpha")), wait("far", selector="beta@far", project="beta", card=card("beta"))]
        self.assertEqual([bool(i["card"]) for i in self.gateway.get("/api/inbox", {})["items"]], [True, False])

    def test_a_board_that_cannot_be_read_leaves_the_sessions_and_hides_the_reason(self):
        self.items, self.error = [wait("a")], "ssh: private host"
        reply = self.gateway.get("/api/inbox", {})
        self.assertEqual((len(reply["items"]), reply["partial"]), (1, True))
        self.assertNotIn("private", json.dumps(reply))

    def test_approve_carries_the_stamp_the_user_saw(self):
        self.items = [wait("a")]
        self.assertEqual(self.resolve("approve"), {"ok": True})
        self.assertEqual(self.calls, [["agent", "approve", "--expected-status-at=5", "--", "a"]])

    def test_an_item_that_changed_or_left_gets_nothing(self):
        self.items = [wait("a", since=6), wait("hidden", selector="hidden")]
        for action in ("approve", "dismiss"):
            self.refused(409, action)
            self.refused(409, action, "hidden")
        self.refused(409, "reply", text="yes")
        self.assertEqual(self.calls, [])

    def test_no_approval_without_the_question_on_screen(self):
        self.items = [wait("a", ask=None), wait("b", selector=None)]
        self.assertEqual([i["approvable"] for i in self.gateway.get("/api/inbox", {})["items"]], [False, False])
        self.refused(409, "approve")
        self.refused(409, "approve", "b")
        self.refused(409, "reply", "b", text="yes")
        self.assertEqual(self.calls, [])

    def test_a_reply_goes_to_the_session_by_id_as_one_line(self):
        self.items = [wait("a", selector="beta@far", project="beta")]
        self.resolve("reply", text="--use option 2")
        self.assertEqual(self.calls, [["agent", "send", "--project=beta@far", "--expected-status-at=5", "--", "a", "--use option 2"]])
        for text in ["", "two\nlines", "ș" * 501, "\x1b[A", None, 3]:
            self.refused(400, "reply", text=text)
        self.assertEqual(len(self.calls), 1)

    def test_a_refused_action_says_whether_anything_was_sent_and_never_leaks_stderr(self):
        self.items = [wait("a")]
        for action, code, status in [("approve", 4, 504), ("approve", 6, 409), ("reply", 3, 504), ("reply", 4, 409), ("reply", 6, 409)]:
            self.exit = code
            self.assertNotIn("private", self.refused(status, action, **({"text": "x"} if action == "reply" else {})))

    def test_proposals_are_accepted_or_dismissed_on_the_board_within_scope(self):
        self.items = [proposal("p")]
        self.resolve("approve", "p")
        self.resolve("dismiss", "p")
        self.assertEqual([call[:3] for call in self.calls], [["todo", "accept", "--scope=alpha"], ["todo", "dismiss", "--scope=alpha"]])
        self.refused(400, "reply", "p", text="x")

    def test_dismissing_a_wait_sends_nothing_and_ends_when_the_session_asks_again(self):
        self.items = [wait("a"), wait("b")]
        self.resolve("dismiss")
        self.assertEqual(self.shown(), ["b"])
        self.assertEqual(self.gateway.get("/api/inbox", {})["hidden"], 1)
        self.assertEqual(self.calls, [])
        self.assertEqual((self.store.stat().st_mode & 0o777, self.store.parent.stat().st_mode & 0o777), (0o600, 0o700))
        self.resolve("restore")
        self.assertEqual(self.shown(), ["a", "b"])
        self.resolve("dismiss")
        self.items = [wait("a", since=9), wait("b")]
        self.assertEqual(self.shown(), ["a", "b"])

    def test_a_damaged_store_hides_nothing(self):
        self.items = [wait("a")]
        self.store.parent.mkdir()
        for text in ["{", "3", "[1]", "[[]]", "[[[],1]]"]:
            self.store.write_text(text)
            self.assertEqual(self.shown(), ["a"], text)

    def test_invalid_requests(self):
        for body in [{"action": "delete"}, {"action": "approve", "since": True}, {"action": "approve", "since": "5"},
                     {"action": "approve", "id": "--all"}, {"action": "approve", "id": None}]:
            with self.subTest(body=body), self.assertRaises(Problem) as caught:
                self.gateway.post("/api/inbox/resolve", {"id": "a", "since": 5, **body})
            self.assertEqual(caught.exception.status, 400)


class GroupedPushTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.now, self.sent, self.rows, self.hidden = T0, [], {}, set()
        self.push = PushService(None, "https://example.com", Path(tmp.name) / "push.json", public_key="B" * 87,
                                sender=lambda subscription, data: self.sent.append(data), clock=lambda: self.now)
        self.push.subscribe({"endpoint": "https://web.push.apple.com/x", "keys": {"p256dh": "A" * 40, "auth": "b" * 8}})
        self.gateway = SimpleNamespace(projects=["alpha"], dismissed=lambda: self.hidden,
                                       sessions=lambda project: [dict(row) for row in self.rows.values()])

    def set(self, status, *names):
        for name in names:
            self.rows[name] = {"id": name, "name": name, "status": status, "archived": False, "status_changed_at": self.now * 1000}

    def poll(self, seconds=0):
        """Poll every 5 s as the gateway's monitor does, for `seconds`."""
        self.push.poll(self.gateway)
        for _ in range(seconds // 5):
            self.now += 5
            self.push.poll(self.gateway)

    def bodies(self):
        return [data["body"] for data in self.sent]

    def test_a_lone_question_is_pushed_at_once(self):
        self.set("running", "A")
        self.poll()
        self.set("needs_feedback", "A")
        self.poll()
        self.assertEqual(self.sent, [{"title": "Nebula", "body": "A: așteaptă răspunsul tău", "url": "/inbox", "tag": "nebula-inbox", "badge": 1}])

    def test_a_burst_is_one_push_and_one_digest_that_names_every_wait(self):
        names = [f"W{i}" for i in range(30)]
        self.set("running", *names)
        self.poll()
        for name in names:
            self.set("needs_feedback", name)
            self.poll(5)
        self.poll(300)
        self.assertEqual(len(self.sent), 3)  # 150 s of burst: at 0, 90 and 180 s
        self.assertEqual(self.sent[-1]["badge"], 30)
        self.assertTrue(self.sent[-1]["body"].startswith("30 te așteaptă: W0, W1, W2 +27"))
        self.assertEqual({data["tag"] for data in self.sent}, {"nebula-inbox"})

    def test_what_was_answered_or_dismissed_inside_the_window_is_not_announced(self):
        self.set("running", "A", "B", "C")
        self.poll()
        self.set("needs_feedback", "A")
        self.poll()
        self.set("needs_feedback", "B", "C")
        self.poll(5)
        self.set("running", "A", "B")
        self.hidden = {("C", (T0) * 1000)}
        self.poll(200)
        self.assertEqual(self.bodies(), ["A: așteaptă răspunsul tău"])
        self.set("needs_feedback", "A")
        self.poll()
        self.assertEqual(len(self.sent), 2, "a digest with nothing left must not use up the window")

    def test_a_session_that_was_answered_and_asks_again_between_two_polls_is_announced(self):
        self.set("running", "A")
        self.poll()
        self.set("needs_feedback", "A")
        self.poll(90)
        self.set("needs_feedback", "A")
        self.poll()
        self.assertEqual(len(self.sent), 2)

    def test_two_threads_at_once_open_one_window(self):
        late = threading.Event()
        def clock():
            if threading.current_thread() is not threading.main_thread():
                late.wait(0.3)
                return T0
            return T0 + 0.05
        self.push.clock = clock
        notice = lambda tag: {"title": tag, "body": "x", "url": "/", "tag": tag}
        other = threading.Thread(target=self.push.notify, args=[notice("a")])
        other.start()
        self.push.notify(notice("b"))
        self.push.notify(notice("c"))
        late.set()
        other.join()
        self.assertEqual(len(self.sent), 1)

    def test_finished_and_waiting_sessions_share_the_digest(self):
        self.set("running", "A", "B", "C")
        self.poll()
        self.set("finished", "A")
        self.poll()
        self.set("needs_feedback", "B")
        self.set("finished", "C")
        self.poll(90)
        self.assertEqual(self.bodies(), ["A: a terminat", "1 te așteaptă: B · 1 au terminat: C"])
        self.assertEqual([d["url"] for d in self.sent], ["/p/alpha/s/A", "/inbox"])

    def test_a_forgotten_session_is_reminded_with_growing_gaps_until_dismissed(self):
        self.set("running", "A")
        self.poll()
        self.set("needs_feedback", "A")
        self.poll(3 * 3600)
        self.assertEqual(len(self.sent), 3)  # at once, after 30 min, after 2 h
        self.hidden = {("A", T0 * 1000)}
        self.poll(7 * 3600)
        self.assertEqual(len(self.sent), 3)

    def test_a_gateway_restart_repeats_nothing(self):
        self.set("needs_feedback", "A")
        self.now += 3600
        self.poll(60)
        self.assertEqual(self.sent, [])

    def test_server_notices_are_grouped_and_a_single_held_one_arrives_unchanged(self):
        notice = lambda i: {"title": f"Bot {i}", "body": "raport", "url": "/", "tag": f"n{i}"}
        self.assertEqual(self.push.notify(notice(0)), 1)
        self.assertIsNone(self.push.notify(notice(1)))
        self.poll(90)
        self.assertEqual(self.sent, [notice(0), notice(1)])
        for i in range(2, 12):
            self.push.notify(notice(i))
        self.poll(90)
        self.assertEqual(len(self.sent), 3)
        self.assertEqual(self.bodies()[-1], "10 mesaje: Bot 2, Bot 3, Bot 4 +7")

    def test_held_notices_with_the_same_tag_are_all_in_the_digest(self):
        for title in ["Prima", "Deploy ok", "Backup failed"]:
            self.push.notify({"title": title, "body": "x", "url": "/", "tag": "nebula-notify"})
        self.poll(90)
        self.assertEqual(self.bodies()[-1], "2 mesaje: Deploy ok, Backup failed")


if __name__ == "__main__":
    unittest.main()
