"""Cross-file selection tests with a deterministic stdio language server."""

import concurrent.futures
import os
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import time
import unittest
from protocol import fixture_uuid

from shared import BIN, Automation, Client


def span(start, end):
    return {
        "start": {"line": 0, "character": start},
        "end": {"line": 0, "character": end},
    }


def send(message):
    data = json.dumps({"jsonrpc": "2.0", **message}).encode()
    sys.stdout.buffer.write(f"Content-Length: {len(data)}\r\n\r\n".encode() + data)
    sys.stdout.buffer.flush()


def serve():
    source = Path("main.fx").resolve().as_uri()
    target = Path("lib file.fx").resolve().as_uri()
    documents = {}
    while True:
        header = sys.stdin.buffer.readline()
        if not header:
            return
        size = int(header.split(b":")[1])
        assert sys.stdin.buffer.readline() == b"\r\n"
        message = json.loads(sys.stdin.buffer.read(size))
        method = message.get("method")
        if not method:
            assert message["id"] == "deny-edit" and "error" in message
            continue
        p = message["params"]
        with Path("methods").open("a") as f:
            print(method, file=f)
        result = None
        if method == "initialize":
            result = {
                "capabilities": {
                    "textDocumentSync": {"openClose": True, "change": 2},
                    "definitionProvider": True,
                    "declarationProvider": True,
                    "typeDefinitionProvider": True,
                    "implementationProvider": True,
                    "referencesProvider": True,
                    "documentSymbolProvider": True,
                    "hoverProvider": True,
                    "codeLensProvider": {"resolveProvider": True},
                }
            }
        elif method == "textDocument/didOpen":
            doc = p["textDocument"]
            assert doc["uri"] not in documents
            documents[doc["uri"]] = doc["text"]
        elif method == "textDocument/didChange":
            doc = p["textDocument"]
            change = p["contentChanges"][0]
            old = documents[doc["uri"]]
            assert change["range"] == span(0, len(old.encode("utf-16-le")) // 2)
            documents[doc["uri"]] = change["text"]
        elif method == "textDocument/didClose":
            del documents[p["textDocument"]["uri"]]
        elif method == "textDocument/definition":
            assert p["position"] == {"line": 0, "character": 3}
            assert p["textDocument"]["uri"] == source
            assert documents[source] == "🙂 run()"
            if Path("delay").exists():
                Path("waiting").touch()
                while Path("delay").exists():
                    time.sleep(0.01)
            if Path("crash").exists():
                return
            send(
                {
                    "id": "deny-edit",
                    "method": "workspace/applyEdit",
                    "params": {"edit": {}},
                }
            )
            result = [
                {
                    "targetUri": target,
                    "targetRange": span(0, len(documents[target])),
                    "targetSelectionRange": span(3, 6),
                    "originSelectionRange": span(3, 6),
                }
            ]
            if Path("invalid").exists():
                result.extend(
                    [
                        {"uri": source, "range": span(1, 2)},
                        {"uri": "file:///outside/private", "range": span(0, 3)},
                        {"uri": target, "range": span(400, 401)},
                    ]
                )
        elif method in (
            "textDocument/declaration",
            "textDocument/typeDefinition",
            "textDocument/implementation",
        ):
            result = {"uri": target, "range": span(3, 6)}
        elif method == "textDocument/documentSymbol":
            if p["textDocument"]["uri"] == target:
                result = [
                    {
                        "name": "run",
                        "range": span(0, len(documents[target])),
                        "selectionRange": span(3, 6),
                    }
                ]
        elif method == "textDocument/references":
            assert p["context"] == {"includeDeclaration": False}
            result = [{"uri": source, "range": span(3, 6)}]
        elif method == "textDocument/hover":
            result = {"contents": {"kind": "plaintext", "value": "fn run()"}}
        elif method == "textDocument/codeLens":
            result = [
                {"range": span(3, 3), "data": "opaque"},
                {"range": span(0, 0), "command": {"title": "unrelated"}},
            ]
        elif method == "codeLens/resolve":
            result = {
                **p,
                "command": {
                    "title": "2 references",
                    "command": "doNotRun",
                    "arguments": ["hidden"],
                },
            }
        elif method != "initialized":
            raise AssertionError(method)
        if "id" in message:
            send({"id": message["id"], "result": result})


class LanguageServerFixture(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        socket = self.root / "owner.sock"
        manifest = self.root / "lsp.json"
        config = {
            "language_id": "fixture",
            "command": sys.executable,
            "args": [str(Path(__file__).resolve()), "--fixture"],
            "extensions": ["fx"],
            "timeout_ms": 1200,
        }
        manifest.write_text(json.dumps({"schema_version": 1, "servers": [config]}))
        process = subprocess.Popen(
            [
                self.binary,
                "serve",
                "--socket",
                socket,
                "--db",
                self.root / "state.sqlite3",
                "--root",
                self.root,
                "--lsp-config",
                manifest,
            ],
            env=dict(
                os.environ,
                TEAMMATES_ACP_CONFIG=str(
                    Path(__file__).with_name("agents.json").resolve()
                ),
            ),
        )
        self.owner = process
        self.addCleanup(process.wait, 5)
        self.addCleanup(process.terminate)
        for _ in range(200):
            if socket.exists():
                break
            time.sleep(0.01)
        self.a = Client(socket, "editor-one")
        self.addCleanup(self.a.close)
        self.b = Client(socket, "editor-two")
        self.addCleanup(self.b.close)
        self.source = self.a.call(
            "document.open",
            path="main.fx",
            text="🙂 run()",
            op_id=fixture_uuid("source"),
        )["document_id"]
        target = self.a.call(
            "document.open",
            path="lib file.fx",
            text="fn run(){ work() }",
            op_id=fixture_uuid("target"),
        )
        self.target = target["document_id"]
        self.note = self.a.call(
            "annotation.create",
            document_id=self.target,
            frontiers=target["frontiers"],
            op_id=fixture_uuid("comment"),
            start=10,
            end=14,
            body="why work?",
        )
        self.seed = dict(
            frontiers=self.note["frontiers"], document_id=self.source, start=5, end=8
        )

    def select(self):
        return self.a.call("context.selection", **self.seed)

    def edit(self):
        return self.b.call(
            "document.edit",
            op_id=fixture_uuid("change"),
            document_id=self.target,
            base_frontiers=self.seed["frontiers"],
            edits=[{"start": 0, "end": 0, "text": " "}],
        )


class LanguageServerTests(LanguageServerFixture):
    binary = BIN

    def test_cross_file_source_discussion_positions_and_lenses(self):
        self.assertIn("lsp_selection_context", self.a.hello["capabilities"])
        page = self.select()
        self.assertEqual(page["coverage"]["lsp"], "ready")
        report = page["lsp"]
        self.assertEqual(report["provider"]["language_id"], "fixture")
        self.assertEqual(report["provider"]["encoding"], "utf-16")
        self.assertEqual(len(report["regions"]), 1)
        self.assertEqual(
            [x["method"].split("/")[-1] for x in report["links"]],
            ["definition", "declaration", "typeDefinition", "implementation"],
        )
        self.assertEqual(report["links"][0]["origin"], {"start": 5, "end": 8})
        self.assertEqual(
            report["links"][0]["target_selection_range"], {"start": 3, "end": 6}
        )
        preview = report["regions"][0]["preview"]
        self.assertEqual(preview["text"], "fn run(){ work() }")
        self.assertEqual(preview["threads"][0]["body"], "why work?")
        self.assertEqual(report["hover"][0]["contents"], ["fn run()"])
        self.assertEqual(
            report["code_lenses"],
            [{"range": {"start": 5, "end": 5}, "title": "2 references"}],
        )
        for forbidden in ("doNotRun", "hidden", "opaque", "unrelated"):
            self.assertNotIn(forbidden, json.dumps(page))
        self.assertEqual(self.select()["lsp"]["provider"], report["provider"])
        self.assertNotIn(
            "workspace/executeCommand", (self.root / "methods").read_text()
        )
        self.assertNotIn("textDocument/references", (self.root / "methods").read_text())
        self.assertEqual(
            self.a.call(
                "context.read",
                context=preview["context"],
                annotation_id=self.note["annotation_id"],
            )["original"]["quote"],
            "work",
        )

    def test_stale_result_does_not_block_edits_or_mix_frontiers(self):
        delay = self.root / "delay"
        delay.touch()
        with concurrent.futures.ThreadPoolExecutor() as pool:
            pending = pool.submit(self.select)
            for _ in range(200):
                if (self.root / "waiting").exists():
                    break
                time.sleep(0.005)
            self.assertTrue((self.root / "waiting").exists())
            competing = self.b.call("context.selection", **self.seed)
            self.assertEqual(competing["coverage"]["lsp"], "busy")
            updated = self.edit()
            delay.unlink()
            result = pending.result(timeout=4)
        self.assertEqual(result["coverage"]["lsp"], "stale")
        self.assertNotIn("lsp", result)
        self.assertEqual(result["root"]["text"], "run")
        self.assertEqual(self.select()["coverage"]["lsp"], "historical")
        self.seed["frontiers"] = updated["frontiers"]
        current = self.select()["lsp"]["regions"][0]
        self.assertEqual(current["document_version"], 2)
        self.assertEqual(current["preview"]["text"], " fn run(){ work() }")

    def test_timeout_crash_and_recovery(self):
        self.assertNotIn(
            "lsp", self.a.call("context.selection", **self.seed, max_depth=0)
        )
        self.assertFalse((self.root / "methods").exists())
        previous = self.select()["lsp"]["provider"]["generation"]
        for marker, status in [("delay", "timeout"), ("crash", "unavailable")]:
            path = self.root / marker
            path.touch()
            page = self.select()
            self.assertEqual(page["coverage"]["lsp"], status)
            self.assertEqual(page["root"]["text"], "run")
            path.unlink()
        recovered = self.select()
        self.assertEqual(recovered["coverage"]["lsp"], "ready")
        self.assertNotEqual(recovered["lsp"]["provider"]["generation"], previous)

    def test_stdio_pending_retries_share_one_lookup_and_drain_on_eof(self):
        self.owner.terminate()
        self.assertEqual(self.owner.wait(5), 0)
        manifest = self.root / "lsp.json"
        config = json.loads(manifest.read_text())
        config["servers"][0]["references"] = True
        manifest.write_text(json.dumps(config))
        request = dict(v=1, id=" ", method="context.selection", params=self.seed)
        frame = json.dumps(request) + "\n"
        result = subprocess.run(
            [
                BIN,
                "serve",
                "--db",
                self.root / "state.sqlite3",
                "--root",
                self.root,
                "--lsp-config",
                manifest,
            ],
            env=dict(
                os.environ,
                TEAMMATES_ACP_CONFIG=str(
                    Path(__file__).with_name("agents.json").resolve()
                ),
            ),
            input=frame + frame,
            text=True,
            capture_output=True,
            check=True,
            timeout=6,
        )
        answers = [json.loads(line) for line in result.stdout.splitlines()]
        self.assertEqual(len(answers), 2)
        self.assertEqual(answers[0], answers[1])
        self.assertEqual(answers[0]["id"], " ")
        report = answers[0]["result"]["lsp"]
        self.assertEqual(report["links"][-1]["method"], "textDocument/references")
        methods = (self.root / "methods").read_text().splitlines()
        self.assertEqual(methods.count("textDocument/definition"), 1)

    def test_symlinked_source_is_excluded_before_starting_server(self):
        (self.root / "main.fx").symlink_to(self.root / "other.fx")
        page = self.select()
        self.assertEqual(page["coverage"]["lsp"], "unavailable_path")
        self.assertEqual(page["root"]["text"], "run")
        self.assertFalse((self.root / "methods").exists())

    def test_invalid_locations_are_omitted(self):
        (self.root / "invalid").touch()
        page = self.select()
        self.assertEqual(page["coverage"]["lsp"], "partial")
        self.assertEqual(len(page["lsp"]["links"]), 4)
        self.assertNotIn("outside", json.dumps(page))


class AssignmentTests(LanguageServerFixture):
    binary = BIN

    def setUp(self):
        super().setUp()
        controller = Automation(self, self.root, self.root / "owner.sock")
        self.jobs = controller.connect(self.a, "editor-one")

    def test_assignment_pins_cross_file_context_before_task_record(self):
        focal = self.a.call(
            "annotation.create",
            **self.seed,
            op_id=fixture_uuid("focal"),
            body="explain run",
        )
        seed = dict(annotation_id=focal["annotation_id"], frontiers=focal["frontiers"])
        page = self.a.call("context.selection", **seed)
        task = self.jobs.call(
            "_teammates/jobs.assign",
            annotation_id=focal["annotation_id"],
            op_id=fixture_uuid("assign"),
            agent_id="teammates",
        )
        (self.root / "crash").touch()
        before = (self.root / "methods").read_text()
        pinned = self.jobs.pinned(task)
        self.assertEqual(pinned["selection"]["frontiers"], focal["frontiers"])
        self.assertEqual(pinned["selection"], page)
        self.assertEqual(
            pinned["selection"]["lsp"]["regions"][0]["preview"]["threads"][0][
                "annotation_id"
            ],
            self.note["annotation_id"],
        )
        self.assertEqual((self.root / "methods").read_text(), before)

    def test_changed_assignment_rejects_before_recording_task(self):
        focal = self.a.call(
            "annotation.create",
            **self.seed,
            op_id=fixture_uuid("focal"),
            body="explain run",
        )
        delay = self.root / "delay"
        delay.touch()
        with concurrent.futures.ThreadPoolExecutor() as pool:
            assignment = pool.submit(
                self.jobs.call,
                "_teammates/jobs.assign",
                annotation_id=focal["annotation_id"],
                op_id=fixture_uuid("assign"),
                agent_id="teammates",
            )
            for _ in range(200):
                if (self.root / "waiting").exists():
                    break
                time.sleep(0.005)
            self.assertTrue((self.root / "waiting").exists())
            self.edit()
            delay.unlink()
            with self.assertRaisesRegex(ValueError, "unresolved_target"):
                assignment.result(timeout=4)
        self.assertEqual(self.jobs.call("_teammates/jobs.assignments")["tasks"], [])
        self.assertEqual(self.b.call("thread.children")["items"], [])


if __name__ == "__main__":
    if "--fixture" in sys.argv:
        serve()
    else:
        unittest.main(verbosity=2)
