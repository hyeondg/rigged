"""End-to-end checks against the locked owner, without model credentials."""

import hashlib
import json
import os
import select
import socket
import sqlite3
import subprocess
import sys
import tempfile
import time
import unittest
from protocol import (
    AUTOMATION,
    BINARY as BIN,
    fixture_uuid,
    INITIALIZE,
    job_request,
    job_response,
)
from pathlib import Path


def sha(s):
    return hashlib.sha256(s.encode()).hexdigest()


def connect_socket(endpoint, server=None):
    deadline = time.monotonic() + 15
    while True:
        if server is not None and (status := server.poll()) is not None:
            raise RuntimeError(
                f"Shared server exited with status {status} before accepting connections"
            )
        sock = socket.socket(socket.AF_UNIX)
        sock.settimeout(5)
        try:
            sock.connect(str(endpoint))
            return sock
        except (FileNotFoundError, ConnectionRefusedError) as error:
            sock.close()
            if server is None:
                raise
            if time.monotonic() >= deadline:
                raise TimeoutError(
                    f"Shared server did not accept connections on {endpoint}"
                ) from error
            time.sleep(0.01)
        except OSError:
            sock.close()
            raise


class Client:
    jobs = False

    def __init__(self, endpoint, client, *, server=None, **scope):
        self.sock = connect_socket(endpoint, server)
        self.io = self.sock.makefile("rwb")
        self.seq = 0
        if self.jobs:
            assert self.call("initialize", **INITIALIZE)["protocolVersion"] == 2
        self.hello = self.call(
            "_teammates/jobs.attach" if self.jobs else "hello",
            client_instance_id=fixture_uuid(client),
            **scope,
        )

    def call(self, method, **params):
        response = self.request_raw(method, params)
        if "error" in response:
            raise ValueError(response["error"])
        return response["result"]

    def request_raw(self, method, params=None):
        params = params or {}
        self.seq += 1
        rid = str(self.seq)
        self.io.write(
            json.dumps(
                job_request(rid, method, params)
                if self.jobs
                else dict(v=1, id=rid, method=method, params=params)
            ).encode()
            + b"\n"
        )
        self.io.flush()
        while True:
            line = self.io.readline()
            if not line:
                raise EOFError(method)
            result = json.loads(line)
            if self.jobs:
                result = job_response(result)
            if result.get("id") == rid:
                return result

    def close(self):
        self.io.close()
        self.sock.close()


class WorkspaceClient(Client):
    def request_raw(self, method, params=None):
        if method.startswith("integration."):
            params = dict(params or {}, review_drafts=True)
        return super().request_raw(method, params)

    def request(self, method, params=None):
        return self.call(method, **(params or {}))


class Jobs(Client):
    jobs = True

    def run_scope(self, task):
        return dict(run_id=task["run_id"], thread_id=task["thread_id"])

    def pinned(self, task):
        events = self.call("_teammates/jobs.events", **self.run_scope(task))["events"]
        return next(
            event["payload"]
            for event in events
            if event["kind"] == "run.context_pinned"
        )

    def finish(self, task):
        deadline = time.monotonic() + 10
        while time.monotonic() < deadline:
            result = self.call("_teammates/jobs.get", **self.run_scope(task))
            if result["status"] != "running":
                return result
            time.sleep(0.02)
        raise TimeoutError(task)


class Automation:
    def __init__(self, test, root, owner, *, config=None, env=None, database=None):
        self.test = test
        self.endpoint = owner.parent / "jobs"
        self.args = [
            AUTOMATION,
            "--workspace-socket",
            owner,
            "--socket",
            self.endpoint,
            "--db",
            database or root / "state.sqlite3",
            "--root",
            root,
        ]
        self.env = dict(
            env or os.environ,
            TEAMMATES_ACP_CONFIG=str(
                config or Path(__file__).with_name("agents.json").resolve()
            ),
        )
        self.process = subprocess.Popen(self.args, env=self.env)
        test.addCleanup(self.stop)

    def connect(self, workspace, name):
        jobs = Jobs(
            self.endpoint,
            name,
            server=self.process,
            workspace_id=workspace.hello["workspace_id"],
            stream_id=workspace.hello["stream_id"],
        )
        self.test.addCleanup(jobs.close)
        return jobs

    def stop(self):
        self.process.terminate()
        self.process.wait(5)


class Remote(Client):
    def __init__(self, server, token):
        self.process = subprocess.Popen(
            [BIN, "connect", "--server", server],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            bufsize=0,
            env=dict(os.environ, TEAMMATES_TOKEN=token),
        )
        self.io = self
        self.seq = 0
        try:
            self.hello = self.call(
                "hello", client_instance_id=fixture_uuid("same-client")
            )
        except Exception:
            self.close()
            raise

    def write(self, data):
        self.process.stdin.write(data)

    def flush(self):
        self.process.stdin.flush()

    def readline(self):
        if not select.select([self.process.stdout], [], [], 5)[0]:
            raise TimeoutError("WebSocket bridge timed out")
        return self.process.stdout.readline()

    def close(self):
        self.process.terminate()
        self.process.wait(timeout=5)
        self.process.stdin.close()
        self.process.stdout.close()


class DebugServer(unittest.TestCase):
    def test_private_owner_lives_until_host_disconnects(self):
        with tempfile.TemporaryDirectory() as root:
            for stop in ("eof", "terminate"):
                with (
                    self.subTest(stop=stop),
                    subprocess.Popen(
                        [BIN, "debug-server", "--root", root],
                        stdin=subprocess.PIPE,
                        stdout=subprocess.PIPE,
                        text=True,
                    ) as owner,
                ):
                    try:
                        self.assertTrue(select.select([owner.stdout], [], [], 5)[0])
                        line = owner.stdout.readline().strip()
                        self.assertTrue(line)
                        socket_path = Path(line)
                        self.assertEqual(
                            socket_path.parent.stat().st_mode & 0o777, 0o700
                        )
                        self.assertEqual(socket_path.stat().st_mode & 0o777, 0o600)
                        client = Client(socket_path, "development")
                        try:
                            self.assertIn(
                                "automatic_sync", client.hello["capabilities"]
                            )
                            self.assertEqual(
                                client.call("annotation.list")["annotations"], []
                            )
                            doc = client.call(
                                "document.open",
                                op_id=fixture_uuid("open"),
                                path="example",
                                text="source",
                            )
                            client.call(
                                "annotation.create",
                                op_id=fixture_uuid("note"),
                                document_id=doc["document_id"],
                                version=doc["version"],
                                start=0,
                                end=1,
                                body="local",
                            )
                            if stop == "eof":
                                owner.stdin.close()
                            else:
                                owner.terminate()
                            self.assertEqual(owner.wait(5), 0)
                        finally:
                            client.close()
                        self.assertFalse(socket_path.parent.exists())
                        self.assertEqual(list(Path(root).iterdir()), [])
                    finally:
                        if owner.poll() is None:
                            owner.kill()


class Shared(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.root = Path(folder.name)
        self.path = self.root / "socket"
        self.start()

    def start(self, *extra, env=None, config=None):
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
                *extra,
            ],
            env=dict(
                env or os.environ,
                TEAMMATES_ACP_CONFIG=str(
                    config or Path(__file__).with_name("agents.json").resolve()
                ),
            ),
        )
        self.addCleanup(self.stop)
        self.a = self.connect("a", server=self.server)
        self.b = self.connect("b")

    def connect(self, name, *, server=None):
        client = Client(self.path, name, server=server)
        self.addCleanup(client.close)
        return client

    def stop(self):
        self.server.terminate()
        self.server.wait(5)

    def open(self):
        view = self.a.call(
            "document.open", op_id=fixture_uuid("open"), path="file", text="abc\r\n"
        )
        self.doc = view["document_id"]
        self.assertEqual(view["text"], "abc\n")
        return view

    def automate(self, **options):
        self.automation = Automation(self, self.root, self.path, **options)
        self.jobs = self.automation.connect(self.a, "a")
        self.other_jobs = self.automation.connect(self.b, "b")

    def test_separate_automation_and_workspace_review(self):
        view = self.open()
        self.automate()
        jobs = self.jobs
        self.assertIn("acp_automation", jobs.hello["capabilities"])
        self.assertNotIn("agent_tasks", self.a.hello["capabilities"])
        duplicate = subprocess.run(
            self.automation.args,
            env=self.automation.env,
            capture_output=True,
            timeout=5,
        )
        self.assertNotEqual(duplicate.returncode, 0)
        self.assertIn(b"another ACP automation client", duplicate.stderr)
        for method in [
            "session.open",
            "run.start",
            "workspace.status",
            "integration.commit",
        ]:
            with self.assertRaises(ValueError):
                jobs.call(method)
        note = self.a.call(
            "annotation.create",
            op_id=fixture_uuid("new-note"),
            document_id=self.doc,
            version=view["version"],
            start=0,
            end=2,
            body="Suggest an edit",
        )
        params = dict(
            op_id=fixture_uuid("assign"),
            annotation_id=note["annotation_id"],
            agent_id="teammates",
        )
        with self.assertRaises(ValueError):
            self.a.call("annotation.assign", **params)
        receipt = jobs.call("_teammates/jobs.assign", **params)
        scope = dict(run_id=receipt["run_id"], thread_id=receipt["thread_id"])
        for _ in range(150):
            task = jobs.call("_teammates/jobs.get", **scope)
            if task["status"] != "running":
                break
            time.sleep(0.05)
        self.assertEqual(task["status"], "completed", task)
        target = dict(thread_id=self.a.hello["primary_thread_id"], file_id=self.doc)
        self.assertEqual(self.a.call("integration.list", **target)["items"], [])
        source = dict(
            **target,
            source_thread_id=scope["thread_id"],
            proposal_id=task["draft"]["id"],
        )
        with self.assertRaises(ValueError):
            self.a.call("integration.prepare", **source)
        candidate = self.a.call("integration.prepare", **source, review_drafts=True)
        self.assertEqual(
            self.b.call("document.read", document_id=self.doc)["text"], view["text"]
        )
        handle = dict(
            thread_id=target["thread_id"],
            candidate_id=candidate["candidate_id"],
            review_drafts=True,
        )
        checked = self.a.call("integration.verify", **handle)
        approval = dict(
            **handle,
            verification_id=checked["verification_id"],
            op_id=fixture_uuid("approved"),
        )
        result = self.a.call("integration.commit", **approval)
        self.assertEqual(self.a.call("integration.commit", **approval), result)
        self.assertTrue(
            self.b.call("document.read", document_id=self.doc)["text"].startswith(
                "after"
            )
        )

    def test_private_clients_share_responsibility_and_recover_denial(self):
        config = self.root / "agents.json"
        profile = dict(
            model="fixture",
            instructions="Read.",
            base_url="http://127.0.0.1:1/v1",
            api_key_env="TEAMMATES_UNSET_CREDENTIAL",
            allow_schedules=True,
        )
        config.write_text(json.dumps(dict(agents=dict(reviewer=profile))))
        env = os.environ.copy()
        env.pop("TEAMMATES_UNSET_CREDENTIAL", None)
        self.automate(env=env, config=config)
        self.assertIn("responsibilities", self.other_jobs.hello["capabilities"])
        view = self.open()
        thread = self.a.call("thread.read")["thread_id"]
        plan = self.jobs.call(
            "_teammates/jobs.responsibility.set",
            op_id=fixture_uuid("set"),
            expected_revision=0,
            actor_id="reviewer",
            template_id="explain_change",
            file_id=self.doc,
            thread_id=thread,
            trigger=dict(kind="on_change", debounce_seconds=0),
        )
        identity = dict(thread_id=thread, responsibility_id=plan["responsibility_id"])
        self.assertEqual(
            self.other_jobs.call("_teammates/jobs.responsibility.get", **identity), plan
        )
        active = self.other_jobs.call(
            "_teammates/jobs.responsibility.activate",
            **identity,
            op_id=fixture_uuid("activate"),
            expected_revision=1,
        )
        self.a.call(
            "document.replace",
            op_id=fixture_uuid("edit"),
            document_id=self.doc,
            base_version=view["version"],
            text="new",
        )
        while True:
            message = job_response(json.loads(self.other_jobs.io.readline()))
            if message.get("method") == "_teammates/jobs.schedule_progress":
                denial = message["params"]
                break
        self.assertEqual(denial["denial"], "credential_unavailable")
        self.assertEqual(denial["revision"], active["revision"])
        self.automation.stop()
        self.automate(env=env, config=config)
        (item,) = self.jobs.call("_teammates/jobs.responsibility.events", **identity)[
            "items"
        ]
        self.assertEqual(item["task_id"], denial["task_id"])
        self.assertEqual(
            self.other_jobs.call("_teammates/jobs.responsibility.get", **identity)[
                "blocked"
            ],
            denial["denial"],
        )

    def test_one_client_prepares_another_approves_with_one_publication(self):
        view = self.open()
        parent = self.b.call("thread.read")
        child = self.a.call(
            "thread.fork", op_id=fixture_uuid("fork"), version=view["version"]
        )
        self.a.call(
            "document.replace",
            thread_id=child["thread_id"],
            op_id=fixture_uuid("edit"),
            document_id=self.doc,
            base_version=child["version"],
            text="child\n",
        )
        scope = dict(thread_id=parent["thread_id"])
        self.assertNotIn("responsibilities", self.b.hello["capabilities"])
        self.assertIn("thread_integration", self.b.hello["capabilities"])
        candidate = self.a.call(
            "integration.prepare",
            **scope,
            source_thread_id=child["thread_id"],
            file_id=self.doc,
        )
        handle = dict(**scope, candidate_id=candidate["candidate_id"])
        self.assertEqual(self.b.call("integration.get", **handle)["text"], "child\n")
        proof = self.b.call("integration.verify", **handle)
        command = dict(
            **handle,
            op_id=fixture_uuid("approve"),
            verification_id=proof["verification_id"],
        )
        before = self.a.call("workspace.subscribe")
        receipt = self.b.call("integration.commit", **command)
        self.assertEqual(self.b.call("integration.commit", **command), receipt)
        self.assertEqual(
            self.a.call("workspace.subscribe")["sequence"], before["sequence"] + 1
        )
        self.assertEqual(
            self.a.call("document.read", document_id=self.doc)["text"], "child\n"
        )

    def test_child_enrollment_offline_chains_and_publication_isolation(self):
        view = self.open()
        original = self.a.call("workspace.subscribe")
        child = self.a.call(
            "thread.fork", op_id=fixture_uuid("fork"), version=view["version"]
        )
        scope = {"thread_id": child["thread_id"]}
        editor = Client(self.path, "editor", **scope)
        self.addCleanup(editor.close)
        self.assertIn("thread_tree", editor.hello["capabilities"])
        self.assertEqual(editor.hello["thread_id"], child["thread_id"])
        cursor = editor.call("workspace.subscribe", **scope)
        self.assertEqual(cursor["stream_id"], editor.hello["stream_id"])
        self.assertNotEqual(original["stream_id"], cursor["stream_id"])
        with self.assertRaisesRegex(ValueError, "thread_mismatch"):
            editor.call("document.read", document_id=self.doc)
        command = {
            **scope,
            "op_id": fixture_uuid("offline"),
            "document_id": self.doc,
            "sequence": 1,
            "before_hash": sha("abc\n"),
            "after_hash": sha("a!bc\n"),
            "base_version": child["version"],
            "edits": [{"start": 1, "end": 1, "text": "!"}],
        }
        result = self.b.call("document.edit_local", **command)
        self.assertEqual(result["text"], "a!bc\n")
        event = json.loads(editor.io.readline())
        self.assertEqual(event["event"], "thread.available")
        self.assertEqual(event["data"]["thread_id"], child["thread_id"])
        self.assertEqual(self.a.call("workspace.subscribe"), original)
        self.assertEqual(self.b.call("document.edit_local", **command), result)
        self.assertEqual(
            self.b.call("document.read", document_id=self.doc)["text"], "abc\n"
        )
        self.stop()
        self.start()
        self.assertEqual(self.a.call("workspace.subscribe"), original)
        self.assertEqual(self.b.call("document.edit_local", **command), result)
        updates = self.a.call(
            "workspace.changes", **scope, stream_id=cursor["stream_id"], after=0
        )
        self.assertEqual(len(updates["events"]), 1)
        self.assertEqual(updates["events"][0]["client_instance_id"], fixture_uuid("b"))
        self.assertEqual(updates["events"][0]["op_id"], fixture_uuid("offline"))

    def test_memory_honors_bound_children_and_pinned_source_versions(self):
        view = self.open()
        self.assertIn("thread_memory", self.a.hello["capabilities"])
        root = self.a.call("thread.read")
        child = self.a.call(
            "thread.fork", op_id=fixture_uuid("fork"), version=view["version"]
        )
        scope = {"thread_id": child["thread_id"]}
        editor = Client(self.path, "child", **scope)
        self.addCleanup(editor.close)
        self.assertIn("thread_memory", editor.hello["capabilities"])
        note = editor.call(
            "annotation.create",
            **scope,
            op_id=fixture_uuid("child-note"),
            document_id=self.doc,
            version=child["version"],
            start=0,
            end=2,
            body="restricted evidence",
        )
        private = dict(thread_id=child["thread_id"], version=note["version"])
        self.assertEqual(self.a.call("memory.related", query="restricted")["items"], [])
        self.assertEqual(
            editor.call(
                "memory.related", **scope, version=child["version"], query="restricted"
            )["items"],
            [],
        )
        result = editor.call("memory.related", **scope, query="restricted")
        self.assertEqual(
            result["items"][0]["excerpt"]["discussion_id"], note["annotation_id"]
        )
        self.assertEqual(
            result["items"][0]["evidence"][0]["delta_id"], note["delta_id"]
        )
        with self.assertRaisesRegex(ValueError, "thread_mismatch"):
            editor.call("memory.for_file", file_id=self.doc)
        with self.assertRaisesRegex(ValueError, "thread_mismatch"):
            editor.call(
                "memory.for_thread",
                **scope,
                scope="selected",
                threads=[dict(thread_id=root["thread_id"], version=root["version"])],
            )
        both = self.a.call(
            "memory.for_file", file_id=self.doc, scope="selected", threads=[private]
        )
        self.assertEqual(
            [item["thread_id"] for item in both["items"]],
            [root["thread_id"], child["thread_id"]],
        )
        self.assertEqual(both["items"][0]["discussion_ids"], [])
        self.assertEqual(both["items"][1]["discussion_ids"], [note["annotation_id"]])
        self.assertEqual(self.a.call("thread.read"), root)
        self.stop()
        self.start()
        self.assertEqual(
            self.a.call("memory.related", **private, query="restricted"), result
        )

    def test_local_username_and_replay(self):
        self.stop()
        subprocess.run(["git", "init", "-q"], cwd=self.root, check=True)
        subprocess.run(
            ["git", "config", "user.name", "Local Name"], cwd=self.root, check=True
        )
        gh = self.root / "gh"
        gh.write_text(
            """#!/bin/sh
test "$*" = 'api --hostname github.com /user --jq .login // empty' || exit 1
test -z "$GH_TOKEN$GITHUB_TOKEN" || exit 1
echo octo-test
"""
        )
        gh.chmod(0o700)
        env = dict(os.environ, PATH=f"{self.root}:{os.environ['PATH']}", GH_TOKEN="ci")
        self.start(env=env)
        self.assertEqual(self.a.hello["username"], "octo-test")
        self.assertEqual(self.b.hello["principal_id"], f"uid:{os.geteuid()}")
        view = self.open()
        create = dict(
            op_id=fixture_uuid("note"),
            document_id=self.doc,
            version=view["version"],
            start=0,
            end=1,
            body="Why?",
            author="forged",
            username="forged",
        )
        note = self.a.call("annotation.create", **create)
        self.assertEqual(note["author"], "octo-test")
        reply = dict(
            op_id=fixture_uuid("reply"),
            annotation_id=note["annotation_id"],
            body="Because",
        )
        saved = self.b.call("annotation.reply", **reply)
        self.assertEqual(saved["replies"][0]["author"], "octo-test")

        self.stop()
        gh.write_text("#!/bin/sh\nexit 1\n")
        self.start(env=env)
        self.assertEqual(self.a.hello["username"], "Local Name")
        self.assertEqual(self.a.call("annotation.create", **create), note)
        self.assertEqual(self.b.call("annotation.reply", **reply), saved)
        with self.assertRaisesRegex(ValueError, "idempotency_conflict"):
            self.b.call("annotation.reply", **dict(reply, body="changed"))
        updated = self.b.call(
            "annotation.reply", **dict(reply, op_id=fixture_uuid("next"))
        )
        self.assertCountEqual(
            [item["author"] for item in updated["replies"]], ["octo-test", "Local Name"]
        )

        self.stop()
        gh.write_text("#!/bin/sh\necho 'not a login'\n")
        subprocess.run(["git", "config", "user.name", " "], cwd=self.root, check=True)
        self.start(env=env)
        self.assertEqual(self.a.hello["username"], self.a.hello["principal_id"])

    def test_listener_without_members_denies_access_but_keeps_owner(self):
        self.stop()
        with socket.socket() as listener:
            listener.bind(("127.0.0.1", 0))
            address = f"127.0.0.1:{listener.getsockname()[1]}"
        self.start("--listen", address)
        denied = subprocess.run(
            [BIN, "connect", "--server", "http://" + address],
            env=dict(os.environ, TEAMMATES_TOKEN="a" * 64),
            capture_output=True,
            timeout=5,
        )
        self.assertNotEqual(denied.returncode, 0)
        self.assertIn(b"401", denied.stderr)
        self.open()

    def test_websocket_members(self):
        self.automate()
        view = self.open()

        def thread(op):
            return self.a.call(
                "annotation.create",
                document_id=self.doc,
                version=view["version"],
                start=0,
                end=1,
                op_id=fixture_uuid(op),
                body="Why " + op + "?",
            )["annotation_id"]

        key, private = thread("public"), thread("private")
        version = self.a.call("workspace.subscribe")["version"]
        seed = dict(document_id=self.doc, version=version, start=0, end=1)
        args = dict(
            thread_id=self.a.hello["primary_thread_id"],
            agent_id="review",
            selection=seed,
        )
        run = self.jobs.call(
            "_teammates/jobs.submit",
            op_id=fixture_uuid("public-job"),
            prompt="review prefix",
            **args,
        )
        session = run["session_id"]
        other = self.jobs.call(
            "_teammates/jobs.submit",
            op_id=fixture_uuid("private-job"),
            prompt="hidden prompt",
            **args,
        )
        secret = other["session_id"]
        evidence = self.jobs.pinned(run)
        self.assertEqual(self.jobs.finish(run)["status"], "completed")
        self.assertEqual(self.jobs.finish(other)["status"], "completed")
        self.automation.stop()
        handle = evidence["selection"]["context"]
        self.assertEqual(
            {note["annotation_id"] for note in evidence["selection"]["threads"]},
            {key, private},
        )
        self.stop()
        members = self.root / "members.json"
        members.write_text(
            json.dumps(
                {
                    "alice": dict(
                        token_sha256=sha("a" * 64),
                        sessions=[session],
                        threads=[key],
                        reply=True,
                    ),
                    "bob": dict(token_sha256=sha("b" * 64), threads=[key]),
                }
            )
        )
        with socket.socket() as listener:
            listener.bind(("127.0.0.1", 0))
            address = f"127.0.0.1:{listener.getsockname()[1]}"
        self.start("--listen", address, "--members", members)
        server = "http://" + address
        for url, token in [(server, "x" * 64), ("http://example.org", "a" * 64)]:
            denied = subprocess.run(
                [BIN, "connect", "--server", url],
                env=dict(os.environ, TEAMMATES_TOKEN=token),
                capture_output=True,
                timeout=5,
            )
            self.assertNotEqual(denied.returncode, 0)
            self.assertNotIn(token.encode(), denied.stderr)
        alice = Remote(server, "a" * 64)
        self.addCleanup(alice.close)
        bob = Remote(server, "b" * 64)
        self.addCleanup(bob.close)
        self.assertEqual(alice.hello["principal_id"], "member:alice")
        self.assertEqual(bob.hello["capabilities"], ["shared_discussions"])
        self.assertEqual(
            [i["id"] for i in alice.call("shared.list")["items"]], [session, key]
        )
        self.assertEqual([i["id"] for i in bob.call("shared.list")["items"]], [key])
        conversation = alice.call("shared.read", kind="session", id=session)
        self.assertTrue(conversation["done"])
        self.assertIn("review prefix", conversation["text"])
        self.assertEqual(conversation["author_lines"], [0])
        for hidden in ["Why private?", private, "abc", handle["context_id"]]:
            self.assertNotIn(hidden, json.dumps(conversation))
        for method, params in [
            ("integration.list", {}),
            ("integration.prepare", {}),
            ("integration.reject", {}),
            ("integration.resolve", {}),
            ("integration.verify", {}),
            ("integration.get", {}),
            ("integration.commit", {}),
            ("actor.list", {}),
            ("agent.start", {}),
            ("agent.get", {}),
            ("agent.cancel", {}),
            ("agent.events", {}),
            ("task.handoff", {}),
            ("task.accept", {}),
            ("responsibility.list", {}),
            ("responsibility.activate", {}),
            ("responsibility.events", {}),
            ("memory.for_file", dict(file_id=self.doc)),
            ("memory.for_thread", {}),
            ("memory.related", dict(query="private")),
            ("context.selection", seed),
            ("context.page", dict(context=handle, offset=0)),
            ("context.read", dict(context=handle, annotation_id=key)),
            ("run.context", dict(run_id=run["run_id"])),
            ("session.events", dict(session_id=session)),
        ]:
            with self.assertRaisesRegex(ValueError, "permission_denied"):
                alice.call(method, **params)
        for method in [
            "session.list",
            "document.read",
            "document.edit_local",
            "annotation.list",
            "annotation.reply",
            "workspace.changes",
            "run.start",
            "permission.grant",
        ]:
            with self.assertRaisesRegex(ValueError, "permission_denied"):
                alice.call(method)
        for client, kind, hidden in [
            (alice, "session", secret),
            (alice, "thread", private),
            (bob, "session", session),
        ]:
            with self.assertRaisesRegex(ValueError, "permission_denied"):
                client.call("shared.read", kind=kind, id=hidden)
        for client, forbidden in [(bob, key), (alice, private)]:
            with self.assertRaisesRegex(ValueError, "permission_denied"):
                client.call(
                    "shared.reply",
                    id=forbidden,
                    body="Denied",
                    op_id=fixture_uuid("post"),
                )
        for _ in range(2):
            alice.call(
                "shared.reply",
                id=key,
                body="For compatibility.",
                op_id=fixture_uuid("post"),
                author="forged",
            )
        note = self.a.call("annotation.read", annotation_id=key)
        self.assertEqual(len(note["replies"]), 1)
        self.assertEqual(note["replies"][0]["author"], "member:alice")
        page = bob.call("shared.read", kind="thread", id=key)
        text = page["text"]
        self.assertEqual(
            [text.split("\n")[line] for line in page["author_lines"]],
            [note["author"], "member:alice"],
        )
        self.assertIn("Why public?", text)
        self.assertIn("For compatibility.", text)
        self.assertNotIn("Why private?", text)
        self.assertNotIn("abc", text)
        again = Remote(server, "a" * 64)
        self.addCleanup(again.close)
        with self.assertRaisesRegex(ValueError, "fenced"):
            alice.call("shared.list")
        bob.call("shared.list")

    def test_selection_run_survives_restart_and_excludes_unrelated_discussions(self):
        self.automate()
        view = self.open()

        def post(op, start, body):
            return self.a.call(
                "annotation.create",
                document_id=self.doc,
                version=view["version"],
                start=start,
                end=start + 1,
                body=body,
                op_id=fixture_uuid(op),
            )

        note = post("included", 0, "why a")
        for index in range(33):
            outside = post(f"outside-{index}", 2, "z" * 64000)
        version = outside["version"]
        seed = dict(version=version, document_id=self.doc, start=0, end=1)
        page = self.b.call("context.selection", **seed)
        args = dict(
            thread_id=self.a.hello["primary_thread_id"],
            agent_id="slow",
            prompt="explain",
            op_id=fixture_uuid("start"),
            selection=seed,
        )
        with self.assertRaisesRegex(ValueError, "source_mismatch"):
            self.jobs.call("_teammates/jobs.submit", **args, source_hash="mismatch")
        run = self.jobs.call("_teammates/jobs.submit", **args)
        pinned = self.jobs.pinned(run)
        self.assertEqual(pinned["selection"], page)
        self.assertEqual(
            [item["annotation_id"] for item in pinned["selection"]["threads"]],
            [note["annotation_id"]],
        )
        self.assertLess(len(json.dumps(pinned)), 16384)
        with sqlite3.connect(self.root / "state.sqlite3") as db:
            manifest, payload_hash, raw = db.execute(
                "SELECT m.bytes,e.payload_hash,p.bytes FROM runs r "
                "JOIN blobs m ON r.request_manifest_hash=m.hash JOIN events e ON e.run_id=r.id "
                "JOIN blobs p ON e.payload_hash=p.hash WHERE r.id=? AND e.kind='run.context_pinned'",
                (run["run_id"],),
            ).fetchone()
        self.assertEqual(json.loads(manifest)["context_hash"], payload_hash)
        self.assertEqual(hashlib.sha256(raw).hexdigest(), payload_hash)
        self.b.call(
            "document.edit",
            document_id=self.doc,
            base_version=version,
            edits=[dict(start=0, end=1, text="X")],
            op_id=fixture_uuid("change"),
        )
        self.automation.process.kill()
        self.automation.process.wait(5)
        self.automate()
        self.assertEqual(self.jobs.pinned(run), pinned)
        events = self.jobs.call("_teammates/jobs.events", **self.jobs.run_scope(run))[
            "events"
        ]
        self.assertEqual(
            [event["kind"] for event in events if event["kind"].startswith("run.")],
            ["run.started", "run.context_pinned", "run.interrupted"],
        )

    def test_acp_provider_preserves_journal_and_fences_old_connection(self):
        from acp import Client as AcpClient

        command = dict(op_id=fixture_uuid("open"), path="file", text="abc\r\n")
        before = self.a.call("workspace.subscribe")
        created = self.a.call("document.open", **command)
        provider = AcpClient(
            endpoint=["provider", "--socket", str(self.path)],
        )
        self.addCleanup(provider.close)
        provider.initialize()
        provider.request(
            "_teammates/workspace.attach", {"client_instance_id": fixture_uuid("a")}
        )
        with self.assertRaisesRegex(ValueError, "fenced"):
            self.a.call("document.list")
        self.assertEqual(provider.request("_teammates/document.open", command), created)
        self.assertEqual(
            provider.request("_teammates/workspace.subscribe", {})["sequence"],
            before["sequence"] + 1,
        )
        edit = dict(
            op_id=fixture_uuid("replace"),
            document_id=created["document_id"],
            base_version=created["version"],
            text="next",
        )
        posted = provider.request("_teammates/document.replace", edit)
        provider.close()
        replaced = self.connect("a")
        self.assertEqual(replaced.call("document.replace", **edit), posted)
        self.assertEqual(
            replaced.call("workspace.subscribe")["sequence"], before["sequence"] + 2
        )
        with self.assertRaisesRegex(ValueError, "idempotency_conflict"):
            replaced.call("document.replace", **{**edit, "text": "altered"})

    def test_default_owner_is_workspace_only(self):
        self.assertNotIn("acp", self.a.hello)
        self.assertNotIn("agent_tasks", self.a.hello["capabilities"])
        for method in (
            "session.open",
            "run.start",
            "agent.list",
            "annotation.assign",
            "task.list",
            "permission.respond",
            "responsibility.list",
        ):
            with (
                self.subTest(method=method),
                self.assertRaisesRegex(ValueError, "unknown_method"),
            ):
                self.a.call(method)
        self.open()
        self.assertEqual(
            self.b.call("document.read", document_id=self.doc)["text"], "abc\n"
        )

    def test_workspace_only_owner_ignores_registry_and_rejects_lifecycle(self):
        self.stop()
        self.start("--workspace-only", config=self.root / "missing-config.json")
        self.open()
        self.assertNotIn("acp", self.a.hello)
        with self.assertRaisesRegex(ValueError, "unknown_method"):
            self.b.call("session.open")
        self.assertEqual(
            self.b.call("document.read", document_id=self.doc)["text"], "abc\n"
        )

    def test_workspace_provider_fences_pending_language_results(self):
        from acp import Client as AcpClient

        self.stop()
        manifest = self.root / "lsp.json"
        manifest.write_text(
            json.dumps(
                {
                    "schema_version": 1,
                    "servers": [
                        {
                            "language_id": "fixture",
                            "extensions": ["fx"],
                            "command": sys.executable,
                            "args": [
                                str(Path(__file__).with_name("lsp.py").resolve()),
                                "--fixture",
                            ],
                            "timeout_ms": 5000,
                        }
                    ],
                }
            )
        )
        self.start(
            "--workspace-only",
            "--lsp-config",
            manifest,
            config=self.root / "absent.json",
        )
        source = self.a.call(
            "document.open",
            op_id=fixture_uuid("source"),
            path="main.fx",
            text="🙂 run()",
        )
        target = self.b.call(
            "document.open",
            op_id=fixture_uuid("target"),
            path="lib file.fx",
            text="fn run(){ work() }",
        )

        def attach():
            client = AcpClient(
                endpoint=["provider", "--socket", str(self.path)],
            )
            self.addCleanup(client.close)
            client.initialize()
            client.request(
                "_teammates/workspace.attach",
                {"client_instance_id": fixture_uuid("language-editor")},
            )
            return client

        client = attach()
        query = dict(
            document_id=source["document_id"], version=target["version"], position=5
        )
        delay = self.root / "delay"
        waiting = self.root / "waiting"

        def pause_lookup():
            waiting.unlink(missing_ok=True)
            delay.touch()
            request = client.start("_teammates/lsp.definition", query)
            for _ in range(400):
                if waiting.exists():
                    break
                time.sleep(0.005)
            self.assertTrue(waiting.exists())
            return request

        request = pause_lookup()
        self.assertEqual(self.b.call("lsp.hover", **query)["coverage"]["lsp"], "busy")
        edit = self.b.call(
            "document.replace",
            op_id=fixture_uuid("update"),
            document_id=target["document_id"],
            base_version=query["version"],
            text="fn run() {}",
        )
        delay.unlink()
        result = client.response(request)["result"]
        self.assertEqual(result["coverage"]["lsp"], "stale")
        self.assertNotIn("lsp", result)
        self.assertEqual(
            client.request("_teammates/lsp.definition", query)["coverage"]["lsp"],
            "historical",
        )
        query["version"] = edit["version"]
        request = pause_lookup()
        replacement = attach()
        delay.unlink()
        self.assertEqual(client.response(request)["error"]["data"]["code"], "fenced")
        self.assertEqual(
            replacement.request("_teammates/lsp.definition", query)["lsp"]["regions"][
                0
            ]["preview"]["text"],
            "fn run() {}",
        )

    def test_acp_and_owner_share_selection_and_replay(self):
        self.automate()
        from acp import Client as AcpClient

        view = self.open()
        seed = dict(document_id=self.doc, version=view["version"], start=1, end=3)
        page = self.a.call("context.selection", **seed)
        self.b.call(
            "document.edit",
            document_id=self.doc,
            base_version=view["version"],
            edits=[dict(start=0, end=3, text="xyz")],
            op_id=fixture_uuid("changed"),
        )
        acp = AcpClient(endpoint=["provider", "--socket", str(self.path)])
        self.addCleanup(acp.close)
        self.assertIn("teammates/context", acp.initialize()["capabilities"]["_meta"])
        acp.request(
            "_teammates/workspace.attach",
            dict(client_instance_id=fixture_uuid("acp-editor")),
        )
        self.assertEqual(acp.request("_teammates/context.selection", seed), page)
        args = dict(
            thread_id=self.a.hello["primary_thread_id"],
            agent_id="review",
            prompt="Explain",
            op_id=fixture_uuid("explain"),
            selection=seed,
        )
        run = self.jobs.call("_teammates/jobs.submit", **args)
        self.assertEqual(self.jobs.finish(run)["status"], "completed")
        self.assertEqual(self.jobs.pinned(run)["selection"], page)
        self.assertEqual(self.jobs.call("_teammates/jobs.submit", **args), run)
        self.assertEqual(self.other_jobs.pinned(run), self.jobs.pinned(run))

    def test_context_skill(self):
        def context(*args):
            script = (
                BIN.parents[2] / ".agents/skills/teammates-context/scripts/context.py"
            )
            return json.loads(
                subprocess.check_output(
                    [
                        sys.executable,
                        script,
                        "--binary",
                        BIN,
                        "--socket",
                        self.path,
                        *args,
                    ],
                    timeout=10,
                )
            )

        view = self.open()
        post = self.a.call(
            "annotation.create",
            document_id=self.doc,
            version=view["version"],
            start=0,
            end=1,
            op_id=fixture_uuid("post"),
            body="Keep this prefix?",
        )
        key = post["annotation_id"]
        self.b.call(
            "annotation.reply",
            op_id=fixture_uuid("reply"),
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
        selection = context(
            "--selection", self.doc, "0", "1", "--version", page["version"]
        )["selection"]
        self.assertEqual(selection["root"]["text"], "a")
        self.assertEqual(selection["threads"][0]["annotation_id"], key)
        self.assertEqual(
            context("--focus", key)["selection"]["focus"]["annotation_id"], key
        )
        self.assertEqual(
            context("--thread", key, "--version", post["version"])["thread"]["replies"],
            [],
        )
        self.assertEqual(
            context("--thread", key, "--handle", json.dumps(selection["context"]))[
                "thread"
            ],
            context("--thread", key)["thread"],
        )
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
                op_id=fixture_uuid("same"),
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
            previous_op=fixture_uuid("same"),
            op_id=fixture_uuid("next"),
            document_id=self.doc,
            before_hash=sha("aYc\n"),
            after_hash=sha("aY!c\n"),
            edits=[dict(start=2, end=2, text="!")],
        )
        self.assertCountEqual(z["text"], "aXY!c\n")
        for i in range(2):
            u = self.b.call(
                "document.undo", op_id=fixture_uuid("u" + str(i)), document_id=self.doc
            )
        self.assertEqual(u["text"], "aXc\n")
        for i in range(2):
            u = self.b.call(
                "document.redo", op_id=fixture_uuid("r" + str(i)), document_id=self.doc
            )
        self.assertEqual(u["text"], z["text"])
        self.stop()
        self.start()
        self.assertEqual(edit(self.b, "Y"), y)
        with self.assertRaisesRegex(ValueError, "dependency"):
            self.b.call(
                "document.edit_local",
                sequence=4,
                op_id=fixture_uuid("bad"),
                document_id=self.doc,
            )
        self.assertEqual(
            self.b.call("document.read", document_id=self.doc)["text"], z["text"]
        )

    def test_cursor_and_causality(self):
        v = self.open()
        head = self.a.call("workspace.subscribe")
        b = self.b.call(
            "document.open", op_id=fixture_uuid("open"), path="file", text="different"
        )
        self.assertEqual(b["document_id"], self.doc)
        self.assertFalse(b["created"])
        p = dict(
            document_id=self.doc,
            version=v["version"],
            start=0,
            end=1,
            op_id=fixture_uuid("post"),
            body="hey",
        )
        post = self.a.call("annotation.create", **p)
        self.assertEqual(post, self.a.call("annotation.create", **p))
        key = post["annotation_id"]
        for c in (self.a, self.b):
            reply = c.call(
                "annotation.reply",
                op_id=fixture_uuid("reply"),
                annotation_id=key,
                body="reply",
            )
        self.assertEqual(len({r["reply_id"] for r in reply["replies"]}), 2)
        result = self.a.call(
            "annotation.set_status",
            op_id=fixture_uuid("resolve"),
            annotation_id=key,
            status="resolved",
            observed_version=post["version"],
        )
        self.assertEqual(result["status"], "open")
        events = self.a.call(
            "workspace.changes", after=head["sequence"], stream_id=head["stream_id"]
        )["events"]
        self.assertEqual(
            [e["client_instance_id"] for e in events], list(map(fixture_uuid, "baaba"))
        )
        self.connect("a")
        with self.assertRaisesRegex(ValueError, "fenced"):
            self.a.call("document.list")
        self.b.call("document.list")

    def test_aba(self):
        v = self.open()
        self.a.call(
            "document.edit_local",
            op_id=fixture_uuid("insert"),
            sequence=1,
            document_id=self.doc,
            before_hash=sha(v["text"]),
            after_hash=sha("!abc\n"),
            base_version=v["version"],
            edits=[dict(start=0, end=0, text="!")],
        )
        self.assertEqual(
            self.a.call(
                "document.undo", op_id=fixture_uuid("undo"), document_id=self.doc
            )["text"],
            v["text"],
        )
        with self.assertRaisesRegex(ValueError, "stale_version"):
            self.b.call(
                "document.replace",
                op_id=fixture_uuid("old"),
                document_id=self.doc,
                base_version=v["version"],
                text="stale",
            )

    def test_claims_and_incarnations(self):
        v = self.open()
        ann = self.a.call(
            "annotation.create",
            op_id=fixture_uuid("ann"),
            document_id=self.doc,
            version=v["version"],
            body="review",
            start=0,
            end=1,
        )
        for c, n in [(self.a, 0), (self.b, 1)]:
            r = c.call(
                "annotation.rebind",
                op_id=fixture_uuid("bind"),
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
                op_id=fixture_uuid("invalid"),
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
                op_id=fixture_uuid("move"),
                document_id=self.doc,
                path=name,
                observed_version=v["version"],
            )
        self.assertEqual(moved["path_candidates"], ["left", "right"])
        final = self.a.call(
            "document.rename",
            op_id=fixture_uuid("pick"),
            document_id=self.doc,
            path="file",
            observed_version=moved["version"],
        )
        self.a.call(
            "document.retire",
            document_id=self.doc,
            op_id=fixture_uuid("delete"),
            base_version=final["version"],
        )
        new = self.b.call(
            "document.open", op_id=fixture_uuid("new"), path="file", text=""
        )
        self.assertNotEqual(new["document_id"], self.doc)
        self.assertEqual(
            self.a.call("document.read", document_id=self.doc, version=v["version"])[
                "text"
            ],
            "abc\n",
        )

    def test_agent_survives_disconnect(self):
        self.automate()
        import acp

        v = self.open()
        adapter = acp.Client(endpoint=["provider", "--socket", str(self.path)])
        self.addCleanup(adapter.close)
        adapter.initialize()
        adapter.request(
            "_teammates/workspace.attach",
            dict(client_instance_id=fixture_uuid("provider")),
        )
        self.assertEqual(
            adapter.request(
                "_teammates/document.read",
                {"document_id": self.doc, "version": v["version"]},
            )["text"],
            v["text"],
        )
        anchor = self.a.call(
            "annotation.create",
            document_id=self.doc,
            version=v["version"],
            op_id=fixture_uuid("p"),
            start=0,
            end=1,
            body="make edit",
        )
        params = dict(
            annotation_id=anchor["annotation_id"],
            op_id=fixture_uuid("assign"),
            agent_id="teammates",
        )
        task = self.jobs.call("_teammates/jobs.assign", **params)
        self.jobs.close()
        self.a.close()
        adapter.close()
        result = self.other_jobs.finish(task)
        self.assertEqual(result["status"], "completed")
        self.assertEqual(result["draft"]["mode"], "review")
        jobs = self.automation.connect(self.connect("a"), "a")
        self.assertEqual(jobs.call("_teammates/jobs.assign", **params), task)
        self.assertEqual(
            len(self.other_jobs.call("_teammates/jobs.assignments")["tasks"]), 1
        )
        changes = self.b.call(
            "workspace.changes", stream_id=self.b.hello["stream_id"], after=0
        )
        self.assertNotIn("task.created", [e["method"] for e in changes["events"]])

    def test_publication_rollback(self):
        import sqlite3

        v = self.open()
        db = sqlite3.connect(self.root / "state.sqlite3")
        self.addCleanup(db.close)
        db.execute(
            "CREATE TRIGGER fail BEFORE INSERT ON publications BEGIN SELECT RAISE(ABORT,'simulated disk error'); END"
        )
        args = dict(
            op_id=fixture_uuid("p"),
            version=v["version"],
            document_id=self.doc,
            start=0,
            end=1,
            body="hello",
        )
        seed = dict(document_id=self.doc, version=v["version"], start=0, end=1)
        before = self.a.call("context.selection", **seed)
        self.assertEqual(before["total"], 0)
        with self.assertRaisesRegex(ValueError, "simulated disk error"):
            self.b.call("annotation.create", **args)
        self.assertEqual(self.a.call("workspace.subscribe")["version"], v["version"])
        self.assertEqual(self.a.call("context.selection", **seed), before)
        self.assertEqual(self.a.call("annotation.list")["annotations"], [])
        db.execute("DROP TRIGGER fail")
        note = self.b.call("annotation.create", **args)
        after = self.a.call("context.selection", **{**seed, "version": note["version"]})
        self.assertEqual(
            [item["annotation_id"] for item in after["threads"]],
            [note["annotation_id"]],
        )
        self.assertEqual(self.a.call("context.selection", **seed), before)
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
                op_id=fixture_uuid("p"),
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
                op_id=fixture_uuid("s" + str(i)),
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
                op_id=fixture_uuid("quote"),
                version=v["version"],
                start=0,
                end=1,
                quote="wrong",
                body="hi",
            )
        with self.assertRaisesRegex(ValueError, "invalid_params"):
            self.a.call("workspace.changes", stream_id="another", after=0)
        with self.assertRaisesRegex(ValueError, "resnapshot"):
            self.a.call("workspace.changes", stream_id=fixture_uuid("another"), after=0)


if __name__ == "__main__":
    unittest.main()
