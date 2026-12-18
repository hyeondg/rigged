#!/usr/bin/env python3
"""Replicated documents, semantic comments and execution authority over real pipes.

All agent work uses a local ACP test process. Source files are never modified
by these tests' sidecars; canonical state is read back from independent replicas.
"""

from pathlib import Path
import json
import tempfile
import unittest
from protocol import fixture_uuid
import uuid
import sqlite3
from protocol import Client
from shared import BIN, LEGACY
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
                "base_version": document["version"],
                "edits": edits,
            },
        )

    def sync(self, sender, recipient):
        return self.mutate(
            recipient,
            "workspace.import",
            {"envelope": sender.request("workspace.export")},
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
                "version": document["version"],
                "start": start,
                "end": start + len(quote.encode()),
                "body": body,
                "author": "human:test",
                "intent": intent,
            },
        )

    def assign(self, annotation, replacement, **extra):
        self.a.plan.write_text(
            json.dumps({"lines": replacement, "delay": extra.pop("delay", 0.05)})
        )
        request = dict(
            op_id=str(uuid.uuid4()),
            annotation_id=annotation["annotation_id"],
            agent_id="teammates",
            **extra,
        )
        return self.a.request("annotation.assign", request), request


class WorkspaceTests(WorkspaceFixture):
    binary = BIN

    def test_integration_composes_rename_and_disjoint_edits_without_child_discussions(
        self,
    ):
        document = self.open("a\nb\nc\n")
        root = self.a.request("thread.read")
        child = self.mutate(self.a, "thread.fork", dict(version=root["version"]))
        file = document["document_id"]
        branch = dict(thread_id=child["thread_id"], document_id=file)
        renamed = self.mutate(
            self.a,
            "document.rename",
            dict(**branch, observed_version=child["version"], path="moved.rs"),
        )
        edited = self.mutate(
            self.a,
            "document.replace",
            dict(**branch, base_version=renamed["version"], text="a\nb\n한\n"),
        )
        self.mutate(
            self.a,
            "annotation.create",
            dict(
                **branch, version=edited["version"], start=0, end=1, body="child only"
            ),
        )
        self.mutate(
            self.a,
            "document.replace",
            dict(document_id=file, base_version=root["version"], text="parent\nb\nc\n"),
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
        replica = self.client("integration-replica")
        self.sync(self.a, replica)
        self.assertEqual(self.read(document, replica)["text"], preview["text"])
        self.assertEqual(self.read(document, replica)["path"], "moved.rs")
        self.assertEqual(replica.request("annotation.list")["annotations"], [])

    def test_fork_ancestry_pages_use_immutable_checkpoints(self):
        capabilities = self.a.request("hello")["capabilities"]
        self.assertIn("thread_list", capabilities)
        self.assertIn("thread_ancestry", capabilities)
        document = self.open("original")
        root = self.a.request("thread.read")
        self.edit(document, [dict(start=0, end=8, text="advanced")])
        parent = self.mutate(self.a, "thread.fork", dict(version=root["version"]))
        child = self.mutate(self.a, "thread.fork", dict(thread_id=parent["thread_id"]))
        first = self.a.request(
            "thread.ancestry", dict(thread_id=child["thread_id"], limit=1)
        )
        self.assertFalse(first["done"])
        self.assertEqual(first["items"][0]["parent"], child["parent"])
        self.assertEqual(first["next"], parent["thread_id"])
        last = self.a.request("thread.ancestry", dict(thread_id=first["next"], limit=1))
        self.assertTrue(last["done"])
        self.assertIsNone(last["next"])
        self.assertEqual(last["items"][0]["parent"], parent["parent"])
        self.assertEqual(last["items"][0]["parent"]["version"], root["version"])
        head = self.a.request("thread.read", dict(thread_id=child["thread_id"]))
        history = self.a.request("thread.history", head)
        self.assertEqual(history["inherited_through"], 1)
        self.assertEqual(history["parent"], child["parent"])
        self.assertEqual(history["items"][0]["origin_thread_id"], root["thread_id"])
        self.assertEqual(len(self.a.request("thread.list")["items"]), 3)

    def test_branch_fencing_and_direct_parent_only(self):
        document = self.open("old")
        file = document["document_id"]
        root = self.a.request("thread.read")
        parent = self.mutate(self.a, "thread.fork", dict(version=root["version"]))
        source = self.mutate(
            self.a,
            "thread.fork",
            dict(thread_id=parent["thread_id"], version=parent["version"]),
        )
        child = dict(thread_id=source["thread_id"], document_id=file)
        changed = self.mutate(
            self.a,
            "document.replace",
            dict(**child, base_version=source["version"], text="new"),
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
                dict(**write, base_version=original["version"], text="other"),
            )
            self.mutate(
                self.a,
                "document.replace",
                dict(**write, base_version=middle["version"], text=original["text"]),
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
        child = self.mutate(self.a, "thread.fork", dict(version=root["version"]))
        file = document["document_id"]
        branch = dict(thread_id=child["thread_id"], document_id=file)
        self.mutate(
            self.a,
            "document.rename",
            dict(**branch, observed_version=child["version"], path="different.rs"),
        )
        parent = self.mutate(
            self.a,
            "document.rename",
            dict(document_id=file, observed_version=root["version"], path="another.rs"),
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
            dict(document_id=file, base_version=parent["version"]),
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
                "version": evidence["version"],
            },
        )
        self.assertEqual(source["text"], original["text"])
        self.assertEqual(source["path"], original["path"])
        self.assertEqual(
            self.a.request_raw("memory.search", {"query": "backoff"})["error"]["code"],
            "unknown_method",
        )
        self.assertEqual(self.a.request("memory.for_thread")["next"], 2)

    def test_two_process_offline_edits_and_annotations_converge_after_restart(self):
        doc = self.open("fn café() { value(); }\n")
        note = self.annotate(doc, "value()")
        b = self.client("b")
        self.sync(self.a, b)
        left = self.read(doc)
        right = self.read(doc, b)
        self.edit(left, [{"start": 0, "end": 0, "text": "// human\n"}])
        end = len(right["text"].encode())
        self.edit(right, [{"start": end, "end": end, "text": "// agent\n"}], b)
        self.sync(self.a, b)
        self.sync(b, self.a)
        expected = "// human\nfn café() { value(); }\n// agent\n"
        self.assertEqual(self.read(doc)["text"], expected)
        self.assertEqual(self.read(doc, b)["text"], expected)
        self.sync(b, self.a)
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
        historical = note["version"]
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
            {"annotation_id": note["annotation_id"], "version": historical},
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
    binary = LEGACY

    def test_assign_two_agents_to_one_thread(self):
        doc = self.open("fn main() {}\n")
        note = self.annotate(doc, "main", body="Review this function.")
        target = {"annotation_id": note["annotation_id"]}
        rejected = self.a.request_raw(
            "annotation.assign",
            dict(target, op_id=fixture_uuid("invalid"), command="./unregistered"),
        )
        self.assertEqual(rejected["error"]["code"], "agent_configuration")
        self.assertEqual(self.a.request("task.list")["tasks"], [])
        tasks = [
            self.mutate(self.a, "annotation.assign", dict(target, agent_id=agent))
            for agent in ("review", "teammates")
        ]
        self.assertNotEqual(tasks[0]["run_id"], tasks[1]["run_id"])
        self.assertNotEqual(tasks[0]["assignee"]["id"], tasks[1]["assignee"]["id"])
        self.assertEqual(tasks[0]["assignee"]["name"], "Code Reviewer")
        for task, status in zip(tasks, ("completed", "awaiting_review")):
            run = self.a.event("run.completed", task["run_id"])
            self.assertEqual(run["agent_id"], task["agent_id"])
            self.assertEqual(run["actor"], task["assignee"])
            info = self.a.request("task.get", {"task_id": task["id"]})
            self.assertEqual(info["status"], status)
        self.assertEqual(self.read(doc)["text"], doc["text"])

    def test_plain_comments_do_not_dispatch_and_review_assignment_is_once(self):
        text = "fn main() {}\n"
        doc = self.open(text)
        note = self.annotate(doc, "main", body="@teammates Add a comment.")
        self.assertEqual(self.a.request("task.list")["tasks"], [])
        task, request = self.assign(note, ["// reviewed", "fn main() {}", ""])
        self.assertEqual(task["mode"], "review")
        proposal = self.a.event("run.proposal", task["run_id"])
        self.a.event("run.completed", task["run_id"])
        self.assertEqual(self.read(doc)["text"], text)
        repeat = self.a.request("annotation.assign", request)
        self.assertEqual(repeat["id"], task["id"])
        self.assertEqual(len(self.a.request("session.list")["sessions"]), 1)
        self.assertEqual(proposal["document_id"], doc["document_id"])
        commit = dict(
            op_id=str(uuid.uuid4()),
            proposal_id=proposal["id"],
            document_id=doc["document_id"],
            expected_version=proposal["base_version"],
        )
        result = self.a.request("proposal.commit", commit)
        self.assertEqual(result["proposal"]["status"], "applied")
        self.assertEqual(self.read(doc)["text"], "// reviewed\nfn main() {}\n")
        self.assertEqual(result, self.a.request("proposal.commit", commit))
        head = self.a.request("thread.read")
        deltas = self.a.request("thread.history", head)["items"]
        edits = [entry for entry in deltas if entry["method"] == "document.replace"]
        self.assertEqual(len(edits), 1)
        self.assertEqual(edits[0]["actor"]["kind"], "agent")
        self.assertEqual(edits[0]["actor"], task["assignee"])
        self.assertEqual(edits[0]["run_id"], task["run_id"])
        self.assertEqual(edits[0]["base_version"], commit["expected_version"])
        self.assertEqual(edits[0]["delta_id"], result["document"]["delta_id"])
        by_id = {entry["delta_id"]: entry for entry in deltas}
        human = by_id[doc["delta_id"]]["actor"]
        self.assertEqual(human["kind"], "human")
        self.assertEqual(by_id[note["delta_id"]]["actor"], human)
        activity = [entry for entry in deltas if entry["task_id"] == task["id"]]
        self.assertEqual(activity[0]["actor"], human)
        self.assertEqual(activity[0]["discussion_id"], note["annotation_id"])
        self.assertTrue(any(entry["run_id"] == task["run_id"] for entry in activity))
        events = self.a.request(
            "session.events", {"session_id": proposal["session_id"]}
        )["events"]
        context = [e for e in events if e["kind"] == "run.context_pinned"][0]["payload"]
        self.assertTrue(context["available"])
        self.assertEqual(
            context["annotations"][0]["annotation_id"], note["annotation_id"]
        )
        b = self.client("b")
        self.sync(self.a, b)
        self.assertTrue(b.request("task.list")["replicated_assignments"])
        self.assertEqual(b.request("task.list")["tasks"], [])
        self.assertEqual(b.request("session.list")["sessions"], [])

    def test_direct_grant_is_explicit_scoped_and_rechecked_at_application(self):
        text = "fn main() {}\n"
        doc = self.open(text)
        note = self.annotate(doc, "main", body="@teammates Add a comment.")
        missing = self.a.request_raw(
            "annotation.assign",
            {
                "op_id": str(uuid.uuid4()),
                "annotation_id": note["annotation_id"],
                "mode": "direct",
                "agent_id": "teammates",
            },
        )
        self.assertEqual(missing["error"]["code"], "permission_denied")
        grant = self.mutate(
            self.a,
            "permission.grant",
            {"document_id": doc["document_id"], "agent_id": "teammates"},
        )
        task, _ = self.assign(
            note, ["// direct", "fn main() {}", ""], mode="direct", grant_id=grant["id"]
        )
        proposal = self.a.event("run.proposal", task["run_id"])
        self.a.event("run.completed", task["run_id"])
        self.assertEqual(proposal["status"], "applied")
        self.assertEqual(self.read(doc)["text"], "// direct\nfn main() {}\n")
        task, _ = self.assign(
            note,
            ["// must review", "fn main() {}", ""],
            mode="direct",
            grant_id=grant["id"],
            delay=0.25,
        )
        self.a.request("permission.revoke", {"grant_id": grant["id"]})
        second = self.a.event("run.proposal", task["run_id"])
        self.a.event("run.completed", task["run_id"])
        self.assertEqual(second["status"], "proposed")
        state = self.a.request("task.get", {"task_id": task["id"]})
        self.assertEqual(state["status"], "awaiting_review")
        self.assertIn("permission_denied", state["detail"])
        self.assertEqual(self.read(doc)["text"], "// direct\nfn main() {}\n")

    def test_stale_review_and_operation_reuse_cannot_overwrite_newer_text(self):
        doc = self.open("fn main() {}\n")
        note = self.annotate(doc, "main")
        task, _ = self.assign(note, ["fn changed() {}", ""])
        proposal = self.a.event("run.proposal", task["run_id"])
        self.a.event("run.completed", task["run_id"])
        live = self.read(doc)
        edited = self.edit(live, [{"start": 0, "end": 0, "text": "// concurrent\n"}])
        failure = self.a.request_raw(
            "proposal.commit",
            dict(
                op_id=str(uuid.uuid4()),
                proposal_id=proposal["id"],
                document_id=doc["document_id"],
                expected_version=proposal["base_version"],
            ),
        )
        self.assertEqual(failure["error"]["code"], "stale_version")
        self.assertEqual(self.read(doc)["text"], edited["text"])
        self.assertEqual(
            self.a.request("proposal.get", {"proposal_id": proposal["id"]})["status"],
            "proposed",
        )

    def test_canonical_broker_checks_the_materialized_final_newline(self):
        for name, text, should_apply in [
            ("without.rs", "old", False),
            ("with.rs", "old\n", True),
        ]:
            doc = self.open(text, name)
            session = self.a.request("session.open", {"title": "EOF regression"})
            snapshot = self.a.request(
                "buffer.capture",
                {
                    "session_id": session["id"],
                    "path": name,
                    "lines": ["old"],
                    "endofline": True,
                    "fileformat": "unix",
                    "lease": {
                        "editor_id": "test",
                        "bufnr": 1,
                        "generation": "1",
                        "changedtick": "1",
                    },
                },
            )
            self.a.plan.write_text(json.dumps({"lines": ["new"]}))
            run = self.a.request(
                "run.start",
                {
                    "session_id": session["id"],
                    "snapshot_id": snapshot["id"],
                    "prompt": "Change old to new.",
                    "agent_id": "teammates",
                },
            )
            proposal = self.a.event("run.proposal", run["id"])
            self.a.event("run.completed", run["id"])
            response = self.a.request_raw(
                "proposal.commit",
                {
                    "op_id": str(uuid.uuid4()),
                    "proposal_id": proposal["id"],
                    "document_id": doc["document_id"],
                    "expected_version": doc["version"],
                },
            )
            if should_apply:
                self.assertEqual(response["result"]["document"]["text"], "new\n")
            else:
                self.assertEqual(response["error"]["code"], "stale_version")
                self.assertEqual(self.read(doc)["text"], "old")

    def test_explicit_commit_retry_recovers_before_or_after_the_crdt_effect(self):
        for phase in ["before_effect", "before_receipt"]:
            with self.subTest(phase=phase):
                doc = self.open("fn main() {}\n", phase + ".rs")
                note = self.annotate(doc, "main")
                task, _ = self.assign(note, ["// once", "fn main() {}", ""])
                proposal = self.a.event("run.proposal", task["run_id"])
                self.a.event("run.completed", task["run_id"])
                command = dict(
                    op_id=str(uuid.uuid4()),
                    proposal_id=proposal["id"],
                    document_id=doc["document_id"],
                    expected_version=proposal["base_version"],
                )
                # Fault injection at actual durable boundaries, not a timing
                # assertion. The sidecar remains the only application writer.
                with sqlite3.connect(self.root / "a.sqlite3") as db:
                    if phase == "before_effect":
                        db.execute(
                            "CREATE TRIGGER injected_crash BEFORE UPDATE ON workspace_state BEGIN SELECT RAISE(ABORT,'injected effect failure'); END"
                        )
                    else:
                        db.execute(
                            "CREATE TRIGGER injected_crash BEFORE UPDATE ON proposals WHEN NEW.status='applied' BEGIN SELECT RAISE(ABORT,'injected receipt failure'); END"
                        )
                response = self.a.request_raw("proposal.commit", command)
                self.assertIn("error", response)
                self.a.close(kill=True)
                with sqlite3.connect(self.root / "a.sqlite3") as db:
                    db.execute("DROP TRIGGER injected_crash")
                self.a = self.client("a")
                self.assertEqual(
                    self.a.request("proposal.get", {"proposal_id": proposal["id"]})[
                        "status"
                    ],
                    "unknown",
                )
                expected = (
                    "fn main() {}\n"
                    if phase == "before_effect"
                    else "// once\nfn main() {}\n"
                )
                self.assertEqual(self.read(doc)["text"], expected)
                recovered = self.a.request("proposal.commit", command)
                self.assertEqual(recovered["proposal"]["status"], "applied")
                self.assertEqual(self.read(doc)["text"], "// once\nfn main() {}\n")
                self.assertEqual(
                    self.a.request("task.get", {"task_id": task["id"]})["status"],
                    "applied",
                )
                self.assertEqual(recovered, self.a.request("proposal.commit", command))


if __name__ == "__main__":
    unittest.main(verbosity=2)
