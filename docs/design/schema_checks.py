"""Executable invariants for schema.sql; Python standard library only.

Run: python schema_checks.py

Scope: SQLite constraints, immutability, event graph edges, identity/deduplication,
FTS maintenance, and the documented generation-CAS predicate. This does not
implement an agent, validate Rig serialization, verify Delta integration, execute
filesystem/editor edits, prove CRDT convergence, or establish exactly-once effects.
"""

from __future__ import annotations

import hashlib
import json
from pathlib import Path
import sqlite3
import unittest


SCHEMA = Path(__file__).with_name("schema.sql")
NOW = "2026-12-13T00:00:00Z"


class SchemaChecks(unittest.TestCase):
    def setUp(self):
        self.db = sqlite3.connect(":memory:")
        self.db.executescript(SCHEMA.read_text())
        self.db.execute("INSERT INTO projects VALUES ('p', 'Example', NULL)")
        self.db.execute("INSERT INTO actors VALUES ('a', 'agent', 'Rig worker')")
        self.db.execute(
            "INSERT INTO workspaces(workspace_id, project_id, root_uri) "
            "VALUES ('w', 'p', 'file:///example')"
        )
        self.db.execute(
            "INSERT INTO sessions(session_id, project_id, title) VALUES ('s', 'p', 'Session')"
        )
        self.sequence = 0
        self.snapshot(0)
        self.db.execute(
            "UPDATE workspaces SET current_snapshot_id = 's0' WHERE workspace_id = 'w'"
        )
        self.db.execute(
            "INSERT INTO runs(run_id, project_id, session_id, workspace_id, "
            "start_snapshot_id, status, provider_name, model_name) "
            "VALUES ('r', 'p', 's', 'w', 's0', 'created', 'example', 'example-model')"
        )
        self.request("q1", 1)
        self.db.commit()

    def tearDown(self):
        self.db.close()

    def blob(self, content: str | bytes, media_type="text/plain") -> str:
        if isinstance(content, str):
            content = content.encode("utf-8")
        digest = hashlib.sha256(content).hexdigest()
        self.db.execute(
            "INSERT OR IGNORE INTO blobs VALUES (?, ?, ?, ?)",
            (digest, media_type, len(content), content),
        )
        # Cryptographic agreement belongs to the host helper, not schema.sql.
        actual = self.db.execute("SELECT content FROM blobs WHERE hash = ?", (digest,)).fetchone()[0]
        self.assertEqual(actual, content)
        return digest

    def event(self, event_id: str, *, sequence=None, producer="producer", project="p"):
        if sequence is None:
            self.sequence += 1
            sequence = self.sequence
        self.db.execute(
            "INSERT INTO events(event_id, project_id, actor_id, producer_id, "
            "producer_sequence, kind, schema_version, payload_hash, recorded_at) "
            "VALUES (?, ?, NULL, ?, ?, 'example', 1, ?, ?)",
            (event_id, project, producer, sequence, self.blob("{}", "application/json"), NOW),
        )

    def snapshot(self, generation: int):
        body = f"fn example() {{ /* version {generation} */ }}\n"
        content_hash = self.blob(body)
        self.event(f"capture{generation}")
        self.db.execute(
            "INSERT INTO file_versions(file_version_id, project_id, logical_file_id, "
            "content_hash, observed_event_id, origin, content_representation, encoding, "
            "line_endings, final_newline, editor_instance_id, buffer_number, "
            "attachment_generation, changedtick) "
            "VALUES (?, 'p', 'logical-main', ?, ?, 'editor_unknown', 'editor_text_lf_utf8', "
            "'utf-8', 'lf', 1, 'editor-incarnation-1', 1, 1, ?)",
            (f"v{generation}", content_hash, f"capture{generation}", generation + 20),
        )
        manifest = json.dumps({"src/main.rs": {"hash": content_hash, "mode": "regular"}}, sort_keys=True)
        self.db.execute(
            "INSERT INTO manifests VALUES (?, 'p', ?)",
            (f"m{generation}", self.blob(manifest, "application/json")),
        )
        self.db.execute(
            "INSERT INTO manifest_entries VALUES ('p', ?, 'src/main.rs', ?, 'regular')",
            (f"m{generation}", f"v{generation}"),
        )
        self.db.execute(
            "INSERT INTO snapshots VALUES (?, 'p', 'w', ?, ?, ?, NULL, ?)",
            (f"s{generation}", generation, f"m{generation}", f"capture{generation}", NOW),
        )
        return content_hash

    def request(self, request_id: str, turn: int):
        self.event(f"request-{request_id}")
        request_hash = self.blob('{"messages":[]}', "application/json")
        context_hash = self.blob('{"excerpts":[],"dependencies":[]}', "application/json")
        run_generation = self.db.execute("SELECT generation FROM runs WHERE run_id='r'").fetchone()[0]
        self.db.execute(
            "INSERT INTO model_requests VALUES (?, 'p', 'r', ?, ?, 1, 's0', ?, "
            "'example', 'example-model', 'projection-v1', ?, NULL, ?)",
            (request_id, run_generation, turn, f"request-{request_id}", request_hash, context_hash),
        )

    def invocation(self, invocation_id: str, request_id="q1", ordinal=0, key=None):
        self.event(f"prepare-{invocation_id}")
        self.db.execute(
            "INSERT INTO tool_invocations(invocation_id, project_id, run_id, request_id, "
            "call_ordinal, provider_tool_call_id, tool_name, arguments_hash, effect_kind, "
            "idempotency_key, status, prepared_event_id) "
            "VALUES (?, 'p', 'r', ?, ?, 'provider-reuses-this-id', 'propose_edit', ?, "
            "'idempotent_write', ?, 'prepared', ?)",
            (invocation_id, request_id, ordinal, self.blob("{}"), key, f"prepare-{invocation_id}"),
        )

    def proposal(self):
        self.event("proposal")
        self.db.execute(
            "INSERT INTO edit_proposals(proposal_id, project_id, run_id, "
            "base_snapshot_id, proposed_event_id, status) "
            "VALUES ('ep', 'p', 'r', 's0', 'proposal', 'proposed')"
        )
        before = self.db.execute("SELECT content_hash FROM file_versions WHERE file_version_id='v0'").fetchone()[0]
        after = self.blob("fn example() { improved(); }\n")
        self.db.execute(
            "INSERT INTO edit_files(project_id, proposal_id, relative_path, operation, "
            "expected_file_version_id, expected_content_hash, resulting_content_hash) "
            "VALUES ('p', 'ep', 'src/main.rs', 'modify', 'v0', ?, ?)",
            (before, after),
        )
        return before, after

    def outbox(self, sequence=1):
        self.db.execute(
            "INSERT INTO delta_outbox(project_id, session_id, source_event_id, "
            "delta_thread_reference, source, external_id, sequence, record_hash) "
            "VALUES ('p', 's', 'capture0', 'returned-reference', 'example-plugin', 'external-s', ?, ?)",
            (sequence, self.blob('{"sequence":' + str(sequence) + '}')),
        )

    def test_foreign_keys_enabled_and_schema_consistent(self):
        self.assertEqual(self.db.execute("PRAGMA foreign_keys").fetchone()[0], 1)
        self.assertEqual(self.db.execute("PRAGMA recursive_triggers").fetchone()[0], 1)
        self.assertEqual(self.db.execute("PRAGMA foreign_key_check").fetchall(), [])

    def test_null_text_identity_is_rejected(self):
        # Ordinary SQLite rowid tables do not imply NOT NULL for TEXT PRIMARY KEY.
        with self.assertRaises(sqlite3.IntegrityError):
            self.db.execute("INSERT INTO projects VALUES (NULL, 'No identity', NULL)")

    def test_duplicate_producer_sequence_rejected(self):
        self.event("dedup-a", producer="external", sequence=1)
        with self.assertRaises(sqlite3.IntegrityError):
            self.event("dedup-b", producer="external", sequence=1)

    def test_same_sequence_for_different_producers_allowed(self):
        self.event("producer-a", producer="a", sequence=1)
        self.event("producer-b", producer="b", sequence=1)

    def test_orphan_parent_rejected(self):
        with self.assertRaises(sqlite3.IntegrityError):
            self.db.execute("INSERT INTO event_parents VALUES ('p', 'capture0', 'missing')")

    def test_parent_edge_cannot_cross_project(self):
        self.db.execute("INSERT INTO projects VALUES ('other', 'Other', NULL)")
        self.event("other-event", project="other")
        with self.assertRaises(sqlite3.IntegrityError):
            self.db.execute("INSERT INTO event_parents VALUES ('p', 'capture0', 'other-event')")

    def test_arrival_order_is_not_causal_order(self):
        self.event("arrived-first-child")
        self.event("arrived-later-parent")
        self.db.execute(
            "INSERT INTO event_parents VALUES ('p', 'arrived-first-child', 'arrived-later-parent')"
        )
        child_order = self.db.execute("SELECT local_order FROM events WHERE event_id='arrived-first-child'").fetchone()[0]
        parent_order = self.db.execute("SELECT local_order FROM events WHERE event_id='arrived-later-parent'").fetchone()[0]
        self.assertLess(child_order, parent_order)

    def test_causal_cycle_rejected(self):
        for event_id in ("a", "b", "c"):
            self.event(event_id)
        self.db.execute("INSERT INTO event_parents VALUES ('p', 'b', 'a')")
        self.db.execute("INSERT INTO event_parents VALUES ('p', 'c', 'b')")
        with self.assertRaisesRegex(sqlite3.IntegrityError, "causal cycle"):
            self.db.execute("INSERT INTO event_parents VALUES ('p', 'a', 'c')")

    def test_events_cannot_be_modified_or_deleted(self):
        for statement in (
            "UPDATE events SET kind='rewritten' WHERE event_id='capture0'",
            "DELETE FROM events WHERE event_id='capture0'",
        ):
            with self.subTest(statement=statement), self.assertRaises(sqlite3.IntegrityError):
                self.db.execute(statement)

    def test_replace_cannot_bypass_event_or_blob_immutability(self):
        self.event("unreferenced-event", producer="replace-producer", sequence=1)
        with self.assertRaisesRegex(sqlite3.IntegrityError, "append-only"):
            self.db.execute(
                "INSERT OR REPLACE INTO events(event_id, project_id, producer_id, "
                "producer_sequence, kind, schema_version, payload_hash, recorded_at) "
                "VALUES ('unreferenced-event', 'p', 'replace-producer', 1, 'changed', 1, ?, ?)",
                (self.blob("{}"), NOW),
            )
        digest = self.blob("old")
        with self.assertRaisesRegex(sqlite3.IntegrityError, "immutable"):
            self.db.execute(
                "INSERT OR REPLACE INTO blobs VALUES (?, 'text/plain', 3, ?)",
                (digest, b"new"),
            )

    def test_published_manifest_rejects_late_entries(self):
        with self.assertRaisesRegex(sqlite3.IntegrityError, "sealed"):
            self.db.execute("INSERT INTO manifest_entries VALUES ('p', 'm0', 'extra.rs', 'v0', 'regular')")

    def test_historical_records_and_request_body_immutable(self):
        for statement in (
            "UPDATE file_versions SET changedtick=100 WHERE file_version_id='v0'",
            "UPDATE snapshots SET generation=3 WHERE snapshot_id='s0'",
            "UPDATE model_requests SET model_name='different' WHERE request_id='q1'",
        ):
            with self.subTest(statement=statement), self.assertRaises(sqlite3.IntegrityError):
                self.db.execute(statement)

    def test_missing_blob_rejected(self):
        with self.assertRaises(sqlite3.IntegrityError):
            self.db.execute("INSERT INTO manifests VALUES ('bad', 'p', ?)", ("0" * 64,))

    def test_blob_size_constraint_but_digest_is_host_responsibility(self):
        with self.assertRaises(sqlite3.IntegrityError):
            self.db.execute("INSERT INTO blobs VALUES (?, 'text/plain', 99, ?)", ("a" * 64, b"x"))
        # SQL accepts a well-shaped incorrect digest: a deliberate boundary test.
        self.db.execute("INSERT INTO blobs VALUES (?, 'text/plain', 1, ?)", ("b" * 64, b"x"))
        self.assertNotEqual("b" * 64, hashlib.sha256(b"x").hexdigest())

    def test_editor_unknown_capture_has_editor_version_without_claiming_human(self):
        row = self.db.execute(
            "SELECT v.origin, v.editor_instance_id, v.attachment_generation, v.changedtick, "
            "v.content_representation, v.final_newline, e.actor_id "
            "FROM file_versions v JOIN events e ON e.event_id=v.observed_event_id "
            "WHERE v.file_version_id='v0'"
        ).fetchone()
        self.assertEqual(row, ("editor_unknown", "editor-incarnation-1", 1, 20,
                               "editor_text_lf_utf8", 1, None))

    def test_generation_cas_rejects_stale_writer(self):
        self.db.execute("BEGIN IMMEDIATE")
        self.snapshot(1)
        first = self.db.execute(
            "UPDATE workspaces SET generation=generation+1, current_snapshot_id='s1' "
            "WHERE workspace_id='w' AND generation=0"
        )
        self.assertEqual(first.rowcount, 1)
        self.db.commit()
        self.db.execute("BEGIN IMMEDIATE")
        stale = self.db.execute(
            "UPDATE workspaces SET generation=generation+1, current_snapshot_id='s1' "
            "WHERE workspace_id='w' AND generation=0"
        )
        self.assertEqual(stale.rowcount, 0)
        self.db.rollback()  # The host must check rowcount and perform this rollback.
        self.assertEqual(self.db.execute("SELECT generation FROM workspaces").fetchone()[0], 1)

    def test_workspace_generation_must_match_snapshot(self):
        with self.assertRaises(sqlite3.IntegrityError):
            self.db.execute("UPDATE workspaces SET generation=99 WHERE workspace_id='w'")

    def test_run_generation_fences_late_response_after_cancellation(self):
        captured = self.db.execute("SELECT run_generation FROM model_requests WHERE request_id='q1'").fetchone()[0]
        self.db.execute("BEGIN IMMEDIATE")
        cancelled = self.db.execute(
            "UPDATE runs SET generation=generation+1, status='cancel_requested' "
            "WHERE run_id='r' AND generation=?", (captured,),
        )
        self.assertEqual(cancelled.rowcount, 1)
        self.event("cancel-requested")
        self.db.commit()
        late = self.db.execute(
            "UPDATE runs SET status='running' WHERE run_id='r' AND generation=?", (captured,),
        )
        self.assertEqual(late.rowcount, 0)
        self.assertEqual(self.db.execute("SELECT status, generation FROM runs").fetchone(),
                         ("cancel_requested", captured + 1))

    def test_checkpoint_requires_format_and_rig_version(self):
        checkpoint = self.blob('{"native_messages":[]}', "application/json")
        with self.assertRaises(sqlite3.IntegrityError):
            self.db.execute("UPDATE runs SET checkpoint_hash=? WHERE run_id='r'", (checkpoint,))
        self.db.execute(
            "UPDATE runs SET checkpoint_hash=?, checkpoint_format='AgentRunCheckpoint', "
            "checkpoint_version=1, rig_version='PINNED_BY_IMPLEMENTATION' WHERE run_id='r'",
            (checkpoint,),
        )

    def test_reused_provider_tool_id_allowed_with_distinct_host_ids(self):
        self.request("q2", 2)
        self.invocation("host-1", "q1")
        self.invocation("host-2", "q2")
        self.assertEqual(self.db.execute("SELECT count(*) FROM tool_invocations").fetchone()[0], 2)

    def test_request_call_ordinal_and_idempotency_key_deduplicate(self):
        self.invocation("host-1", ordinal=0, key="apply-1")
        with self.assertRaises(sqlite3.IntegrityError):
            self.invocation("host-2", ordinal=0, key="apply-2")
        with self.assertRaises(sqlite3.IntegrityError):
            self.invocation("host-3", ordinal=1, key="apply-1")

    def test_unknown_tool_outcome_is_representable(self):
        self.invocation("host-unknown")
        self.event("crash-observed")
        self.db.execute(
            "UPDATE tool_invocations SET status='unknown', execution_attempts=1, "
            "outcome_event_id='crash-observed' WHERE invocation_id='host-unknown'"
        )
        self.assertEqual(self.db.execute("SELECT status, result_hash FROM tool_invocations").fetchone(), ("unknown", None))

    def test_tool_intent_cannot_change_after_preparation(self):
        self.invocation("host-1")
        with self.assertRaises(sqlite3.IntegrityError):
            self.db.execute("UPDATE tool_invocations SET tool_name='run_shell'")

    def test_edit_hash_must_match_its_base_file_version(self):
        self.proposal()
        with self.assertRaises(sqlite3.IntegrityError):
            self.db.execute(
                "INSERT INTO edit_files(project_id, proposal_id, relative_path, operation, "
                "expected_file_version_id, expected_content_hash, resulting_content_hash) "
                "VALUES ('p', 'ep', 'bad.rs', 'modify', 'v0', ?, ?)",
                (self.blob("wrong base"), self.blob("new value")),
            )

    def test_partial_multifile_application_is_not_forced_atomic(self):
        _, after = self.proposal()
        self.event("accepted")
        self.event("file-a-applied")
        self.event("file-b-failed")
        self.event("partial-outcome")
        self.db.execute(
            "INSERT INTO edit_files(project_id, proposal_id, relative_path, operation, "
            "resulting_content_hash, status, outcome_event_id) "
            "VALUES ('p', 'ep', 'src/new.rs', 'create', ?, 'failed', 'file-b-failed')",
            (self.blob("new file"),),
        )
        self.db.execute(
            "UPDATE edit_files SET status='applied', observed_exists=1, "
            "observed_content_hash=?, outcome_event_id='file-a-applied' "
            "WHERE relative_path='src/main.rs'", (after,),
        )
        self.db.execute(
            "UPDATE edit_proposals SET status='partially_applied', decision_event_id='accepted', "
            "outcome_event_id='partial-outcome' WHERE proposal_id='ep'"
        )
        self.assertEqual(set(self.db.execute("SELECT status FROM edit_files").fetchall()), {("applied",), ("failed",)})

    def test_recovered_matching_hash_remains_postcondition_observed(self):
        _, after = self.proposal()
        self.event("recovered-file")
        self.db.execute(
            "UPDATE edit_files SET status='postcondition_observed', observed_exists=1, "
            "observed_content_hash=?, outcome_event_id='recovered-file'", (after,),
        )
        self.assertEqual(self.db.execute("SELECT status FROM edit_files").fetchone()[0], "postcondition_observed")
        # A different observed hash cannot claim the intended postcondition.
        with self.assertRaises(sqlite3.IntegrityError):
            self.db.execute("UPDATE edit_files SET observed_content_hash=?", (self.blob("other"),))

    def test_postcondition_requires_an_actual_observation(self):
        _, after = self.proposal()
        self.event("recovery")
        with self.assertRaises(sqlite3.IntegrityError):
            self.db.execute(
                "UPDATE edit_files SET status='postcondition_observed', outcome_event_id='recovery'"
            )
        with self.assertRaises(sqlite3.IntegrityError):
            self.db.execute("UPDATE edit_files SET observed_content_hash=?", (after,))

    def test_outbox_sequence_unique_and_content_immutable(self):
        self.outbox()
        with self.assertRaises(sqlite3.IntegrityError):
            self.outbox()
        with self.assertRaises(sqlite3.IntegrityError):
            self.db.execute("UPDATE delta_outbox SET record_hash=?", (self.blob("changed"),))

    def test_outbox_confirmation_requires_receipt_and_ack_scope(self):
        self.outbox()
        with self.assertRaises(sqlite3.IntegrityError):
            self.db.execute("UPDATE delta_outbox SET state='recorded'")
        receipt = self.blob('{"status":"recorded"}', "application/json")
        self.db.execute(
            "UPDATE delta_outbox SET state='recorded', receipt_hash=?, "
            "acknowledgement_scope='local', attempts=1", (receipt,),
        )
        self.assertEqual(self.db.execute("SELECT acknowledgement_scope FROM delta_outbox").fetchone()[0], "local")

    def test_fts_projection_rebuild_update_delete(self):
        self.db.execute(
            "INSERT INTO memory_documents(memory_id, project_id, source_event_id, "
            "source_snapshot_id, chunk_number, chunker_version, body_hash, body, "
            "provenance_hash, status) VALUES ('memory', 'p', 'capture0', 's0', 0, "
            "'v1', ?, 'parser transaction', ?, 'active')",
            (self.blob("parser transaction"), self.blob('{"sources":["capture0"]}')),
        )
        query = (
            "SELECT m.memory_id FROM memory_fts f JOIN memory_documents m ON m.rowid=f.rowid "
            "WHERE memory_fts MATCH ? AND m.project_id='p' AND m.status='active'"
        )
        self.assertEqual(self.db.execute(query, ("parser",)).fetchall(), [("memory",)])
        self.db.execute("INSERT INTO memory_fts(memory_fts) VALUES ('rebuild')")
        self.assertEqual(self.db.execute(query, ("transaction",)).fetchall(), [("memory",)])
        self.db.execute("UPDATE memory_documents SET body='compiler', body_hash=?", (self.blob("compiler"),))
        self.assertEqual(self.db.execute(query, ("parser",)).fetchall(), [])
        self.assertEqual(self.db.execute(query, ("compiler",)).fetchall(), [("memory",)])
        self.db.execute("DELETE FROM memory_documents")
        self.assertEqual(self.db.execute(query, ("compiler",)).fetchall(), [])


if __name__ == "__main__":
    unittest.main(verbosity=2)
