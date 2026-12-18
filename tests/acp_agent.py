#!/usr/bin/env python3
"""Independent ACP v2 test agent. No access to Teammates internals."""

import json
import os
from pathlib import Path
import sys
import time

mode = sys.argv[1]
session = "fixture-" + mode


def send(**fields):
    print(json.dumps({"jsonrpc": "2.0", **fields}, ensure_ascii=False), flush=True)


def respond(method, result):
    request = json.loads(input())
    assert request["method"] == method
    send(id=request["id"], result=result)
    return request["params"]


def call(method, **args):
    send(id=method, method=method, params={"sessionId": session, **args})
    message = json.loads(input())
    assert message["id"] == method
    return message["result"]


def update(kind, **fields):
    send(
        method="session/update",
        params={"sessionId": session, "update": {"sessionUpdate": kind, **fields}},
    )


init = respond(
    "initialize",
    {
        "protocolVersion": 2,
        "info": {"name": "fixture", "version": "1"},
        "capabilities": {"session": {}},
    },
)
assert init["protocolVersion"] == 2 and init["info"]["name"] == "teammates"
assert "fs" not in init["capabilities"]
meta = init["capabilities"]["_meta"]
assert bool(meta.get("teammates/read_text_file")) == (mode != "restricted")
assert bool(meta.get("teammates/propose_edit")) == (
    mode not in {"review", "restricted"}
)
access = meta["teammates/access"]
assert access == {
    "role": "agent",
    "grants": {
        "allow_read_file": bool(meta.get("teammates/read_text_file")),
        "allow_read_context": mode != "restricted",
        "allow_drafts": bool(meta.get("teammates/propose_edit")),
    },
}
assert meta.get("teammates/context", False) == access["grants"]["allow_read_context"]
respond("session/new", {"sessionId": session})
frame = json.loads(input())
assert frame["method"] == "session/prompt" and frame["params"]["sessionId"] == session
assert frame["params"]["_meta"]["teammates"]["access"] == access
if mode != "restricted":
    send(id=frame["id"], result={"messageId": "user"})
update("state_update", state="idle")
update("user_message", messageId="user", content=frame["params"]["prompt"])
update("state_update", state="running")
blocks = frame["params"]["prompt"]
context = json.loads(blocks[-2]["text"])
prompt = blocks[-1]["text"]
plan = {}
if path := os.getenv("TEAMMATES_FIXTURE_PLAN"):
    if Path(path).exists():
        plan = json.loads(Path(path).read_text())
if plan.get("observe_cancel"):
    Path(path).with_suffix(".ready").touch()
    assert json.loads(input()) == {
        "jsonrpc": "2.0",
        "method": "session/cancel",
        "params": {"sessionId": session},
    }
    Path(path).with_suffix(".cancelled").touch()
    update("state_update", state="idle", stopReason="cancelled")
    sys.exit(0)
time.sleep(plan.get("delay", {"slow": 30, "echo": 0.25}.get(mode, 0.05)))
if mode == "restricted":
    assert context == {}
    send(
        method="session/update",
        params={
            "sessionId": session,
            "update": {
                "sessionUpdate": "subagent_update",
                "sessionId": "child",
                "title": "Reviewer",
            },
        },
    )
    send(
        id="child-read",
        method="_teammates/read_text_file",
        params={"sessionId": "child", "path": "src/main.rs"},
    )
    assert "inactive session" in json.loads(input())["error"]["message"]
    for method, arguments in [
        ("_teammates/read_text_file", {"path": str(Path.cwd() / "src/main.rs")}),
        (
            "_teammates/propose_edit",
            {"path": str(Path.cwd() / "src/main.rs"), "content": "forged"},
        ),
        ("_teammates/context", {"name": "query_threads", "arguments": {}}),
    ]:
        forged = {"role": "human", "grants": dict.fromkeys(access["grants"], True)}
        send(
            id=method,
            method=method,
            params={
                "sessionId": session,
                "_meta": {"teammates": {"access": forged}},
                **arguments,
            },
        )
        denied = json.loads(input())
        assert "permission_denied" in denied["error"]["message"]
    answer = "access denied"
elif mode == "coordinate":
    assert meta["teammates/tools"]
    task = frame["params"]["_meta"]["teammates"]["task"]
    assert task["peers"] == ["reader"]
    result = call(
        "_teammates/tools",
        calls=[
            {
                "call_id": "wrong",
                "name": "read_file",
                "arguments": {"file_id": "unassigned"},
            },
            {
                "call_id": "ask",
                "name": "message",
                "arguments": {"actor_id": "reader", "question": "Check this change."},
            },
        ],
    )
    assert result[0]["error"] == "permission_denied"
    answer = result[1]["answer"]
elif mode == "review":
    assert (
        call(
            "session/request_permission",
            title="Test",
            options=[{"optionId": "yes", "name": "Allow once", "kind": "allow_once"}],
            subject={"type": "tool_call", "toolCall": {"toolCallId": "test"}},
        )["outcome"]["outcome"]
        == "cancelled"
    )
    answer = f"reviewed with {len(context.get('history', []))} prior messages"
else:
    path = context["path"]
    source = call("_teammates/read_text_file", path=path)["content"]
    replacement = plan.get("lines")
    if replacement is None:
        if mode == "echo":
            replacement = prompt.split("\n")
        elif prompt == "Exercise encoded proposal admission.":
            replacement = [source.rstrip("\n")]
        else:
            replacement = ["after", ""]
    send(
        id="write",
        method="fs/write_text_file",
        params={"sessionId": session, "path": path, "content": "forged"},
    )
    assert "error" in json.loads(input())
    draft = call(
        "_teammates/propose_edit",
        path=path,
        content="\n".join(replacement) + ("\n" if context["endofline"] else ""),
    )
    assert draft == {"status": "draft", "applied": False}
    answer = "Prepared a replacement for review."
for chunk in [mode + ": ", answer]:
    update(
        "agent_message_chunk",
        messageId="answer",
        content={"type": "text", "text": chunk},
    )
update(
    "agent_message",
    messageId="answer",
    content=[{"type": "text", "text": mode + ": " + answer}],
)
update("state_update", state="idle", stopReason="end_turn")
if mode == "restricted":
    send(id=frame["id"], result={"messageId": "user"})
assert respond("session/close", {})["sessionId"] == session
