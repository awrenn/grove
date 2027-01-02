"""Offline integration with the image's Codex binary and two WebSocket clients."""
import json
import os
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
import socket
import subprocess
import tempfile
import threading
import time
import unittest
from unittest.mock import patch
from uuid import uuid4

import harness


class Fixture(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_GET(self):
        self.send_error(405)

    def do_POST(self):
        req = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        if self.path == "/mcp":
            self.mcp(req)
        else:
            self.respond(req)

    def mcp(self, req):
        if "id" not in req:
            self.send_response(202)
            self.end_headers()
            return
        if req["method"] == "initialize":
            result = dict(protocolVersion=req["params"]["protocolVersion"],
                          capabilities={"tools": {}}, serverInfo=dict(name="tools", version="1"))
        elif req["method"] == "tools/list":
            # Offer both tools to every thread to independently test Codex's selection.
            result = dict(tools=[dict(
                name=name, description=name, inputSchema=dict(type="object", properties={}),
                annotations=dict(readOnlyHint=True, destructiveHint=False, openWorldHint=False),
            ) for name in ("alpha", "beta")])
        elif req["method"] == "tools/call":
            self.server.calls.append((
                self.headers.get("X-Grove-Run"), self.headers.get("X-Grove-Task"),
                json.loads(self.headers.get("X-Grove-Tools", "null")), req["params"]["name"],
            ))
            result = dict(content=[dict(type="text", text="done")])
        else:
            result = {}
        data = json.dumps(dict(jsonrpc="2.0", id=req["id"], result=result)).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def respond(self, req):
        last = req["input"][-1]
        if last.get("call_id") == "spawn":
            helper = json.loads(last["output"])["agent_id"]
            return self.stream(dict(type="function_call", namespace="multi_agent_v1",
                                    name="wait_agent", arguments=json.dumps({"targets": [helper]}),
                                    call_id="wait", id="fc_wait"))
        # Codex can append a completion notification after the wait result.
        if last.get("call_id") == "wait" or "<subagent_notification>" in json.dumps(last):
            label = "PARENT"
        elif last["type"] == "message":
            labels = ("CHAT", "AGAIN", "DAILY", "WEEKLY", "RESTARTED", "PARENT", "HELPER")
            label = next(k for k in labels if k in json.dumps(last))
            self.server.catalogs[label] = sorted(
                f["name"] for t in req["tools"] for f in t.get("tools", [])
                if f["name"] in ("alpha", "beta")
            )
            if label == "CHAT":
                self.server.started.set()
                if not self.server.release.wait(45):
                    self.server.expired.set()
            if label == "HELPER":
                self.server.helper_model = req["model"]
            if label == "PARENT":
                self.server.parallel_tools = {
                    f["name"] for t in req["tools"] if t.get("name") == "multi_agent_v1"
                    for f in t["tools"]
                }
                return self.stream(dict(type="function_call", namespace="multi_agent_v1",
                                        name="spawn_agent", arguments=json.dumps({"message": "HELPER"}),
                                        call_id="spawn", id="fc_spawn"))
            tools = {"DAILY": "alpha", "WEEKLY": "beta", "HELPER": "alpha"}
            if label in tools:
                return self.stream(dict(type="function_call", namespace="mcp__shared",
                                        name=tools[label],
                                        arguments="{}", call_id=label, id="fc_" + label))
        else:
            label = last["call_id"]
        self.stream(dict(type="message", role="assistant", id="msg_" + label,
                         content=[dict(type="output_text", text="answer " + label)]))

    def stream(self, item):
        rid = "resp_" + uuid4().hex
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        for event in (
            dict(type="response.created", response=dict(id=rid)),
            dict(type="response.output_item.done", item=item),
            dict(type="response.completed", response=dict(id=rid, status="completed", output=[])),
        ):
            self.wfile.write(f"event: {event['type']}\ndata: {json.dumps(event)}\n\n".encode())


def drain(session):
    while session.active:
        session.handle(session.events.popleft() if session.events else session.receive(), [])


@unittest.skipUnless(Path("/opt/grove/codex").is_file(), "run in the Codex image")
class ScheduledThreads(unittest.TestCase):
    def test_chat_stays_active_across_schedules_and_local_helpers(self):
        import websocket

        home = self.enterContext(tempfile.TemporaryDirectory())
        self.enterContext(patch.dict(os.environ, HOME=home, CODEX_HOME=home))
        server = self.enterContext(ThreadingHTTPServer(("127.0.0.1", 0), Fixture))
        server.catalogs, server.calls = {}, []
        server.started, server.release, server.expired = (threading.Event() for _ in range(3))
        threading.Thread(target=server.serve_forever, daemon=True).start()
        self.addCleanup(server.shutdown)
        url = f"http://127.0.0.1:{server.server_port}"
        Path(home, "config.toml").write_text(f"""
model = "fixture"
model_provider = "offline"
[model_providers.offline]
name = "Offline"
base_url = "{url}/v1"
wire_api = "responses"
[mcp_servers.shared]
url = "{url}/mcp"
required = true
default_tools_approval_mode = "approve"
""")
        with socket.socket() as sock:
            sock.bind(("127.0.0.1", 0))
            address = f"ws://127.0.0.1:{sock.getsockname()[1]}"
        cmd = harness.app_command(shell=True)
        cmd[cmd.index("stdio://")] = address
        proc = self.enterContext(subprocess.Popen(cmd, cwd=home))
        self.addCleanup(proc.kill)
        self.addCleanup(server.release.set)
        launch = dict(persistent=True, model="fixture", instructions="base")

        def connect():
            deadline = time.monotonic() + 15
            while True:
                try:
                    ws = websocket.create_connection(address, suppress_origin=True, timeout=15)
                    break
                except ConnectionRefusedError:
                    if proc.poll() is not None or time.monotonic() > deadline:
                        raise
                    time.sleep(0.05)
            self.addCleanup(ws.close)
            return harness.Session(ws, launch)

        reports = self.enterContext(patch.object(harness, "runtime"))
        chat, worker = connect(), connect()
        item = {"source": "human", "conversation": "main:1"}
        chat.submit(item, "CHAT")
        original, = chat.active
        self.assertTrue(server.started.wait(15))
        threads = {original}
        expected_calls = []
        with patch.object(harness, "runtime") as report:
            for label, name in (("DAILY", "alpha"), ("WEEKLY", "beta")):
                uid = str(uuid4())
                tools = ["shared." + name]
                worker.delivery(dict(id=uid, invocation=dict(
                    task=label, taskName=label.lower(), tools=tools,
                    requirements=dict(requiredCalls=tools))))
                thread, = worker.scheduled
                self.assertNotIn(thread, threads)
                threads.add(thread)
                drain(worker)
                self.assertIn(original, worker.busy_threads)
                self.assertNotIn("Idle", [c.kwargs["activity"] for c in report.call_args_list
                                           if c.args[0] == "status"])
                results = [c for c in report.call_args_list if c.args[0] == "result"]
                self.assertEqual(len(results), 1)
                self.assertEqual(results[0].kwargs, dict(id=uid, success=True, failure=None,
                                                         answer="answer " + label))
                report.reset_mock()
                self.assertEqual(server.catalogs[label], [name])
                expected_calls.append((uid, label.lower(), [name], name))
                self.assertEqual(server.calls, expected_calls)
                self.assertFalse(server.expired.is_set())
            # Only the local helper calls alpha. Its receipt must not pass the
            # parent turn's evidence check or generate a separate Grove result.
            for required in ([], ["shared.alpha"]):
                uid = str(uuid4())
                worker.delivery(dict(id=uid, invocation=dict(
                    task="PARENT", taskName="parallel", tools=["shared.alpha"],
                    requirements=dict(requiredCalls=required))))
                drain(worker)
                self.assertTrue({"spawn_agent", "wait_agent"} <= server.parallel_tools)
                self.assertEqual(server.helper_model, launch["model"])
                self.assertEqual(server.catalogs["HELPER"], ["alpha"])
                expected_calls.append((uid, "parallel", ["alpha"], "alpha"))
                self.assertEqual(server.calls, expected_calls)
                results = [c.kwargs for c in report.call_args_list if c.args[0] == "result"]
                self.assertEqual(results, [dict(id=uid, success=not required,
                                                failure="RuntimeError" if required else None,
                                                answer="answer PARENT")])
                report.reset_mock()
                self.assertIn(original, worker.busy_threads)
                self.assertFalse(server.expired.is_set())
        server.release.set()
        drain(chat)
        self.assertEqual(chat.answer, "answer CHAT")
        reports.reset_mock()
        while worker.busy_threads:
            worker.handle(worker.events.popleft() if worker.events else worker.receive(), [])
        reports.assert_called_with("status", launch, readyServices=[], activity="Idle")
        chat.submit(item, "AGAIN")
        self.assertIn(original, chat.active)
        drain(chat)
        self.assertEqual(chat.answer, "answer AGAIN")
        for label in ("CHAT", "AGAIN"):
            self.assertEqual(server.catalogs[label], ["alpha", "beta"])

        chat.ws.close()
        worker.ws.close()
        proc.terminate()
        proc.wait(timeout=10)
        proc = self.enterContext(subprocess.Popen(cmd, cwd=home))
        self.addCleanup(proc.kill)
        resumed = connect()
        resumed.submit(item, "RESTARTED")
        self.assertIn(original, resumed.active)
        drain(resumed)
        self.assertEqual(resumed.answer, "answer RESTARTED")
        history = resumed.request("thread/read", threadId=original, includeTurns=True)
        transcript = json.dumps(history["thread"]["turns"])
        for label in ("CHAT", "AGAIN", "RESTARTED"):
            self.assertIn("answer " + label, transcript)
        for label in ("DAILY", "WEEKLY", "PARENT", "HELPER"):
            self.assertNotIn("answer " + label, transcript)
