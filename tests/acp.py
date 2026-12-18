#!/usr/bin/env python3
"""Process tests for the Teammates ACP v2 adapter; all successful turns use a local ACP agent.

Exercise the agent-client-protocol v2 connection as an independent JSON-RPC client.
Run after building: python3 tests/acp.py. TEAMMATES_BIN selects another binary.
"""

from __future__ import annotations

import json
import os
from pathlib import Path
import queue
import subprocess
import tempfile
import threading
import time
import unittest
import uuid

from parser_fixtures import rust_language, write_config


BINARY = Path(
    os.environ.get(
        "TEAMMATES_BIN", Path(__file__).resolve().parents[1] / "target/debug/teammates"
    )
).resolve()
TIMEOUT = 12.0


def validate_envelope(message: dict) -> None:
    """Check the v2 wire subset on every emitted frame, including notifications."""
    assert message.get("jsonrpc") == "2.0", message
    assert "v" not in message and "event" not in message, message
    if "error" in message:
        assert isinstance(message["error"]["code"], int), message
        assert isinstance(message["error"]["message"], str), message
    if message.get("method") == "session/update":
        params = message["params"]
        assert isinstance(params["sessionId"], str), message
        update = params["update"]
        kind = update["sessionUpdate"]
        assert kind in {
            "agent_message_chunk",
            "user_message_chunk",
            "state_update",
            "replay_complete",
            "session_info_update",
            "tool_call_update",
        }, message
        if kind.endswith("message_chunk"):
            assert update["messageId"], message
            assert update["content"]["type"] == "text", message
            assert isinstance(update["content"]["text"], str), message
        elif kind == "state_update":
            assert update["state"] in {"running", "requires_action", "idle"}
        elif kind == "tool_call_update":
            assert isinstance(update["toolCallId"], str), message
            if "status" in update:
                assert update["status"] in {
                    "pending",
                    "in_progress",
                    "completed",
                    "failed",
                    "cancelled",
                }, message
            for content in update.get("content", []):
                if content["type"] == "diff":
                    assert Path(content["changes"][0]["path"]).is_absolute(), content
                    assert content["patch"]["format"] == "git_patch", content
    if message.get("method") == "session/request_permission":
        params = message["params"]
        assert params["title"] and params["subject"]["type"] == "tool_call"
        assert params["subject"]["toolCall"]["toolCallId"], message
        assert params["options"], message
        assert all(
            option["kind"] in {"allow_once", "reject_once"}
            for option in params["options"]
        ), message
    assert message.get("method") != "fs/write_text_file", (
        "Non-atomic client writes are forbidden"
    )


class Client:
    def __init__(
        self,
        root: Path,
        db: Path,
        agent: str = "teammates",
        cwd: Path | None = None,
        treesitter_config: Path | None = None,
        socket_path: Path | None = None,
        agent_config: Path | None = None,
    ) -> None:
        environment = os.environ.copy()
        environment["TEAMMATES_ACP_CONFIG"] = str(
            agent_config or Path(__file__).with_name("agents.json").resolve()
        )
        command = [
            str(BINARY),
            "acp",
            "--db",
            str(db),
            "--root",
            str(root),
            "--agent-id",
            agent,
        ]
        if socket_path is not None:
            command[2:4] = ["--socket", str(socket_path)]
        if treesitter_config is not None:
            command.extend(["--treesitter-config", str(treesitter_config)])
        self.process = subprocess.Popen(
            command,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            encoding="utf-8",
            bufsize=1,
            env=environment,
            cwd=cwd,
        )
        self.incoming: queue.Queue = queue.Queue()
        self.pending: list[dict] = []
        self.observed: list[dict] = []
        self.errors: list[str] = []
        self.counter = 0
        self.closed = False
        self.readers = [
            threading.Thread(target=self._read, daemon=True),
            threading.Thread(target=self._stderr, daemon=True),
        ]
        for reader in self.readers:
            reader.start()

    def _read(self) -> None:
        try:
            for line in self.process.stdout:
                message = json.loads(line)
                validate_envelope(message)
                self.incoming.put(message)
        except Exception as error:
            self.incoming.put(error)
        finally:
            self.incoming.put(None)

    def _stderr(self) -> None:
        for line in self.process.stderr:
            self.errors.append(line)

    def send(self, message: dict) -> None:
        self.process.stdin.write(json.dumps(message, separators=(",", ":")) + "\n")
        self.process.stdin.flush()

    def start(self, method: str, params: dict) -> int:
        self.counter += 1
        self.send(
            {"jsonrpc": "2.0", "id": self.counter, "method": method, "params": params}
        )
        return self.counter

    def notification(self, method: str, params: dict) -> None:
        self.send({"jsonrpc": "2.0", "method": method, "params": params})

    def wait(self, predicate, timeout: float = TIMEOUT) -> dict:
        for index, message in enumerate(self.pending):
            if predicate(message):
                return self.pending.pop(index)
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            try:
                message = self.incoming.get(
                    timeout=max(0.001, deadline - time.monotonic())
                )
            except queue.Empty as error:
                raise TimeoutError(
                    "ACP response timed out\n" + "".join(self.errors[-20:])
                ) from error
            if not isinstance(message, dict):
                raise AssertionError(
                    f"ACP process stopped: {message!r}\n{''.join(self.errors[-20:])}"
                )
            self.observed.append(message)
            if predicate(message):
                return message
            self.pending.append(message)
        raise TimeoutError("ACP response timed out")

    def response(self, identifier: int) -> dict:
        return self.wait(lambda m: m.get("id") == identifier and "method" not in m)

    def request(self, method: str, params: dict) -> dict:
        message = self.response(self.start(method, params))
        if "error" in message:
            raise AssertionError(f"{method}: {message['error']}")
        return message["result"]

    def initialize(self, can_read: bool = False) -> dict:
        return self.request(
            "initialize",
            {
                "protocolVersion": 2,
                "info": {"name": "test-client", "version": "1"},
                "capabilities": {"_meta": {"teammates/read_text_file": can_read}},
            },
        )

    def new_session(self, root: Path) -> str:
        return self.request("session/new", {"cwd": str(root), "mcpServers": []})[
            "sessionId"
        ]

    def idle(self, session: str) -> dict:
        def complete(message):
            if (
                message.get("method") != "session/update"
                or message["params"]["sessionId"] != session
            ):
                return False
            update = message["params"]["update"]
            return update.get("state") == "idle" and "stopReason" in update

        return self.wait(complete)["params"]["update"]

    def finish(self, session: str, turn: int) -> dict:
        response = self.response(turn)
        assert set(response["result"]) == {"messageId"}, response
        idle = self.idle(session)
        assert any(
            m.get("params", {}).get("update", {}).get("messageId")
            == response["result"]["messageId"]
            for m in self.observed
        )
        return idle

    def permission(self) -> dict:
        return self.wait(lambda m: m.get("method") == "session/request_permission")

    def decide(self, permission: dict, option: str) -> None:
        self.send(
            {
                "jsonrpc": "2.0",
                "id": permission["id"],
                "result": {"outcome": {"outcome": "selected", "optionId": option}},
            }
        )

    def close(self) -> None:
        if self.closed:
            return
        self.closed = True
        try:
            self.process.stdin.close()
            self.process.wait(timeout=8)
        except (OSError, subprocess.TimeoutExpired):
            self.process.kill()
            self.process.wait(timeout=3)
        for reader in self.readers:
            reader.join(timeout=1)
        for stream in (self.process.stdout, self.process.stderr):
            stream.close()


class AcpTests(unittest.TestCase):
    def setUp(self) -> None:
        self.temp = tempfile.TemporaryDirectory(prefix="teammates-acp-")
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name).resolve()
        self.db = self.root / "state.sqlite3"
        self.client = self.connect()

    def connect(self, agent: str = "teammates") -> Client:
        client = Client(self.root, self.db, agent)
        self.addCleanup(client.close)
        return client

    def document(self, text: str = "before\n") -> dict:
        return self.client.request(
            "_teammates/document.open",
            {"path": "source.rs", "text": text, "op_id": str(uuid.uuid4())},
        )

    def prompt(self, session: str, document: dict, **options) -> int:
        meta = {"document_id": document["document_id"]}
        meta.update(options)
        return self.client.start(
            "session/prompt",
            {
                "sessionId": session,
                "prompt": [{"type": "text", "text": "Replace the captured document."}],
                "_meta": {"teammates": meta},
            },
        )

    def test_initialization_errors_and_capabilities(self) -> None:
        error = self.client.response(
            self.client.start("session/new", {"cwd": str(self.root), "mcpServers": []})
        )
        self.assertEqual(error["error"]["code"], -32600)
        capabilities = self.client.initialize()
        self.assertEqual(capabilities["protocolVersion"], 2)
        self.assertEqual(capabilities["info"]["name"], "teammates")
        self.assertIn(
            "embeddedContext", capabilities["capabilities"]["session"]["prompt"]
        )
        self.assertEqual(
            capabilities["capabilities"]["_meta"]["teammates/editorAccess"],
            {
                "role": "human",
                "grants": {
                    "allow_read_file": True,
                    "allow_read_context": True,
                    "allow_drafts": True,
                },
            },
        )
        self.assertFalse(capabilities["capabilities"]["_meta"]["teammates/externalMcp"])
        unknown = self.client.response(self.client.start("not/a/method", {}))
        self.assertEqual(unknown["error"]["code"], -32601)
        external = self.client.response(
            self.client.start(
                "session/new",
                {
                    "cwd": str(self.root),
                    "mcpServers": [
                        {
                            "type": "stdio",
                            "name": "unapproved",
                            "command": "/bin/false",
                            "args": [],
                            "env": [],
                        }
                    ],
                },
            )
        )
        self.assertEqual(external["error"]["code"], -32602)
        self.assertIn("MCP", external["error"]["message"])

    def test_v2_negotiation(self) -> None:
        def initialize(version):
            return self.client.response(
                self.client.start(
                    "initialize",
                    {
                        "protocolVersion": version,
                        "info": {"name": "client", "version": "1"},
                        "capabilities": {},
                    },
                )
            )

        self.assertEqual(initialize(65536)["error"]["code"], -32602)
        rejected = initialize(1)["error"]
        self.assertEqual(rejected["code"], -32022)
        self.assertEqual(rejected["data"], {"requested": 1, "supported": [2]})
        self.assertEqual(initialize(3)["result"]["protocolVersion"], 2)
        self.client.initialize()
        self.assertEqual(self.client.request("session/list", {}), {"sessions": []})
        self.assertEqual(initialize(2)["error"]["code"], -32600)
        self.assertEqual(
            self.client.response(self.client.start("session/load", {}))["error"][
                "code"
            ],
            -32601,
        )

    def test_keyed_prompt_survives_close_and_restart(self) -> None:
        self.client.initialize()
        session = self.client.new_session(self.root)
        params = {
            "sessionId": session,
            "idempotencyKey": str(uuid.uuid4()),
            "prompt": [{"type": "text", "text": "Please review."}],
            "_meta": {"teammates": {"document_id": self.document()["document_id"]}},
        }
        invalid = self.client.start("session/prompt", {**params, "idempotencyKey": ""})
        self.assertEqual(self.client.response(invalid)["error"]["code"], -32602)
        first = self.client.start("session/prompt", params)
        second = self.client.start("session/prompt", params)
        accepted = self.client.response(first)["result"]
        self.assertTrue(accepted["messageId"])
        self.assertEqual(self.client.response(second)["result"], accepted)
        self.client.decide(self.client.permission(), "reject-once")
        self.assertEqual(self.client.idle(session)["stopReason"], "end_turn")
        self.assertEqual(self.client.request("session/prompt", params), accepted)
        self.assertEqual(
            self.client.request("session/close", {"sessionId": session}), {}
        )
        self.assertEqual(
            self.client.request("session/close", {"sessionId": session}), {}
        )
        inactive = self.client.start("session/prompt", params)
        self.assertEqual(self.client.response(inactive)["error"]["code"], -32002)
        self.client.close()
        self.client = self.connect()
        self.client.initialize()
        listed = self.client.request("session/list", {"cwd": str(self.root)})[
            "sessions"
        ]
        self.assertEqual([item["sessionId"] for item in listed], [session])
        self.client.request(
            "session/resume",
            {
                "sessionId": session,
                "cwd": str(self.root),
                "replayFrom": {"type": "start"},
            },
        )
        updates = [
            m["params"]["update"]
            for m in self.client.observed
            if m.get("method") == "session/update"
        ]
        self.assertEqual(
            [
                u["messageId"]
                for u in updates
                if u["sessionUpdate"] == "user_message_chunk"
            ],
            [accepted["messageId"]],
        )
        self.assertEqual(
            [u["sessionUpdate"] for u in updates[-3:]],
            ["replay_complete", "session_info_update", "state_update"],
        )
        self.assertEqual(self.client.request("session/prompt", params), accepted)
        self.assertFalse(
            any(
                m.get("method") == "session/request_permission"
                for m in self.client.observed
            )
        )

    def test_close_cancels_permission_and_pending_prompts(self) -> None:
        self.client.initialize()
        session = self.client.new_session(self.root)
        document = self.document()
        active = self.prompt(session, document)
        self.assertTrue(self.client.response(active)["result"]["messageId"])
        permission = self.client.permission()
        held = self.prompt(session, document)
        withdrawn = self.prompt(session, document)
        self.client.notification("$/cancel_request", {"requestId": withdrawn})
        self.assertEqual(self.client.response(withdrawn)["error"]["code"], -32800)
        self.client.request("session/close", {"sessionId": session})
        self.assertEqual(self.client.response(held)["error"]["code"], -32800)
        cancel = self.client.wait(lambda m: m.get("method") == "$/cancel_request")
        self.assertEqual(cancel["params"]["requestId"], permission["id"])
        self.assertEqual(self.client.idle(session)["stopReason"], "cancelled")
        self.assertEqual(self.client.observed[-1]["result"], {})

    def test_held_prompt_runs_after_review(self) -> None:
        self.client.initialize()
        session = self.client.new_session(self.root)
        document = self.document()
        first = self.prompt(session, document)
        permission = self.client.permission()
        second = self.prompt(session, document, agent_id="review")
        self.client.decide(permission, "reject-once")
        self.assertEqual(self.client.finish(session, first)["stopReason"], "end_turn")
        self.assertEqual(self.client.finish(session, second)["stopReason"], "end_turn")
        updates = [
            m["params"]["update"]
            for m in self.client.observed
            if m.get("method") == "session/update"
        ]
        self.assertEqual(
            [u["state"] for u in updates if u.get("state")],
            [
                "idle",
                "running",
                "requires_action",
                "running",
                "idle",
                "running",
                "idle",
            ],
        )
        answers = [
            u["content"]["text"]
            for u in updates
            if u["sessionUpdate"] == "agent_message_chunk"
        ]
        self.assertEqual(
            answers,
            [
                "edit: Prepared a replacement for review.",
                "review: reviewed with 2 prior messages",
            ],
        )

    def test_sdk_retry_and_invalid_attachment(self) -> None:
        self.client.initialize()
        request = {
            "jsonrpc": "2.0",
            "id": "session-retry",
            "method": "session/new",
            "params": {"cwd": str(self.root), "mcpServers": []},
        }
        self.client.send(request)
        first = self.client.response(request["id"])
        self.client.send(request)
        self.assertEqual(self.client.response(request["id"]), first)
        self.client.send({**request, "method": "_teammates/session.list"})
        conflict = self.client.response(request["id"])
        self.assertEqual(conflict["error"]["code"], -32600)
        session = first["result"]["sessionId"]
        turn = self.client.start(
            "session/prompt",
            {
                "sessionId": session,
                "prompt": [
                    {"type": "text", "text": "Review this."},
                    {
                        "type": "resource",
                        "resource": {
                            "uri": (self.root / "binary").as_uri(),
                            "blob": "AA==",
                        },
                    },
                ],
            },
        )
        self.assertEqual(self.client.response(turn)["error"]["code"], -32602)
        sessions = self.client.request("_teammates/session.list", {})["sessions"]
        self.assertEqual([s["id"] for s in sessions], [session])

    def test_relative_and_symlink_roots_accept_the_canonical_cwd(self) -> None:
        self.client.close()
        alias = self.root / "project-link"
        alias.symlink_to(self.root, target_is_directory=True)
        for configured in (Path("."), alias):
            with self.subTest(root=str(configured)):
                client = Client(configured, self.db, cwd=self.root)
                self.addCleanup(client.close)
                client.initialize()
                session = client.new_session(self.root)
                self.assertIsInstance(session, str)
                self.assertEqual(
                    client.request(
                        "session/resume",
                        {"sessionId": session, "cwd": str(self.root), "mcpServers": []},
                    ),
                    {},
                )
                client.close()

    def test_treesitter_config_is_forwarded_to_the_owner(self) -> None:
        self.client.close()
        config = write_config(self.root / "treesitter.json", [rust_language()])
        # A relative config path must keep its meaning in the spawned owner.
        self.client = Client(
            Path("."), self.db, cwd=self.root, treesitter_config=Path(config.name)
        )
        self.addCleanup(self.client.close)
        self.client.initialize()
        document = self.document("fn configured() {}\n")
        result = self.client.request(
            "_teammates/semantic.symbols", {"document_id": document["document_id"]}
        )
        parsed = result["documents"][0]
        self.assertEqual(parsed["index_status"], "ready")
        self.assertEqual(parsed["language"], "rust")
        self.assertEqual(
            [item["name"] for item in parsed["occurrences"]], ["configured"]
        )

    def test_confirmed_tools_do_not_approve_the_final_edit(self) -> None:
        self.client.close()
        config = self.root / "agents.json"
        config.write_text(
            json.dumps(
                {
                    "agents": {
                        "teammates": {
                            "command": str(
                                Path(__file__).with_name("acp_agent.py").resolve()
                            ),
                            "args": ["edit"],
                            "tool_permissions": {},
                        }
                    }
                }
            )
        )
        self.client = Client(self.root, self.db, agent_config=config)
        self.addCleanup(self.client.close)
        self.client.initialize()
        document = self.document()
        session = self.client.new_session(self.root)
        turn = self.prompt(session, document)
        for operation in ("read_context", "read_file", "propose_edit"):
            request = self.client.permission()
            self.assertEqual(
                request["params"]["subject"]["toolCall"]["rawInput"]["tool"], operation
            )
            self.client.decide(request, "allow-once")
        review = self.client.permission()
        self.assertIn(
            "+after\n",
            review["params"]["subject"]["toolCall"]["content"][0]["patch"]["text"],
        )
        self.client.decide(review, "reject-once")
        self.assertEqual(self.client.finish(session, turn)["stopReason"], "end_turn")
        self.assertEqual(
            self.client.request(
                "_teammates/document.read", {"document_id": document["document_id"]}
            )["text"],
            "before\n",
        )

    def test_review_permission_applies_only_to_canonical_document(self) -> None:
        self.client.initialize()
        (self.root / "source.rs").write_text("disk version\n")
        document = self.document()
        session = self.client.new_session(self.root)
        turn = self.prompt(session, document)
        permission = self.client.permission()
        diff = permission["params"]["subject"]["toolCall"]["content"][0]
        self.assertIn("-before\n+after\n", diff["patch"]["text"])
        unchanged = self.client.request(
            "_teammates/document.read", {"document_id": document["document_id"]}
        )
        self.assertEqual(unchanged["text"], "before\n")
        self.client.decide(permission, "allow-once")
        result = self.client.finish(session, turn)
        self.assertEqual(result["stopReason"], "end_turn")
        access = result["_meta"]["teammates"]["access"]
        self.assertEqual(
            access,
            permission["params"]["subject"]["toolCall"]["_meta"]["teammates"]["access"],
        )
        self.assertEqual(access["role"], "agent")
        self.assertTrue(access["grants"]["allow_drafts"])
        actor = result["_meta"]["teammates"]["actor"]
        self.assertEqual(actor["name"], "teammates")
        self.assertTrue(uuid.UUID(actor["id"]).int)
        self.assertEqual(
            permission["params"]["subject"]["toolCall"]["_meta"]["teammates"]["actor"],
            actor,
        )
        updated = self.client.request(
            "_teammates/document.read", {"document_id": document["document_id"]}
        )
        self.assertEqual(updated["text"], "after\n")
        self.assertEqual((self.root / "source.rs").read_text(), "disk version\n")

    def test_prompt_metadata_cannot_elevate_the_selected_agent(self) -> None:
        capabilities = self.client.initialize()
        editor = capabilities["capabilities"]["_meta"]["teammates/editorAccess"]
        session = self.client.new_session(self.root)
        turn = self.prompt(session, self.document(), agent_id="review", access=editor)
        result = self.client.finish(session, turn)["_meta"]["teammates"]
        self.assertEqual(result["actor"]["name"], "Code Reviewer")
        self.assertEqual(
            result["access"],
            {
                "role": "agent",
                "grants": {
                    "allow_read_file": True,
                    "allow_read_context": True,
                    "allow_drafts": False,
                },
            },
        )

    def test_stale_permission_cannot_overwrite_concurrent_edit(self) -> None:
        self.client.initialize()
        document = self.document()
        session = self.client.new_session(self.root)
        turn = self.prompt(session, document)
        permission = self.client.permission()
        self.client.request(
            "_teammates/document.edit",
            {
                "document_id": document["document_id"],
                "base_version": document["version"],
                "edits": [{"start": 0, "end": len("before\n"), "text": "concurrent\n"}],
                "op_id": str(uuid.uuid4()),
            },
        )
        self.client.decide(permission, "allow-once")
        response = self.client.finish(session, turn)
        self.assertEqual(response["stopReason"], "error")
        self.assertIn("error", response)
        self.assertRegex(response["error"]["message"], "stale|changed|match")
        current = self.client.request(
            "_teammates/document.read", {"document_id": document["document_id"]}
        )
        self.assertEqual(current["text"], "concurrent\n")

    def test_client_file_reads_unsaved_content_and_never_writes(self) -> None:
        self.client.initialize(can_read=True)
        session = self.client.new_session(self.root)
        path = self.root / "external.txt"
        path.write_text("disk\n")
        turn = self.client.start(
            "session/prompt",
            {
                "sessionId": session,
                "prompt": [
                    {"type": "text", "text": "Prepare a change."},
                    {
                        "type": "resource_link",
                        "name": "external.txt",
                        "uri": path.as_uri(),
                    },
                ],
            },
        )
        read = self.client.wait(
            lambda m: m.get("method") == "_teammates/read_text_file"
        )
        self.assertEqual(read["params"]["path"], str(path))
        self.client.send(
            {
                "jsonrpc": "2.0",
                "id": read["id"],
                "result": {"content": "unsaved editor content\n"},
            }
        )
        permission = self.client.permission()
        self.assertIn(
            "-unsaved editor content\n",
            permission["params"]["subject"]["toolCall"]["content"][0]["patch"]["text"],
        )
        self.client.decide(permission, "allow-once")
        self.assertEqual(self.client.finish(session, turn)["stopReason"], "end_turn")
        self.assertEqual(path.read_text(), "disk\n")
        self.assertTrue(
            any(
                m.get("params", {})
                .get("update", {})
                .get("rawOutput", {})
                .get("applied")
                is False
                for m in self.client.observed
            )
        )

    def test_cancel_delayed_run_and_pending_permission(self) -> None:
        self.client.initialize()
        document = self.document()
        session = self.client.new_session(self.root)
        turn = self.prompt(session, document, agent_id="slow")
        time.sleep(0.15)
        self.client.notification("session/cancel", {"sessionId": session})
        self.assertEqual(self.client.finish(session, turn)["stopReason"], "cancelled")
        turn = self.prompt(session, document)
        permission = self.client.permission()
        self.client.notification("session/cancel", {"sessionId": session})
        self.client.send(
            {
                "jsonrpc": "2.0",
                "id": permission["id"],
                "result": {"outcome": {"outcome": "cancelled"}},
            }
        )
        self.assertEqual(self.client.finish(session, turn)["stopReason"], "cancelled")
        current = self.client.request(
            "_teammates/document.read", {"document_id": document["document_id"]}
        )
        self.assertEqual(current["text"], "before\n")

    def test_restart_resume_replays_history_without_reexecuting(self) -> None:
        self.client.initialize()
        document = self.document()
        session = self.client.new_session(self.root)
        # Seven conversation events per agent turn put the fifteenth turn's
        # read_buffer call at the end of page one and its result on page two.
        for _ in range(15):
            turn = self.prompt(session, document)
            self.client.decide(self.client.permission(), "reject-once")
            self.assertEqual(
                self.client.finish(session, turn)["stopReason"], "end_turn"
            )
        short_session = self.client.new_session(self.root)
        self.client.close()
        self.client = self.connect()
        self.client.initialize()
        load = self.client.start(
            "session/resume",
            {
                "sessionId": session,
                "cwd": str(self.root),
                "mcpServers": [],
                "replayFrom": {"type": "start"},
            },
        )
        short_load = self.client.start(
            "session/resume",
            {"sessionId": short_session, "cwd": str(self.root), "mcpServers": []},
        )
        self.assertEqual(self.client.response(load)["result"], {})
        self.assertEqual(self.client.response(short_load)["result"], {})
        updates = [
            m["params"]["update"]
            for m in self.client.observed
            if m.get("method") == "session/update"
            and m["params"]["sessionId"] == session
        ]
        self.assertEqual(
            sum(u["sessionUpdate"] == "user_message_chunk" for u in updates), 15
        )
        self.assertEqual(
            sum(u["sessionUpdate"] == "agent_message_chunk" for u in updates), 15
        )
        calls = {
            u["toolCallId"]
            for u in updates
            if u["sessionUpdate"] == "tool_call_update"
            and u.get("status") == "in_progress"
            and ":tool:" in u["toolCallId"]
        }
        results = {
            u["toolCallId"]
            for u in updates
            if u["sessionUpdate"] == "tool_call_update"
            and u.get("status") == "completed"
            and ":tool:" in u["toolCallId"]
        }
        self.assertEqual(len(calls), 30)
        self.assertEqual(calls, results)
        self.assertFalse(
            any(
                m.get("method") == "session/request_permission"
                for m in self.client.observed
            )
        )
        current = self.client.request(
            "_teammates/document.read", {"document_id": document["document_id"]}
        )
        self.assertEqual(current["text"], "before\n")

    def test_unknown_agent_is_explicit(self) -> None:
        self.client.close()
        self.client = self.connect(agent="unregistered")
        self.client.initialize()
        session = self.client.new_session(self.root)
        turn = self.client.start(
            "session/prompt",
            {
                "sessionId": session,
                "prompt": [
                    {"type": "text", "text": "Improve this."},
                    {
                        "type": "resource",
                        "resource": {
                            "uri": (self.root / "source.rs").as_uri(),
                            "text": "fn main() {}\n",
                        },
                    },
                ],
            },
        )
        response = self.client.response(turn)
        self.assertEqual(response["error"]["code"], -32000)
        self.assertIn("unregistered", response["error"]["message"])


if __name__ == "__main__":
    unittest.main(verbosity=2)
