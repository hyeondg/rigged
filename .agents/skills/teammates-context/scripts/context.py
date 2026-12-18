"""Read a snapshot of Teammates discussions through the ACP v2 workspace provider."""

import argparse
import json
import os
import select
import subprocess
import sys
import uuid


def request(stream, method, **params):
    request_id = uuid.uuid4().hex
    name = method if method == "initialize" else "_teammates/" + method
    message = {"jsonrpc": "2.0", "id": request_id, "method": name, "params": params}
    stream.stdin.write(json.dumps(message).encode() + b"\n")
    stream.stdin.flush()
    if not select.select([stream.stdout], [], [], 35)[0]:
        raise ValueError("provider timed out")
    line = stream.stdout.readline(8 * 1024 * 1024 + 1)
    if not line.endswith(b"\n"):
        raise ValueError("incomplete or oversized provider response")
    reply = json.loads(line)
    if reply.get("jsonrpc") != "2.0" or reply.get("id") != request_id:
        raise ValueError("unexpected provider response")
    if "error" in reply:
        raise ValueError(f"{method}: {reply['error']}")
    return reply["result"]


def renew(stream, handle):
    # Each invocation attaches a fresh connection. A saved digest by itself
    # cannot authorize a continuation on that connection.
    page = request(stream, "context.selection", **handle["seed"])
    if page["context"] != handle:
        raise ValueError("the pinned context has changed")
    return page["context"]


def discussion(note):
    original = note["original"]
    return {
        "id": note["annotation_id"],
        "frontiers": note["frontiers"],
        "status": note["status"],
        "original": {
            key: original[key]
            for key in (
                "document_id",
                "thread_id",
                "path",
                "frontiers",
                "start",
                "end",
                "quote",
            )
        },
        "resolution": note["resolution"],
        "semantic_resolution": note.get("semantic_resolution"),
        "comment": {key: note[key] for key in ("author", "created_at", "body")},
        "replies": sorted(
            note["replies"], key=lambda r: (r["created_at"], r["reply_id"])
        ),
    }


def context(stream, args):
    initialized = request(
        stream,
        "initialize",
        protocolVersion=2,
        info={"name": "teammates-context", "version": "1"},
        capabilities={},
    )
    meta = initialized["capabilities"]["_meta"]
    if initialized["protocolVersion"] != 2 or any(
        meta[group]["version"] != 1
        for group in ("teammates/workspace", "teammates/context")
    ):
        raise ValueError("unsupported provider protocol")
    hello = request(stream, "workspace.attach", client_instance_id=str(uuid.uuid4()))
    result = {"workspace_id": hello["workspace_id"]}
    if args.page:
        page = json.loads(args.page)
        handle = renew(stream, page["context"])
        return dict(
            result,
            selection=request(
                stream, "context.page", context=handle, offset=page["offset"]
            ),
        )
    if args.seed:
        return dict(
            result,
            selection=request(stream, "context.selection", **json.loads(args.seed)),
        )
    if args.thread:
        params = {"annotation_id": args.thread}
        if args.frontiers:
            params["frontiers"] = args.frontiers
        if args.handle:
            note = request(
                stream,
                "context.read",
                annotation_id=args.thread,
                context=renew(stream, json.loads(args.handle)),
            )
        else:
            note = request(stream, "annotation.read", **params)
        return dict(result, thread=discussion(note))

    frontiers = args.frontiers or request(stream, "workspace.subscribe")["frontiers"]
    if args.selection or args.focus:
        seed = {"frontiers": frontiers, "max_depth": args.depth}
        if args.selection:
            document, start, end = args.selection
            seed.update(document_id=document, start=int(start), end=int(end))
        else:
            seed["annotation_id"] = args.focus
        return dict(result, selection=request(stream, "context.selection", **seed))
    threads = []
    offset = args.offset
    while len(threads) < args.limit:
        ids = request(
            stream,
            "workspace.page",
            frontiers=frontiers,
            kind="annotations",
            offset=offset,
        )["ids"]
        if not ids:
            return dict(result, frontiers=frontiers, threads=threads, next_offset=None)
        for key in ids:
            offset += 1
            note = request(
                stream, "annotation.read", annotation_id=key, frontiers=frontiers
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
    return dict(result, frontiers=frontiers, threads=threads, next_offset=offset)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--binary", default=os.environ.get("TEAMMATES_BIN", "teammates")
    )
    parser.add_argument("--db", help="local archive database for --run")
    parser.add_argument("--root", help="project root for --run")
    parser.add_argument("--socket", default=os.environ.get("TEAMMATES_SOCKET"))
    selection = parser.add_mutually_exclusive_group()
    selection.add_argument(
        "--path", help="exact workspace-relative original or current path"
    )
    selection.add_argument("--thread", help="read one complete thread by ID")
    selection.add_argument(
        "--selection",
        nargs=3,
        metavar=("DOCUMENT_ID", "START", "END"),
        help="half-open UTF-8 byte range",
    )
    selection.add_argument("--focus", help="selection around a thread ID")
    selection.add_argument("--seed", help="JSON region seed from a selection")
    selection.add_argument("--page", help="JSON next object from a selection")
    selection.add_argument("--run", help="read the recorded context for a run ID")
    parser.add_argument("--handle", help="JSON context handle for --thread")
    parser.add_argument("--depth", type=int, choices=(0, 1), default=1)
    parser.add_argument("--limit", type=int, default=10)
    parser.add_argument("--offset", type=int, default=0)
    parser.add_argument(
        "--frontiers",
        help="retained frontiers for a selection, thread or continued list",
    )
    args = parser.parse_args()
    if args.run and not (args.db and args.root):
        parser.error("--run requires --db and --root")
    if not args.run and not args.socket:
        parser.error("set TEAMMATES_SOCKET or pass --socket")
    if not 1 <= args.limit <= 100 or args.offset < 0:
        parser.error("limit must be 1–100 and offset must be nonnegative")
    if args.offset and not args.frontiers:
        parser.error("continuing a list requires --frontiers")
    if args.handle and not args.thread:
        parser.error("--handle requires --thread")
    if args.frontiers and (args.handle or args.seed or args.page or args.run):
        parser.error("this handle, seed, page or run already pins its checkout")
    if args.offset and (args.selection or args.focus or args.thread):
        parser.error("use --page with a selection continuation")
    try:
        if args.run:
            raw = subprocess.check_output(
                [
                    args.binary,
                    "archive",
                    "--db",
                    args.db,
                    "--root",
                    args.root,
                    "context",
                    args.run,
                ],
                timeout=35,
            )
            result = {"run_context": json.loads(raw)}
        else:
            with subprocess.Popen(
                [args.binary, "provider", "--socket", args.socket],
                stdin=subprocess.PIPE,
                stdout=subprocess.PIPE,
            ) as client:
                try:
                    result = context(client, args)
                finally:
                    client.stdin.close()
                    try:
                        client.wait(timeout=3)
                    except subprocess.TimeoutExpired:
                        client.kill()
        print(json.dumps(result, ensure_ascii=False))
    except (
        OSError,
        ValueError,
        KeyError,
        TypeError,
        subprocess.SubprocessError,
    ) as error:
        sys.exit(f"Teammates context unavailable: {error}")


if __name__ == "__main__":
    main()
