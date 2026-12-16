#!/usr/bin/env python3
"""Black-box tests for the real Rigged JSONL service; only loopback model fixtures are used.

Build the sidecar first, then run ``python3 tests/protocol.py``. Set
RIGGED_BIN to exercise another built executable. Each child uses an isolated agent configuration.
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
import tempfile
import threading
import time
import unittest


REPOSITORY = Path(__file__).resolve().parents[1]
BINARY = Path(
    os.environ.get("RIGGED_BIN", REPOSITORY / "target/debug/rigged")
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
        native_config: Path | None = None,
    ) -> None:
        environment = os.environ.copy()
        environment["RIGGED_ACP_CONFIG"] = str(
            Path(__file__).with_name("agents.json").resolve()
        )
        environment.pop("RIGGED_NATIVE_CONFIG", None)
        if native_config is not None:
            environment.pop("RIGGED_ACP_CONFIG")
            environment["HOME"] = str(root)
            environment["RIGGED_NATIVE_CONFIG"] = str(native_config)
            environment["RIGGED_TEST_KEY"] = "private-fixture-key"
        self.plan = database.with_suffix(".fixture.json")
        environment["RIGGED_FIXTURE_PLAN"] = str(self.plan)
        command = [str(BINARY), "serve", "--db", str(database), "--root", str(root)]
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
                f"timed out waiting for Rigged\n{self._diagnostics()}"
            ) from error
        if kind != "message":
            raise AssertionError(
                f"Rigged output ended unexpectedly ({kind}: {value!r}); "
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
                    f"expected Rigged response did not arrive\n{self._diagnostics()}"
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
                f"cannot write to Rigged\n{self._diagnostics()}"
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


class NativeTeammateTests(unittest.TestCase):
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
            "api_key_env": "RIGGED_TEST_KEY",
            "instructions": "Review edits.",
        }
        self.config = self.root / "profiles.json"
        self.config.write_text(
            json.dumps(
                {
                    "profiles": {
                        "review": dict(profile, allow_drafts=True),
                        "reader": profile,
                    }
                }
            )
        )
        self.connect()
        self.document = self.client.request(
            "document.open", {"op_id": "open", "path": "demo.rs", "text": "pinned\n"}
        )
        self.file = self.document["document_id"]
        self.start = dict(
            op_id="start",
            actor_id="native:review",
            thread_id=self.client.request("thread.read")["thread_id"],
            version=self.document["version"],
            file_id=self.file,
            prompt="Review the latest edit.",
        )
        self.read = self.call("r", "read_file", file_id=self.file)
        self.memory = self.call("m", "memory_for_file", file_id=self.file)

    def connect(self):
        self.client = Client(self.root, self.root / "state", native_config=self.config)
        self.addCleanup(self.client.close)
        self.assertIn("native_teammates", self.client.request("hello")["capabilities"])
        self.assertEqual(self.client.request("agent.list")["agents"], [])

    def call(self, identifier, name, **arguments):
        return {
            "id": identifier,
            "type": "function",
            "function": {"name": name, "arguments": json.dumps(arguments)},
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

    def respond(self, *calls):
        message = {"role": "assistant", "content": "Review complete."}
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

    def test_paired_reads_durable_draft_and_human_commit(self):
        actors = self.client.request("actor.list")
        self.assertNotIn("api_key", json.dumps(actors))
        self.begin()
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
        self.assertEqual(
            self.client.request("document.read", dict(document_id=self.file))["text"],
            "pinned\n",
        )
        self.client.close()
        self.connect()
        self.assertEqual(self.events(), events)
        self.assertEqual(self.client.request("agent.start", self.start), self.handle)
        self.assertEqual(
            self.client.request_raw("proposal.prepare", dict(proposal_id=proposal))[
                "error"
            ]["code"],
            "permission_denied",
        )
        args = dict(
            op_id="approve",
            proposal_id=proposal,
            document_id=self.file,
            expected_version=self.start["version"],
        )
        committed = self.client.request("proposal.commit", args)
        self.assertEqual(committed["document"]["text"], "fixed\n")
        self.assertEqual(self.client.request("proposal.commit", args), committed)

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
            "thread.fork", dict(op_id="fork", version=self.start["version"])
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
            handle, verification_id=verified["verification_id"], op_id="integrate"
        )

    def test_native_review_survives_rename_restart_rollback_and_recall(self):
        draft = self.prepare_draft()
        self.client.request(
            "document.rename",
            dict(
                op_id="rename",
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
                "integration.commit", dict(command, verification_id="fake")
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
                "integration.commit", dict(command, op_id="duplicate")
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
        self.assertEqual(citation["actor"]["kind"], "ai_agent")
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
                op_id="after",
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
                op_id="concurrent",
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
            "thread.fork", dict(op_id="fork", version=self.start["version"])
        )
        self.begin(thread_id=child["thread_id"], version=child["version"])
        self.receive()
        self.respond(self.read)
        self.respond(self.draft(self.results()["r"]["receipt_id"]))
        proposal = self.results()["d"]["proposal_id"]
        self.respond()
        self.assertEqual(self.finish()["draft"]["thread_id"], child["thread_id"])
        args = dict(
            op_id="wrong-target",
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
        self.assertEqual(self.events()[-1]["payload"]["message"], "provider_error")

    def test_cancel_with_outstanding_model_request(self):
        self.begin()
        self.receive()
        self.respond(self.read)
        reads = self.results()
        cancel = dict(self.scope, generation="0", op_id="stop")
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
                op_id="edit",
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
            "thread.fork", dict(op_id="fork", version=self.start["version"])
        )
        self.begin(
            thread_id=child["thread_id"],
            version=child["version"],
            actor_id="native:reader",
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
        self.begin(op_id="interrupt")
        self.receive()
        self.client.close(kill=True)
        self.connect()
        self.assertEqual(
            self.client.request("agent.get", self.scope)["status"], "interrupted"
        )
        self.assertEqual(
            self.client.request("agent.start", dict(self.start, op_id="interrupt")),
            self.handle,
        )
        self.assertEqual(self.events()[-1]["kind"], "run.interrupted")


class ProtocolTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        if not BINARY.is_file():
            raise RuntimeError(
                f"Rigged executable not found at {BINARY}; run cargo build first or set RIGGED_BIN"
            )

    def setUp(self) -> None:
        self.temporary = tempfile.TemporaryDirectory(prefix="rigged-protocol-")
        self.addCleanup(self.temporary.cleanup)
        self.directory = Path(self.temporary.name)
        self.root = self.directory / "project"
        (self.root / "src").mkdir(parents=True)
        self.file = self.root / "src/main.rs"
        self.disk_text = "fn main() {}\n"
        self.file.write_text(self.disk_text, encoding="utf-8")
        self.database = self.directory / "state" / "rigged.sqlite3"
        self.client = self.start_client()

    def start_client(self) -> Client:
        client = Client(self.root, self.database)
        self.addCleanup(client.close)
        hello = client.request("hello")
        self.assertEqual(hello["name"], "rigged")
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
                "agent_id": "slow" if delay_ms else "rigged",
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

    def test_switch_agents_within_session(self) -> None:
        listing = self.client.request("agent.list")
        self.assertEqual(
            listing,
            {"agents": ["echo", "review", "rigged", "slow"], "default": "rigged"},
        )
        self.assertEqual(self.client.request("hello")["acp"], listing)
        session, snapshot = self.capture()
        first, _ = self.complete_agent(session, snapshot)
        self.assertEqual(first["agent_id"], "rigged")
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
                "agent_id": "rigged",
            },
        )
        failure = self.client.event("run.failed", run["id"], timeout=20.0)
        self.assertIn("serialized proposal", failure["message"])
        self.assertIn("frame limit", failure["message"])
        self.assertEqual(self.client.request("hello")["name"], "rigged")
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
