"""Verify that incompatible workspace formats leave the original database readable."""

import argparse
from pathlib import Path
import subprocess
import tempfile

import protocol
import shared


def upgrade_history(root: Path, baseline: Path):
    db = root / "old.sqlite3"
    protocol.BINARY = baseline.resolve()
    config = root / "legacy-agents.json"
    config.write_text(
        '{"default":"test","agents":{"test":{"command":"/bin/false","args":[]}}}'
    )
    seed = dict(op_id=protocol.fixture_uuid("open"), path="a.txt", text="original\n")
    old = protocol.Client(root, db, acp_config=config)
    try:
        view = old.request("document.open", seed)
        comment = dict(
            op_id=protocol.fixture_uuid("comment"),
            document_id=view["document_id"],
            version=view["version"],
            start=0,
            end=8,
            body="kept",
        )
        thread = old.request("annotation.create", comment)
        reply = old.request(
            "annotation.reply",
            dict(
                op_id=protocol.fixture_uuid("reply"),
                annotation_id=thread["annotation_id"],
                body="legacy",
            ),
        )
        packet = old.request("workspace.export")
    finally:
        old.close()

    protocol.BINARY = shared.BIN
    rejected = subprocess.run(
        [shared.BIN, "serve", "--db", db, "--root", root],
        input=b"",
        capture_output=True,
        timeout=10,
    )
    assert rejected.returncode != 0 and b"unsupported_format" in rejected.stderr, (
        rejected
    )
    replica = protocol.Client(root, root / "replica.sqlite3")
    try:
        before = replica.request("thread.read")
        result = replica.request_raw(
            "workspace.import",
            {"op_id": protocol.fixture_uuid("import"), "envelope": packet},
        )
        assert result["error"]["code"] == "invalid_params", result
        assert replica.request("thread.read") == before
    finally:
        replica.close()

    protocol.BINARY = baseline.resolve()
    original = protocol.Client(root, db, acp_config=config)
    try:
        assert original.request("document.open", seed) == view
        assert original.request("annotation.create", comment) == thread
        assert (
            original.request(
                "annotation.read", dict(annotation_id=thread["annotation_id"])
            )["replies"]
            == reply["replies"]
        )
    finally:
        original.close()


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("baseline", type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as folder:
        upgrade_history(Path(folder), args.baseline)
    print("Workspace format boundary and original database readability verified")
