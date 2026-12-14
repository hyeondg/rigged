"""Read a snapshot of Rigged discussions over the shared owner's JSONL socket."""

import argparse
import json
import os
import socket
import sys
import uuid


def request(stream, method, **params):
    request_id = uuid.uuid4().hex
    message = {"v": 1, "id": request_id, "method": method, "params": params}
    stream.write(json.dumps(message).encode() + b"\n")
    stream.flush()
    while True:
        line = stream.readline(8 * 1024 * 1024 + 1)
        if not line.endswith(b"\n"):
            raise ValueError("incomplete or oversized owner response")
        reply = json.loads(line)
        if reply.get("id") == request_id:
            if "error" in reply:
                raise ValueError(f"{method}: {reply['error']}")
            return reply["result"]


def discussion(note):
    original = note["original"]
    return {
        "id": note["annotation_id"],
        "version": note["version"],
        "status": note["status"],
        "original": {
            key: original[key]
            for key in ("document_id", "path", "version", "start", "end", "quote")
        },
        "resolution": note["resolution"],
        "semantic_resolution": note.get("semantic_resolution"),
        "comment": {key: note[key] for key in ("author", "created_at", "body")},
        "replies": sorted(
            note["replies"], key=lambda r: (r["created_at"], r["reply_id"])
        ),
    }


def context(stream, args):
    hello = request(stream, "hello", client_instance_id=uuid.uuid4().hex)
    if hello["protocol_version"] != 1:
        raise ValueError("unsupported owner protocol")
    result = {"workspace_id": hello["workspace_id"]}
    if args.thread:
        note = request(stream, "annotation.read", annotation_id=args.thread)
        return dict(result, thread=discussion(note))

    version = args.version or request(stream, "workspace.subscribe")["version"]
    threads = []
    offset = args.offset
    while len(threads) < args.limit:
        ids = request(
            stream, "workspace.page", version=version, kind="annotations", offset=offset
        )["ids"]
        if not ids:
            return dict(result, version=version, threads=threads, next_offset=None)
        for key in ids:
            offset += 1
            note = request(
                stream, "annotation.read", annotation_id=key, version=version
            )
            original = note["original"]
            paths = [target.get("path") for target in note["resolution"]["targets"]]
            paths.extend(
                t.get("path")
                for t in note.get("semantic_resolution", {}).get("targets", [])
            )
            if args.path and args.path != original["path"] and args.path not in paths:
                continue
            threads.append(
                {
                    "id": key,
                    "path": original["path"],
                    "status": note["status"],
                    "preview": note["body"][:160],
                    "replies": len(note["replies"]),
                }
            )
            if len(threads) == args.limit:
                break
    return dict(result, version=version, threads=threads, next_offset=offset)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--socket", default=os.environ.get("RIGGED_SOCKET"))
    selection = parser.add_mutually_exclusive_group()
    selection.add_argument(
        "--path", help="exact workspace-relative original or current path"
    )
    selection.add_argument("--thread", help="read one complete thread by ID")
    parser.add_argument("--limit", type=int, default=10)
    parser.add_argument("--offset", type=int, default=0)
    parser.add_argument("--version", help="workspace version for continuing a list")
    args = parser.parse_args()
    if not args.socket:
        parser.error("set RIGGED_SOCKET or pass --socket")
    if not 1 <= args.limit <= 100 or args.offset < 0:
        parser.error("limit must be 1–100 and offset must be nonnegative")
    if args.offset and not args.version:
        parser.error("continuing a list requires --version")
    if args.thread and args.version:
        parser.error("--thread reads the latest discussion")
    try:
        with socket.socket(socket.AF_UNIX) as client:
            client.settimeout(10)
            client.connect(args.socket)
            with client.makefile("rwb") as stream:
                print(json.dumps(context(stream, args), ensure_ascii=False))
    except (OSError, ValueError, KeyError, TypeError) as error:
        sys.exit(f"Rigged context unavailable: {error}")


if __name__ == "__main__":
    main()
