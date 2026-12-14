#!/usr/bin/env python3
"""Independent ACP v1 test agent. No access to Rigged internals."""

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


init = respond("initialize", {"protocolVersion": 1, "agentCapabilities": {}})
assert init["clientCapabilities"]["fs"]["readTextFile"]
respond("session/new", {"sessionId": session})
frame = json.loads(input())
assert frame["method"] == "session/prompt" and frame["params"]["sessionId"] == session
blocks = frame["params"]["prompt"]
context = json.loads(blocks[-2]["text"])
prompt = blocks[-1]["text"]
plan = {}
if path := os.getenv("RIGGED_FIXTURE_PLAN"):
    if Path(path).exists():
        plan = json.loads(Path(path).read_text())
time.sleep(plan.get("delay", {"slow": 30, "echo": 0.25}.get(mode, 0.05)))
if mode == "review":
    assert (
        call("session/request_permission", options=[], toolCall={"toolCallId": "test"})[
            "outcome"
        ]["outcome"]
        == "cancelled"
    )
    answer = f"reviewed with {len(context['history'])} prior messages"
else:
    path = context["path"]
    source = call("fs/read_text_file", path=path)["content"]
    replacement = plan.get("lines")
    if replacement is None:
        if mode == "echo":
            replacement = prompt.split("\n")
        elif prompt == "Exercise encoded proposal admission.":
            replacement = [source.rstrip("\n")]
        else:
            replacement = ["after", ""]
    call(
        "fs/write_text_file",
        path=path,
        content="\n".join(replacement) + ("\n" if context["endofline"] else ""),
    )
    answer = "Prepared a replacement for review."
for chunk in [mode + ": ", answer]:
    send(
        method="session/update",
        params={
            "sessionId": session,
            "update": {
                "sessionUpdate": "agent_message_chunk",
                "content": {"type": "text", "text": chunk},
            },
        },
    )
send(id=frame["id"], result={"stopReason": "end_turn"})
