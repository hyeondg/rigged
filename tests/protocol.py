#!/usr/bin/env python3
"""Black-box tests for the real Rigged JSONL service; no model API is called.

Build the sidecar first, then run ``python3 tests/protocol.py``. Set
RIGGED_BIN to exercise another built executable. Every child has
an isolated registry of ACP test processes.
"""

from __future__ import annotations

import hashlib
import json
import os
from pathlib import Path
import queue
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
        agents_config: Path | None = None,
    ) -> None:
        environment = os.environ.copy()
        environment["RIGGED_ACP_CONFIG"] = str(
            agents_config or Path(__file__).with_name("agents.json").resolve()
        )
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
