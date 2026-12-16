"""Run the owner and Rig adapter against a loopback Chat Completions provider."""

import json
import os
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path
import tempfile
import threading
import unittest
from unittest.mock import patch

from protocol import Client, REPOSITORY


class Provider(BaseHTTPRequestHandler):
    def do_POST(self):
        requests = self.server.requests
        requests.append(
            json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        )
        message = {"role": "assistant", "content": "Prepared a draft."}
        calls = [
            ("read_buffer", {}),
            ("query_threads", {"query": "review"}),
            ("propose_edit", {"content": "updated\n"}),
        ]
        if len(requests) <= len(calls):
            name, arguments = calls[len(requests) - 1]
            message = {
                "role": "assistant",
                "content": None,
                "tool_calls": [
                    {
                        "id": f"call_{len(requests)}",
                        "type": "function",
                        "function": {"name": name, "arguments": json.dumps(arguments)},
                    }
                ],
            }
        result = {
            "id": "chatcmpl-test",
            "object": "chat.completion",
            "created": 1,
            "model": "fixture",
            "choices": [
                {
                    "index": 0,
                    "message": message,
                    "finish_reason": "tool_calls"
                    if "tool_calls" in message
                    else "stop",
                }
            ],
            "usage": {"prompt_tokens": 8, "completion_tokens": 4, "total_tokens": 12},
        }
        body = json.dumps(result).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


class RigAgentTests(unittest.TestCase):
    def setUp(self):
        provider = HTTPServer(("127.0.0.1", 0), Provider)
        self.requests = provider.requests = []
        self.addCleanup(provider.server_close)
        thread = threading.Thread(target=provider.serve_forever, daemon=True)
        thread.start()
        self.addCleanup(thread.join)
        self.addCleanup(provider.shutdown)
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        root = Path(temporary.name)
        self.file = root / "sample.txt"
        self.file.write_text("disk\n")
        config = root / "agents.json"
        config.write_text(
            json.dumps(
                {
                    "agents": {
                        name: {
                            "command": str(
                                REPOSITORY / "agents/rig/target/debug/rigged-rig"
                            ),
                            "args": ["openai-chat", "fixture", str(turns)],
                        }
                        for name, turns in [("reviewer", 4), ("limited", 1)]
                    }
                }
            )
        )
        with patch.dict(
            os.environ,
            OPENAI_API_KEY="fixture",
            OPENAI_BASE_URL=f"http://127.0.0.1:{provider.server_port}/v1",
            NO_PROXY="127.0.0.1",
        ):
            self.client = Client(root, root / "db.sqlite3", agents_config=config)
        self.addCleanup(self.client.close)
        self.client.request("hello")

    def start(self, agent):
        session = self.client.request("session.open", {"title": "Rig"})
        snapshot = self.client.request(
            "buffer.capture",
            {
                "session_id": session["id"],
                "path": "sample.txt",
                "lines": ["unsaved"],
                "endofline": True,
                "fileformat": "unix",
                "lease": {
                    "editor_id": "test",
                    "bufnr": 1,
                    "generation": "1",
                    "changedtick": "2",
                },
            },
        )
        return self.client.request(
            "run.start",
            {
                "session_id": session["id"],
                "snapshot_id": snapshot["id"],
                "prompt": "Update the file",
                "agent_id": agent,
            },
        )["id"]

    def test_snapshot_and_proposal(self):
        run = self.start("reviewer")
        result = self.client.wait_for(
            lambda frame: frame.get("event") in {"run.failed", "run.completed"}
        )
        self.assertEqual(result["event"], "run.completed", result)
        proposal = self.client.event("run.proposal", run)
        self.assertEqual(proposal["replacement_lines"], ["updated"])
        self.assertEqual(self.file.read_text(), "disk\n")
        self.assertEqual(len(self.requests), 4)
        self.assertIn("unsaved", json.dumps(self.requests[1]["messages"][-1]))
        self.assertIn(
            "context_unavailable", json.dumps(self.requests[2]["messages"][-1])
        )
        self.assertEqual(self.requests[3]["messages"][-1]["tool_call_id"], "call_3")

    def test_turn_limit(self):
        run = self.start("limited")
        failure = self.client.event("run.failed", run)
        self.assertIn("turn limit", failure["message"])
        self.assertEqual(len(self.requests), 1)
        self.assertEqual(self.file.read_text(), "disk\n")


if __name__ == "__main__":
    unittest.main()
