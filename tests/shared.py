"""End-to-end checks against the locked owner, without model credentials."""

import hashlib
import json
import socket
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path

BIN = Path(__file__).resolve().parents[1] / "target/debug/rigged"


def sha(s):
    return hashlib.sha256(s.encode()).hexdigest()


class Client:
    def __init__(self, endpoint, client):
        self.sock = socket.socket(socket.AF_UNIX)
        self.sock.settimeout(5)
        self.sock.connect(str(endpoint))
        self.io = self.sock.makefile("rwb")
        self.seq = 0
        self.hello = self.call("hello", client_instance_id=client)

    def call(self, method, **params):
        self.seq += 1
        rid = str(self.seq)
        self.io.write(
            json.dumps(dict(v=1, id=rid, method=method, params=params)).encode() + b"\n"
        )
        self.io.flush()
        while True:
            line = self.io.readline()
            if not line:
                raise EOFError(method)
            result = json.loads(line)
            if result.get("id") == rid:
                if "error" in result:
                    raise ValueError(result["error"])
                return result["result"]

    def close(self):
        self.io.close()
        self.sock.close()


class Shared(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.root = Path(folder.name)
        self.path = self.root / "socket"
        self.start()

    def start(self):
        self.server = subprocess.Popen(
            [
                BIN,
                "serve",
                "--db",
                self.root / "state.sqlite3",
                "--root",
                self.root,
                "--socket",
                self.path,
            ]
        )
        self.addCleanup(self.stop)
        for _ in range(200):
            if self.path.exists():
                break
            time.sleep(0.01)
        self.a, self.b = self.connect("a"), self.connect("b")

    def connect(self, name):
        client = Client(self.path, name)
        self.addCleanup(client.close)
        return client

    def stop(self):
        self.server.terminate()
        self.server.wait(5)

    def open(self):
        view = self.a.call("document.open", op_id="open", path="file", text="abc\r\n")
        self.doc = view["document_id"]
        self.assertEqual(view["text"], "abc\n")
        return view

    def test_context_skill(self):
        def context(*args):
            script = BIN.parents[2] / ".agents/skills/rigged-context/scripts/context.py"
            return json.loads(
                subprocess.check_output(
                    [sys.executable, script, "--socket", self.path, *args], timeout=10
                )
            )

        view = self.open()
        post = self.a.call(
            "annotation.create",
            document_id=self.doc,
            version=view["version"],
            start=0,
            end=1,
            op_id="post",
            body="Keep this prefix?",
        )
        key = post["annotation_id"]
        self.b.call(
            "annotation.reply",
            op_id="reply",
            annotation_id=key,
            body="Yes, for compatibility.",
        )
        self.assertEqual(context("--path", "other")["threads"], [])
        page = context("--path", "file", "--limit", "1")
        self.assertEqual(page["threads"][0]["id"], key)
        self.assertEqual(page["workspace_id"], self.a.hello["workspace_id"])
        more = context(
            "--version", page["version"], "--offset", str(page["next_offset"])
        )
        self.assertEqual(more["threads"], [])
        thread = context("--thread", key)["thread"]
        self.assertEqual(thread["original"]["quote"], "a")
        self.assertEqual(thread["original"]["version"], view["version"])
        self.assertEqual(thread["comment"]["body"], "Keep this prefix?")
        self.assertEqual(thread["replies"][0]["body"], "Yes, for compatibility.")
        self.assertEqual(thread["resolution"]["targets"][0]["quote"], "a")
        self.assertEqual(self.a.call("workspace.subscribe")["version"], page["version"])

    def test_merge(self):
        v = self.open()

        def edit(c, letter):
            return c.call(
                "document.edit_local",
                op_id="same",
                sequence=1,
                document_id=self.doc,
                before_hash=sha("abc\n"),
                after_hash=sha("a" + letter + "c\n"),
                base_version=v["version"],
                edits=[dict(start=1, end=2, text=letter)],
            )

        x = edit(self.a, "X")
        y = edit(self.b, "Y")
        self.assertEqual(edit(self.a, "X"), x)
        self.assertCountEqual(y["text"], "aXYc\n")
        self.assertEqual(
            self.b.call(
                "document.read", document_id=self.doc, version=y["authored_version"]
            )["text"],
            "aYc\n",
        )
        z = self.b.call(
            "document.edit_local",
            sequence=2,
            previous_op="same",
            op_id="next",
            document_id=self.doc,
            before_hash=sha("aYc\n"),
            after_hash=sha("aY!c\n"),
            edits=[dict(start=2, end=2, text="!")],
        )
        self.assertCountEqual(z["text"], "aXY!c\n")
        for i in range(2):
            u = self.b.call("document.undo", op_id="u" + str(i), document_id=self.doc)
        self.assertEqual(u["text"], "aXc\n")
        for i in range(2):
            u = self.b.call("document.redo", op_id="r" + str(i), document_id=self.doc)
        self.assertEqual(u["text"], z["text"])
        self.stop()
        self.start()
        self.assertEqual(edit(self.b, "Y"), y)
        with self.assertRaisesRegex(ValueError, "dependency"):
            self.b.call(
                "document.edit_local", sequence=4, op_id="bad", document_id=self.doc
            )
        self.assertEqual(
            self.b.call("document.read", document_id=self.doc)["text"], z["text"]
        )

    def test_cursor_and_causality(self):
        v = self.open()
        head = self.a.call("workspace.subscribe")
        b = self.b.call("document.open", op_id="open", path="file", text="different")
        self.assertEqual(b["document_id"], self.doc)
        self.assertFalse(b["created"])
        p = dict(
            document_id=self.doc,
            version=v["version"],
            start=0,
            end=1,
            op_id="post",
            body="hey",
        )
        post = self.a.call("annotation.create", **p)
        self.assertEqual(post, self.a.call("annotation.create", **p))
        key = post["annotation_id"]
        for c in (self.a, self.b):
            reply = c.call(
                "annotation.reply", op_id="reply", annotation_id=key, body="reply"
            )
        self.assertEqual(len({r["reply_id"] for r in reply["replies"]}), 2)
        result = self.a.call(
            "annotation.set_status",
            op_id="resolve",
            annotation_id=key,
            status="resolved",
            observed_version=post["version"],
        )
        self.assertEqual(result["status"], "open")
        events = self.a.call(
            "workspace.changes", after=head["sequence"], stream_id=head["stream_id"]
        )["events"]
        self.assertEqual([e["client_instance_id"] for e in events], list("baaba"))
        self.connect("a")
        with self.assertRaisesRegex(ValueError, "fenced"):
            self.a.call("document.list")
        self.b.call("document.list")

    def test_aba(self):
        v = self.open()
        self.a.call(
            "document.edit_local",
            op_id="insert",
            sequence=1,
            document_id=self.doc,
            before_hash=sha(v["text"]),
            after_hash=sha("!abc\n"),
            base_version=v["version"],
            edits=[dict(start=0, end=0, text="!")],
        )
        self.assertEqual(
            self.a.call("document.undo", op_id="undo", document_id=self.doc)["text"],
            v["text"],
        )
        with self.assertRaisesRegex(ValueError, "stale_version"):
            self.b.call(
                "document.replace",
                op_id="old",
                document_id=self.doc,
                base_version=v["version"],
                text="stale",
            )

    def test_claims_and_incarnations(self):
        v = self.open()
        ann = self.a.call(
            "annotation.create",
            op_id="ann",
            document_id=self.doc,
            version=v["version"],
            body="review",
            start=0,
            end=1,
        )
        for c, n in [(self.a, 0), (self.b, 1)]:
            r = c.call(
                "annotation.rebind",
                op_id="bind",
                annotation_id=ann["annotation_id"],
                document_id=self.doc,
                start=n,
                end=n + 1,
                version=v["version"],
                observed_version=ann["version"],
            )
        self.assertEqual(r["resolution"]["status"], "ambiguous")
        self.assertEqual(len(set(r["resolution"]["claim_ids"])), 2)
        with self.assertRaises(ValueError):
            self.a.call(
                "annotation.rebind",
                op_id="invalid",
                annotation_id=ann["annotation_id"],
                document_id=self.doc,
                start=0,
                end=1,
                version=v["version"],
                observed_version=ann["version"],
                supersedes=r["resolution"]["claim_ids"],
            )
        for c, name in [(self.a, "left"), (self.b, "right")]:
            moved = c.call(
                "document.rename",
                op_id="move",
                document_id=self.doc,
                path=name,
                observed_version=v["version"],
            )
        self.assertEqual(moved["path_candidates"], ["left", "right"])
        final = self.a.call(
            "document.rename",
            op_id="pick",
            document_id=self.doc,
            path="file",
            observed_version=moved["version"],
        )
        self.a.call(
            "document.retire",
            document_id=self.doc,
            op_id="delete",
            base_version=final["version"],
        )
        new = self.b.call("document.open", op_id="new", path="file", text="")
        self.assertNotEqual(new["document_id"], self.doc)
        self.assertEqual(
            self.a.call("document.read", document_id=self.doc, version=v["version"])[
                "text"
            ],
            "abc\n",
        )

    def test_agent_survives_disconnect(self):
        import acp

        v = self.open()
        adapter = acp.Client(self.root, self.root / "unused", socket_path=self.path)
        self.addCleanup(adapter.close)
        adapter.initialize()
        self.assertEqual(
            adapter.request("_rigged/document.read", {"document_id": self.doc})["text"],
            v["text"],
        )
        anchor = self.a.call(
            "annotation.create",
            document_id=self.doc,
            version=v["version"],
            op_id="p",
            start=0,
            end=1,
            body="make edit",
        )
        params = dict(
            annotation_id=anchor["annotation_id"],
            op_id="assign",
            provider="mock",
            mock_delay_ms=300,
            mock_replacement_lines=["mock"],
        )
        task = self.a.call("annotation.assign", **params)
        self.a.close()
        adapter.close()
        for _ in range(100):
            result = self.b.call("task.get", task_id=task["id"])
            if result["status"] not in ("starting", "running"):
                break
            time.sleep(0.05)
        self.assertEqual(result["status"], "awaiting_review")
        retry = self.connect("a").call("annotation.assign", **params)
        self.assertEqual(retry["id"], task["id"])
        self.assertEqual(len(self.b.call("task.list")["tasks"]), 1)
        changes = self.b.call(
            "workspace.changes", stream_id=self.b.hello["stream_id"], after=0
        )
        self.assertIn("task.created", [e["method"] for e in changes["events"]])

    def test_publication_rollback(self):
        import sqlite3

        v = self.open()
        db = sqlite3.connect(self.root / "state.sqlite3")
        self.addCleanup(db.close)
        db.execute(
            "CREATE TRIGGER fail BEFORE INSERT ON publications BEGIN SELECT RAISE(ABORT,'simulated disk error'); END"
        )
        args = dict(
            op_id="p",
            version=v["version"],
            document_id=self.doc,
            start=0,
            end=1,
            body="hello",
        )
        with self.assertRaisesRegex(ValueError, "simulated disk error"):
            self.b.call("annotation.create", **args)
        self.assertEqual(self.a.call("annotation.list")["annotations"], [])
        db.execute("DROP TRIGGER fail")
        self.b.call("annotation.create", **args)
        self.assertEqual(len(self.a.call("annotation.list")["annotations"]), 1)

    def test_subscription_and_slow_reader(self):
        import concurrent.futures

        slow = self.connect("slow")
        slow.sock.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 1024)
        v = self.open()
        with concurrent.futures.ThreadPoolExecutor(2) as pool:
            snapshot = pool.submit(self.a.call, "workspace.subscribe")
            post = pool.submit(
                self.b.call,
                "annotation.create",
                op_id="p",
                version=v["version"],
                document_id=self.doc,
                start=0,
                end=1,
                body="race",
            )
            cursor = snapshot.result()
            key = post.result()["annotation_id"]
        pinned = self.a.call(
            "workspace.page", version=cursor["version"], kind="annotations", offset=0
        )
        changes = self.a.call(
            "workspace.changes", stream_id=cursor["stream_id"], after=cursor["sequence"]
        )
        self.assertEqual(
            (key in pinned["ids"])
            + sum(e["annotation_id"] == key for e in changes["events"]),
            1,
        )
        for i in range(110):
            self.b.call(
                "annotation.set_status",
                op_id="s" + str(i),
                annotation_id=key,
                observed_version=post.result()["version"],
                status="open",
            )
        self.assertGreater(self.a.call("workspace.subscribe")["sequence"], 110)

    def test_hint_policy_and_source_hash(self):
        v = self.open()
        hints = [
            c.call("semantic.bind", language=lang, document_id=self.doc)
            for c, lang in [(self.a, "c"), (self.b, "rust")]
        ]
        self.assertEqual(hints[0]["binding_revision"], hints[1]["binding_revision"])
        with self.assertRaisesRegex(ValueError, "source_mismatch"):
            self.a.call(
                "annotation.create",
                document_id=self.doc,
                op_id="quote",
                version=v["version"],
                start=0,
                end=1,
                quote="wrong",
                body="hi",
            )
        with self.assertRaisesRegex(ValueError, "resnapshot"):
            self.a.call("workspace.changes", stream_id="another", after=0)


if __name__ == "__main__":
    unittest.main()
