#!/usr/bin/env python3
"""Black-box tests for the real Teammates JSONL service; only loopback model fixtures are used.

Build the sidecar first, then run ``python3 tests/protocol.py``. Set
TEAMMATES_LEGACY_BIN to exercise another built executable. Each child uses an isolated agent configuration.
"""

from __future__ import annotations

import hashlib
import http.client
import json
import os
from pathlib import Path
import queue
import socket
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time
import unittest
import uuid


def fixture_uuid(label):
    return str(uuid.uuid5(uuid.NAMESPACE_URL, label))


REPOSITORY = Path(__file__).resolve().parents[1]
BINARY = Path(
    os.environ.get("TEAMMATES_LEGACY_BIN", REPOSITORY / "target/debug/teammates-legacy")
).resolve()
TIMEOUT = 10.0


def content_hash(lines: list[str]) -> str:
    return hashlib.sha256("\n".join(lines).encode("utf-8")).hexdigest()


class Client:
    """Pipe client with bounded reads and a queue shared with one reader thread."""

    def __init__(
        self,
        root: Path,
        database: Path,
        treesitter_config: Path | None = None,
        *,
        legacy_config: Path | None = None,
        acp_config: Path | None = None,
        binary: Path = BINARY,
    ) -> None:
        environment = os.environ.copy()
        environment["TEAMMATES_ACP_CONFIG"] = str(
            acp_config or Path(__file__).with_name("agents.json").resolve()
        )
        environment.pop("TEAMMATES_NATIVE_CONFIG", None)
        if legacy_config is not None:
            environment.pop("TEAMMATES_ACP_CONFIG")
            environment["HOME"] = str(root)
            environment["TEAMMATES_NATIVE_CONFIG"] = str(legacy_config)
        environment["TEAMMATES_TEST_KEY"] = "private-fixture-key"
        self.plan = database.with_suffix(".fixture.json")
        environment["TEAMMATES_FIXTURE_PLAN"] = str(self.plan)
        command = [str(binary), "serve", "--db", str(database), "--root", str(root)]
        if binary.name == "teammates-automation":
            command.remove("serve")
        if treesitter_config is not None:
            command.extend(["--treesitter-config", str(treesitter_config)])
        self.process = subprocess.Popen(
            command,
            cwd=root,
            env=environment,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            encoding="utf-8",
            bufsize=1,
        )
        self.incoming: queue.Queue[tuple[str, object]] = queue.Queue()
        self.pending: list[dict] = []
        self.stderr_lines: list[str] = []
        self.next_id = 0
        self.closed = False
        self.stdout_reader = threading.Thread(target=self._read_stdout, daemon=True)
        self.stderr_reader = threading.Thread(target=self._read_stderr, daemon=True)
        self.stdout_reader.start()
        self.stderr_reader.start()

    def _read_stdout(self) -> None:
        assert self.process.stdout is not None
        try:
            for line in self.process.stdout:
                message = json.loads(line)
                if not isinstance(message, dict):
                    raise AssertionError(
                        f"protocol output is not an object: {message!r}"
                    )
                self.incoming.put(("message", message))
        except Exception as error:
            self.incoming.put(("error", error))
        finally:
            self.incoming.put(("eof", None))

    def _read_stderr(self) -> None:
        assert self.process.stderr is not None
        for line in self.process.stderr:
            self.stderr_lines.append(line)

    def _diagnostics(self) -> str:
        return "".join(self.stderr_lines[-40:]) or "(stderr is empty)"

    def _next(self, timeout: float) -> dict:
        try:
            kind, value = self.incoming.get(timeout=max(timeout, 0.001))
        except queue.Empty as error:
            raise TimeoutError(
                f"timed out waiting for Teammates\n{self._diagnostics()}"
            ) from error
        if kind != "message":
            raise AssertionError(
                f"Teammates output ended unexpectedly ({kind}: {value!r}); "
                f"exit={self.process.poll()}\n{self._diagnostics()}"
            )
        assert isinstance(value, dict)
        if value.get("v") != 1:
            raise AssertionError(f"unexpected protocol version: {value!r}")
        return value

    def wait_for(self, predicate, timeout: float = TIMEOUT) -> dict:
        for index, message in enumerate(self.pending):
            if predicate(message):
                return self.pending.pop(index)
        deadline = time.monotonic() + timeout
        while True:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise TimeoutError(
                    f"expected Teammates response did not arrive\n{self._diagnostics()}"
                )
            message = self._next(remaining)
            if predicate(message):
                return message
            self.pending.append(message)

    def request_raw(
        self, method: str, params: dict | None = None, *, request_id: str | None = None
    ) -> dict:
        self.next_id += 1
        identifier = request_id or f"request-{self.next_id}"
        envelope = {"v": 1, "id": identifier, "method": method, "params": params or {}}
        assert self.process.stdin is not None
        try:
            # Stable framing is intentional: repeated request IDs below resend
            # byte-identical requests, as required by the connection cache.
            self.process.stdin.write(
                json.dumps(envelope, sort_keys=True, separators=(",", ":")) + "\n"
            )
            self.process.stdin.flush()
        except (BrokenPipeError, OSError) as error:
            raise AssertionError(
                f"cannot write to Teammates\n{self._diagnostics()}"
            ) from error
        return self.wait_for(lambda message: message.get("id") == identifier)

    def request(self, method: str, params: dict | None = None) -> dict:
        response = self.request_raw(method, params)
        if "error" in response:
            raise AssertionError(f"{method} unexpectedly failed: {response['error']!r}")
        return response["result"]

    def event(self, name: str, run_id: str, timeout: float = TIMEOUT) -> dict:
        message = self.wait_for(
            lambda item: (
                item.get("event") == name
                and (
                    item.get("data", {}).get("run_id") or item.get("data", {}).get("id")
                )
                == run_id
            ),
            timeout,
        )
        return message["data"]

    def assert_no_run_result(self, run_id: str, duration: float) -> None:
        def forbidden(message: dict) -> bool:
            data = message.get("data", {})
            return (
                message.get("event") in {"run.proposal", "run.completed"}
                and (data.get("run_id") or data.get("id")) == run_id
            )

        if any(forbidden(message) for message in self.pending):
            raise AssertionError("a cancelled or interrupted run produced a result")
        deadline = time.monotonic() + duration
        while time.monotonic() < deadline:
            try:
                message = self._next(deadline - time.monotonic())
            except TimeoutError:
                return
            if forbidden(message):
                raise AssertionError(f"a fenced run produced a result: {message!r}")
            self.pending.append(message)

    def close(self, *, kill: bool = False) -> None:
        if self.closed:
            return
        self.closed = True
        if kill and self.process.poll() is None:
            self.process.kill()
        elif self.process.stdin is not None:
            try:
                self.process.stdin.close()
            except OSError:
                pass
        try:
            self.process.wait(timeout=5)
        except subprocess.TimeoutExpired:
            self.process.kill()
            self.process.wait(timeout=5)
        self.stdout_reader.join(timeout=1)
        self.stderr_reader.join(timeout=1)
        for stream in (self.process.stdin, self.process.stdout, self.process.stderr):
            if stream is not None:
                try:
                    stream.close()
                except OSError:
                    pass


class AgentTaskTests(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.root = Path(folder.name)
        self.listener = socket.create_server(("127.0.0.1", 0))
        self.addCleanup(self.listener.close)
        self.listener.settimeout(TIMEOUT)
        profile = {
            "model": "fixture",
            "base_url": f"http://127.0.0.1:{self.listener.getsockname()[1]}/v1",
            "api_key_env": "TEAMMATES_TEST_KEY",
            "instructions": "Review edits.",
            "allow_read_file": True,
            "allow_read_context": True,
        }
        self.config = self.root / "agents.json"
        self.config.write_text(
            json.dumps(
                {
                    "agents": {
                        "review": dict(
                            profile,
                            name="Code Reviewer",
                            allow_drafts=True,
                            allow_schedules=True,
                            peers=["reader", "writer"],
                            subagents=["writer"],
                        ),
                        "writer": dict(
                            profile,
                            allow_drafts=True,
                            peers=["reader"],
                            subagents=["reader"],
                            accept_handoffs_from=["review"],
                        ),
                        "reader": profile,
                    }
                }
            )
        )
        self.connect()
        self.document = self.client.request(
            "document.open",
            {"op_id": fixture_uuid("open"), "path": "demo.rs", "text": "pinned\n"},
        )
        self.file = self.document["document_id"]
        self.start = dict(
            op_id=fixture_uuid("start"),
            actor_id="review",
            thread_id=self.client.request("thread.read")["thread_id"],
            version=self.document["version"],
            file_id=self.file,
            prompt="Review the latest edit.",
        )
        self.read = self.call("r", "read_file", file_id=self.file)
        self.memory = self.call("m", "memory_for_file", file_id=self.file)

    def connect(self, legacy=False):
        config = (
            {"legacy_config": self.config} if legacy else {"acp_config": self.config}
        )
        self.client = Client(self.root, self.root / "state", **config)
        self.addCleanup(self.client.close)
        self.assertIn("agent_tasks", self.client.request("hello")["capabilities"])
        prefix = "native:" if legacy else ""
        self.assertEqual(
            self.client.request("agent.list")["agents"],
            [prefix + name for name in ("reader", "review", "writer")],
        )

    def call(self, identifier, tool, **arguments):
        return {
            "id": identifier,
            "type": "function",
            "function": {"name": tool, "arguments": json.dumps(arguments)},
        }

    def draft(self, receipt):
        return self.call(
            "d",
            "propose_patch",
            read_receipt=receipt,
            text="fixed\n",
            reason="Clarify intent",
        )

    def begin(self, **overrides):
        self.handle = self.client.request("agent.start", dict(self.start, **overrides))
        self.scope = {field: self.handle[field] for field in ("run_id", "thread_id")}

    def receive(self):
        stream, _ = self.listener.accept()
        self.addCleanup(stream.close)
        stream.settimeout(TIMEOUT)
        with stream.makefile("rb") as reader:
            self.assertTrue(reader.readline().startswith(b"POST /v1/chat/completions "))
            headers = http.client.parse_headers(reader)
            self.assertEqual(headers["Authorization"], "Bearer private-fixture-key")
            request = json.loads(reader.read(int(headers["Content-Length"])))
        self.stream = stream
        return request

    def respond(self, *calls, answer="Review complete."):
        message = {"role": "assistant", "content": answer}
        if calls:
            message.update(content=None, tool_calls=calls)
        body = json.dumps(
            {
                "id": "chatcmpl-test",
                "object": "chat.completion",
                "created": 1,
                "model": "fixture",
                "choices": [
                    {
                        "index": 0,
                        "message": message,
                        "finish_reason": "tool_calls" if calls else "stop",
                    }
                ],
                "usage": {
                    "prompt_tokens": 7,
                    "completion_tokens": 4,
                    "total_tokens": 11,
                },
            }
        ).encode()
        self.stream.sendall(
            f"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {len(body)}\r\nConnection: close\r\n\r\n".encode()
            + body
        )
        self.stream.close()

    def results(self):
        request = self.receive()
        return {
            message["tool_call_id"]: json.loads(message["content"])
            for message in request["messages"]
            if message["role"] == "tool"
        }

    def finish(self, status="completed"):
        while True:
            event = self.client.event("agent.progress", self.scope["run_id"])
            if event["kind"].startswith("run."):
                self.assertEqual(event["kind"], "run." + status)
                break
        return self.client.request("agent.get", self.scope)

    def events(self):
        events = []
        cursor = "0"
        while True:
            page = self.client.request(
                "agent.events", dict(self.scope, after_sequence=cursor, limit=2)
            )
            events.extend(page["events"])
            if page["done"]:
                return events
            self.assertNotEqual(page["next_sequence"], cursor)
            cursor = page["next_sequence"]

    def ask(self, identifier="one", recipient="reader"):
        return self.call(
            identifier,
            "message",
            actor_id=recipient,
            question="Check " + identifier,
        )

    def spawn(self, identifier="child"):
        return self.call(
            identifier,
            "spawn_agent",
            actor_id="writer",
            name="Patch Author",
            task="Draft a smaller fix.",
        )

    def get_children(self):
        return self.client.request("agent.get", self.scope)["dependents"]

    def test_actor_policy_confirm_is_one_shot_and_path_bound(self):
        self.client.close()
        config = json.loads(self.config.read_text())
        config["agents"]["review"]["tool_permissions"] = {
            "default": "deny",
            "tools": {"read_file": {"always_confirm": [{"pattern": r"^DEMO\.rs$"}]}},
        }
        self.config.write_text(json.dumps(config))
        self.connect()
        self.begin()
        tools = self.receive()["tools"]
        self.assertEqual([tool["function"]["name"] for tool in tools], ["read_file"])
        self.respond(self.read, self.memory)
        event = self.client.event("permission.requested", self.scope["run_id"])
        self.assertEqual((event["tool"], event["target"]), ("read_file", "demo.rs"))
        self.assertFalse(self.get_children())
        response = dict(request_id=event["request_id"], decision="allow_once")
        self.client.request("permission.respond", response)
        self.assertEqual(
            self.client.request_raw("permission.respond", response)["error"]["code"],
            "permission_denied",
        )
        result = self.results()
        self.assertEqual(result["r"]["text"], "pinned\n")
        self.assertEqual(result["m"]["error"], "permission_denied")
        self.respond(self.call("another", "read_file", file_id=self.file))
        another = self.client.event("permission.requested", self.scope["run_id"])
        self.client.request(
            "permission.respond",
            dict(request_id=another["request_id"], decision="deny"),
        )
        self.assertEqual(self.results()["another"]["error"], "permission_denied")
        self.respond()
        self.finish()

    def test_cancel_fences_a_pending_permission(self):
        self.client.close()
        config = json.loads(self.config.read_text())
        config["agents"]["review"]["tool_permissions"] = {}
        self.config.write_text(json.dumps(config))
        self.connect()
        self.begin()
        self.receive()
        self.respond(self.read)
        event = self.client.event("permission.requested", self.scope["run_id"])
        self.client.request(
            "agent.cancel", dict(self.scope, op_id=fixture_uuid("stop"), generation="0")
        )
        late = self.client.request_raw(
            "permission.respond",
            dict(request_id=event["request_id"], decision="allow_once"),
        )
        self.assertEqual(late["error"]["code"], "permission_denied")
        self.assertFalse(any(item["kind"] == "tool.result" for item in self.events()))

    def test_spawn_inherits_confirm_and_cannot_bypass_parent_deny(self):
        self.client.close()
        config = json.loads(self.config.read_text())
        config["agents"]["review"]["tool_permissions"] = {
            "default": "allow",
            "tools": {
                "spawn_agent": {"default": "confirm"},
                "read_file": {"default": "confirm"},
                "read_context": {"default": "deny"},
            },
        }
        self.config.write_text(json.dumps(config))
        self.connect()
        self.begin(limits={"max_delegations": 1})
        self.receive()
        self.respond(self.spawn())
        event = self.client.event("permission.requested", self.scope["run_id"])
        self.assertEqual((event["tool"], event["target"]), ("spawn_agent", "writer"))
        self.assertFalse(self.get_children())
        self.client.request(
            "permission.respond",
            dict(request_id=event["request_id"], decision="allow_once"),
        )
        self.receive()
        self.respond(self.read, self.memory)
        child = self.get_children()[0]
        event = self.client.event("permission.requested", child["run_id"])
        self.assertEqual(event["tool"], "read_file")
        self.client.request(
            "permission.respond",
            dict(request_id=event["request_id"], decision="allow_once"),
        )
        result = self.results()
        self.assertEqual(result["r"]["text"], "pinned\n")
        self.assertEqual(result["m"]["error"], "permission_denied")
        self.respond()
        self.results()
        self.respond()
        self.finish()

    def test_no_grants_denies_fabricated_calls(self):
        self.client.close()
        config = json.loads(self.config.read_text())
        reader = config["agents"]["reader"]
        del reader["allow_read_file"], reader["allow_read_context"]
        self.config.write_text(json.dumps(config))
        self.connect()
        self.begin(actor_id="reader")
        request = self.receive()
        self.assertFalse(request.get("tools"))
        self.assertNotIn(self.file, json.dumps(request))
        self.assertNotIn("pinned", json.dumps(request))
        self.respond(
            self.read, self.memory, self.draft("forged"), self.spawn(), self.ask()
        )
        self.assertNotIn("pinned", json.dumps(self.receive()))
        denied = [
            event["payload"]["result"]
            for event in self.events()
            if event["kind"] == "tool.result"
        ]
        self.assertEqual(len(denied), 5)
        for result in denied:
            self.assertEqual(result["error"], "permission_denied")
        self.assertEqual(self.get_children(), [])
        self.respond()
        self.assertNotIn("draft", self.finish())

    def test_spawn_cannot_expand_parent_reads(self):
        self.client.close()
        config = json.loads(self.config.read_text())
        del config["agents"]["review"]["allow_read_context"]
        self.config.write_text(json.dumps(config))
        self.connect()
        self.begin(limits={"max_delegations": 1})
        self.receive()
        self.respond(self.spawn())
        tools = self.receive()["tools"]
        self.assertEqual(
            [tool["function"]["name"] for tool in tools], ["read_file", "propose_patch"]
        )
        self.respond(self.read, self.memory)
        results = self.results()
        self.assertEqual(results["r"]["text"], "pinned\n")
        self.assertEqual(results["m"]["error"], "permission_denied")
        self.respond()
        self.results()
        self.respond()
        self.finish()

    def test_parallel_peers_reply_out_of_order_replay_and_keep_scope(self):
        self.begin(limits={"max_delegations": 2})
        first = self.receive()
        self.assertIn(
            "agent_coordination", self.client.request("hello")["capabilities"]
        )
        self.assertIn("message", [tool["function"]["name"] for tool in first["tools"]])
        self.respond(self.ask(), self.ask("two", "writer"))
        # Hold both HTTP responses until the owner has dispatched both workers.
        streams = {}
        for _ in range(2):
            request = self.receive()
            self.assertEqual(
                [t["function"]["name"] for t in request["tools"]],
                ["read_file", "memory_for_file"],
            )
            self.assertNotIn(self.start["prompt"], json.dumps(request))
            question = request["messages"][-1]["content"]
            streams[question] = self.stream
        self.assertEqual(set(streams), {"Check one", "Check two"})
        links = self.get_children()
        self.assertEqual([link["actor_id"] for link in links], ["reader", "writer"])
        self.assertTrue(
            all(
                link["thread_id"] == self.scope["thread_id"]
                and link["status"] == "running"
                for link in links
            )
        )
        self.assertEqual(self.client.request("thread.children")["items"], [])
        self.stream = streams["Check two"]
        self.respond(self.draft("untrusted"), self.spawn())
        denied = self.results()
        self.assertEqual(
            [item["error"] for item in denied.values()],
            ["permission_denied", "permission_denied"],
        )
        self.respond(answer="Answer two")
        self.client.wait_for(
            lambda message: (
                message.get("event") == "agent.progress"
                and message["data"]["run_id"] == links[1]["run_id"]
                and message["data"]["kind"] == "run.completed"
            )
        )
        self.stream = streams["Check one"]
        self.respond(answer="Answer one")
        replies = self.results()
        self.assertEqual(list(replies), ["one", "two"])
        self.assertEqual(
            [reply["answer"] for reply in replies.values()],
            ["Answer one", "Answer two"],
        )
        self.respond(self.ask(), self.ask("third"))
        replay = self.results()
        self.assertEqual(replay["one"], replies["one"])
        self.assertEqual(replay["third"]["error"], "budget_exceeded")
        self.respond()
        view = self.finish()
        self.assertEqual(len(view["dependents"]), 2)
        self.assertEqual(
            [
                event["payload"]["call_id"]
                for event in self.events()
                if event["kind"] == "tool.result"
            ],
            ["two", "one", "third"],
        )
        self.client.close()
        self.connect()
        self.assertEqual(self.client.request("agent.get", self.scope), view)
        self.assertEqual(self.client.request("session.list")["sessions"], [])

    def test_subagent_has_isolated_version_and_reviewed_attribution(self):
        self.begin(limits={"max_delegations": 1}, delegate_drafts_only=True)
        self.assertNotIn(
            "propose_patch", [t["function"]["name"] for t in self.receive()["tools"]]
        )
        self.client.request(
            "document.rename",
            dict(
                document_id=self.file,
                op_id=fixture_uuid("rename"),
                observed_version=self.start["version"],
                path="moved.rs",
            ),
        )
        self.respond(self.spawn())
        request = self.receive()
        self.assertEqual(
            [tool["function"]["name"] for tool in request["tools"]],
            ["read_file", "memory_for_file", "propose_patch"],
        )
        child = self.get_children()[0]
        self.assertNotEqual(child["task_id"], self.handle["task_id"])
        self.assertTrue(child["actor_id"].startswith("subagent:"))
        self.assertEqual(child["profile_actor_id"], "writer")
        self.assertEqual(child["actor"]["name"], "Patch Author")
        self.assertEqual(child["actor_id"], "subagent:" + child["actor"]["id"])
        self.assertEqual(uuid.UUID(child["actor"]["id"]).version, 4)
        self.assertEqual(child["actor"]["parent_id"], self.handle["actor"]["id"])
        self.assertEqual(child["actor"]["kind"], "agent")
        self.assertEqual(
            set(child["actor"]), {"kind", "id", "parent_id", "name", "grants"}
        )
        self.assertTrue(child["actor"]["grants"]["allow_drafts"])
        self.assertEqual(
            self.client.request("thread.children")["items"][0]["actor"],
            self.handle["actor"],
        )
        self.assertNotEqual(child["thread_id"], self.scope["thread_id"])
        recent = self.client.request("thread.list")["items"]
        self.assertEqual(
            [entry["thread_id"] for entry in recent], [self.scope["thread_id"]]
        )
        all_threads = self.client.request("thread.list", dict(include_subagents=True))[
            "items"
        ]
        delegated = next(
            entry for entry in all_threads if entry["thread_id"] == child["thread_id"]
        )
        self.assertEqual(delegated["kind"], "subagent")
        self.assertEqual(delegated["parent_id"], self.scope["thread_id"])
        child_scope = dict(thread_id=child["thread_id"], run_id=child["run_id"])
        self.assertEqual(
            self.client.request("agent.get", child_scope)["parent"]["run_id"],
            self.scope["run_id"],
        )
        self.respond(self.read)
        pinned = self.results()["r"]
        self.assertEqual(
            (pinned["version"], pinned["path"]), (child["version"], "demo.rs")
        )
        self.respond(self.draft(pinned["receipt_id"]))
        proposal = self.results()["d"]["proposal_id"]
        self.respond()
        result = self.results()["child"]
        self.assertEqual(result["proposal_id"], proposal)
        self.assertEqual(result["run_id"], child["run_id"])
        self.assertEqual(result["actor"], child["actor"])
        target = dict(thread_id=self.scope["thread_id"], file_id=self.file)
        self.assertEqual(self.client.request("integration.list", target)["items"], [])
        self.respond(self.spawn())
        self.assertEqual(self.results()["child"], result)
        self.respond()
        self.assertEqual(self.finish()["dependents"][0]["proposal_id"], proposal)
        self.assertEqual(len(self.client.request("thread.children")["items"]), 1)
        self.assertEqual(
            self.client.request("document.read", dict(document_id=self.file))["text"],
            "pinned\n",
        )
        self.client.close()
        self.connect()
        inbox = self.client.request("integration.list", target)["items"]
        self.assertEqual([item["proposal_id"] for item in inbox], [proposal])
        self.assertEqual(inbox[0]["actor"], child["actor"])
        source = dict(target, source_thread_id=child["thread_id"], proposal_id=proposal)
        candidate = self.client.request("integration.prepare", source)
        self.assertEqual(
            (candidate["text"], candidate["path"]), ("fixed\n", "moved.rs")
        )
        self.assertEqual(candidate["draft"]["parent"]["run_id"], self.scope["run_id"])
        self.client.request("integration.commit", self.verify(candidate))
        history = self.client.request(
            "thread.history", self.client.request("thread.read")
        )["items"]
        self.assertEqual(history[-1]["task_id"], child["task_id"])
        self.assertEqual(history[-1]["actor"], child["actor"])

    def test_cancelling_child_fences_pending_draft_and_returns_a_denial(self):
        self.begin(limits={"max_delegations": 1})
        self.receive()
        self.respond(self.spawn())
        self.receive()
        self.respond(self.read)
        receipt = self.results()["r"]["receipt_id"]
        child = self.get_children()[0]
        cancel = dict(
            thread_id=child["thread_id"],
            run_id=child["run_id"],
            generation="0",
            op_id=fixture_uuid("revoke"),
        )
        self.client.request("agent.cancel", cancel)
        try:
            self.respond(self.draft(receipt))
        except (BrokenPipeError, ConnectionResetError):
            pass
        self.assertEqual(self.results()["child"]["error"], "dependent_cancelled")
        self.respond()
        self.assertEqual(self.finish()["dependents"][0]["status"], "cancelled")
        self.assertNotIn("draft", self.client.request("agent.get", cancel))
        self.assertEqual(
            self.client.request(
                "integration.list",
                dict(thread_id=self.scope["thread_id"], file_id=self.file),
            )["items"],
            [],
        )

    def test_cancelling_parent_fences_all_live_dependents(self):
        self.begin(limits={"max_delegations": 2})
        self.receive()
        self.respond(self.ask(), self.spawn())
        self.receive()
        self.receive()
        cancel = dict(self.scope, generation="0", op_id=fixture_uuid("cancel-all"))
        self.client.request("agent.cancel", cancel)
        self.assertEqual(
            [link["status"] for link in self.finish("cancelled")["dependents"]],
            ["cancelled", "cancelled"],
        )
        self.client.close()
        self.connect()
        self.assertEqual(
            [link["generation"] for link in self.get_children()], ["1", "1"]
        )
        self.assertFalse(any(e["kind"] == "tool.result" for e in self.events()))

    def test_restart_during_coordination_interrupts_without_dispatch(self):
        request = dict(self.start, limits={"max_delegations": 1})
        self.begin(limits=request["limits"])
        self.receive()
        self.respond(self.spawn())
        self.receive()
        self.client.close(kill=True)
        self.connect()
        self.assertEqual(self.client.request("agent.start", request), self.handle)
        self.assertEqual(
            self.client.request("agent.get", self.scope)["status"], "interrupted"
        )
        self.assertEqual(self.get_children()[0]["status"], "interrupted")
        self.assertEqual(len(self.client.request("thread.children")["items"]), 1)
        self.listener.settimeout(0.15)
        with self.assertRaises(TimeoutError):
            self.listener.accept()

    def test_failed_link_insert_rolls_back_fork_and_run(self):
        self.begin(limits={"max_delegations": 1})
        self.receive()
        with sqlite3.connect(self.root / "state") as database:
            database.execute(
                "CREATE TRIGGER fail_link BEFORE INSERT ON task_links BEGIN SELECT RAISE(ABORT,'rollback'); END"
            )
        self.respond(self.spawn())
        self.assertEqual(self.finish("failed")["dependents"], [])
        self.assertEqual(self.client.request("thread.children")["items"], [])
        with sqlite3.connect(self.root / "state") as database:
            self.assertEqual(
                database.execute("SELECT count(*) FROM runs").fetchone()[0], 1
            )
        self.assertFalse(any(e["kind"] == "tool.called" for e in self.events()))

    def test_coordination_requires_an_explicit_limit_and_configured_target(self):
        self.begin()
        self.receive()
        self.respond(self.spawn(), self.ask())
        self.assertEqual(
            [v["error"] for v in self.results().values()], ["permission_denied"] * 2
        )
        self.respond()
        self.finish()
        self.assertEqual(
            self.client.request_raw(
                "agent.start",
                dict(
                    self.start,
                    op_id=fixture_uuid("too-many"),
                    limits={"max_delegations": 4},
                ),
            )["error"]["code"],
            "invalid_params",
        )
        self.begin(op_id=fixture_uuid("check-policy"), limits={"max_delegations": 1})
        self.receive()
        self.respond(
            self.ask("self", "review"),
            self.call(
                "forge",
                "spawn_agent",
                actor_id="writer",
                task="Do it",
                thread_id="outside",
            ),
            self.call("empty", "message", actor_id="writer", question=" "),
            self.call(
                "blank",
                "spawn_agent",
                actor_id="writer",
                name="  ",
                task="Check it",
            ),
        )
        failures = self.results()
        self.assertEqual(
            [item["error"] for item in failures.values()],
            [
                "permission_denied",
                "invalid_arguments",
                "invalid_arguments",
                "invalid_arguments",
            ],
        )
        self.respond()
        self.assertEqual(self.finish()["dependents"], [])
        self.assertEqual(self.client.request("thread.children")["items"], [])

    def test_handoff_requires_latest_offer_and_fences_predecessor_and_children(self):
        self.begin(limits={"max_delegations": 1}, delegate_drafts_only=True)
        self.receive()
        self.respond(self.ask())
        self.receive()
        parent = self.client.request("agent.get", self.scope)
        self.assertEqual(parent["waiting_for"], [parent["dependents"][0]["run_id"]])
        request = dict(
            self.scope,
            task_id=self.handle["task_id"],
            revision=0,
            generation="0",
            actor_id="writer",
            op_id=fixture_uuid("offer"),
        )
        self.assertEqual(
            self.client.request_raw("task.handoff", dict(request, actor_id="reader"))[
                "error"
            ]["code"],
            "permission_denied",
        )
        self.assertEqual(
            self.client.request_raw("task.handoff", dict(request, revision=1))["error"][
                "code"
            ],
            "stale_generation",
        )
        old = self.client.request("task.handoff", request)
        self.assertEqual(self.client.request("task.handoff", request), old)
        offer = self.client.request(
            "task.handoff", dict(request, op_id=fixture_uuid("replace"))
        )
        self.assertNotEqual(old["offer_id"], offer["offer_id"])
        self.assertEqual(self.get_children()[0]["status"], "running")
        accept = dict(request, op_id=fixture_uuid("accept"), offer_id=offer["offer_id"])
        self.assertEqual(
            self.client.request_raw(
                "task.accept", dict(accept, offer_id=old["offer_id"])
            )["error"]["code"],
            "stale_offer",
        )
        with sqlite3.connect(self.root / "state") as db:
            db.execute(
                "CREATE TRIGGER fail_accept BEFORE INSERT ON task_commands BEGIN SELECT RAISE(ABORT,'rollback'); END"
            )
        self.assertIn(
            "rollback",
            self.client.request_raw("task.accept", accept)["error"]["message"],
        )
        self.assertEqual(self.get_children()[0]["status"], "running")
        with sqlite3.connect(self.root / "state") as db:
            db.execute("DROP TRIGGER fail_accept")
        successor = self.client.request("task.accept", accept)
        self.assertEqual(self.client.request("task.accept", accept), successor)
        self.assertEqual(successor["actor"]["name"], "writer")
        self.assertNotEqual(successor["actor"]["id"], self.handle["actor"]["id"])
        self.assertEqual(
            (successor["actor_id"], successor["task_id"], successor["revision"]),
            ("writer", request["task_id"], 1),
        )
        self.assertEqual(
            self.client.request_raw(
                "task.accept", dict(accept, op_id=fixture_uuid("late"))
            )["error"]["code"],
            "stale_generation",
        )
        old_run = self.finish("cancelled")
        self.assertEqual(old_run["handoff"]["successor"], successor)
        self.assertEqual(old_run["dependents"][0]["status"], "cancelled")
        self.assertEqual(old_run["waiting_for"], [])
        self.scope = dict(thread_id=successor["thread_id"], run_id=successor["run_id"])
        next_request = self.receive()
        self.assertEqual(next_request["messages"][-1]["content"], self.start["prompt"])
        self.assertEqual(
            [tool["function"]["name"] for tool in next_request["tools"]],
            ["read_file", "memory_for_file"],
        )
        self.respond()
        self.assertEqual(self.finish()["predecessor"]["offer_id"], offer["offer_id"])
        self.client.close()
        self.connect()
        self.assertEqual(self.client.request("task.accept", accept), successor)
        self.assertEqual(
            self.client.request("agent.get", self.scope)["status"], "completed"
        )

    def test_cancel_after_subagent_completion_excludes_draft_from_review(self):
        self.begin(limits={"max_delegations": 1}, delegate_drafts_only=True)
        self.receive()
        self.respond(self.spawn())
        self.receive()
        self.respond(self.read)
        self.respond(self.draft(self.results()["r"]["receipt_id"]))
        draft = self.results()["d"]["proposal_id"]
        self.respond()
        child = self.results()["child"]
        self.client.request(
            "agent.cancel", dict(self.scope, op_id=fixture_uuid("stop"), generation="0")
        )
        self.finish("cancelled")
        target = dict(thread_id=self.scope["thread_id"], file_id=self.file)
        self.assertEqual(self.client.request("integration.list", target)["items"], [])
        source = dict(target, source_thread_id=child["thread_id"], proposal_id=draft)
        self.assertEqual(
            self.client.request_raw("integration.prepare", source)["error"]["code"],
            "stale_approval",
        )

    def schedule(self, **options):
        self.parent = dict(thread_id=self.start["thread_id"])
        params = dict(
            self.parent,
            op_id=fixture_uuid("schedule"),
            actor_id="review",
            file_id=self.file,
            template_id="reliability",
            trigger=dict(kind="interval", every_seconds=3600),
            expected_revision=0,
        )
        params.update(options)
        plan = self.client.request("responsibility.set", params)
        self.assertFalse(plan["active"])
        self.assertEqual(self.client.request("responsibility.set", params), plan)
        self.identity = dict(self.parent, responsibility_id=plan["responsibility_id"])
        return plan

    def control(self, action, plan, **options):
        params = dict(
            self.identity,
            op_id=fixture_uuid(action + str(plan["revision"])),
            expected_revision=plan["revision"],
        )
        params.update(options)
        return self.client.request("responsibility." + action, params)

    def schedule_events(self, after=0):
        return self.client.request(
            "responsibility.events", dict(self.identity, after=after)
        )["items"]

    def make_overdue(self):
        self.client.close(kill=True)
        at = int(time.time()) - 10
        with sqlite3.connect(self.root / "state") as database:
            database.execute(
                "UPDATE responsibilities SET next_at=? WHERE id=?",
                (at - 7200, self.identity["responsibility_id"]),
            )
        self.connect()
        return at

    def test_schedule_restart_coalesces_once_and_interrupts_without_retry(self):
        inactive = self.schedule()
        plan = self.control("activate", inactive)
        self.assertGreater(plan["next_at"], int(time.time()))
        at = self.make_overdue()
        model = self.receive()
        self.assertFalse(
            {"message", "spawn_agent", "propose_patch"}
            & {t["function"]["name"] for t in model["tools"]}
        )
        (event,) = self.schedule_events()
        self.assertEqual(
            (event["scheduled_at"], event["coalesced"], event["status"]),
            (at, 2, "running"),
        )
        self.assertEqual(event["run_thread_id"], self.parent["thread_id"])
        self.assertEqual(
            self.client.request("responsibility.get", self.identity)["next_at"],
            at + 3600,
        )
        self.client.close(kill=True)
        self.connect()
        (final,) = self.schedule_events(event["sequence"])
        self.assertEqual(
            (final["task_id"], final["status"]), (event["task_id"], "interrupted")
        )
        self.assertEqual(
            self.client.request("responsibility.get", self.identity)["last"], final
        )
        self.listener.settimeout(0.15)
        with self.assertRaises(TimeoutError):
            self.listener.accept()

    def test_schedule_denial_blocks_and_feedback_is_revision_bound(self):
        plan = self.control("activate", self.schedule(allow_drafts=True))
        original = self.config.read_text()
        profiles = json.loads(original)
        profiles["agents"]["review"]["allow_schedules"] = False
        self.config.write_text(json.dumps(profiles))
        self.make_overdue()
        denial = self.client.wait_for(
            lambda m: m.get("event") == "responsibility.progress"
        )["data"]
        self.assertEqual(
            (denial["status"], denial["denial"], denial["run_id"]),
            ("denied", "permission_denied", None),
        )
        self.assertEqual(self.client.request("thread.children")["items"], [])
        self.config.write_text(original)
        self.make_overdue()
        correction = dict(
            occurrence_id=denial["occurrence_id"],
            prompt="Only check cancellation on the pinned branch.",
        )
        revised = self.control("approve_feedback", plan, **correction)
        self.assertEqual(revised["blocked"], "permission_denied")
        self.assertEqual(revised["feedback_from"], denial["occurrence_id"])
        historical = self.client.request(
            "responsibility.get", dict(self.identity, revision=plan["revision"])
        )
        self.assertEqual(historical["prompt"], plan["prompt"])
        self.assertEqual(len(self.schedule_events()), 1)
        self.assertIn(
            "error",
            self.client.request_raw(
                "responsibility.approve_feedback",
                dict(
                    self.identity,
                    op_id=fixture_uuid("replay"),
                    expected_revision=revised["revision"],
                    **correction,
                ),
            ),
        )
        active = self.control("activate", self.control("pause", revised))
        self.assertIsNone(active["blocked"])
        self.make_overdue()
        model = self.receive()
        self.assertIn(correction["prompt"], json.dumps(model["messages"]))
        event = self.schedule_events()[-1]
        self.assertEqual(event["revision"], active["revision"])
        self.assertNotEqual(event["run_thread_id"], self.parent["thread_id"])
        self.scope = dict(thread_id=event["run_thread_id"], run_id=event["run_id"])
        self.respond(self.read)
        self.respond(self.draft(self.results()["r"]["receipt_id"]))
        self.results()
        self.respond()
        result = self.finish()
        self.assertEqual(
            result["responsibility"]["occurrence_id"], event["occurrence_id"]
        )
        self.client.close()
        self.connect()
        self.assertEqual(
            self.client.request("thread.read")["version"], self.start["version"]
        )
        target = dict(self.parent, file_id=self.file)
        (item,) = self.client.request("integration.list", target)["items"]
        self.assertEqual(item["proposal_id"], result["draft"]["id"])
        self.assertEqual(item["actor"], result["actor"])
        self.assertEqual(result["actor"]["name"], "Code Reviewer")
        candidate = self.client.request(
            "integration.prepare",
            dict(
                target,
                proposal_id=item["proposal_id"],
                source_thread_id=event["run_thread_id"],
            ),
        )
        self.assertEqual(candidate["text"], "fixed\n")
        self.client.request("integration.commit", self.verify(candidate))
        self.assertEqual(
            [e["status"] for e in self.schedule_events()],
            ["denied", "running", "completed"],
        )

    def test_schedule_file_monitor_follows_rename_and_coalesces_while_busy(self):
        plan = self.schedule(trigger=dict(kind="on_change", debounce_seconds=0))
        renamed = self.client.request(
            "document.rename",
            dict(
                document_id=self.file,
                observed_version=self.start["version"],
                op_id=fixture_uuid("rename-before"),
                path="before.rs",
            ),
        )
        self.control("activate", plan)
        child = self.client.request(
            "thread.fork", dict(op_id=fixture_uuid("fork"), version=renamed["version"])
        )
        self.client.request(
            "document.replace",
            dict(
                thread_id=child["thread_id"],
                document_id=self.file,
                base_version=child["version"],
                op_id=fixture_uuid("sibling"),
                text="private",
            ),
        )
        other = self.client.request(
            "document.open",
            dict(op_id=fixture_uuid("other"), path="other.rs", text="test"),
        )
        changed = self.client.request(
            "document.replace",
            dict(
                document_id=other["document_id"],
                base_version=other["version"],
                op_id=fixture_uuid("other-edit"),
                text="other",
            ),
        )
        rename = dict(
            document_id=self.file,
            observed_version=changed["version"],
            op_id=fixture_uuid("rename"),
            path="after.rs",
        )
        pinned = self.client.request("document.rename", rename)
        self.assertEqual(self.client.request("document.rename", rename), pinned)
        self.receive()
        (event,) = self.schedule_events()
        self.assertEqual(
            (event["source_version"], event["coalesced"]), (pinned["version"], 0)
        )
        self.assertTrue(event["delta_id"])
        self.scope = dict(self.parent, run_id=event["run_id"])
        for content in ["one", "two"]:
            pinned = self.client.request(
                "document.replace",
                dict(
                    document_id=self.file,
                    base_version=pinned["version"],
                    op_id=fixture_uuid(content),
                    text=content,
                ),
            )
        self.respond(self.read)
        self.assertEqual(self.results()["r"]["text"], "pinned\n")
        self.respond()
        self.finish()
        self.receive()
        latest = self.schedule_events()[-1]
        self.assertEqual(
            (latest["source_version"], latest["coalesced"]), (pinned["version"], 1)
        )
        self.scope = dict(self.parent, run_id=latest["run_id"])
        self.respond(self.read)
        self.assertEqual(self.results()["r"]["text"], "two")
        self.respond()
        self.finish()
        self.assertEqual(
            [e["status"] for e in self.schedule_events()], ["running", "completed"] * 2
        )

    def test_schedule_ignores_imports_and_stops_at_file_retirement(self):
        self.control(
            "activate",
            self.schedule(trigger=dict(kind="on_change", debounce_seconds=0)),
        )
        replica = Client(self.root, self.root / "replica")
        self.addCleanup(replica.close)
        replica.request(
            "workspace.import",
            dict(
                op_id=fixture_uuid("import"),
                envelope=self.client.request("workspace.export"),
            ),
        )
        replica.request(
            "document.replace",
            dict(
                op_id=fixture_uuid("external"),
                document_id=self.file,
                base_version=replica.request("thread.read")["version"],
                text="imported",
            ),
        )
        packet = replica.request("workspace.export")
        for operation in ["incoming", "duplicate"]:
            self.client.request(
                "workspace.import", dict(op_id=fixture_uuid(operation), envelope=packet)
            )
        self.client.close(kill=True)
        self.connect()
        self.client.request(
            "document.retire",
            dict(
                op_id=fixture_uuid("retire"),
                document_id=self.file,
                base_version=self.client.request("thread.read")["version"],
            ),
        )
        replacement = self.client.request(
            "document.open",
            dict(op_id=fixture_uuid("replacement"), path="demo.rs", text="new"),
        )
        self.assertNotEqual(replacement["document_id"], self.file)
        event = self.client.wait_for(
            lambda item: item.get("event") == "responsibility.progress"
        )["data"]
        self.assertEqual(
            (event["status"], event["coalesced"], event["denial"]),
            ("denied", 0, "file_unavailable"),
        )
        self.assertEqual(
            self.client.request(
                "responsibility.list",
                dict(self.parent, file_id=replacement["document_id"]),
            )["items"],
            [],
        )
        self.listener.settimeout(0.15)
        with self.assertRaises(TimeoutError):
            self.listener.accept()

    def test_schedule_worker_limit_and_paged_recovery(self):
        identities = []
        for index in range(17):
            self.schedule(op_id=fixture_uuid(str(index)), trigger=dict(kind="manual"))
            identities.append(self.identity)
        page = self.client.request("responsibility.list", self.parent)
        self.assertFalse(page["done"])
        tail = self.client.request(
            "responsibility.list", dict(self.parent, after=page["next"])
        )
        self.assertTrue(tail["done"])
        self.assertEqual(
            [p["responsibility_id"] for p in page["items"] + tail["items"]],
            [p["responsibility_id"] for p in identities],
        )
        for index, identity in enumerate(identities[:4]):
            self.client.request(
                "responsibility.run",
                dict(
                    identity,
                    op_id=fixture_uuid("run" + str(index)),
                    expected_revision=1,
                ),
            )
            self.receive()
        fifth = dict(identities[4], op_id=fixture_uuid("fifth"), expected_revision=1)
        self.assertEqual(
            self.client.request_raw("responsibility.run", fifth)["error"]["code"],
            "busy",
        )
        self.client.request(
            "responsibility.pause",
            dict(identities[0], op_id=fixture_uuid("free"), expected_revision=1),
        )
        self.client.request("responsibility.run", fifth)
        self.receive()
        self.client.close(kill=True)
        self.connect()
        self.assertEqual(
            len(self.client.request("responsibility.events", self.parent)["items"]), 10
        )

    def automate(self):
        self.client.close()
        self.client = Client(
            self.root,
            self.root / "state",
            acp_config=self.config,
            binary=BINARY.with_name("teammates-automation"),
        )
        self.addCleanup(self.client.close)
        hello = self.client.request("hello", self.enrollment)
        self.assertIn("acp_automation", hello["capabilities"])

    def test_automation_cutover(self):
        annotation = self.client.request(
            "annotation.create",
            dict(
                op_id=fixture_uuid("note"),
                document_id=self.file,
                version=self.document["version"],
                start=0,
                end=4,
                body="Check this code",
            ),
        )
        status = self.client.request("workspace.status")
        self.enrollment = dict(
            workspace_id=status["workspace_id"],
            stream_id=status["replica_id"],
            client_instance_id=fixture_uuid("editor"),
        )
        self.automate()
        for method in [
            "session.open",
            "run.start",
            "document.open",
            "workspace.status",
        ]:
            self.assertIn("error", self.client.request_raw(method))
        assignment = dict(
            op_id=fixture_uuid("assign"),
            annotation_id=annotation["annotation_id"],
            agent_id="review",
        )
        self.assertIn(
            "error",
            self.client.request_raw(
                "annotation.assign", dict(assignment, mode="direct")
            ),
        )
        receipt = self.client.request("annotation.assign", assignment)
        self.scope = {field: receipt[field] for field in ("run_id", "thread_id")}
        self.assertIn("Check this code", json.dumps(self.receive()))
        self.respond(self.memory)
        self.assertIn("evidence", self.results()["m"])
        self.respond()
        self.assertEqual(self.finish()["status"], "completed")
        self.assertNotEqual(receipt["thread_id"], self.start["thread_id"])
        update = self.client.event("task.updated", receipt["run_id"])
        self.assertEqual(update["id"], receipt["task_id"])
        self.assertEqual(update["status"], "completed")
        self.assertFalse(update["has_draft"])
        events = self.events()
        self.assertEqual(
            sum(item["kind"] == "acp.request_prepared" for item in events), 1
        )
        self.assertEqual(
            sum(item["kind"] == "acp.prompt_accepted" for item in events), 1
        )
        self.automate()
        self.assertEqual(receipt, self.client.request("annotation.assign", assignment))
        assigned = self.client.request("task.get", dict(task_id=receipt["id"]))
        self.assertEqual(assigned["status"], "completed")
        self.assertEqual([assigned], self.client.request("task.list")["tasks"])
        request = next(
            item["payload"]["request"]
            for item in events
            if item["kind"] == "acp.request_prepared"
        )
        self.assertEqual(request["idempotencyKey"], receipt["run_id"])
        self.assertIn(
            "error",
            self.client.request_raw(
                "annotation.assign", dict(assignment, agent_id="reader")
            ),
        )
        self.begin(limits=dict(max_delegations=2))
        self.receive()
        self.respond(
            self.call(
                "question",
                "message",
                actor_id="reader",
                question="Review the latest edit.",
            )
        )
        self.receive()
        self.respond(answer="Looks good.")
        self.assertIn("Looks good.", json.dumps(self.results()))
        self.respond()
        self.finish()

    def test_automation_command_cancel_and_draft(self):
        status = self.client.request("workspace.status")
        self.enrollment = dict(
            workspace_id=status["workspace_id"],
            stream_id=status["replica_id"],
            client_instance_id=fixture_uuid("editor"),
        )
        self.config = Path(__file__).with_name("agents.json").resolve()
        self.automate()
        self.client.plan.write_text(json.dumps({"observe_cancel": True}))
        self.begin(actor_id="slow")
        for _ in range(200):
            if self.client.plan.with_suffix(".ready").exists():
                break
            time.sleep(0.02)
        self.assertTrue(self.client.plan.with_suffix(".ready").exists())
        for _ in range(100):
            if any(event["kind"] == "acp.prompt_accepted" for event in self.events()):
                break
            time.sleep(0.02)
        else:
            self.fail(
                "The accepted prompt was not recorded while the agent was still running"
            )
        self.client.request(
            "agent.cancel",
            dict(
                self.scope,
                op_id=fixture_uuid("stop"),
                generation=self.handle["generation"],
            ),
        )
        self.finish("cancelled")
        for _ in range(200):
            if self.client.plan.with_suffix(".cancelled").exists():
                break
            time.sleep(0.02)
        self.assertTrue(self.client.plan.with_suffix(".cancelled").exists())
        self.client.plan.unlink()
        selection = dict(
            document_id=self.file, version=self.start["version"], start=0, end=3
        )
        task = self.client.request(
            "agent.start",
            dict(
                thread_id=self.start["thread_id"],
                selection=selection,
                prompt="Review",
                agent_id="teammates",
                op_id=fixture_uuid("review"),
            ),
        )
        self.scope = dict(thread_id=task["thread_id"], run_id=task["run_id"])
        result = self.finish()
        self.assertEqual(result["draft"]["mode"], "review")
        self.assertNotEqual(result["thread_id"], self.start["thread_id"])

    def test_automation_plan_transfer_and_selection(self):
        plan = self.schedule(trigger=dict(kind="manual"), allow_drafts=True)
        status = self.client.request("workspace.status")
        self.enrollment = dict(
            workspace_id=status["workspace_id"],
            stream_id=status["replica_id"],
            client_instance_id=fixture_uuid("editor"),
        )
        self.automate()
        event = self.control("run", plan)
        self.assertEqual(event, self.control("run", plan))
        self.receive()
        self.respond(self.read)
        self.assertIn("receipt_id", self.results()["r"])
        self.respond()
        self.scope = dict(run_id=event["run_id"], thread_id=event["run_thread_id"])
        self.finish()
        selection = dict(
            document_id=self.file, version=self.start["version"], start=0, end=3
        )
        query = dict(
            op_id=fixture_uuid("selection"),
            agent_id="reader",
            thread_id=self.start["thread_id"],
            selection=selection,
            prompt="Explain my selection",
        )
        self.assertIn(
            "error",
            self.client.request_raw("agent.start", dict(query, source_hash="stale")),
        )
        receipt = self.client.request("agent.start", query)
        self.scope = {field: receipt[field] for field in ("run_id", "thread_id")}
        self.assertIn("pin", json.dumps(self.receive()))
        self.respond()
        self.finish()

    def test_schedule_manual_atomicity_pause_and_policy(self):
        self.assertIn("responsibilities", self.client.request("hello")["capabilities"])
        template = self.client.request("responsibility.templates")["items"][0]
        for override in [
            dict(actor_id="reader"),
            dict(trigger=dict(kind="interval", every_seconds=0)),
            dict(
                trigger=dict(
                    kind="weekly", timezone="bogus", weekday=1, hour=9, minute=0
                )
            ),
            dict(prompt="ambiguous"),
            dict(expected_revision=7),
        ]:
            params = dict(
                self.start,
                expected_revision=0,
                template_id=template["template_id"],
                trigger=dict(kind="manual"),
            )
            del params["version"], params["prompt"]
            params.update(override)
            self.assertIn(
                "error", self.client.request_raw("responsibility.set", params)
            )
        plan = self.schedule(trigger=dict(kind="manual"), allow_drafts=True)
        self.assertEqual(template["prompt"], plan["prompt"])
        self.assertEqual(
            self.client.request(
                "responsibility.list", dict(self.parent, file_id=self.file)
            )["items"],
            [plan],
        )
        command = dict(self.identity, op_id=fixture_uuid("run1"), expected_revision=1)
        with sqlite3.connect(self.root / "state") as database:
            database.execute(
                "CREATE TRIGGER fail_occurrence BEFORE INSERT ON responsibility_occurrences BEGIN SELECT RAISE(ABORT,'rollback'); END"
            )
        self.assertIn("error", self.client.request_raw("responsibility.run", command))
        self.assertEqual(self.client.request("thread.children")["items"], [])
        with sqlite3.connect(self.root / "state") as database:
            database.execute("DROP TRIGGER fail_occurrence")
            self.assertEqual(
                database.execute("SELECT count(*) FROM runs").fetchone()[0], 0
            )
        event = self.control("run", plan)
        self.assertEqual(event, self.control("run", plan))
        self.receive()
        self.assertIn(
            "error",
            self.client.request_raw(
                "responsibility.run", dict(command, op_id=fixture_uuid("overlap"))
            ),
        )
        self.respond(self.read)
        self.respond(self.draft(self.results()["r"]["receipt_id"]))
        self.results()
        paused = self.control("pause", plan)
        self.assertIsNone(paused["running_run_id"])
        self.assertEqual(paused["last"]["status"], "cancelled")
        self.assertIn(
            "error",
            self.client.request_raw(
                "responsibility.run", dict(command, op_id=fixture_uuid("stale"))
            ),
        )
        self.assertEqual(
            self.client.request(
                "integration.list", dict(self.parent, file_id=self.file)
            )["items"],
            [],
        )
        self.assertEqual(
            [event["status"] for event in self.schedule_events()],
            ["running", "cancelled"],
        )

    def test_version_four_upgrade_preserves_earlier_review_receipts(self):
        self.client.close()
        profiles = json.loads(self.config.read_text())["agents"]
        for profile in profiles.values():
            for field in ("peers", "subagents", "accept_handoffs_from"):
                if field in profile:
                    profile[field] = ["native:" + target for target in profile[field]]
        self.config.write_text(json.dumps({"profiles": profiles}))
        self.start["actor_id"] = "native:review"
        self.connect(legacy=True)
        draft = self.prepare_draft()
        self.client.close()
        with sqlite3.connect(self.root / "state") as database:
            database.executescript("""
                DROP TRIGGER notify_occurrence_result;
                DROP TABLE responsibility_notifications;
                DROP TABLE responsibility_occurrences;
                DROP TABLE responsibilities;
                DROP TABLE responsibility_revisions;
                DROP VIEW reviewable_task_drafts;
                DROP TABLE task_runs;
                DROP TABLE task_links;
                ALTER TABLE task_commands RENAME TO native_commands;
                ALTER TABLE task_invocations RENAME TO native_invocations;
                DROP INDEX native_event_lookup;
                PRAGMA user_version = 4;
                """)
        for _ in range(2):
            self.connect(legacy=True)
            self.assertEqual(
                self.client.request("agent.get", self.scope)["draft"], draft
            )
            self.assertEqual(
                self.client.request("integration.list", self.target)["items"][0][
                    "proposal_id"
                ],
                draft["id"],
            )
            self.client.close()
        with sqlite3.connect(self.root / "state") as database:
            self.assertEqual(database.execute("PRAGMA user_version").fetchone()[0], 7)
            self.assertEqual(
                database.execute("PRAGMA foreign_key_check").fetchall(), []
            )

    def test_command_can_ask_rig_through_acp_task_batch(self):
        self.client.close()
        config = json.loads(self.config.read_text())
        config["agents"]["review"] = dict(
            command=str(Path(__file__).with_name("acp_agent.py").resolve()),
            args=["coordinate"],
            allow_read_file=True,
            allow_read_context=True,
            allow_drafts=True,
            peers=["reader"],
        )
        self.config.write_text(json.dumps(config))
        self.connect()
        self.begin(limits={"max_delegations": 1})
        request = self.receive()
        self.assertIn("Check this change.", request["messages"][-1]["content"])
        self.assertNotIn(
            "propose_patch", [tool["function"]["name"] for tool in request["tools"]]
        )
        self.respond(answer="Peer reply.")
        self.assertEqual(self.finish()["answer"], "coordinate: Peer reply.")

    def test_mixed_endpoints_share_registry_callbacks_and_task_isolation(self):
        self.client.close()
        config = json.loads(self.config.read_text())
        command = dict(
            command=str(Path(__file__).with_name("acp_agent.py").resolve()),
            allow_read_file=True,
            allow_read_context=True,
        )
        config["agents"]["reader"] = dict(command, args=["review"])
        config["agents"]["writer"] = dict(command, args=["edit"], allow_drafts=True)
        self.config.write_text(json.dumps(config))
        self.connect()
        listing = self.client.request("agent.list")
        actors = self.client.request("actor.list")["actors"]
        self.assertEqual(listing["agents"], [profile["actor_id"] for profile in actors])
        for profile in actors:
            self.assertEqual(
                listing["actors"][profile["actor_id"]]["id"], profile["id"]
            )
        self.begin(limits={"max_delegations": 1})
        self.receive()
        self.respond(self.ask())
        self.assertIn("review: reviewed", self.results()["one"]["answer"])
        self.respond()
        self.finish()
        self.begin(actor_id="writer", op_id=fixture_uuid("command-draft"))
        view = self.finish()
        self.assertEqual(view["answer"], "edit: Prepared a replacement for review.")
        self.assertIn("draft", view)
        events = [event["kind"] for event in self.events()]
        self.assertIn("acp.request_prepared", events)
        self.assertIn("acp.request_outcome", events)
        self.assertEqual(self.client.request("session.list")["sessions"], [])
        self.assertEqual(
            self.client.request_raw(
                "proposal.prepare", {"proposal_id": view["draft"]["id"]}
            )["error"]["code"],
            "permission_denied",
        )

    def test_paired_reads_durable_draft_and_human_commit(self):
        actors = self.client.request("actor.list")
        self.assertNotIn("api_key", json.dumps(actors))
        reviewer = next(
            item for item in actors["actors"] if item["actor_id"] == "review"
        )
        self.assertEqual(reviewer["name"], "Code Reviewer")
        self.assertTrue(uuid.UUID(reviewer["id"]).int)
        self.begin()
        self.assertEqual(self.handle["actor"]["name"], reviewer["name"])
        self.assertEqual(self.handle["actor"]["id"], reviewer["id"])
        self.assertEqual(self.client.request("agent.start", self.start), self.handle)
        self.assertEqual(
            self.client.request_raw("agent.start", dict(self.start, prompt="changed"))[
                "error"
            ]["code"],
            "idempotency_conflict",
        )
        first = self.receive()
        self.assertEqual(
            [tool["function"]["name"] for tool in first["tools"]],
            ["read_file", "memory_for_file", "propose_patch"],
        )
        self.assertNotIn("pinned\\n", json.dumps(first))
        self.respond(self.read, self.memory)
        reads = self.results()
        self.assertEqual(list(reads), ["r", "m"])
        self.assertEqual(reads["r"]["text"], "pinned\n")
        self.assertEqual(reads["m"]["evidence"][0]["file_id"], self.file)
        self.respond(self.draft(reads["r"]["receipt_id"]))
        results = self.results()
        proposal = results["d"]["proposal_id"]
        self.respond()
        view = self.finish()
        self.assertEqual(view["draft"]["id"], proposal)
        self.assertEqual(view["draft"]["replacement_lines"], ["fixed", ""])
        self.assertEqual(view["answer"], "Review complete.")
        events = self.events()
        self.assertEqual(
            [
                event["payload"]["result"]
                for event in events
                if event["kind"] == "tool.result"
            ],
            list(results.values()),
        )
        self.assertEqual(
            [event["kind"] for event in events].count("model.requested"), 3
        )
        self.assertNotIn("private-fixture-key", json.dumps(events))
        kinds = [event["kind"] for event in events]
        self.assertLess(
            kinds.index("acp.request_prepared"), kinds.index("model.requested")
        )
        self.assertLess(
            kinds.index("model.responded"), kinds.index("acp.request_outcome")
        )
        self.assertEqual(
            self.client.request("document.read", dict(document_id=self.file))["text"],
            "pinned\n",
        )
        self.client.close()
        config = json.loads(self.config.read_text())
        config["agents"]["review"]["name"] = "Renamed Reviewer"
        self.config.write_text(json.dumps(config))
        self.connect()
        renamed = next(
            item
            for item in self.client.request("actor.list")["actors"]
            if item["actor_id"] == "review"
        )
        self.assertEqual(renamed["id"], reviewer["id"])
        self.assertEqual(renamed["name"], "Renamed Reviewer")
        self.assertEqual(self.events(), events)
        self.assertEqual(self.client.request("agent.start", self.start), self.handle)
        self.assertEqual(
            self.client.request_raw("proposal.prepare", dict(proposal_id=proposal))[
                "error"
            ]["code"],
            "permission_denied",
        )
        args = dict(
            op_id=fixture_uuid("approve"),
            proposal_id=proposal,
            document_id=self.file,
            expected_version=self.start["version"],
        )
        committed = self.client.request("proposal.commit", args)
        self.assertEqual(committed["document"]["text"], "fixed\n")
        self.assertEqual(self.client.request("proposal.commit", args), committed)
        history = self.client.request(
            "thread.history", self.client.request("thread.read")
        )["items"]
        self.assertEqual(history[-1]["actor"], self.handle["actor"])
        self.assertEqual(
            history[0]["actor"]["name"], self.client.request("hello")["username"]
        )
        self.assertNotEqual(history[0]["actor"]["id"], reviewer["id"])

    def test_forged_receipt_and_repeated_call_id(self):
        self.begin()
        self.receive()
        self.respond(self.draft("fabricated"))
        denied = self.results()["d"]
        self.assertEqual(denied["error"], "read_receipt_required")
        self.respond(self.draft("fabricated"))
        self.assertEqual(self.results()["d"], denied)
        self.respond(self.draft("changed"))
        self.assertNotIn("draft", self.finish("failed"))
        self.assertEqual(
            sum(event["kind"] == "tool.result" for event in self.events()), 1
        )

    def prepare_draft(self):
        child = self.client.request(
            "thread.fork",
            dict(op_id=fixture_uuid("fork"), version=self.start["version"]),
        )
        self.begin(thread_id=child["thread_id"], version=child["version"])
        self.receive()
        self.respond(self.read, self.memory)
        reads = self.results()
        self.respond(self.draft(reads["r"]["receipt_id"]))
        self.results()
        self.respond()
        draft = self.finish()["draft"]
        self.target = dict(thread_id=self.start["thread_id"], file_id=self.file)
        pending = self.client.request("integration.list", self.target)
        self.assertEqual(
            [item["proposal_id"] for item in pending["items"]], [draft["id"]]
        )
        self.source = dict(
            self.target, source_thread_id=child["thread_id"], proposal_id=draft["id"]
        )
        return draft

    def verify(self, candidate):
        handle = dict(
            thread_id=self.start["thread_id"], candidate_id=candidate["candidate_id"]
        )
        verified = self.client.request("integration.verify", handle)
        self.assertEqual(verified["evidence"]["content_hash"], candidate["result_hash"])
        return dict(
            handle,
            verification_id=verified["verification_id"],
            op_id=fixture_uuid("integrate"),
        )

    def test_task_review_survives_rename_restart_rollback_and_recall(self):
        draft = self.prepare_draft()
        self.client.request(
            "document.rename",
            dict(
                op_id=fixture_uuid("rename"),
                document_id=self.file,
                observed_version=self.start["version"],
                path="renamed.rs",
            ),
        )
        candidate = self.client.request("integration.prepare", self.source)
        self.assertEqual(candidate["status"], "clean")
        self.assertEqual(candidate["path"], "renamed.rs")
        self.assertEqual(candidate["text"], "fixed\n")
        self.assertEqual(
            self.client.request("integration.prepare", self.source), candidate
        )
        command = self.verify(candidate)
        self.client.close()
        self.connect()
        self.assertEqual(
            self.client.request_raw(
                "integration.commit",
                dict(command, verification_id=fixture_uuid("fake")),
            )["error"]["code"],
            "verification_required",
        )
        with sqlite3.connect(self.root / "state") as database:
            database.execute(
                "CREATE TRIGGER fail_integration BEFORE INSERT ON integrations BEGIN SELECT RAISE(ABORT,'rollback'); END"
            )
        self.assertIn(
            "rollback",
            self.client.request_raw("integration.commit", command)["error"]["message"],
        )
        self.assertEqual(
            self.client.request("document.read", dict(document_id=self.file))["text"],
            "pinned\n",
        )
        self.assertEqual(
            self.client.request("agent.get", self.scope)["draft"]["status"], "proposed"
        )
        with sqlite3.connect(self.root / "state") as database:
            database.execute("DROP TRIGGER fail_integration")
        receipt = self.client.request("integration.commit", command)
        self.assertEqual(receipt["approver"]["kind"], "human")
        self.assertEqual(
            self.client.request("document.read", dict(document_id=self.file))["text"],
            "fixed\n",
        )
        self.assertEqual(
            self.client.request("agent.get", self.scope)["draft"]["status"], "applied"
        )
        self.assertEqual(
            self.client.request("integration.list", self.target)["items"], []
        )
        self.assertEqual(
            self.client.request(
                "document.read",
                dict(document_id=self.file, thread_id=draft["thread_id"]),
            )["text"],
            "pinned\n",
        )
        self.client.close()
        self.connect()
        self.assertEqual(self.client.request("integration.commit", command), receipt)
        self.assertEqual(
            self.client.request_raw(
                "integration.commit", dict(command, op_id=fixture_uuid("duplicate"))
            )["error"]["code"],
            "already_integrated",
        )
        evidence = self.client.request("memory.for_file", dict(path="renamed.rs"))[
            "items"
        ][0]["evidence"]
        citation = next(
            item for item in evidence if item["delta_id"] == receipt["delta_id"]
        )
        self.assertEqual(citation["candidate_id"], candidate["candidate_id"])
        self.assertEqual(citation["actor"]["kind"], "agent")
        self.assertEqual(citation["actor"], self.handle["actor"])
        review = self.client.request(
            "integration.get",
            dict(
                thread_id=self.start["thread_id"],
                candidate_id=citation["candidate_id"],
            ),
        )
        self.assertEqual(review["receipt"], receipt)
        self.assertEqual(review["draft"]["run_id"], self.scope["run_id"])
        history = self.client.request(
            "thread.history", self.client.request("thread.read")
        )["items"]
        self.assertEqual(history[-1]["candidate_id"], candidate["candidate_id"])
        self.assertEqual(history[-1]["delta_id"], receipt["delta_id"])
        self.client.request(
            "document.replace",
            dict(
                op_id=fixture_uuid("after"),
                document_id=self.file,
                base_version=receipt["version"],
                text="follow-up\n",
            ),
        )
        later = self.client.request("memory.for_file", dict(file_id=self.file))[
            "items"
        ][0]["evidence"]
        self.assertTrue(any(item["delta_id"] == receipt["delta_id"] for item in later))

    def test_competing_parent_edit_requires_resolution_and_new_verification(self):
        self.prepare_draft()
        first = self.client.request("integration.prepare", self.source)
        approval = self.verify(first)
        self.client.request(
            "document.replace",
            dict(
                op_id=fixture_uuid("concurrent"),
                document_id=self.file,
                base_version=self.start["version"],
                text="local\n",
            ),
        )
        self.assertEqual(
            self.client.request_raw("integration.commit", approval)["error"]["code"],
            "stale_approval",
        )
        conflict = self.client.request("integration.prepare", self.source)
        self.assertEqual(conflict["status"], "conflict")
        self.assertEqual(conflict["conflicts"][0]["target"], "local\n")
        self.assertEqual(conflict["conflicts"][0]["source"], "fixed\n")
        handle = dict(
            thread_id=self.start["thread_id"], candidate_id=conflict["candidate_id"]
        )
        self.assertEqual(
            self.client.request_raw("integration.verify", handle)["error"]["code"],
            "unresolved_conflict",
        )
        self.assertIn(
            "error",
            self.client.request_raw(
                "integration.resolve", dict(handle, text=conflict["text"])
            ),
        )
        resolved = self.client.request(
            "integration.resolve", dict(handle, text="combined\n")
        )
        self.assertEqual(resolved["resolved_from"], conflict["candidate_id"])
        command = self.verify(resolved)
        self.assertEqual(
            self.client.request_raw(
                "integration.commit",
                dict(command, verification_id=approval["verification_id"]),
            )["error"]["code"],
            "verification_required",
        )
        self.client.request("integration.commit", command)
        self.assertEqual(
            self.client.request("document.read", dict(document_id=self.file))["text"],
            "combined\n",
        )
        history = self.client.request(
            "thread.history", self.client.request("thread.read")
        )["items"]
        self.assertEqual(history[-1]["actor"]["kind"], "human")

    def test_rejection_fences_a_verified_draft(self):
        draft = self.prepare_draft()
        command = self.verify(self.client.request("integration.prepare", self.source))
        declined = self.client.request(
            "integration.reject",
            dict(thread_id=command["thread_id"], candidate_id=command["candidate_id"]),
        )
        self.assertEqual(declined["proposal_id"], draft["id"])
        self.assertEqual(declined["status"], "rejected")
        self.assertEqual(
            self.client.request_raw("integration.commit", command)["error"]["code"],
            "stale_approval",
        )
        self.assertEqual(
            self.client.request("document.read", dict(document_id=self.file))["text"],
            "pinned\n",
        )

    def test_child_draft_cannot_enter_default_thread(self):
        child = self.client.request(
            "thread.fork",
            dict(op_id=fixture_uuid("fork"), version=self.start["version"]),
        )
        self.begin(thread_id=child["thread_id"], version=child["version"])
        self.receive()
        self.respond(self.read)
        self.respond(self.draft(self.results()["r"]["receipt_id"]))
        proposal = self.results()["d"]["proposal_id"]
        self.respond()
        self.assertEqual(self.finish()["draft"]["thread_id"], child["thread_id"])
        args = dict(
            op_id=fixture_uuid("wrong-target"),
            proposal_id=proposal,
            document_id=self.file,
            expected_version=self.start["version"],
        )
        self.assertEqual(
            self.client.request_raw("proposal.commit", args)["error"]["code"],
            "permission_denied",
        )
        self.assertEqual(self.client.request("session.list")["sessions"], [])
        self.assertEqual(
            self.client.request("memory.search", dict(query="Clarify"))["events"], []
        )

    def test_provider_redirect_fails_without_forwarding_the_prompt(self):
        self.begin()
        self.receive()
        redirect = f"http://127.0.0.1:{self.listener.getsockname()[1]}/another"
        self.stream.sendall(
            f"HTTP/1.1 307 Temporary Redirect\r\nLocation: {redirect}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".encode()
        )
        self.stream.close()
        self.finish("failed")
        self.assertEqual(
            self.events()[-1]["payload"]["message"],
            "ACP session/prompt failed: provider_error",
        )

    def test_cancel_with_outstanding_model_request(self):
        self.begin()
        self.receive()
        self.respond(self.read)
        reads = self.results()
        cancel = dict(self.scope, generation="0", op_id=fixture_uuid("stop"))
        self.assertEqual(
            self.client.request_raw("agent.cancel", dict(cancel, generation="1"))[
                "error"
            ]["code"],
            "stale_generation",
        )
        cancelled = self.client.request("agent.cancel", cancel)
        self.assertEqual(cancelled["generation"], "1")
        self.assertEqual(self.client.request("agent.cancel", cancel), cancelled)
        try:
            self.respond(self.draft(reads["r"]["receipt_id"]))
        except (BrokenPipeError, ConnectionResetError):
            pass
        self.assertNotIn("draft", self.finish("cancelled"))
        self.assertEqual(self.events()[-1]["kind"], "run.cancelled")

    def test_historical_reads_and_denied_writes(self):
        self.client.request(
            "document.replace",
            dict(
                op_id=fixture_uuid("edit"),
                document_id=self.file,
                base_version=self.start["version"],
                text="newer",
            ),
        )
        self.begin()
        self.receive()
        self.respond(
            self.read,
            self.call("other", "read_file", file_id="outside"),
            self.call("bad", "read_file", file_id=self.file, path="extra"),
        )
        reads = self.results()
        self.assertEqual(reads["r"]["text"], "pinned\n")
        self.assertEqual(reads["other"]["error"], "permission_denied")
        self.assertEqual(reads["bad"]["error"], "invalid_arguments")
        self.respond(self.draft(reads["r"]["receipt_id"]))
        self.assertEqual(self.results()["d"]["error"], "stale_version")
        self.respond()
        self.assertNotIn("draft", self.finish())

    def test_child_scope_and_read_only_profile(self):
        child = self.client.request(
            "thread.fork",
            dict(op_id=fixture_uuid("fork"), version=self.start["version"]),
        )
        self.begin(
            thread_id=child["thread_id"],
            version=child["version"],
            actor_id="reader",
        )
        self.assertNotIn("propose_patch", json.dumps(self.receive()["tools"]))
        self.respond(self.read, self.memory)
        reads = self.results()
        self.assertEqual(reads["r"]["version"], child["version"])
        self.assertEqual(reads["m"]["thread_id"], child["thread_id"])
        self.respond(self.draft(reads["r"]["receipt_id"]))
        self.assertEqual(self.results()["d"]["error"], "permission_denied")
        self.respond()
        self.assertNotIn("draft", self.finish())
        self.assertEqual(
            self.client.request_raw(
                "agent.get", dict(self.scope, thread_id=self.start["thread_id"])
            )["error"]["code"],
            "thread_mismatch",
        )

    def test_budget_rejects_whole_batch_and_restart_fences_pending_attempt(self):
        self.begin(limits={"max_tool_calls": 1})
        self.receive()
        self.respond(self.read, self.memory)
        self.finish("failed")
        self.assertFalse(any(event["kind"] == "tool.called" for event in self.events()))
        self.begin(op_id=fixture_uuid("interrupt"))
        self.receive()
        self.client.close(kill=True)
        self.connect()
        self.assertEqual(
            self.client.request("agent.get", self.scope)["status"], "interrupted"
        )
        self.assertEqual(
            self.client.request(
                "agent.start", dict(self.start, op_id=fixture_uuid("interrupt"))
            ),
            self.handle,
        )
        self.assertEqual(self.events()[-1]["kind"], "run.interrupted")


class ProtocolTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        if not BINARY.is_file():
            raise RuntimeError(
                f"Teammates executable not found at {BINARY}; run cargo build -p teammates-legacy first or set TEAMMATES_LEGACY_BIN"
            )

    def setUp(self) -> None:
        self.temporary = tempfile.TemporaryDirectory(prefix="teammates-protocol-")
        self.addCleanup(self.temporary.cleanup)
        self.directory = Path(self.temporary.name)
        self.root = self.directory / "project"
        (self.root / "src").mkdir(parents=True)
        self.file = self.root / "src/main.rs"
        self.disk_text = "fn main() {}\n"
        self.file.write_text(self.disk_text, encoding="utf-8")
        self.database = self.directory / "state" / "teammates.sqlite3"
        self.client = self.start_client()

    def start_client(self) -> Client:
        client = Client(self.root, self.database)
        self.addCleanup(client.close)
        hello = client.request("hello")
        self.assertEqual(hello["name"], "teammates")
        self.assertEqual(hello["protocol_version"], 1)
        self.assertEqual(Path(hello["root"]), self.root)
        return client

    def capture(
        self, *, lines: list[str] | None = None, title: str = "Protocol test"
    ) -> tuple[dict, dict]:
        session = self.client.request("session.open", {"title": title})
        captured = lines if lines is not None else ["fn main() {}"]
        snapshot = self.client.request(
            "buffer.capture",
            {
                "session_id": session["id"],
                "path": "src/main.rs",
                "lines": captured,
                "endofline": True,
                "fileformat": "unix",
                "lease": {
                    "editor_id": "protocol-test-editor",
                    "bufnr": 1,
                    "generation": "1",
                    "changedtick": "2",
                },
            },
        )
        self.assertEqual(snapshot["content_hash"], content_hash(captured))
        return session, snapshot

    def test_workspace_cutover_preserves_pending_run_and_private_archive(self):
        session, snapshot = self.capture(title="Historical discussion")
        run = self.start_agent(session, snapshot, delay_ms=10000)
        pinned = self.client.request("run.context", {"run_id": run["id"]})
        self.client.close(kill=True)
        production = Path(
            os.environ.get("TEAMMATES_BIN", BINARY.with_name("teammates"))
        )
        archive = [production, "archive", "--root", self.root, "--db", self.database]

        def history(*args):
            return json.loads(subprocess.check_output([*archive, *args], timeout=10))

        before = history("events", session["id"])
        self.assertEqual(history("sessions")["sessions"][0]["id"], session["id"])
        self.assertEqual(history("context", run["id"]), pinned)
        helper = REPOSITORY / ".agents/skills/teammates-context/scripts/context.py"
        saved = subprocess.check_output(
            [
                sys.executable,
                helper,
                "--binary",
                production,
                "--db",
                self.database,
                "--root",
                self.root,
                "--run",
                run["id"],
            ],
            timeout=10,
        )
        self.assertEqual(json.loads(saved)["run_context"], pinned)
        self.assertTrue(history("search", "copper")["events"])
        first = history("events", session["id"], "--limit", "1")["events"][0]
        self.assertEqual(
            history("events", session["id"], "--after", str(first["sequence"]))[
                "events"
            ],
            before["events"][1:],
        )
        wrong_root = subprocess.run(
            [
                production,
                "archive",
                "--db",
                self.database,
                "--root",
                self.directory,
                "sessions",
            ],
            capture_output=True,
            timeout=10,
        )
        self.assertNotEqual(wrong_root.returncode, 0)
        self.assertFalse(wrong_root.stdout)
        with sqlite3.connect(self.database) as connection:
            sequence = connection.execute(
                "INSERT INTO publications(method,after_version,subject) SELECT 'task.created',version,? FROM workspace_state",
                (run["id"],),
            ).lastrowid
        client = Client(
            self.root,
            self.database,
            binary=production,
            acp_config=self.root / "absent.json",
        )
        self.addCleanup(client.close)
        self.assertNotIn("acp", client.request("hello"))
        for method in (
            "agent.list",
            "annotation.assign",
            "buffer.capture",
            "session.open",
            "session.events",
            "run.context",
            "run.start",
            "run.cancel",
            "permission.respond",
            "task.list",
            "responsibility.list",
            "memory.search",
            "proposal.commit",
        ):
            with self.subTest(method=method):
                self.assertEqual(
                    client.request_raw(method)["error"]["code"], "unknown_method"
                )
        head = client.request("workspace.subscribe")
        page = client.request(
            "workspace.changes", {"stream_id": head["stream_id"], "after": sequence - 1}
        )
        self.assertEqual(
            page["events"],
            [
                {
                    "method": "workspace.checkpoint",
                    "sequence": sequence,
                    "version": head["version"],
                }
            ],
        )
        client.close()
        self.assertEqual(history("events", session["id"]), before)
        self.assertEqual(history("context", run["id"]), pinned)
        self.client = self.start_client()
        events = self.client.request("session.events", {"session_id": session["id"]})[
            "events"
        ]
        self.assertEqual(events[-1]["kind"], "run.interrupted")
        self.assertEqual(events[:-1], before["events"])

    def start_agent(self, session: dict, snapshot: dict, *, delay_ms: int = 0) -> dict:
        self.client.plan.write_text(
            json.dumps({"lines": ["// copper entry point", "fn main() {}"]})
        )
        return self.client.request(
            "run.start",
            {
                "session_id": session["id"],
                "snapshot_id": snapshot["id"],
                "prompt": "Add an explanatory copper comment.",
                "agent_id": "slow" if delay_ms else "teammates",
            },
        )

    def complete_agent(self, session: dict, snapshot: dict) -> tuple[dict, dict]:
        run = self.start_agent(session, snapshot)
        proposal = self.client.event("run.proposal", run["id"])
        completed = self.client.event("run.completed", run["id"])
        self.assertEqual(completed["status"], "completed")
        self.assertEqual(proposal["base"]["id"], snapshot["id"])
        return run, proposal

    def test_capture_proposal_receipt_and_persisted_history(self) -> None:
        unsaved = ["// unsaved editor text", "fn main() {}"]
        session, snapshot = self.capture(lines=unsaved)
        run, proposal = self.complete_agent(session, snapshot)
        self.assertEqual(proposal["base"]["lines"], unsaved)
        self.assertEqual(
            proposal["replacement_lines"], ["// copper entry point", "fn main() {}"]
        )
        self.assertEqual(self.file.read_text(encoding="utf-8"), self.disk_text)

        prepared = self.client.request(
            "proposal.prepare", {"proposal_id": proposal["id"]}
        )
        self.assertEqual(prepared["status"], "applying")
        self.assertTrue(prepared["apply_token"])
        receipt = {
            "proposal_id": proposal["id"],
            "apply_token": prepared["apply_token"],
            "status": "applied",
            "observed_hash": content_hash(proposal["replacement_lines"]),
        }
        bad_receipt = dict(receipt, observed_hash="0" * 64)
        rejected = self.client.request_raw("proposal.record", bad_receipt)
        self.assertIn("error", rejected)
        self.assertEqual(
            self.client.request("proposal.get", {"proposal_id": proposal["id"]})[
                "status"
            ],
            "applying",
        )
        applied = self.client.request("proposal.record", receipt)
        self.assertEqual(applied["status"], "applied")
        duplicate = self.client.request("proposal.record", receipt)
        self.assertEqual(duplicate, applied)
        # A receipt describes an editor action; the sidecar itself writes no file.
        self.assertEqual(self.file.read_text(encoding="utf-8"), self.disk_text)

        resumed = self.client.request("session.resume", {"session_id": session["id"]})
        self.assertEqual(resumed["session"]["id"], session["id"])
        self.assertTrue(
            any(event["run_id"] == run["id"] for event in resumed["events"])
        )
        self.assertEqual(resumed["proposals"][0]["status"], "applied")
        found = self.client.request("memory.search", {"query": "copper", "limit": 10})
        self.assertTrue(
            found["events"], "durable prompt/tool history should be searchable"
        )
        self.assertTrue(
            all(event["session_id"] == session["id"] for event in found["events"])
        )

    def test_active_session_receives_acp_cancellation(self):
        session, snapshot = self.capture()
        self.client.plan.write_text(json.dumps({"observe_cancel": True}))
        run = self.client.request(
            "run.start",
            {
                "session_id": session["id"],
                "snapshot_id": snapshot["id"],
                "agent_id": "slow",
                "prompt": "Wait.",
            },
        )
        for signal in ["ready", "cancelled"]:
            deadline = time.monotonic() + TIMEOUT
            while not self.client.plan.with_suffix("." + signal).exists():
                self.assertLess(time.monotonic(), deadline, signal)
                time.sleep(0.01)
            if signal == "ready":
                self.client.request("run.cancel", {"run_id": run["id"]})

    def test_cancelled_agent_never_produces_a_late_proposal(self) -> None:
        session, snapshot = self.capture()
        run = self.start_agent(session, snapshot, delay_ms=1200)
        cancelled = self.client.request("run.cancel", {"run_id": run["id"]})
        self.assertEqual(cancelled["status"], "cancelled")
        self.assertGreater(int(cancelled["generation"]), int(run["generation"]))
        self.client.assert_no_run_result(run["id"], duration=1.6)
        resumed = self.client.request("session.resume", {"session_id": session["id"]})
        self.assertFalse(resumed["proposals"])
        self.assertTrue(
            any(
                event["kind"] == "run.cancelled" and event["run_id"] == run["id"]
                for event in resumed["events"]
            )
        )

    def test_crash_preserves_history_and_does_not_reexecute_ambiguous_work(
        self,
    ) -> None:
        session, snapshot = self.capture()
        _, proposal = self.complete_agent(session, snapshot)
        prepared = self.client.request(
            "proposal.prepare", {"proposal_id": proposal["id"]}
        )
        self.assertEqual(prepared["status"], "applying")
        active = self.start_agent(session, snapshot, delay_ms=1200)

        # SIGKILL bypasses graceful shutdown, exercising startup recovery.
        self.client.close(kill=True)
        self.client = self.start_client()
        resumed = self.client.request("session.resume", {"session_id": session["id"]})
        self.assertTrue(resumed["events"])
        recovered = self.client.request("proposal.get", {"proposal_id": proposal["id"]})
        self.assertEqual(recovered["status"], "unknown")
        self.assertIn(
            "error",
            self.client.request_raw(
                "proposal.prepare", {"proposal_id": proposal["id"]}
            ),
        )
        self.assertTrue(
            any(
                event["kind"] == "run.interrupted" and event["run_id"] == active["id"]
                for event in resumed["events"]
            ),
            "the interrupted agent run needs a durable recovery record",
        )
        self.client.assert_no_run_result(active["id"], duration=1.6)
        after = self.client.request("session.resume", {"session_id": session["id"]})
        self.assertEqual(len(after["proposals"]), 1)
        self.assertEqual(self.file.read_text(encoding="utf-8"), self.disk_text)

    def test_duplicate_request_id_cannot_repeat_or_change_a_mutation(self) -> None:
        first = self.client.request_raw(
            "session.open", {"title": "Once"}, request_id="same-id"
        )
        repeated = self.client.request_raw(
            "session.open", {"title": "Once"}, request_id="same-id"
        )
        self.assertEqual(repeated, first)
        changed = self.client.request_raw(
            "session.open", {"title": "Twice"}, request_id="same-id"
        )
        self.assertEqual(changed["error"]["code"], "request_id_reused")
        listed = self.client.request("session.list")
        self.assertEqual(len(listed["sessions"]), 1)
        self.assertEqual(listed["sessions"][0]["id"], first["result"]["id"])

    def test_acp_without_grants_has_only_the_prompt(self):
        session, snapshot = self.capture()
        self.complete_agent(session, snapshot)
        self.client.close()
        config = self.directory / "restricted.json"
        config.write_text(
            json.dumps(
                {
                    "agents": {
                        "restricted": {
                            "command": str(
                                Path(__file__).with_name("acp_agent.py").resolve()
                            ),
                            "args": ["restricted"],
                        }
                    }
                }
            )
        )
        self.client = Client(self.root, self.database, acp_config=config)
        self.addCleanup(self.client.close)
        run = self.client.request(
            "run.start",
            dict(
                session_id=session["id"],
                snapshot_id=snapshot["id"],
                agent_id="restricted",
                prompt="Just answer.",
            ),
        )
        self.assertEqual(run["actor"]["kind"], "agent")
        self.assertEqual(
            run["access"],
            {
                "role": "agent",
                "grants": {
                    "allow_read_file": False,
                    "allow_read_context": False,
                    "allow_drafts": False,
                },
            },
        )
        result = self.client.event("run.completed", run["id"])
        self.assertEqual(result["answer"], "restricted: access denied")
        child = self.client.event("acp.subagent_update", run["id"])
        self.assertEqual(child["actor"]["parent_id"], run["actor"]["id"])
        self.assertEqual(child["actor"]["name"], "Reviewer")
        self.assertEqual(child["update"]["sessionId"], "child")
        context = self.client.request("run.context", {"run_id": run["id"]})
        self.assertFalse(context["available"])
        self.assertNotIn("selection", context)

    def test_switch_agents_within_session(self) -> None:
        listing = self.client.request("agent.list")
        self.assertEqual(listing["agents"], ["echo", "review", "slow", "teammates"])
        self.assertEqual(listing["default"], "teammates")
        reviewer = listing["actors"]["review"]
        self.assertEqual(reviewer["name"], "Code Reviewer")
        self.assertTrue(uuid.UUID(reviewer["id"]).int)
        self.assertNotEqual(reviewer["id"], listing["actors"]["teammates"]["id"])
        self.assertEqual(self.client.request("hello")["acp"], listing)
        session, snapshot = self.capture()
        first, _ = self.complete_agent(session, snapshot)
        self.assertEqual(first["agent_id"], "teammates")
        run = self.client.request(
            "run.start",
            dict(
                session_id=session["id"],
                snapshot_id=snapshot["id"],
                agent_id="review",
                prompt="Review this.",
            ),
        )
        result = self.client.event("run.completed", run["id"])
        self.assertEqual(result["agent_id"], "review")
        self.assertEqual(run["access"], listing["access"]["review"])
        self.assertEqual(
            run["access"]["grants"],
            {
                "allow_read_file": True,
                "allow_read_context": True,
                "allow_drafts": False,
            },
        )
        self.assertEqual(run["actor"]["grants"], run["access"]["grants"])
        self.assertEqual(run["actor"], reviewer)
        self.assertEqual(result["actor"], reviewer)
        self.assertEqual(result["access"], run["access"])
        context = self.client.request("run.context", {"run_id": run["id"]})
        self.assertEqual(context["actor"], reviewer)
        self.assertEqual(result["answer"], "review: reviewed with 2 prior messages")
        self.assertEqual(self.file.read_text(), self.disk_text)

    def test_unknown_agent_is_an_explicit_error(self) -> None:
        session, snapshot = self.capture()
        response = self.client.request_raw(
            "run.start",
            {
                "session_id": session["id"],
                "snapshot_id": snapshot["id"],
                "prompt": "Explain this file.",
                "agent_id": "unregistered",
            },
        )
        self.assertEqual(response["error"]["code"], "unknown_agent")
        self.assertIn("unregistered", response["error"]["message"])
        resumed = self.client.request("session.resume", {"session_id": session["id"]})
        self.assertFalse(resumed["proposals"])

    def test_encoded_oversize_proposal_fails_without_losing_the_connection(
        self,
    ) -> None:
        # U+0001 is valid UTF-8 without LF/NUL, but JSON represents each byte
        # as six bytes. Each request/snapshot fits independently; a proposal
        # containing both the base and replacement cannot fit one frame.
        control_line = "\x01" * 800_000
        self.assertLess(len(control_line.encode("utf-8")), 1024 * 1024)
        encoded_lines = len(json.dumps({"lines": [control_line]}).encode("utf-8"))
        self.assertLess(encoded_lines, 8 * 1024 * 1024 - 2048)
        self.assertGreater(encoded_lines * 2, 8 * 1024 * 1024)
        session, snapshot = self.capture(
            lines=[control_line], title="JSON expansion regression"
        )
        run = self.client.request(
            "run.start",
            {
                "session_id": session["id"],
                "snapshot_id": snapshot["id"],
                "prompt": "Exercise encoded proposal admission.",
                "agent_id": "teammates",
            },
        )
        failure = self.client.event("run.failed", run["id"], timeout=20.0)
        self.assertIn("serialized proposal", failure["message"])
        self.assertIn("frame limit", failure["message"])
        self.assertEqual(self.client.request("hello")["name"], "teammates")
        resumed = self.client.request("session.resume", {"session_id": session["id"]})
        self.assertFalse(
            resumed["proposals"], "an oversized proposal must not be persisted"
        )
        self.assertTrue(
            any(
                event["kind"] == "run.failed" and event["run_id"] == run["id"]
                for event in resumed["events"]
            )
        )
        self.client.assert_no_run_result(run["id"], duration=0.1)
        self.assertEqual(self.file.read_text(encoding="utf-8"), self.disk_text)


if __name__ == "__main__":
    unittest.main(verbosity=2)
