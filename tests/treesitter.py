#!/usr/bin/env python3
"""Configuration-only language support and parser provenance over the real service.

Run after cargo test --workspace and cargo build. The Rust grammar is compiled from its cached pinned
dev dependency. Set TEAMMATES_TEST_PARSER_ROOT to a Neovim parser directory to require
the independent C grammar test; CI does so using its verified Neovim archive.
No network access is required.
"""

from __future__ import annotations

import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest
import uuid

from parser_fixtures import (
    C_QUERY,
    RUST_QUERY,
    installed_c_parser,
    invalid_abi_parser,
    library_suffix,
    rust_language,
    rust_parser,
    write_config,
)
from protocol import Client

BINARY = Path(
    os.environ.get(
        "TEAMMATES_BIN", Path(__file__).resolve().parents[1] / "target/debug/teammates"
    )
).resolve()


class TreeSitterTests(unittest.TestCase):
    def setUp(self) -> None:
        self.temp = tempfile.TemporaryDirectory(prefix="teammates-treesitter-")
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.db = self.root / "state.sqlite3"

    def connect(self, config: Path | None = None) -> Client:
        client = Client(self.root, self.db, treesitter_config=config, binary=BINARY)
        self.addCleanup(client.close)
        client.request("hello")
        return client

    def open(self, client: Client, path: str, text: str) -> dict:
        return client.request(
            "document.open", {"op_id": str(uuid.uuid4()), "path": path, "text": text}
        )

    def parsed(self, client: Client, document: dict) -> dict:
        return client.request(
            "semantic.symbols", {"document_id": document["document_id"]}
        )["documents"][0]

    def test_absent_configuration_does_not_select_a_builtin_grammar(self) -> None:
        client = self.connect()
        document = self.open(client, "source.rs", "fn unconfigured() {}\n")
        parsed = self.parsed(client, document)
        self.assertEqual(parsed["index_status"], "unconfigured")
        self.assertIsNone(parsed["parser_fingerprint"])
        self.assertEqual(parsed["occurrences"], [])
        self.assertEqual(
            client.request("document.read", {"document_id": document["document_id"]})[
                "text"
            ],
            document["text"],
        )

    def test_generic_fields_and_explicit_binding_do_not_mutate_document_version(
        self,
    ) -> None:
        config = write_config(self.root / "treesitter.json", [rust_language()])
        client = self.connect(config)
        code = "fn configured(value: i32) -> i32 { value + 1 }\n"
        document = self.open(client, "extensionless", code)
        self.assertEqual(self.parsed(client, document)["index_status"], "unconfigured")
        frontiers = client.request("workspace.status")["frontiers"]
        bound = client.request(
            "semantic.bind",
            {"document_id": document["document_id"], "language": "rust"},
        )
        self.assertEqual(bound["index_status"], "ready")
        self.assertEqual(bound["extraction_mode"], "generic_fields")
        function = next(
            item for item in bound["occurrences"] if item["name"] == "configured"
        )
        self.assertEqual(
            code[function["name_range"]["start"] : function["name_range"]["end"]],
            "configured",
        )
        self.assertEqual(
            code[function["body_range"]["start"] : function["body_range"]["end"]],
            "{ value + 1 }",
        )
        self.assertEqual(client.request("workspace.status")["frontiers"], frontiers)
        unknown = client.request(
            "semantic.bind",
            {"document_id": document["document_id"], "language": "not-installed"},
        )
        self.assertEqual(unknown["index_status"], "unconfigured")
        self.assertEqual(client.request("workspace.status")["frontiers"], frontiers)
        client.close()
        client = self.connect(config)
        self.assertEqual(
            self.parsed(client, document)["index_status"],
            "unconfigured",
            "process-local editor binding must not become replicated parser authority",
        )

    def test_new_language_routes_and_query_captures_are_configuration_only(
        self,
    ) -> None:
        parser = installed_c_parser()
        if parser is None:
            self.skipTest(
                "Set TEAMMATES_TEST_PARSER_ROOT to require the installed Neovim C-parser regression"
            )
        (self.root / "public-api.scm").write_text(C_QUERY, encoding="utf-8")
        config = write_config(
            self.root / "treesitter.json",
            [
                {
                    "name": "configured_c",
                    "parser": str(parser),
                    "symbol": "tree_sitter_c",
                    "extensions": ["custom"],
                    "filenames": ["Buildfile"],
                    "query_path": "public-api.scm",
                }
            ],
            documents={"mapped.unknown": "configured_c"},
        )
        client = self.connect(config)
        code = "int hidden(int x) { return x - 1; }\nint exposed(int x) { return x + 1; }\n"
        fingerprints = set()
        for path in ("code.custom", "Buildfile", "mapped.unknown"):
            with self.subTest(path=path):
                document = self.open(client, path, code)
                parsed = self.parsed(client, document)
                self.assertEqual(parsed["index_status"], "ready")
                self.assertEqual(parsed["language"], "configured_c")
                self.assertEqual(parsed["extraction_mode"], "tags_query")
                self.assertFalse(parsed["has_error"])
                self.assertEqual(
                    len(parsed["occurrences"]),
                    1,
                    "query predicates must filter unmatched declarations",
                )
                occurrence = parsed["occurrences"][0]
                self.assertEqual(occurrence["name"], "exposed")
                self.assertEqual(occurrence["kind"], "public_api")
                self.assertEqual(
                    code[
                        occurrence["body_range"]["start"] : occurrence["body_range"][
                            "end"
                        ]
                    ],
                    "{ return x + 1; }",
                )
                fingerprints.add(parsed["parser_fingerprint"])
        self.assertEqual(len(fingerprints), 1)
        unmapped = self.open(client, "unmapped.c", code)
        self.assertEqual(self.parsed(client, unmapped)["index_status"], "unconfigured")

    def test_parser_and_query_errors_are_diagnosed_without_disabling_other_languages(
        self,
    ) -> None:
        parser = rust_parser()
        incompatible = invalid_abi_parser(self.root)
        languages = [
            rust_language(),
            {
                "name": "missing",
                "parser": str(self.root / "missing.so"),
                "extensions": ["missing"],
            },
            {
                "name": "wrong_symbol",
                "parser": str(parser),
                "symbol": "tree_sitter_missing_symbol",
                "extensions": ["symbol"],
            },
            {"name": "invalid_abi", "parser": str(incompatible), "extensions": ["abi"]},
            {
                "name": "bad_query",
                "parser": str(parser),
                "symbol": "tree_sitter_rust",
                "extensions": ["query"],
                "query": "(node_that_does_not_exist) @definition.function",
            },
            {
                "name": "unsupported_predicate",
                "parser": str(parser),
                "symbol": "tree_sitter_rust",
                "extensions": ["predicate"],
                "query": '((function_item name: (identifier) @name) @definition.function (#set! role "declaration"))',
            },
        ]
        config = write_config(self.root / "treesitter.json", languages)
        client = self.connect(config)
        status = {
            entry["name"]: entry
            for entry in client.request("semantic.status")["languages"]
        }
        self.assertEqual(status["rust"]["status"], "ready")
        for name, suffix, expected in [
            ("missing", "missing", "parser_unavailable"),
            ("wrong_symbol", "symbol", "parser_error"),
            ("invalid_abi", "abi", "parser_error"),
            ("bad_query", "query", "query_error"),
            ("unsupported_predicate", "predicate", "query_error"),
        ]:
            with self.subTest(language=name):
                self.assertEqual(status[name]["status"], expected)
                self.assertTrue(status[name]["diagnostic"])
                document = self.open(client, "source." + suffix, "fn preserved() {}\n")
                parsed = self.parsed(client, document)
                self.assertEqual(parsed["index_status"], expected)
                self.assertTrue(parsed["diagnostic"])
                self.assertEqual(parsed["occurrences"], [])
                self.assertEqual(
                    client.request(
                        "document.read", {"document_id": document["document_id"]}
                    )["text"],
                    document["text"],
                )
        self.assertEqual(
            self.parsed(client, self.open(client, "working.rs", "fn works() {}"))[
                "index_status"
            ],
            "ready",
        )

    def test_restart_and_parser_fingerprint_guard_preserve_historical_evidence(
        self,
    ) -> None:
        config = write_config(
            self.root / "treesitter.json", [rust_language(query=RUST_QUERY)]
        )
        client = self.connect(config)
        code = "fn calculate(x: i32) -> i32 { x + 1 }"
        document = self.open(client, "source.rs", code)
        creation = {
            "op_id": str(uuid.uuid4()),
            "document_id": document["document_id"],
            "frontiers": document["frontiers"],
            "start": 0,
            "end": len(code.encode()),
            "body": "Explain this function.",
            "author": "human:test",
            "intent": "symbol",
        }
        annotation = client.request("annotation.create", creation)
        evidence = annotation["semantic"]
        original_frontiers = annotation["frontiers"]
        client.request(
            "document.edit",
            {
                "op_id": str(uuid.uuid4()),
                "document_id": document["document_id"],
                "base_frontiers": document["frontiers"],
                "edits": [{"start": 0, "end": 0, "text": "// later\n"}],
            },
        )
        client.close()

        # Identical grammar bytes at another installation path keep their
        # provenance identity; the filesystem location is not the identity.
        copied = self.root / ("copied-rust" + library_suffix())
        shutil.copyfile(rust_parser(), copied)
        write_config(config, [rust_language(parser=str(copied), query=RUST_QUERY)])
        client = self.connect(config)
        parsed = self.parsed(client, document)
        self.assertEqual(parsed["parser_fingerprint"], evidence["parser_fingerprint"])
        current = client.request(
            "annotation.read", {"annotation_id": annotation["annotation_id"]}
        )
        self.assertEqual(current["semantic"], evidence)
        self.assertEqual(current["semantic_resolution"]["status"], "present")
        historical = client.request(
            "annotation.read",
            {
                "annotation_id": annotation["annotation_id"],
                "frontiers": original_frontiers,
            },
        )
        self.assertEqual(historical["semantic_resolution"]["targets"][0]["quote"], code)
        self.assertEqual(historical["semantic_resolution"]["targets"][0]["start"], 0)
        client.close()

        # A revised query can produce identical syntax observations. Its bytes
        # still form part of parser/extraction provenance, so old evidence must
        # be re-evaluated without changing or invalidating native signatures.
        revised_query = RUST_QUERY + "\n; revised extraction configuration\n"
        write_config(config, [rust_language(parser=str(copied), query=revised_query)])
        client = self.connect(config)
        parsed = self.parsed(client, document)
        self.assertEqual(parsed["index_status"], "ready")
        self.assertNotEqual(
            parsed["parser_fingerprint"], evidence["parser_fingerprint"]
        )
        self.assertEqual(client.request("annotation.create", creation), annotation)
        stale = client.request(
            "annotation.read", {"annotation_id": annotation["annotation_id"]}
        )
        self.assertEqual(stale["semantic"], evidence)
        self.assertEqual(stale["semantic_resolution"]["status"], "pending")
        self.assertTrue(
            stale["resolution"]["targets"],
            "parser changes must retain independent positional evidence",
        )
        self.assertEqual(stale["original"]["quote"], code)

    def test_invalid_manifest_fails_before_serving_requests(self) -> None:
        environment = os.environ.copy()
        for name, config in [
            ("schema", {"schema_version": 99, "languages": []}),
            (
                "duplicate",
                {"schema_version": 1, "languages": [rust_language(), rust_language()]},
            ),
            (
                "conflicting-query",
                {
                    "schema_version": 1,
                    "languages": [
                        rust_language(query=RUST_QUERY, query_path="also.scm")
                    ],
                },
            ),
        ]:
            with self.subTest(case=name):
                path = self.root / (name + ".json")
                path.write_text(json.dumps(config), encoding="utf-8")
                process = subprocess.run(
                    [
                        str(BINARY),
                        "serve",
                        "--root",
                        str(self.root),
                        "--db",
                        str(self.root / (name + ".sqlite3")),
                        "--treesitter-config",
                        str(path),
                    ],
                    input='{"v":1,"id":"hello","method":"hello","params":{}}\n',
                    capture_output=True,
                    text=True,
                    timeout=10,
                    env=environment,
                )
                self.assertNotEqual(process.returncode, 0)
                self.assertIn("semantic_config", process.stderr)
                self.assertEqual(process.stdout, "")


if __name__ == "__main__":
    unittest.main(verbosity=2)
