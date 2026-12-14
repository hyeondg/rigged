"""Check an in-place upgrade using an independently built audited executable."""

import argparse
from pathlib import Path
import subprocess
import tempfile
import time

import protocol
import shared


def exercise(root: Path, baseline: Path):
    db = root / "old.sqlite3"
    protocol.BINARY = baseline.resolve()
    seed = dict(op_id="open", path="a.txt", text="original\n")
    old = protocol.Client(root, db)
    try:
        view = old.request("document.open", seed)
        comment = dict(
            op_id="comment",
            document_id=view["document_id"],
            version=view["version"],
            start=0,
            end=8,
            body="kept",
        )
        thread = old.request("annotation.create", comment)
        reply = old.request(
            "annotation.reply",
            dict(op_id="reply", annotation_id=thread["annotation_id"], body="legacy"),
        )
    finally:
        old.close()

    protocol.BINARY = shared.BIN
    upgraded = protocol.Client(root, db)
    try:
        assert upgraded.request("document.open", seed) == view
        assert upgraded.request("annotation.create", comment) == thread
    finally:
        upgraded.close()

    endpoint = root / "owner"
    owner = subprocess.Popen(
        [shared.BIN, "serve", "--db", db, "--root", root, "--socket", endpoint]
    )
    try:
        for _ in range(200):
            if endpoint.exists():
                break
            time.sleep(0.01)
        client = shared.Client(endpoint, "editor")
        try:
            cursor = client.call("workspace.subscribe")
            assert cursor["sequence"] == 3
            result = client.call(
                "annotation.reply",
                op_id="reply",
                annotation_id=thread["annotation_id"],
                body="new",
            )
            assert len(result["replies"]) == 2
            assert reply["replies"][0] in result["replies"]
            assert (
                client.call(
                    "document.read",
                    document_id=view["document_id"],
                    version=view["version"],
                )["text"]
                == "original\n"
            )
            assert client.call("workspace.subscribe")["sequence"] == 4
        finally:
            client.close()
    finally:
        owner.terminate()
        owner.wait(10)


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("baseline", type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as folder:
        exercise(Path(folder), args.baseline)
    print(
        "Legacy receipt, reply identity, historical source and change backfill verified"
    )
