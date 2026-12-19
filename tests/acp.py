#!/usr/bin/env python3
"""Process tests for the ACP v2 provider and Rig session endpoints.

Exercise the agent-client-protocol v2 connection as an independent JSON-RPC client.
Run after building: python3 tests/acp.py. TEAMMATES_BIN selects another binary.
"""

from __future__ import annotations

import json
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import os
from pathlib import Path
import queue
import subprocess
import sqlite3
import sys
import tempfile
import threading
import time
import unittest
import uuid

from parser_fixtures import RUST_QUERY, rust_language, write_config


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
            "agent_message",
            "user_message",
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
        *,
        endpoint: list[str],
        agent_config: Path | None = None,
    ) -> None:
        environment = os.environ.copy()
        environment["TEAMMATES_ACP_CONFIG"] = str(
            agent_config or Path(__file__).with_name("agents.json").resolve()
        )
        self.process = subprocess.Popen(
            [str(BINARY), *endpoint],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            encoding="utf-8",
            bufsize=1,
            env=environment,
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


class ProviderTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name).resolve()
        self.db = self.root / "provider.sqlite"
        self.journal = str(uuid.uuid4())
        self.client = self.connect()
        self.attached = self.attach()

    def connect(self, delegated=False, *, options=()):
        command = ["provider", "--db", str(self.db), "--root", str(self.root), *options]
        if delegated:
            command.append("--delegated")
        client = Client(agent_config=self.root / "absent.json", endpoint=command)
        self.addCleanup(client.close)
        result = client.request(
            "initialize",
            {
                "protocolVersion": 2,
                "info": {"name": "test", "version": "1"},
                "capabilities": {
                    "_meta": {
                        "teammates/workspace": {
                            "version": 1,
                            "notifications": ["workspace.available"],
                        }
                    }
                },
            },
        )
        self.assertNotIn("session", result["capabilities"])
        self.meta = result["capabilities"]["_meta"]
        return client

    def attach(self, **params):
        return self.call("workspace.attach", client_instance_id=self.journal, **params)

    def call(self, name, /, **params):
        return self.client.request("_teammates/" + name, params)

    def denied(self, name, **params):
        reply = self.client.response(self.client.start("_teammates/" + name, params))
        self.assertIn("error", reply)
        return reply["error"]

    def test_private_methods_cannot_be_forwarded(self):
        self.assertEqual(
            set(self.meta),
            {
                "teammates/workspace",
                "teammates/thread",
                "teammates/candidate",
                "teammates/memory",
                "teammates/context",
                "teammates/treesitter",
                "teammates/lsp",
            },
        )
        supported = {name for group in self.meta.values() for name in group["methods"]}
        self.assertEqual(
            supported,
            set(
                """
            workspace.attach workspace.status workspace.subscribe workspace.page workspace.changes
            document.read document.list document.open document.rename document.retire
            document.edit document.edit_local document.replace document.undo document.redo
            document.capture source.revoke annotation.create annotation.list annotation.read
            annotation.resolve annotation.reply annotation.rebind annotation.set_status
            thread.read thread.list thread.history thread.ancestry thread.children thread.fork worktree.list
            integration.list integration.prepare integration.get integration.resolve integration.verify integration.commit integration.reject
            candidate.read candidate.seal candidate.commit candidate.reject
            memory.for_file memory.for_thread memory.related
            context.selection context.page context.read
            treesitter.status treesitter.symbols treesitter.references treesitter.enclosing
            lsp.status lsp.definition lsp.declaration lsp.type_definition lsp.implementation
            lsp.references lsp.hover lsp.symbols lsp.code_lenses
        """.split()
            ),
        )
        self.assertTrue(all(group["version"] == 1 for group in self.meta.values()))
        self.assertNotIn("acp", self.attached)
        workspace_methods = (
            Path(__file__).with_name("v1-methods.txt").read_text().splitlines()
        )
        for name in workspace_methods + [
            "jobs.submit",
            "jobs.attach",
            "jobs.decide",
            "event",
            "workspace.available",
            "thread.available",
            "candidate.stage",
            "lsp.request",
            "lsp.execute_command",
            "treesitter.query",
            "source.read",
            "bad",
        ]:
            if name not in supported:
                self.assertEqual(self.denied(name)["code"], -32601, name)
        for method in [
            "session/new",
            "session/prompt",
            "session/cancel",
            "_other/document.read",
        ]:
            self.assertEqual(
                self.client.response(self.client.start(method, {}))["error"]["code"],
                -32601,
            )
        self.denied("workspace.status", role="human")
        self.denied("workspace.status", thread_id=str(uuid.uuid4()))
        self.denied("workspace.attach", client_instance_id=self.journal)

    def test_evidence_is_pinned_to_the_attached_thread(self):
        first = self.call(
            "document.open",
            path="first.rs",
            text="fn one() {}",
            op_id=str(uuid.uuid4()),
        )
        second = self.call(
            "document.open",
            path="second.rs",
            text="fn two() {}",
            op_id=str(uuid.uuid4()),
        )
        file = first["document_id"]
        note = self.call(
            "annotation.create",
            document_id=file,
            frontiers=second["frontiers"],
            start=3,
            end=6,
            body="uniquequartz",
            op_id=str(uuid.uuid4()),
        )
        frontiers = note["frontiers"]
        seed = dict(document_id=file, frontiers=frontiers, start=3, end=6)
        context = self.call("context.selection", **seed)
        self.assertEqual(context["root"]["text"], "one")
        self.assertEqual(context["coverage"]["lsp"], "unconfigured")
        self.assertEqual(
            self.call("treesitter.status", document_id=file, frontiers=frontiers)[
                "index_status"
            ],
            "unconfigured",
        )
        self.assertEqual(
            self.call("lsp.hover", **seed)["coverage"]["lsp"], "unconfigured"
        )
        self.assertEqual(
            self.call("context.page", context=context["context"], offset=0)["total"], 1
        )
        self.assertEqual(
            self.call(
                "context.read",
                context=context["context"],
                annotation_id=note["annotation_id"],
            )["body"],
            "uniquequartz",
        )
        self.assertEqual(
            self.call(
                "context.selection",
                annotation_id=note["annotation_id"],
                frontiers=frontiers,
            )["root"]["text"],
            "one",
        )
        self.denied(
            "context.page",
            context=context["context"],
            frontiers=first["frontiers"],
            offset=0,
        )
        self.denied("memory.for_file", file_id=file)
        self.denied(
            "memory.for_thread", frontiers=frontiers, threads=[], scope="selected"
        )
        page = self.call("memory.for_thread", frontiers=frontiers, limit=1)
        self.assertFalse(page["done"])
        self.denied("memory.for_thread", frontiers=frontiers, offset=page["next"])
        continuation = dict(
            frontiers=frontiers,
            limit=1,
            offset=page["next"],
            index_revision=page["index_revision"],
        )
        self.denied("memory.for_thread", **{**continuation, "limit": 2})
        self.assertTrue(self.call("memory.for_thread", **continuation)["done"])
        self.denied("memory.for_thread", **{**continuation, "index_revision": "forged"})
        self.assertEqual(
            self.call("memory.for_file", frontiers=frontiers, path="first.rs")["items"][
                0
            ]["file_id"],
            file,
        )
        self.assertEqual(
            self.call("memory.related", frontiers=frontiers, query="uniquequartz")[
                "items"
            ][0]["file_id"],
            file,
        )
        self.assertEqual(
            self.call(
                "memory.related", frontiers=second["frontiers"], query="uniquequartz"
            )["items"],
            [],
        )
        child = self.call("thread.fork", op_id=str(uuid.uuid4()), frontiers=frontiers)
        self.client.close()
        self.client = self.connect()
        self.attach(thread_id=child["thread_id"])
        self.denied("context.page", context=context["context"], offset=0)
        self.denied("memory.for_thread", frontiers=frontiers)
        self.denied("treesitter.status", document_id=file, frontiers=frontiers)
        child_seed = dict(seed, frontiers=self.call("workspace.subscribe")["frontiers"])
        self.assertEqual(
            self.call(
                "memory.for_file", frontiers=child_seed["frontiers"], file_id=file
            )["thread_id"],
            child["thread_id"],
        )
        self.assertEqual(
            self.call("lsp.hover", **child_seed)["coverage"]["lsp"], "child_thread"
        )
        page = self.call("context.selection", **child_seed)
        self.assertEqual(page["coverage"]["lsp"], "child_thread")
        self.assertEqual(
            self.call("context.page", context=page["context"], offset=0)["total"], 1
        )
        self.assertEqual(
            self.call(
                "context.read",
                context=page["context"],
                annotation_id=note["annotation_id"],
            )["body"],
            "uniquequartz",
        )

    def test_syntax_pages_and_historical_coordinates(self):
        self.client.close()
        query = (
            RUST_QUERY + "\n(call_expression function: (identifier) @reference.call)"
        )
        config = write_config(self.root / "syntax.json", [rust_language(query=query)])
        self.client = self.connect(options=["--treesitter-config", str(config)])
        self.attach()
        text = "// 🙂 e\u0301\nfn first() { second(); }\nfn second() {}\n"
        document = self.call(
            "document.open", path="lib.rs", text=text, op_id=str(uuid.uuid4())
        )
        pin = dict(document_id=document["document_id"], frontiers=document["frontiers"])
        status = self.call("treesitter.status", **pin)
        self.assertEqual(status["index_status"], "ready")
        self.assertNotIn(str(self.root), json.dumps(status))
        self.denied("treesitter.symbols", **pin, query="(identifier)")
        self.denied("treesitter.symbols", **pin, limit=49)
        self.denied("treesitter.symbols", **pin, position=4)
        self.denied("treesitter.references", **pin, start=7, end=3)
        page = self.call("treesitter.symbols", **pin, limit=1)
        self.assertEqual(page["symbols"][0]["name"], "first")
        self.assertEqual(page["next_offset"], 1)
        self.call(
            "document.replace",
            document_id=pin["document_id"],
            base_frontiers=pin["frontiers"],
            text="",
            op_id=str(uuid.uuid4()),
        )
        self.denied("treesitter.symbols", **pin, offset=1, parser_fingerprint="forged")
        last = self.call(
            "treesitter.symbols",
            **pin,
            limit=1,
            offset=1,
            parser_fingerprint=page["parser_fingerprint"],
        )
        self.assertEqual(last["symbols"][0]["name"], "second")
        self.assertIsNone(last["next_offset"])
        refs = self.call("treesitter.references", **pin)
        position = text.encode().index(b"second")
        reference = refs["references"][0]
        self.assertEqual(reference["confidence"], "inferred")
        self.assertEqual(
            reference["candidates"][0]["occurrence_id"],
            last["symbols"][0]["occurrence_id"],
        )
        self.assertEqual(
            refs["references"][0]["range"], {"start": position, "end": position + 6}
        )
        self.assertEqual(
            self.call("treesitter.enclosing", **pin, position=position)["enclosing"][
                "name"
            ],
            "first",
        )

    def test_typed_lsp_methods(self):
        self.client.close()
        config = self.root / "lsp.json"
        config.write_text(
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
                            "references": True,
                        }
                    ],
                }
            )
        )
        self.client = self.connect(options=["--lsp-config", str(config)])
        self.attach()
        source = self.call(
            "document.open", path="main.fx", text="🙂 run()", op_id=str(uuid.uuid4())
        )
        target = self.call(
            "document.open",
            path="lib file.fx",
            text="fn run(){ work() }",
            op_id=str(uuid.uuid4()),
        )
        pin = dict(document_id=source["document_id"], frontiers=target["frontiers"])
        self.assertEqual(
            self.call("lsp.status", **pin)["coverage"]["lsp"], "configured"
        )
        self.assertEqual(
            self.call(
                "lsp.definition",
                document_id=source["document_id"],
                frontiers=source["frontiers"],
                position=5,
            )["coverage"]["lsp"],
            "historical",
        )
        self.denied("lsp.definition", **pin, position=1)
        self.denied("lsp.definition", **pin, position=5, method="workspace/applyEdit")
        self.denied("lsp.definition", **pin, position=5, command="arbitrary")
        self.assertFalse((self.root / "methods").exists())
        report = self.call("lsp.definition", **pin, position=5)["lsp"]
        self.assertEqual(report["provider"]["encoding"], "utf-16")
        self.assertEqual(report["regions"][0]["document_id"], target["document_id"])
        self.assertEqual(report["links"][0]["origin"], {"start": 5, "end": 8})
        self.assertEqual(
            (self.root / "methods").read_text().splitlines(),
            [
                "initialize",
                "initialized",
                "textDocument/didOpen",
                "textDocument/didOpen",
                "textDocument/definition",
            ],
        )
        self.assertEqual(
            self.call("lsp.status", **pin)["lsp"]["provider"]["generation"],
            report["provider"]["generation"],
        )
        for operation, method in [
            ("declaration", "declaration"),
            ("type_definition", "typeDefinition"),
            ("implementation", "implementation"),
            ("references", "references"),
        ]:
            result = self.call("lsp." + operation, **pin, position=5)
            self.assertEqual(
                [link["method"] for link in result["lsp"]["links"]],
                ["textDocument/" + method],
            )
        hover = self.call("lsp.hover", **pin, position=5)["lsp"]["hover"]
        self.assertEqual(hover, [{"position": 5, "contents": ["fn run()"]}])
        symbols = self.call(
            "lsp.symbols", document_id=target["document_id"], frontiers=pin["frontiers"]
        )["lsp"]["symbols"]
        self.assertEqual(symbols[0]["name"], "run")
        lenses = self.call("lsp.code_lenses", **pin, start=5, end=8)["lsp"][
            "code_lenses"
        ]
        self.assertEqual(
            lenses, [{"range": {"start": 5, "end": 5}, "title": "2 references"}]
        )
        (self.root / "invalid").touch()
        partial = self.call("lsp.definition", **pin, position=5)
        self.assertEqual(partial["coverage"]["lsp"], "partial")
        self.assertNotIn("outside", json.dumps(partial))
        (self.root / "crash").touch()
        self.assertEqual(
            self.call("lsp.definition", **pin, position=5)["coverage"]["lsp"],
            "unavailable",
        )
        (self.root / "crash").unlink()
        self.assertNotEqual(
            self.call("lsp.hover", **pin, position=5)["lsp"]["provider"]["generation"],
            report["provider"]["generation"],
        )

    def test_enrollment_and_journal(self):
        self.client.close()
        self.client = self.connect()
        self.denied("workspace.status")
        self.denied("workspace.attach", client_instance_id=self.journal, role="human")
        self.attach()
        cursor = self.call("workspace.subscribe")
        command = dict(op_id=str(uuid.uuid4()), path="src.rs", text="a\n")
        document = self.call("document.open", **command)
        self.assertEqual(
            self.client.wait(
                lambda message: (
                    message.get("method") == "_teammates/workspace.available"
                )
            )["params"]["frontiers"],
            document["frontiers"],
        )
        self.client.close()
        self.client = self.connect()
        self.attach()
        self.assertEqual(document, self.call("document.open", **command))
        self.assertEqual(
            self.denied("document.open", **{**command, "text": "b"})["data"]["code"],
            "idempotency_conflict",
        )
        self.assertEqual(
            self.call("workspace.subscribe")["sequence"], cursor["sequence"] + 1
        )
        self.assertEqual(
            self.call("document.list", frontiers=cursor["frontiers"])["documents"], []
        )
        self.denied("document.read", document_id=document["document_id"])
        child = self.call(
            "thread.fork", op_id=str(uuid.uuid4()), frontiers=document["frontiers"]
        )
        self.client.close()
        self.client = self.connect()
        self.attach(thread_id=child["thread_id"])
        self.assertEqual(self.call("workspace.status")["thread_id"], child["thread_id"])
        self.denied("workspace.status", thread_id=self.attached["thread_id"])

    def test_child_integration_is_a_separate_decision(self):
        document = self.call(
            "document.open", op_id=str(uuid.uuid4()), path="note", text="original"
        )
        child = self.call(
            "thread.fork", op_id=str(uuid.uuid4()), frontiers=document["frontiers"]
        )
        self.client.close()
        self.client = self.connect()
        self.attach(thread_id=child["thread_id"])
        frontiers = self.call("workspace.subscribe")["frontiers"]
        self.call(
            "document.replace",
            document_id=document["document_id"],
            base_frontiers=frontiers,
            op_id=str(uuid.uuid4()),
            text="changed",
        )
        self.client.close()
        self.client = self.connect()
        self.attach()
        sources = self.call("integration.list", file_id=document["document_id"])
        self.assertEqual(
            sources,
            {
                "items": [{"source_thread_id": child["thread_id"]}],
                "done": True,
                "next": 1,
            },
        )
        self.assertEqual(
            self.call("integration.list", file_id=document["document_id"], after=1)[
                "items"
            ],
            [],
        )
        comparison = self.call(
            "integration.prepare",
            source_thread_id=child["thread_id"],
            file_id=document["document_id"],
        )
        candidate = {"candidate_id": comparison["candidate_id"]}
        verified = self.call("integration.verify", **candidate)
        approval = dict(
            **candidate,
            verification_id=verified["verification_id"],
            op_id=str(uuid.uuid4()),
        )
        self.call("integration.reject", **candidate)
        self.denied("integration.commit", **approval)
        self.assertEqual(
            self.call("workspace.subscribe")["frontiers"], document["frontiers"]
        )

    def staged(self):
        document = self.call(
            "document.open", op_id=str(uuid.uuid4()), path="src.rs", text="before"
        )
        source = dict(
            document_id=document["document_id"], frontiers=document["frontiers"]
        )
        evidence = self.call(
            "document.capture", **source, agent_id="reviewer", name="Reviewer"
        )
        self.client.close()
        self.client = self.connect(True)
        self.assertEqual(
            {name for group in self.meta.values() for name in group["methods"]},
            {"workspace.attach", "document.read", "candidate.stage"},
        )
        self.denied("workspace.attach", grant=str(uuid.uuid4()))
        self.call("workspace.attach", grant=evidence["grant"])
        self.denied("document.replace")
        for method in [
            "memory.for_thread",
            "context.selection",
            "treesitter.status",
            "lsp.hover",
        ]:
            self.assertEqual(self.denied(method, **source)["code"], -32601)
        self.denied("candidate.seal")
        self.denied("candidate.stage", text="after", read_receipt=str(uuid.uuid4()))
        self.denied("document.read", **{**source, "document_id": str(uuid.uuid4())})
        read = self.call("document.read", **source)
        self.assertEqual(read["text"], "before")
        draft = dict(read_receipt=read["read_receipt"], text="after")
        staged = self.call("candidate.stage", **draft)
        self.denied("candidate.stage", **draft)
        self.client.close()
        self.client = self.connect()
        self.attach()
        approval = dict(candidate_id=staged["candidate_id"], digest=staged["digest"])
        self.denied(
            "candidate.commit",
            **approval,
            expected_frontiers=document["frontiers"],
            op_id=str(uuid.uuid4()),
        )
        self.denied("candidate.seal", **{**approval, "digest": "bad"})
        self.call("candidate.seal", **approval)
        return source, evidence["source"]["source_id"], approval

    def test_review_and_recovery(self):
        source, _, approval = self.staged()
        commit = dict(
            **approval, expected_frontiers=source["frontiers"], op_id=str(uuid.uuid4())
        )
        receipt = self.call("candidate.commit", **commit)
        self.assertEqual(receipt["document"]["text"], "after")
        self.client.close()
        self.client = self.connect()
        self.attach()
        self.assertEqual(receipt, self.call("candidate.commit", **commit))
        self.denied("candidate.commit", **{**commit, "op_id": str(uuid.uuid4())})
        self.denied("candidate.reject", **approval)

    def test_approval_and_crdt_write_rollback_together(self):
        source, _, approval = self.staged()
        commit = dict(
            **approval, expected_frontiers=source["frontiers"], op_id=str(uuid.uuid4())
        )
        before = self.call("workspace.subscribe")
        db = sqlite3.connect(self.db)
        self.addCleanup(db.close)
        with db:
            db.execute("""CREATE TRIGGER fail_receipt BEFORE INSERT ON workspace_receipts
                       BEGIN SELECT RAISE(ABORT, 'simulated persistence failure'); END""")
        self.denied("candidate.commit", **commit)
        self.assertEqual(self.call("workspace.subscribe"), before)
        self.assertEqual(
            self.call("candidate.read", candidate_id=approval["candidate_id"])[
                "status"
            ],
            "sealed",
        )
        with db:
            db.execute("DROP TRIGGER fail_receipt")
        self.client.close()
        self.client = self.connect()
        self.attach()
        self.assertEqual(
            self.call("candidate.commit", **commit)["document"]["text"], "after"
        )
        self.assertEqual(
            self.call("workspace.subscribe")["sequence"], before["sequence"] + 1
        )

    def test_expired_after_sealing(self):
        source, token, approval = self.staged()
        db = sqlite3.connect(self.db)
        self.addCleanup(db.close)
        with db:
            db.execute(
                "UPDATE workspace_reviews SET expires=0 WHERE source_id=?", (token,)
            )
        self.denied(
            "candidate.commit",
            **approval,
            expected_frontiers=source["frontiers"],
            op_id=str(uuid.uuid4()),
        )

    def test_revoked(self):
        source, token, approval = self.staged()
        self.call("source.revoke", source_id=token)
        self.denied(
            "candidate.commit",
            **approval,
            expected_frontiers=source["frontiers"],
            op_id=str(uuid.uuid4()),
        )

    def test_rejected(self):
        source, _, approval = self.staged()
        self.call("candidate.reject", **approval)
        self.denied("candidate.seal", **approval)
        self.denied(
            "candidate.commit",
            **approval,
            expected_frontiers=source["frontiers"],
            op_id=str(uuid.uuid4()),
        )

    def test_edit_then_restore(self):
        source, _, approval = self.staged()
        frontiers = source["frontiers"]
        for text in ["other", "before"]:
            frontiers = self.call(
                "document.replace",
                document_id=source["document_id"],
                base_frontiers=frontiers,
                op_id=str(uuid.uuid4()),
                text=text,
            )["frontiers"]
        self.denied(
            "candidate.commit",
            **approval,
            expected_frontiers=source["frontiers"],
            op_id=str(uuid.uuid4()),
        )


class RigSessionTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name).resolve()
        self.state = self.root / "rig.sqlite"
        self.config = self.root / "agents.json"
        self.requests = queue.Queue()
        self.responses = queue.Queue()
        self.release = threading.Event()
        self.addCleanup(self.release.set)
        fixture = self

        class Model(BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def do_POST(self):
                body = json.loads(self.rfile.read(int(self.headers["content-length"])))
                fixture.requests.put(body)
                if body["messages"][-1].get("content") == "hold":
                    fixture.release.wait(TIMEOUT)
                try:
                    message = fixture.responses.get_nowait()
                except queue.Empty:
                    message = {"role": "assistant", "content": "response"}
                reason = "tool_calls" if message.get("tool_calls") else "stop"
                data = json.dumps(
                    {
                        "id": "test",
                        "object": "chat.completion",
                        "created": 1,
                        "model": "fixture",
                        "choices": [
                            {"index": 0, "message": message, "finish_reason": reason}
                        ],
                        "usage": {
                            "prompt_tokens": 8,
                            "completion_tokens": 4,
                            "total_tokens": 12,
                        },
                    }
                ).encode()
                try:
                    self.send_response(200)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", str(len(data)))
                    self.end_headers()
                    self.wfile.write(data)
                except (BrokenPipeError, ConnectionResetError):
                    pass

        server = ThreadingHTTPServer(("127.0.0.1", 0), Model)
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        self.config.write_text(
            json.dumps(
                {
                    "agents": {
                        "review": {
                            "backend": {
                                "kind": "native",
                                "model": "fixture",
                                "instructions": "Review.",
                                "api_key_env": "TEAMMATES_ACP_CONFIG",
                                "base_url": f"http://127.0.0.1:{server.server_port}/v1",
                            },
                            "allow_read_file": True,
                            "allow_drafts": True,
                        }
                    }
                }
            )
        )
        self.client = self.connect()

    def connect(self, meta=None):
        client = Client(
            agent_config=self.config,
            endpoint=["rig", "--agent-id", "review", "--state", str(self.state)],
        )
        self.addCleanup(client.close)
        init = client.request(
            "initialize",
            {
                "protocolVersion": 2,
                "info": {"name": "editor", "version": "1"},
                "capabilities": {"_meta": meta or {}},
            },
        )
        self.assertIn("session", init["capabilities"])
        return client

    def prompt(self, session, text, key=None):
        return self.client.start(
            "session/prompt",
            {
                "sessionId": session,
                "prompt": [{"type": "text", "text": text}],
                "idempotencyKey": key,
            },
        )

    def replay(self, session):
        self.client.request(
            "session/resume",
            {
                "sessionId": session,
                "cwd": str(self.root),
                "mcpServers": [],
                "replayFrom": {"type": "start"},
            },
        )
        seen = [
            frame["params"]["update"]
            for frame in self.client.observed
            if frame.get("method") == "session/update"
            and frame["params"]["sessionId"] == session
        ]
        self.assertEqual(
            [update["sessionUpdate"] for update in seen[-2:]],
            ["replay_complete", "state_update"],
        )
        self.assertEqual(seen[-1]["state"], "idle")
        return seen

    def test_history_retry_and_replay(self):
        session = self.client.new_session(self.root)
        empty = self.client.new_session(self.root)
        first = self.prompt(session, "first", "submission")
        receipt = self.client.response(first)["result"]
        self.assertEqual(self.client.idle(session)["stopReason"], "end_turn")
        self.requests.get(timeout=TIMEOUT)
        self.client.finish(session, self.prompt(session, "second"))
        second = self.requests.get(timeout=TIMEOUT)
        self.assertEqual(
            [item["content"] for item in second["messages"][-3:]],
            ["first", "response", "second"],
        )
        self.client.request("session/close", {"sessionId": session})
        self.client.close()
        self.client = self.connect()
        self.assertEqual(len(self.client.request("session/list", {})["sessions"]), 2)
        self.assertEqual(len(self.replay(empty)), 2)
        seen = self.replay(session)
        self.assertEqual(len(seen), 6)
        self.assertEqual(seen[0]["messageId"], receipt["messageId"])
        self.assertEqual(
            self.client.response(self.prompt(session, "first", "submission"))["result"],
            receipt,
        )
        self.assertTrue(self.requests.empty())

    def test_queued_retry_runs_once_after_the_preceding_turn(self):
        session = self.client.new_session(self.root)
        accepted = self.client.response(self.prompt(session, "hold"))["result"]
        self.requests.get(timeout=TIMEOUT)
        queued = self.prompt(session, "second", "next")
        retry = self.prompt(session, "second", "next")
        self.assertEqual(len(self.client.request("session/list", {})["sessions"]), 1)
        self.assertTrue(self.requests.empty())
        self.release.set()
        self.assertEqual(self.client.idle(session)["stopReason"], "end_turn")
        receipt = self.client.response(queued)["result"]
        self.assertNotEqual(receipt, accepted)
        self.assertEqual(self.client.response(retry)["result"], receipt)
        self.assertEqual(self.client.idle(session)["stopReason"], "end_turn")
        request = self.requests.get(timeout=TIMEOUT)
        self.assertEqual(
            [message["content"] for message in request["messages"][-3:]],
            ["hold", "response", "second"],
        )
        self.assertTrue(self.requests.empty())

    def test_interrupted_prompt_replays_without_another_model_call(self):
        session = self.client.new_session(self.root)
        receipt = self.client.response(self.prompt(session, "hold", "crash"))["result"]
        self.requests.get(timeout=TIMEOUT)
        self.client.process.kill()
        self.client.close()
        self.release.set()
        self.client = self.connect()
        replay = self.replay(session)
        self.assertEqual(len(replay), 3)
        self.assertEqual(replay[0]["messageId"], receipt["messageId"])
        self.assertEqual(
            self.client.response(self.prompt(session, "hold", "crash"))["result"],
            receipt,
        )
        self.assertTrue(self.requests.empty())

    def test_concurrent_sessions_and_withdrawal(self):
        first = self.client.new_session(self.root)
        second = self.client.new_session(self.root)
        self.client.response(self.prompt(first, "hold"))["result"]
        self.requests.get(timeout=TIMEOUT)
        queued = self.prompt(first, "withdraw")
        self.client.notification("$/cancel_request", {"requestId": queued})
        self.assertEqual(self.client.response(queued)["error"]["code"], -32800)
        self.assertEqual(
            self.client.finish(second, self.prompt(second, "other"))["stopReason"],
            "end_turn",
        )
        self.requests.get(timeout=TIMEOUT)
        held = self.prompt(first, "queued")
        self.client.request("session/close", {"sessionId": first})
        self.assertEqual(self.client.response(held)["error"]["code"], -32800)
        self.assertEqual(self.client.idle(first)["stopReason"], "cancelled")
        self.release.set()
        self.assertTrue(self.requests.empty())

    def provider(self, delegated=False):
        command = [
            "provider",
            "--db",
            str(self.root / "workspace.sqlite"),
            "--root",
            str(self.root),
        ]
        if delegated:
            command.append("--delegated")
        client = Client(endpoint=command)
        self.addCleanup(client.close)
        client.initialize()
        return client

    def scoped_workspace(self):
        self.journal = {"client_instance_id": str(uuid.uuid4())}
        editor = self.provider()
        editor.request("_teammates/workspace.attach", self.journal)
        document = editor.request(
            "_teammates/document.open",
            {"path": "file.rs", "text": "before", "op_id": str(uuid.uuid4())},
        )
        captured = editor.request(
            "_teammates/document.capture",
            dict(
                document_id=document["document_id"],
                frontiers=document["frontiers"],
                agent_id="review",
                name="Reviewer",
            ),
        )
        editor.close()
        self.delegate = self.provider(delegated=True)
        self.delegate.request(
            "_teammates/workspace.attach", {"grant": captured["grant"]}
        )
        self.client.close()
        config = json.loads(self.config.read_text())
        config["agents"]["review"]["tool_permissions"] = {
            "default": "deny",
            "tools": {
                "read_file": {"default": "confirm"},
                "propose_edit": {"default": "allow"},
            },
        }
        self.config.write_text(json.dumps(config))
        self.client = self.connect(
            {
                "teammates/workspace": {"version": 1, "methods": ["document.read"]},
                "teammates/candidate": {"version": 1, "methods": ["candidate.stage"]},
            }
        )
        session = self.client.new_session(self.root)
        self.document = document
        return session, captured["source"]

    def test_closing_permission_wait_cancels_queued_prompt_and_fences_late_approval(
        self,
    ):
        session, source = self.scoped_workspace()
        self.responses.put(
            {
                "role": "assistant",
                "content": None,
                "tool_calls": [
                    {
                        "id": "read",
                        "type": "function",
                        "function": {"name": "read_file", "arguments": "{}"},
                    }
                ],
            }
        )
        first = self.client.start(
            "session/prompt",
            {
                "sessionId": session,
                "prompt": [{"type": "text", "text": "Review"}],
                "_meta": {"teammates": {"source": source}},
            },
        )
        self.client.response(first)["result"]
        self.requests.get(timeout=TIMEOUT)
        permission = self.client.permission()
        queued = self.prompt(session, "must not run")
        self.client.request("session/close", {"sessionId": session})
        self.assertEqual(self.client.response(queued)["error"]["code"], -32800)
        self.assertEqual(self.client.idle(session)["stopReason"], "cancelled")
        self.client.decide(permission, "allow-once")
        self.client.request("session/list", {})
        self.assertFalse(
            any(
                frame.get("method") == "_teammates/document.read"
                for frame in self.client.observed
            )
        )
        self.assertTrue(self.requests.empty())

    def test_scoped_workspace_review(self):
        session, source = self.scoped_workspace()

        def tool(identifier, name, **arguments):
            return {
                "id": identifier,
                "type": "function",
                "function": {"name": name, "arguments": json.dumps(arguments)},
            }

        self.responses.put(
            {
                "role": "assistant",
                "content": None,
                "tool_calls": [
                    tool("read", "read_file"),
                    tool("early", "propose_patch", text="bad"),
                ],
            }
        )
        self.responses.put(
            {
                "role": "assistant",
                "content": None,
                "tool_calls": [tool("draft", "propose_patch", text="reviewed")],
            }
        )
        prompt = self.client.start(
            "session/prompt",
            {
                "sessionId": session,
                "prompt": [{"type": "text", "text": "Review this file"}],
                "_meta": {"teammates": {"source": source}},
            },
        )

        def forward(method):
            callback = self.client.wait(lambda frame: frame.get("method") == method)
            params = callback["params"].copy()
            self.assertEqual(params.pop("sessionId"), session)
            result = self.delegate.request(method, params)
            self.client.send({"jsonrpc": "2.0", "id": callback["id"], "result": result})
            return result

        self.client.decide(self.client.permission(), "allow-once")
        forward("_teammates/document.read")
        staged = forward("_teammates/candidate.stage")
        self.assertEqual(self.client.finish(session, prompt)["stopReason"], "end_turn")
        self.requests.get(timeout=TIMEOUT)
        self.assertIn(
            "prior_read_required", json.dumps(self.requests.get(timeout=TIMEOUT))
        )
        self.delegate.close()
        editor = self.provider()
        editor.request("_teammates/workspace.attach", self.journal)
        review = {"candidate_id": staged["candidate_id"], "digest": staged["digest"]}
        self.assertEqual(
            editor.request(
                "_teammates/candidate.read", {"candidate_id": staged["candidate_id"]}
            )["candidate"]["text"],
            "reviewed",
        )
        original = editor.request(
            "_teammates/document.read",
            dict(
                document_id=self.document["document_id"],
                frontiers=self.document["frontiers"],
            ),
        )
        self.assertEqual(original["text"], "before")
        editor.request("_teammates/candidate.seal", review)
        receipt = editor.request(
            "_teammates/candidate.commit",
            dict(
                **review,
                expected_frontiers=self.document["frontiers"],
                op_id=str(uuid.uuid4()),
            ),
        )
        self.assertEqual(receipt["document"]["text"], "reviewed")

    def test_cancel_while_waiting_for_callback(self):
        self.client.close()
        self.client = self.connect({"teammates/model_event": True})
        session = self.client.new_session(self.root)
        self.client.response(self.prompt(session, "never sent"))["result"]
        event = self.client.wait(
            lambda frame: frame.get("method") == "_teammates/model_event"
        )
        self.client.notification("session/cancel", {"sessionId": session})
        self.assertEqual(self.client.idle(session)["stopReason"], "cancelled")
        self.client.send({"jsonrpc": "2.0", "id": event["id"], "result": None})
        self.client.request("session/close", {"sessionId": session})
        self.assertTrue(self.requests.empty())

    def test_chat_compatibility_boundary(self):
        chat = self.client
        for method in [
            "agent.start",
            "annotation.assign",
            "run.start",
            "permission.respond",
            "workspace.record",
            "access.grant",
            "proposal.commit",
            "candidate.seal",
            "source.read",
        ]:
            response = chat.response(chat.start("_teammates/" + method, {}))
            self.assertEqual(response["error"]["code"], -32601)

    def test_negotiation_and_session_scope(self):
        self.client.close()
        client = Client(
            agent_config=self.config,
            endpoint=["rig", "--agent-id", "review", "--state", str(self.state)],
        )
        self.addCleanup(client.close)

        def rejected(method, **params):
            response = client.response(client.start(method, params))
            self.assertIn("error", response)
            return response["error"]["code"]

        self.assertEqual(rejected("session/list"), -32600)
        info = {"name": "editor", "version": "1"}
        self.assertEqual(
            rejected("initialize", protocolVersion=65536, info=info, capabilities={}),
            -32602,
        )
        self.assertEqual(
            rejected("initialize", protocolVersion=1, info=info, capabilities={}),
            -32022,
        )
        negotiated = client.request(
            "initialize", dict(protocolVersion=3, info=info, capabilities={})
        )
        self.assertEqual(negotiated["protocolVersion"], 2)
        self.assertEqual(
            rejected("initialize", protocolVersion=2, info=info, capabilities={}),
            -32602,
        )
        self.assertEqual(rejected("session/load"), -32601)
        self.assertEqual(rejected("session/new", cwd="relative", mcpServers=[]), -32602)
        server = dict(
            type="stdio", name="unapproved", command="/bin/false", args=[], env=[]
        )
        self.assertEqual(
            rejected("session/new", cwd=str(self.root), mcpServers=[server]), -32602
        )
        session = client.new_session(self.root)
        other = str(self.root.parent)
        self.assertEqual(client.request("session/list", {"cwd": other})["sessions"], [])
        rejected("session/resume", sessionId=session, cwd=other, mcpServers=[])
        rejected("session/list", cursor="missing")
        self.assertTrue(self.requests.empty())

    def test_prompt_metadata_cannot_grant_workspace_access(self):
        session = self.client.new_session(self.root)
        source = self.root / "secret.rs"
        source.write_text("private editor content")
        turn = self.client.start(
            "session/prompt",
            {
                "sessionId": session,
                "prompt": [{"type": "text", "text": "Review."}],
                "_meta": {
                    "teammates": {
                        "agent_id": "writer",
                        "path": str(source),
                        "allow_drafts": True,
                        "allow_read_file": True,
                    }
                },
            },
        )
        self.client.finish(session, turn)
        request = self.requests.get(timeout=TIMEOUT)
        self.assertFalse(request.get("tools"))
        self.assertNotIn(source.read_text(), json.dumps(request))
        self.assertEqual(source.read_text(), "private editor content")

    def test_rig_endpoint_rejects_external_agents_before_opening_state(self):
        state = self.root / "external.db"
        config = Path(__file__).with_name("agents.json")
        result = subprocess.run(
            [BINARY, "rig", "--agent-id", "review", "--state", state],
            env=dict(os.environ, TEAMMATES_ACP_CONFIG=str(config)),
            capture_output=True,
            input=b"",
            timeout=TIMEOUT,
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(b"requires a native backend", result.stderr)
        self.assertFalse(state.exists())

    def test_unknown_agent_is_explicit(self):
        result = subprocess.run(
            [BINARY, "rig", "--agent-id", "missing", "--state", self.state],
            env=dict(os.environ, TEAMMATES_ACP_CONFIG=str(self.config)),
            capture_output=True,
            input=b"",
            timeout=TIMEOUT,
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(b"missing", result.stderr)


if __name__ == "__main__":
    unittest.main()
