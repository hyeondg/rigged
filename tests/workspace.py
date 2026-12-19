#!/usr/bin/env python3
"""Shared documents, semantic comments and execution authority over production pipes and sockets.

All agent work uses a local ACP test process. Source files are never modified
by these tests' sidecars; canonical state is read back from the workspace owner.
"""

from pathlib import Path
import json
import os
import subprocess
import tempfile
import unittest
from protocol import fixture_uuid
import uuid
import sqlite3
from protocol import Client
from shared import BIN, Automation, WorkspaceClient, sha
from parser_fixtures import RUST_QUERY, rust_language, write_config


class WorkspaceFixture(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix="teammates-workspace-")
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.treesitter_config = write_config(
            self.root / "treesitter.json", [rust_language()]
        )
        self.a = self.client("a")

    def client(self, name):
        root = self.root / name
        root.mkdir(exist_ok=True)
        client = Client(
            root,
            self.root / (name + ".sqlite3"),
            treesitter_config=self.treesitter_config,
            binary=self.binary,
        )
        self.addCleanup(client.close)
        client.request("hello")
        return client

    def mutate(self, client, method, params):
        return client.request(method, dict(op_id=str(uuid.uuid4()), **params))

    def open(self, text, path="src/main.rs", client=None):
        return self.mutate(
            client or self.a, "document.open", {"path": path, "text": text}
        )

    def read(self, document, client=None):
        return (client or self.a).request(
            "document.read", {"document_id": document["document_id"]}
        )

    def edit(self, document, edits, client=None):
        return self.mutate(
            client or self.a,
            "document.edit",
            {
                "document_id": document["document_id"],
                "base_frontiers": document["frontiers"],
                "edits": edits,
            },
        )

    def annotate(
        self, document, quote, body="Explain this expression.", intent="fragment"
    ):
        start = document["text"].encode().index(quote.encode())
        return self.mutate(
            self.a,
            "annotation.create",
            {
                "document_id": document["document_id"],
                "frontiers": document["frontiers"],
                "start": start,
                "end": start + len(quote.encode()),
                "body": body,
                "author": "human:test",
                "intent": intent,
            },
        )


class WorkspaceTests(WorkspaceFixture):
    binary = BIN

    def test_thread_versions_and_delta_survive_restart(self):
        root = self.a.request("thread.read")
        thread_id = root["thread_id"]
        self.assertNotEqual(thread_id, root["workspace_id"])
        self.assertNotIn(":", root["frontiers"])
        document = self.open("primary")
        frontier = document["frontiers"]
        self.assertEqual(document["thread_id"], thread_id)
        self.assertNotIn(":", frontier)
        workspace_frontiers = root["workspace_id"] + ":" + frontier
        invalid_read = self.a.request_raw(
            "document.read",
            dict(document_id=document["document_id"], frontiers=workspace_frontiers),
        )
        self.assertEqual(invalid_read["error"]["code"], "invalid_params")
        obsolete = self.a.request_raw(
            "document.read",
            dict(document_id=document["document_id"], version=workspace_frontiers),
        )
        self.assertEqual(obsolete["error"]["code"], "invalid_params")

        self.a.close()
        self.a = self.client("a")
        restored = self.a.request("thread.read")
        self.assertEqual(restored["thread_id"], thread_id)
        self.assertEqual(restored["frontiers"], document["frontiers"])
        delta = self.a.request("thread.history", restored)["items"][0]
        self.assertEqual(delta["delta_id"], document["delta_id"])
        self.assertNotIn("parent_delta_id", delta)
        self.assertNotIn("origin_thread_id", delta)
        self.assertEqual(delta["transition"]["after"], restored["publication"])
        for revision, side in enumerate(("before", "after")):
            endpoint = delta["transition"][side]
            self.assertNotEqual(
                uuid.UUID(endpoint["uuid"]), uuid.UUID(delta["delta_id"])
            )
            self.assertEqual(endpoint["version"]["thread_id"], thread_id)
            self.assertEqual(endpoint["version"]["revision"], revision)
            self.assertNotIn(":", endpoint["version"]["frontiers"])
            self.assertEqual(delta["authored"][side]["thread_id"], thread_id)
            self.assertNotIn("revision", delta["authored"][side])

    def test_integration_composes_rename_and_disjoint_edits_without_child_discussions(
        self,
    ):
        document = self.open("a\nb\nc\n")
        root = self.a.request("thread.read")
        child = self.mutate(self.a, "thread.fork", dict(frontiers=root["frontiers"]))
        file = document["document_id"]
        branch = dict(thread_id=child["thread_id"], document_id=file)
        renamed = self.mutate(
            self.a,
            "document.rename",
            dict(**branch, observed_frontiers=child["frontiers"], path="moved.rs"),
        )
        edited = self.mutate(
            self.a,
            "document.replace",
            dict(**branch, base_frontiers=renamed["frontiers"], text="a\nb\n한\n"),
        )
        self.mutate(
            self.a,
            "annotation.create",
            dict(
                **branch,
                frontiers=edited["frontiers"],
                start=0,
                end=1,
                body="child only",
            ),
        )
        self.mutate(
            self.a,
            "document.replace",
            dict(
                document_id=file,
                base_frontiers=root["frontiers"],
                text="parent\nb\nc\n",
            ),
        )
        scope = dict(
            thread_id=root["thread_id"],
            source_thread_id=child["thread_id"],
            file_id=file,
        )
        preview = self.a.request("integration.prepare", scope)
        self.assertEqual(preview["text"], "parent\nb\n한\n")
        self.assertEqual(preview["path"], "moved.rs")
        self.assertEqual(
            preview["source_delta_ids"], [renamed["delta_id"], edited["delta_id"]]
        )
        handle = dict(thread_id=root["thread_id"], candidate_id=preview["candidate_id"])
        check = self.a.request("integration.verify", handle)
        self.mutate(
            self.a,
            "integration.commit",
            dict(**handle, verification_id=check["verification_id"]),
        )
        current = self.read(document)
        self.assertEqual(current["text"], preview["text"])
        self.assertEqual(current["path"], "moved.rs")
        self.assertEqual(self.a.request("annotation.list")["annotations"], [])
        self.assertEqual(
            self.a.request("annotation.list", dict(thread_id=child["thread_id"]))[
                "annotations"
            ][0]["body"],
            "child only",
        )
        self.assertFalse((self.root / "a" / "moved.rs").exists())
        self.a.close()
        self.a = self.client("a")
        self.assertEqual(self.read(document)["text"], preview["text"])
        self.assertEqual(self.read(document)["path"], "moved.rs")
        self.assertEqual(self.a.request("annotation.list")["annotations"], [])

    def test_fork_ancestry_pages_use_immutable_checkpoints(self):
        capabilities = self.a.request("hello")["capabilities"]
        self.assertIn("thread_list", capabilities)
        self.assertIn("thread_ancestry", capabilities)
        document = self.open("original")
        root = self.a.request("thread.read")
        self.edit(document, [dict(start=0, end=8, text="advanced")])
        parent = self.mutate(self.a, "thread.fork", dict(frontiers=root["frontiers"]))
        child = self.mutate(self.a, "thread.fork", dict(thread_id=parent["thread_id"]))
        for edge in (parent, child):
            self.assertNotIn(":", edge["frontiers"])
            source = edge["parent"]["version"]
            self.assertNotIn(":", source["frontiers"])
            self.assertNotEqual(edge["thread_id"], source["thread_id"])
            self.assertNotEqual(edge["frontiers"], source["frontiers"])
        first = self.a.request(
            "thread.ancestry", dict(thread_id=child["thread_id"], limit=1)
        )
        self.assertFalse(first["done"])
        self.assertEqual(first["items"][0]["origin"], child["origin"])
        self.assertEqual(first["items"][0]["parent"], child["parent"])
        self.assertEqual(first["next"], parent["thread_id"])
        last = self.a.request("thread.ancestry", dict(thread_id=first["next"], limit=1))
        self.assertTrue(last["done"])
        self.assertIsNone(last["next"])
        self.assertEqual(last["items"][0]["origin"], parent["origin"])
        self.assertEqual(last["items"][0]["parent"], parent["parent"])
        self.assertEqual(
            last["items"][0]["parent"]["version"]["frontiers"], root["frontiers"]
        )
        head = self.a.request("thread.read", dict(thread_id=child["thread_id"]))
        history = self.a.request("thread.history", head)
        self.assertEqual(history["inherited_through"], 1)
        self.assertEqual(history["parent"], child["parent"])
        inherited = history["items"][0]
        self.assertEqual(
            inherited["transition"]["after"]["version"]["thread_id"], root["thread_id"]
        )
        self.assertEqual(inherited["delta_id"], document["delta_id"])
        original = self.a.request("thread.history", root)["items"][0]
        for field in ("authored", "transition"):
            self.assertEqual(inherited[field], original[field])
        self.assertEqual(
            inherited["transition"]["after"]["version"]["frontiers"],
            document["frontiers"],
        )
        listed = self.a.request("thread.list")["items"]
        self.assertEqual(len(listed), 3)
        by_id = {item["thread_id"]: item for item in listed}
        self.assertEqual(by_id[child["thread_id"]]["parent_id"], parent["thread_id"])
        self.assertNotIn("inherited_through", by_id[child["thread_id"]])

    def test_branch_fencing_and_direct_parent_only(self):
        document = self.open("old")
        file = document["document_id"]
        root = self.a.request("thread.read")
        parent = self.mutate(self.a, "thread.fork", dict(frontiers=root["frontiers"]))
        source = self.mutate(
            self.a,
            "thread.fork",
            dict(thread_id=parent["thread_id"], frontiers=parent["frontiers"]),
        )
        child = dict(thread_id=source["thread_id"], document_id=file)
        changed = self.mutate(
            self.a,
            "document.replace",
            dict(**child, base_frontiers=source["frontiers"], text="new"),
        )
        scope = dict(
            thread_id=parent["thread_id"],
            source_thread_id=source["thread_id"],
            file_id=file,
        )
        self.assertEqual(
            self.a.request_raw(
                "integration.prepare", dict(scope, thread_id=root["thread_id"])
            )["error"]["code"],
            "thread_mismatch",
        )
        for side in (source["thread_id"], parent["thread_id"]):
            candidate = self.a.request("integration.prepare", scope)
            handle = dict(
                thread_id=parent["thread_id"], candidate_id=candidate["candidate_id"]
            )
            proof = self.a.request("integration.verify", handle)
            original = self.a.request(
                "document.read", dict(thread_id=side, document_id=file)
            )
            write = dict(thread_id=side, document_id=file)
            middle = self.mutate(
                self.a,
                "document.replace",
                dict(**write, base_frontiers=original["frontiers"], text="other"),
            )
            self.mutate(
                self.a,
                "document.replace",
                dict(
                    **write, base_frontiers=middle["frontiers"], text=original["text"]
                ),
            )
            stale = self.a.request_raw(
                "integration.commit",
                dict(
                    **handle,
                    op_id=fixture_uuid("attempt"),
                    verification_id=proof["verification_id"],
                ),
            )
            self.assertEqual(stale["error"]["code"], "stale_approval")
        candidate = self.a.request("integration.prepare", scope)
        handle = dict(
            thread_id=parent["thread_id"], candidate_id=candidate["candidate_id"]
        )
        proof = self.a.request("integration.verify", handle)
        command = dict(
            **handle,
            op_id=fixture_uuid("approved"),
            verification_id=proof["verification_id"],
        )
        self.assertEqual(
            self.a.request("integration.commit", command),
            self.a.request("integration.commit", command),
        )
        self.assertEqual(self.read(document)["text"], "old")
        self.assertEqual(
            self.a.request(
                "document.read", dict(thread_id=parent["thread_id"], document_id=file)
            )["text"],
            changed["text"],
        )

    def test_divergent_renames_and_retirement_require_reconciliation(self):
        document = self.open("old")
        root = self.a.request("thread.read")
        child = self.mutate(self.a, "thread.fork", dict(frontiers=root["frontiers"]))
        file = document["document_id"]
        branch = dict(thread_id=child["thread_id"], document_id=file)
        self.mutate(
            self.a,
            "document.rename",
            dict(**branch, observed_frontiers=child["frontiers"], path="different.rs"),
        )
        parent = self.mutate(
            self.a,
            "document.rename",
            dict(
                document_id=file,
                observed_frontiers=root["frontiers"],
                path="another.rs",
            ),
        )
        scope = dict(
            thread_id=root["thread_id"],
            source_thread_id=child["thread_id"],
            file_id=file,
        )
        self.assertEqual(
            self.a.request_raw("integration.prepare", scope)["error"]["code"],
            "path_conflict",
        )
        self.mutate(
            self.a,
            "document.retire",
            dict(document_id=file, base_frontiers=parent["frontiers"]),
        )
        self.open("replacement", "another.rs")
        self.assertEqual(
            self.a.request_raw("integration.prepare", scope)["error"]["code"],
            "path_conflict",
        )

    def test_memory_reopens_the_source_after_path_reuse(self):
        original = self.open("fn retry_request() {}\n", "src/client.rs")
        note = self.annotate(original, "retry_request", body="Cancel before backoff.")
        self.mutate(
            self.a,
            "document.rename",
            {"document_id": original["document_id"], "path": "src/transport.rs"},
        )
        other = self.open("fn unrelated() {}\n", "src/client.rs")
        found = self.a.request("memory.related", {"query": "client.rs"})
        self.assertEqual(
            {item["file_id"] for item in found["items"]},
            {original["document_id"], other["document_id"]},
        )
        by_path = self.a.request("memory.for_file", {"path": "src/transport.rs"})[
            "items"
        ][0]
        self.assertEqual(by_path["file_id"], original["document_id"])
        lexical = self.a.request("memory.related", {"query": "retry_request"})
        self.assertEqual(lexical["coverage"][0]["search"]["definition_coverage"], 0)
        self.assertIsNone(lexical["items"][0]["symbol"])
        self.a.close()
        write_config(self.treesitter_config, [rust_language(query=RUST_QUERY)])
        self.a = self.client("a")
        ranked = self.a.request("memory.related", {"query": "retry_request"})
        self.assertNotEqual(ranked["index_revision"], lexical["index_revision"])
        current = ranked["items"][0]
        self.assertEqual(current["symbol"]["confidence"], "syntax")
        self.assertEqual(current["file_id"], by_path["file_id"])
        evidence = self.a.request("memory.related", {"query": "backoff"})["items"][0][
            "evidence"
        ][0]
        self.assertEqual(evidence["delta_id"], note["delta_id"])
        self.assertEqual(evidence["path"], "src/client.rs")
        source = self.a.request(
            "document.read",
            {
                "document_id": evidence["file_id"],
                "thread_id": evidence["thread_id"],
                "frontiers": evidence["frontiers"],
            },
        )
        self.assertEqual(source["text"], original["text"])
        self.assertEqual(source["path"], original["path"])
        self.assertEqual(
            self.a.request_raw("memory.search", {"query": "backoff"})["error"]["code"],
            "unknown_method",
        )
        self.assertEqual(self.a.request("memory.for_thread")["next"], 2)

    def test_offline_edit_merges_and_retries_once_across_restart(self):
        doc = self.open("fn café() { value(); }\n")
        note = self.annotate(doc, "value()")
        base = self.read(doc)
        end = len(base["text"].encode())
        pending = dict(
            op_id=str(uuid.uuid4()),
            _client=str(uuid.uuid4()),
            _external=str(uuid.uuid4()),
            document_id=doc["document_id"],
            base_frontiers=base["frontiers"],
            sequence=1,
            before_hash=sha(base["text"]),
            after_hash=sha(base["text"] + "// offline\n"),
            edits=[dict(start=end, end=end, text="// offline\n")],
        )
        self.edit(base, [dict(start=0, end=0, text="// online\n")])
        self.a.close()
        self.a = self.client("a")
        result = self.a.request("document.edit_local", pending)
        expected = "// online\nfn café() { value(); }\n// offline\n"
        self.assertEqual(result["text"], expected)
        head = self.a.request("thread.read")
        self.a.close()
        self.a = self.client("a")
        self.assertEqual(self.a.request("document.edit_local", pending), result)
        self.assertEqual(self.a.request("thread.read"), head)
        self.assertEqual(self.read(doc)["text"], expected)
        before = self.a.request(
            "annotation.read", {"annotation_id": note["annotation_id"]}
        )
        self.assertEqual(before["original"]["quote"], "value()")
        self.assertEqual(before["resolution"]["targets"][0]["quote"], "value()")
        self.a.close()
        self.a = self.client("a")
        self.assertEqual(self.read(doc)["text"], expected)
        after = self.a.request(
            "annotation.read", {"annotation_id": note["annotation_id"]}
        )
        self.assertEqual(after["original"], before["original"])

    def test_semantic_move_rename_copy_ambiguity_and_historical_views(self):
        code = "fn compute(x: i32) -> i32 { x + 1 }"
        doc = self.open(code, "old.rs")
        note = self.annotate(doc, code, intent="symbol")
        historical = note["frontiers"]
        current = self.read(doc)
        self.edit(current, [{"start": 0, "end": len(code.encode()), "text": ""}])
        moved = self.open("fn calculate(x: i32) -> i32 { x + 1 }", "new.rs")
        resolved = self.a.request(
            "annotation.resolve", {"annotation_id": note["annotation_id"]}
        )
        self.assertEqual(resolved["semantic_resolution"]["confidence"], "inferred")
        self.assertEqual(
            resolved["semantic_resolution"]["targets"][0]["document_id"],
            moved["document_id"],
        )
        listed = self.a.request(
            "annotation.list", {"document_id": moved["document_id"]}
        )
        self.assertEqual(
            listed["annotations"][0]["annotation_id"], note["annotation_id"]
        )
        old = self.a.request(
            "annotation.read",
            {"annotation_id": note["annotation_id"], "frontiers": historical},
        )
        self.assertEqual(
            old["semantic_resolution"]["targets"][0]["document_id"], doc["document_id"]
        )
        self.open("fn calculate(x: i32) -> i32 { x + 1 }", "copy.rs")
        ambiguous = self.a.request(
            "annotation.read", {"annotation_id": note["annotation_id"]}
        )
        self.assertEqual(ambiguous["semantic_resolution"]["status"], "ambiguous")
        self.assertEqual(ambiguous["original"]["quote"], code)


class AssignmentTests(WorkspaceFixture):
    binary = BIN

    def setUp(self):
        super().setUp()
        self.a.close()
        self.database = self.root / "a.sqlite3"
        self.plan = self.root / "fixture.json"
        self.start()

    def start(self):
        root = self.root / "a"
        socket = self.root / "owner"
        self.owner = subprocess.Popen(
            [
                BIN,
                "serve",
                "--db",
                self.database,
                "--socket",
                socket,
                "--root",
                root,
                "--treesitter-config",
                self.treesitter_config,
            ]
        )
        self.addCleanup(self.owner.wait, 5)
        self.addCleanup(self.owner.terminate)
        self.a = WorkspaceClient(socket, "editor", server=self.owner)
        self.addCleanup(self.a.close)
        self.controller = Automation(
            self,
            root,
            socket,
            database=self.database,
            env=dict(os.environ, TEAMMATES_FIXTURE_PLAN=str(self.plan)),
        )
        self.jobs = self.controller.connect(self.a, "editor")

    def stop(self):
        self.jobs.close()
        self.controller.stop()
        self.a.close()
        self.owner.terminate()
        self.owner.wait(5)

    def assign(self, note, replacement):
        self.plan.write_text(json.dumps({"lines": replacement}))
        request = dict(
            op_id=str(uuid.uuid4()),
            annotation_id=note["annotation_id"],
            agent_id="teammates",
        )
        task = self.jobs.call("_teammates/jobs.assign", **request)
        result = self.jobs.finish(task)
        self.assertEqual(result["status"], "completed", result)
        self.assertEqual(task["mode"], "review")
        self.assertEqual(self.jobs.call("_teammates/jobs.assign", **request), task)
        self.assertEqual(self.jobs.pinned(task)["annotation_id"], note["annotation_id"])
        return task, result["draft"]

    def verify(self, task, draft):
        thread = self.a.hello["primary_thread_id"]
        candidate = self.a.call(
            "integration.prepare",
            thread_id=thread,
            file_id=task["file_id"],
            source_thread_id=task["thread_id"],
            proposal_id=draft["id"],
        )
        handle = dict(thread_id=thread, candidate_id=candidate["candidate_id"])
        proof = self.a.call("integration.verify", **handle)
        return dict(
            **handle, op_id=str(uuid.uuid4()), verification_id=proof["verification_id"]
        )

    def test_assign_two_agents_to_one_thread(self):
        doc = self.open("fn main() {}\n")
        note = self.annotate(doc, "main", body="Review this function.")
        target = {"annotation_id": note["annotation_id"]}
        with self.assertRaisesRegex(ValueError, "agent_configuration"):
            self.jobs.call(
                "_teammates/jobs.assign",
                **target,
                op_id=fixture_uuid("invalid"),
                command="./unregistered",
            )
        self.assertEqual(self.jobs.call("_teammates/jobs.assignments")["tasks"], [])
        tasks = [
            self.jobs.call(
                "_teammates/jobs.assign",
                **target,
                agent_id=name,
                op_id=fixture_uuid(name),
            )
            for name in ("review", "teammates")
        ]
        self.assertNotEqual(tasks[0]["run_id"], tasks[1]["run_id"])
        self.assertNotEqual(tasks[0]["actor"]["id"], tasks[1]["actor"]["id"])
        self.assertEqual(tasks[0]["actor"]["name"], "Code Reviewer")
        for task in tasks:
            result = self.jobs.finish(task)
            self.assertEqual(result["status"], "completed", result)
            self.assertEqual(bool(result.get("draft")), task["actor_id"] == "teammates")
            info = self.jobs.call("_teammates/jobs.assignment", task_id=task["id"])
            self.assertEqual(info["actor"], task["actor"])
            self.assertEqual(info["status"], "completed")
        self.assertEqual(self.read(doc)["text"], doc["text"])

    def test_plain_comments_do_not_dispatch_and_review_assignment_is_once(self):
        doc = self.open("fn main() {}\n")
        note = self.annotate(doc, "main", body="@teammates Add a comment.")
        self.assertEqual(self.jobs.call("_teammates/jobs.assignments")["tasks"], [])
        task, draft = self.assign(note, ["// reviewed", "fn main() {}", ""])
        self.assertEqual(len(self.jobs.call("_teammates/jobs.assignments")["tasks"]), 1)
        self.assertEqual(self.read(doc)["text"], doc["text"])
        command = self.verify(task, draft)
        receipt = self.a.request("integration.commit", command)
        self.assertEqual(self.a.request("integration.commit", command), receipt)
        self.assertEqual(self.read(doc)["text"], "// reviewed\nfn main() {}\n")
        history = self.a.request("thread.history", self.a.request("thread.read"))[
            "items"
        ]
        edits = [delta for delta in history if delta.get("task_id") == task["id"]]
        self.assertEqual(len(edits), 1)
        self.assertEqual(edits[0]["actor"], task["actor"])
        self.assertEqual(edits[0]["run_id"], task["run_id"])
        self.assertEqual(edits[0]["delta_id"], receipt["delta_id"])
        self.assertEqual(receipt["approver"]["kind"], "human")
        self.stop()
        self.a = self.client("a")
        self.assertIn("error", self.a.request_raw("task.list"))
        self.assertIn("error", self.a.request_raw("session.list"))

    def test_direct_grants_cannot_bypass_review(self):
        doc = self.open("fn main() {}\n")
        note = self.annotate(doc, "main")
        for option in (
            dict(mode="direct"),
            dict(mode="review", grant_id=str(uuid.uuid4())),
        ):
            with self.assertRaisesRegex(ValueError, "permission_denied"):
                self.jobs.call(
                    "_teammates/jobs.assign",
                    op_id=str(uuid.uuid4()),
                    annotation_id=note["annotation_id"],
                    agent_id="teammates",
                    **option,
                )
        for method in ("permission.grant", "permission.revoke", "proposal.commit"):
            for endpoint in (self.jobs, self.a):
                with self.assertRaises(ValueError):
                    endpoint.call(method)
        self.assertFalse(self.jobs.call("_teammates/jobs.assignments")["tasks"])
        self.assertEqual(self.read(doc)["text"], doc["text"])

    def test_stale_review_cannot_overwrite_newer_text(self):
        doc = self.open("fn main() {}\n")
        task, draft = self.assign(self.annotate(doc, "main"), ["fn changed() {}", ""])
        command = self.verify(task, draft)
        edited = self.edit(
            self.read(doc), [dict(start=0, end=0, text="// concurrent\n")]
        )
        self.assertIn("error", self.a.request_raw("integration.commit", command))
        self.assertEqual(self.read(doc)["text"], edited["text"])
        self.assertEqual(self.jobs.finish(task)["draft"]["status"], "proposed")

    def test_drafts_preserve_the_materialized_final_newline(self):
        for name, text in [("without.rs", "old"), ("with.rs", "old\n")]:
            with self.subTest(path=name):
                doc = self.open(text, name)
                replacement = text.replace("old", "new")
                task, draft = self.assign(
                    self.annotate(doc, "old"), replacement.split("\n")
                )
                self.assertEqual("\n".join(draft["base"]["lines"]), text)
                self.a.request("integration.commit", self.verify(task, draft))
                self.assertEqual(self.read(doc)["text"], replacement)

    def test_commit_retry_recovers_after_rollback_of_effect_or_receipt(self):
        for phase, table in [("effect", "workspace_state"), ("receipt", "proposals")]:
            with self.subTest(phase=phase):
                doc = self.open("fn main() {}\n", phase + ".rs")
                task, draft = self.assign(
                    self.annotate(doc, "main"), ["// once", "fn main() {}", ""]
                )
                command = self.verify(task, draft)
                with sqlite3.connect(self.database) as db:
                    db.execute(
                        f"CREATE TRIGGER injected_crash BEFORE UPDATE ON {table} BEGIN SELECT RAISE(ABORT,'injected failure'); END"
                    )
                self.assertIn(
                    "injected failure",
                    self.a.request_raw("integration.commit", command)["error"][
                        "message"
                    ],
                )
                self.stop()
                with sqlite3.connect(self.database) as db:
                    db.execute("DROP TRIGGER injected_crash")
                self.start()
                self.assertEqual(self.read(doc)["text"], doc["text"])
                self.assertEqual(self.jobs.finish(task)["draft"]["status"], "proposed")
                recovered = self.a.request("integration.commit", command)
                self.assertEqual(
                    self.a.request("integration.commit", command), recovered
                )
                self.assertEqual(self.read(doc)["text"], "// once\nfn main() {}\n")
                self.assertEqual(self.jobs.finish(task)["draft"]["status"], "applied")


if __name__ == "__main__":
    unittest.main(verbosity=2)
