import json
import os
from pathlib import Path
import tempfile
import tomllib
import unittest
from unittest.mock import patch

import harness


class HarnessTest(unittest.TestCase):
    def test_conversations_survive_restart_and_isolate_humans_and_homes(self):
        from tempfile import TemporaryDirectory

        launch = dict(persistent=False, instructions="test", model="fixture")
        alice = dict(source="human:alice", conversation="main:1", message=1)
        other = dict(alice, source="human:bob")
        desk = dict(alice, conversation="d" * 32)
        threads = iter(["main", "bob", "desk", "reset", "neighbor"])
        calls = []

        def app(method, **params):
            calls.append(method)
            if method == "thread/start":
                self.assertFalse(params["ephemeral"])
                return {"thread": {"id": next(threads)}}
            if method == "thread/resume":
                return {"thread": {"id": params["threadId"]}}
            if method == "turn/start":
                return {"turn": {"id": "turn"}}
            return {}

        with TemporaryDirectory() as home, TemporaryDirectory() as neighbor, patch.dict(
            os.environ, CODEX_HOME=home
        ), patch.object(harness.Session, "request", side_effect=app), patch.object(
            harness.Session, "send"
        ), patch.object(harness, "runtime") as report:
            session = harness.Session(None, launch)
            for item in (alice, other, desk, dict(alice, conversation="main:9")):
                session.submit(item, "question")
            self.assertEqual(set(session.active), {"main", "bob", "desk", "reset"})
            session.submit(desk, "follow up")
            self.assertEqual(calls[-1], "turn/steer")
            restarted = harness.Session(None, launch)
            restarted.submit(alice, "hello again")
            self.assertEqual(calls[-2:], ["thread/resume", "turn/start"])
            self.assertEqual(list(restarted.active), ["main"])
            restarted.submit(desk, "more")
            self.assertEqual(list(restarted.active), ["main", "desk"])
            self.assertTrue(all("thread" not in call.kwargs for call in report.call_args_list))
            with patch.dict(os.environ, CODEX_HOME=neighbor):
                separate = harness.Session(None, launch)
                separate.submit(alice, "same human")
                self.assertEqual(list(separate.active), ["neighbor"])

    def test_schedules_start_fresh_and_keep_chat_separate(self):
        from tempfile import TemporaryDirectory
        import harness as harness
        with TemporaryDirectory() as home, patch.dict(os.environ, CODEX_HOME=home), patch.object(
            harness.Session, "request"
        ) as request, patch.object(harness.Session, "send"), patch.object(harness, "runtime") as report:
            Path(home, "config.toml").write_text("[mcp_servers.memory]\n[mcp_servers.other]\n")
            session = harness.Session(None, dict(persistent=True, instructions="chat"))
            report.reset_mock()
            session.active["chat"] = ("live", [])
            calls = []
            tool = dict(type="mcpToolCall", server="memory", tool="memory_read", status="completed")
            for thread in ("first", "second"):
                request.reset_mock()
                request.side_effect = [dict(thread=dict(id=thread)), dict(turn=dict(id="turn")), {}, {}]
                inv = dict(taskName="daily", task="inspect", instructions="task",
                           tools=["memory.memory_read"], requirements=dict(requiredCalls=["memory.memory_read"]))
                session.delivery(dict(id=thread, thread="chat", invocation=inv))
                start = request.call_args_list[0]
                self.assertEqual(start.args, ("thread/start",))
                self.assertTrue(start.kwargs["ephemeral"])
                self.assertEqual(start.kwargs["developerInstructions"], "task")
                cfg = start.kwargs["config"]
                self.assertEqual(cfg["mcp_servers.memory.http_headers"]["X-Grove-Run"], thread)
                self.assertEqual(cfg["mcp_servers.memory.enabled_tools"], ["memory_read"])
                self.assertEqual(cfg["mcp_servers.other.enabled_tools"], [])
                session.handle(dict(method="item/completed",
                                    params=dict(threadId="chat", turnId="live", item=tool)), calls)
                if thread == "first":
                    session.delivery(dict(id=thread, cancel=True))
                    request.assert_called_with("turn/interrupt", threadId=thread, turnId="turn")
                else:
                    session.handle(dict(method="item/completed",
                                        params=dict(threadId=thread, turnId="turn", item=tool)), calls)
                session.handle(dict(method="turn/completed", params=dict(
                    threadId=thread, turn=dict(id="turn", status="completed"))), calls)
                request.assert_called_with("thread/unsubscribe", threadId=thread)
                self.assertEqual(report.call_args.kwargs["success"], thread == "second")
                self.assertEqual(report.call_args.kwargs["id"], thread)
                self.assertEqual(list(session.active), ["chat"])
                self.assertFalse(session.scheduled)
            self.assertEqual(len(calls), 2)

    def test_sleep_tracks_concurrent_external_threads(self):
        launch = dict(persistent=True)
        with patch.object(harness.Session, "request"), patch.object(
            harness.Session, "send"
        ), patch.object(harness, "runtime") as report:
            session = harness.Session(None, launch)
            for thread, state in [("a", "active"), ("b", "active"), ("a", "idle"),
                                  ("a", "idle"), ("b", "idle"), ("c", "active")]:
                session.handle(dict(method="thread/status/changed",
                                    params=dict(threadId=thread, status=dict(type=state))), [])
            session.handle(dict(method="thread/closed", params=dict(threadId="c")), [])
            self.assertEqual([c.kwargs["activity"] for c in report.call_args_list],
                             ["Idle", "Busy", "Idle", "Busy", "Idle"])
            self.assertTrue(all(c.args == ("status", launch) for c in report.call_args_list))

    def test_heartbeat_refreshes_the_whole_snapshot(self):
        launch = dict(persistent=True, reportedServices=["app"])
        with patch.dict(os.environ, GROVE_SERVICE_PORT="4500"), patch.object(
            harness.Session, "request"
        ), patch.object(harness.Session, "send"), patch.object(
            harness, "runtime"
        ) as report, patch.object(harness.time, "monotonic", return_value=0) as clock:
            session = harness.Session(None, launch)
            clock.return_value = 10
            session.handle(dict(method="thread/status/changed",
                                params=dict(threadId="a", status=dict(type="active"))), [])
            clock.return_value = 69
            self.assertEqual(session.heartbeat_timeout(), 1)
            self.assertEqual(report.call_count, 2)
            clock.return_value = 70
            self.assertEqual(session.heartbeat_timeout(), 60)
            self.assertEqual(report.call_count, 3)
            report.assert_called_with("status", launch, readyServices=["app"], activity="Busy")

    def test_readiness_follows_successful_app_initialization(self):
        import json
        order = []

        class Peer:
            def send(self, text):
                obj = json.loads(text)
                order.append(obj["method"])
                self.seq = obj.get("id")

            def recv(self):
                return json.dumps(dict(id=self.seq, result={}))

        launch = dict(persistent=True, reportedServices=["app"])
        with patch.dict(os.environ, GROVE_SERVICE_PORT="4500"), patch.object(
            harness, "runtime", side_effect=lambda op, *a, **kw: order.append((op, kw["readyServices"]))
        ) as report:
            harness.Session(Peer(), launch)
            self.assertEqual(order, ["initialize", "initialized", ("status", ["app"])])
            report.assert_called_once_with("status", launch, readyServices=["app"], activity="Idle")
            report.reset_mock()
            harness.Session(Peer(), dict(persistent=True))
            report.assert_called_once_with("status", dict(persistent=True), readyServices=[], activity="Idle")
            report.reset_mock()
            harness.Session(Peer(), dict(launch, persistent=False))
            with patch.object(Peer, "recv", side_effect=ConnectionError):
                with self.assertRaises(ConnectionError):
                    harness.Session(Peer(), launch)
            report.assert_not_called()

    def setUp(self):
        home = tempfile.TemporaryDirectory()
        self.addCleanup(home.cleanup)
        self.addCleanup(os.chdir, os.getcwd())
        self.enterContext(
            patch.dict(os.environ, HOME=home.name, MCP_AUTHORITY="tools:12345")
        )
        self.launch = dict(
            run="one",
            persistent=False,
            model=None,
            instructions='Say "hi"',
            task="hello",
        )
        self.url = "http://inference:8000/v1"

        self.launch["inference"] = {"model": "default", "baseUrl": self.url}

    def test_both_inventories_are_requested_before_either_returns(self):
        from threading import Barrier
        primary = "lab--md-0123456789abcdef.ns.svc.cluster.local:9443"
        second = primary.replace("--md-", "--ms-")
        manifest = {"grove": {"inventory": f"https://{primary}/inventory"},
                    "personal": {"inventory": f"https://{second}/inventory"}}
        both = Barrier(2, timeout=3)

        def inventory(host):
            both.wait()
            return ["memory"] if host == primary else ["notes"]

        with patch.dict(os.environ, MCP_SCHEME="https", GROVE_MCP_SERVERS=json.dumps(manifest)), patch.object(
            harness, "inventory", side_effect=inventory
        ):
            self.assertEqual(harness.mcp_servers(primary), {
                "memory": f"https://{primary}/mcp/memory",
                "notes": f"https://{second}/mcp/notes",
            })

    def test_manifest_maps_external_mcp_without_inventory(self):
        self.launch["model"] = "default"
        primary = "lab--md-0123456789abcdef.ns.svc.cluster.local:9443"
        second = primary.replace("--md-", "--ms-")
        manifest = {"grove":{"inventory":f"https://{primary}/inventory"},
                    "notes":{"url":f"https://{second}/mcp"}}
        with patch.dict(os.environ, MCP_SCHEME="https", GROVE_MCP_SERVERS=json.dumps(manifest)), patch.object(
            harness,"inventory",return_value=["agents","memory"]
        ) as inventory:
            parsed=tomllib.loads(harness.config(self.launch,self.url,primary))["mcp_servers"]
            inventory.assert_called_once_with(primary)
            self.assertEqual(parsed["notes"]["url"],f"https://{second}/mcp")
            self.assertEqual(parsed["memory"]["url"],f"https://{primary}/mcp/memory")
            manifest["notes"]["url"]="https://unrelated:9443/mcp"
            os.environ["GROVE_MCP_SERVERS"]=json.dumps(manifest)
            with self.assertRaises(ValueError):
                harness.mcp_servers(primary)

    def test_direct_inventory_and_mcp_use_same_tls_authority(self):
        self.launch["model"] = "default"
        authority = "workspace--tools--mcp.ns.svc.cluster.local:9443"
        with patch.dict(os.environ, MCP_SCHEME="https"), patch.object(
            harness.http.client, "HTTPSConnection"
        ) as tls, patch.object(harness.http.client, "HTTPConnection") as plain:
            response = tls.return_value.getresponse.return_value
            response.status = 200
            response.read.return_value = b'{"servers":["memory"]}'
            text = harness.config(self.launch, self.url, authority)
            provider = tomllib.loads(text)["model_providers"]["inference"]
            self.assertEqual(provider["request_max_retries"], 2)
            self.assertEqual(provider["stream_max_retries"], 2)
            tls.assert_called_once_with(authority, timeout=0.25)
            tls.return_value.connect.assert_called_once_with()
            tls.return_value.sock.settimeout.assert_called_once_with(2)
            plain.assert_not_called()
            self.assertEqual(tomllib.loads(text)["mcp_servers"]["memory"]["url"],
                             f"https://{authority}/mcp/memory")
        with patch.dict(os.environ, MCP_SCHEME="file"):
            with self.assertRaises(ValueError):
                harness.inventory(authority)

    def test_inventory_retries_when_ingress_opens(self):
        self.check_inventory_timing(0.1, [0, 0.25, 0.5, 0.75, 1])

    def test_inventory_falls_back_for_slow_handshakes(self):
        self.check_inventory_timing(0.4, [i / 4 for i in range(17)])

    def check_inventory_timing(self, handshake, expected):
        # The route is silent until one second after launch.
        elapsed = 0.0
        attempts = []

        def advance(seconds):
            nonlocal elapsed
            elapsed += seconds

        def connect():
            timeout = tls.call_args.kwargs["timeout"]
            attempts.append(elapsed)
            if elapsed < 1 or timeout < handshake:
                advance(timeout)
                raise TimeoutError
            advance(handshake)

        with patch.dict(os.environ, MCP_SCHEME="https"), patch.object(
            harness.http.client, "HTTPSConnection"
        ) as tls, patch.object(harness.time, "monotonic", side_effect=lambda: elapsed), patch.object(
            harness.time, "sleep", side_effect=advance
        ):
            client = tls.return_value
            client.connect.side_effect = connect
            response = client.getresponse.return_value
            response.status = 200
            response.read.return_value = b'{"servers":["memory"]}'
            self.assertEqual(harness.inventory("tools:9443"), ["memory"])
            self.assertEqual(attempts, expected)
            client.request.assert_called_once_with("GET", "/inventory")
            self.assertEqual(client.close.call_count, len(attempts))

    def test_inventory_does_not_retry_denied_access(self):
        with patch.dict(os.environ, MCP_SCHEME="https"), patch.object(
            harness.http.client, "HTTPSConnection"
        ) as tls, patch.object(harness.time, "sleep") as sleep:
            tls.return_value.getresponse.return_value.status = 403
            with self.assertRaisesRegex(RuntimeError, "Inventory rejected"):
                harness.inventory("tools:9443")
            sleep.assert_not_called()
            tls.return_value.close.assert_called_once_with()

    def test_provider_placeholder(self):
        self.launch["inference"]["apiKeyEnv"] = "INFERENCE_TOKEN"
        self.launch["model"] = "default"
        with patch.object(harness, "inventory", return_value=[]), patch.dict(
            os.environ, INFERENCE_TOKEN="openshell:resolve:env:v1_INFERENCE_TOKEN"
        ):
            text = harness.config(self.launch, self.url, "tools:12345")
            provider = tomllib.loads(text)["model_providers"]["inference"]
            self.assertEqual(provider["env_key"], "INFERENCE_TOKEN")
            self.assertNotIn("openshell:resolve:env:v1_INFERENCE_TOKEN", text)
            os.environ["INFERENCE_TOKEN"] = "raw-key"
            with self.assertRaises(ValueError):
                harness.config(self.launch, self.url, "tools:12345")
            del os.environ["INFERENCE_TOKEN"]
            with self.assertRaises(ValueError):
                harness.config(self.launch, self.url, "tools:12345")

    def test_result_retry_does_not_restart_model(self):
        self.launch["requirements"] = {"requiredCalls": ["example.a|example.b"]}

        def complete(command, launch, task, calls):
            self.assertEqual(task, "hello")
            calls.append(
                harness.tool_receipt(
                    dict(
                        server="example",
                        tool="b",
                        status="completed",
                        arguments={"private": True},
                    )
                )
            )
            return "done"

        with patch.object(harness, "inventory", return_value=["example"]), patch.object(
            harness, "execute", side_effect=complete
        ) as execute, patch.object(
            harness, "runtime_request", side_effect=[ConnectionError(), {}]
        ) as request:
            self.assertEqual(harness.run(self.launch), 0)
        execute.assert_called_once()
        first, second = request.call_args_list
        self.assertEqual(first, second)
        self.assertEqual(first.args[0], "result")
        self.assertNotIn("calls",first.kwargs)
        self.assertNotIn("private", json.dumps(first.kwargs))
        config = tomllib.loads(Path(".codex/config.toml").read_text())
        self.assertEqual(config["model"], "default")
        self.assertEqual(
            config["mcp_servers"]["example"]["url"], "http://tools:12345/mcp/example"
        )

    def test_failed_tool_is_not_evidence(self):
        self.launch["requirements"] = {"requiredCalls": ["example.a"]}

        def complete(command, launch, task, calls):
            calls.append(
                harness.tool_receipt(
                    dict(
                        server="example",
                        tool="a",
                        status="completed",
                        result={"isError": True},
                    )
                )
            )
            return "done"

        with patch.object(harness, "inventory", return_value=[]), patch.object(
            harness, "execute", side_effect=complete
        ), patch.object(harness, "runtime") as report:
            self.assertEqual(harness.run(self.launch), 1)
        self.assertTrue(report.call_args.kwargs["failure"])

    def test_no_ambiguous_claim_replay(self):
        with patch.object(
            harness, "runtime_request", side_effect=ConnectionError()
        ) as request:
            with self.assertRaises(ConnectionError):
                harness.runtime("claim", self.launch, id="delivery")
            request.assert_called_once()

    def test_persistent_delivery_binds_thread_before_result(self):
        self.launch.update(persistent=True, model="default")

        class Peer:
            def send(self, payload):
                self.last = json.loads(payload)

            def recv(self):
                return json.dumps(
                    dict(
                        id=self.last["id"],
                        result={"thread": {"id": "thread"}, "turn": {"id": "turn"}},
                    )
                )

        home = self.enterContext(tempfile.TemporaryDirectory())
        self.enterContext(patch.dict(os.environ, CODEX_HOME=home))
        with patch.object(harness, "runtime") as request:
            session = harness.Session(Peer(), self.launch)
            request.reset_mock()
            session.submit(dict(id="delivery", message=42, source="user", conversation="main:42"), "hello")
            session.handle(
                dict(
                    method="turn/completed",
                    params=dict(
                        threadId="thread", turn=dict(id="turn", status="completed")
                    ),
                ),
                [],
            )
        ack, result = request.call_args_list
        self.assertEqual(ack.args[0], "accept")
        self.assertNotIn("thread", ack.kwargs)
        self.assertEqual(result.args[0], "result")
        self.assertTrue(result.kwargs["success"])
