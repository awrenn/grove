"""Grove workload adapter for Codex app-server."""
from collections import deque
from contextlib import closing
import http.client
import json
import os
from pathlib import Path
import queue
import re
import select
import socket
import sqlite3
import subprocess
import sys
import threading
import time
import tomllib
from urllib.parse import urlsplit
from uuid import UUID

sys.path.insert(0, str(Path(__file__).resolve().parent))


def runtime_request(op, launch=None, **fields):
    run = os.environ["RUN_ID"]
    payload = dict(fields, op=op, run=run)
    if launch is not None:
        if run != launch["run"]:
            raise ValueError("Wrong run")
        for key in ("agent", "sandbox", "process"):
            payload[key] = launch[key]
    endpoint = urlsplit(os.environ["GROVE_RUNTIME_URL"])
    if (
        endpoint.scheme != "http"
        or not endpoint.hostname
        or endpoint.path != "/v1/runtime"
    ):
        raise ValueError("Invalid runtime endpoint")
    client = http.client.HTTPConnection(endpoint.hostname, endpoint.port, timeout=45)
    try:
        client.request(
            "POST",
            "/v1/runtime",
            json.dumps(payload),
            {
                "Authorization": "Bearer " + os.environ["GROVE_RUNTIME_TOKEN"],
                "Content-Type": "application/json",
            },
        )
        response = client.getresponse()
        if response.status != 200:
            if response.status >= 500:
                raise ConnectionError("Operator unavailable")
            raise RuntimeError("Runtime request rejected")
        if op == "events":
            for line in response:
                if line.startswith(b"data:"):
                    return str(UUID(line[5:].strip().decode()))
            raise ConnectionError("Event stream closed")
        return json.load(response)
    finally:
        client.close()


def runtime(op, launch=None, **fields):
    delay = 0.25
    while True:
        try:
            v = runtime_request(op, launch, **fields)
            if not isinstance(v, dict) or not v.get("starting"):
                return v
        except (OSError, http.client.HTTPException):
            # Never retry an ambiguous handoff. Acknowledgments and results
            # are idempotent, even if the response was lost after commit.
            if op in ("claim", "launch"):
                raise
        time.sleep(delay)
        delay = min(delay * 2, 5)


def listen(launch, pending, signal):
    try:
        while True:
            delivery = runtime("events", launch, schedules=True)
            item = runtime("claim", launch, id=delivery)
            if item["id"] != delivery or any(
                item[k] != launch[k] for k in ("run", "agent", "process", "sandbox")
            ):
                raise ValueError("Foreign invocation")
            pending.put(item)
            signal.sendall(b"1")
    except Exception as error:
        pending.put(error)
        signal.sendall(b"1")


def message_text(item):
    if "body" in item:
        return (
            f"Human message {item['message']} from {item['source']}. "
            "Use the agents reply tool with this message ID to send your response.\n"
            + item["body"]
        )
    return "New messages are waiting. Inspect your unread inbox."


def verify_task(spec, calls):
    spec = spec or {}
    required = spec.get("requiredCalls") or []
    if spec.get("requiredDiagnostics") or any(":" in name for name in required):
        raise ValueError("Unsupported evidence requirement")
    completed = {c["server"] + "." + c["tool"] for c in calls if c["status"] == "completed"}
    if any(completed.isdisjoint(name.split("|")) for name in required):
        raise RuntimeError("Required tool call missing")


def task_config(run, tools, task):
    # Context hints only. Capabilities remain fixed for this sandbox.
    home = Path(os.environ.get("CODEX_HOME") or Path.home() / ".codex")
    with (home / "config.toml").open("rb") as f:
        groups = tomllib.load(f).get("mcp_servers", {})
    config = {}
    for group in groups:
        key = f"mcp_servers.{group}"
        headers = {"X-Grove-Run": run}
        if task:
            headers["X-Grove-Task"] = task
        if tools is not None:
            names = [k.split(".", 1)[1] for k in tools if k.startswith(group + ".")]
            headers["X-Grove-Tools"] = json.dumps(names, separators=(",", ":"))
            config[key + ".enabled_tools"] = names
        config[key + ".http_headers"] = headers
    return config


class Session:
    def __init__(self, ws, launch):
        self.ws = ws
        self.launch = launch
        self.seq = 0
        self.events = deque()
        self.active = {}
        self.scheduled = {}
        self.busy_threads = set()
        self.request(
            "initialize",
            clientInfo=dict(name="agent_run", title="Agent run", version="1"),
        )
        self.send(dict(method="initialized", params={}))
        self.ready_services = []
        if launch.get("persistent"):
            if "app" in launch.get("reportedServices", []):
                if not os.environ.get("GROVE_SERVICE_PORT"):
                    raise ValueError("Cannot report readiness without an app listener")
                self.ready_services.append("app")
            self.report_status()

    def report_status(self):
        runtime("status", self.launch, readyServices=self.ready_services,
                activity="Busy" if self.busy_threads else "Idle")
        self.next_report = time.monotonic() + 60

    def heartbeat_timeout(self):
        if time.monotonic() >= self.next_report:
            self.report_status()
        return max(0, self.next_report - time.monotonic())

    def send(self, payload):
        self.ws.send(json.dumps(payload))

    def receive(self):
        msg = json.loads(self.ws.recv())
        if "method" in msg and "id" in msg:
            self.send(
                dict(
                    id=msg["id"],
                    error=dict(code=-32601, message="Interactive requests disabled"),
                )
            )
        return msg

    def request(self, method, **params):
        self.seq += 1
        self.send(dict(id=self.seq, method=method, params=params))
        while True:
            msg = self.receive()
            if "method" not in msg and msg.get("id") == self.seq:
                if "error" in msg:
                    raise RuntimeError(method + " failed")
                return msg["result"]
            self.events.append(msg)

    def delivery(self, item):
        if item.get("cancel"):
            for thread, task in self.scheduled.items():
                if task["id"] == item["id"]:
                    try:
                        self.request("turn/interrupt", threadId=thread, turnId=self.active[thread][0])
                    except RuntimeError:
                        # The completion event may already be queued.
                        pass
                    break
            return
        if "invocation" not in item:
            self.submit(item, message_text(item))
            return
        thread = None
        inv = item["invocation"]
        try:
            # Always use a fresh thread. A loaded thread retains its original MCP config.
            thread = self.request(
                "thread/start", cwd=os.getcwd(), ephemeral=True, approvalPolicy="never",
                developerInstructions=inv.get("instructions", self.launch["instructions"]),
                model=self.launch.get("model") or "primary",
                config=task_config(item["id"], inv.get("tools"), inv.get("taskName")),
            )["thread"]["id"]
            if thread in self.active:
                raise ValueError("Thread already active")
            prompt = inv["task"]
            turn = self.request("turn/start", threadId=thread, input=[dict(type="text", text=prompt)])
            self.active[thread] = turn["turn"]["id"], []
            self.scheduled[thread] = dict(id=item["id"], calls=[], answer="",
                                          requirements=inv.get("requirements"))
        except (ValueError, RuntimeError, KeyError, OSError) as exc:
            if thread and thread not in self.active:
                self.release_schedule(thread)
            runtime("result", self.launch, id=item["id"], success=False, failure=type(exc).__name__)

    def release_schedule(self, thread):
        try:
            self.request("thread/unsubscribe", threadId=thread)
        except RuntimeError:
            pass  # The app server may have already closed this thread.

    def finish_schedule(self, thread, ok):
        task = self.scheduled.pop(thread)
        self.release_schedule(thread)
        failure = None if ok else "IncompleteTurn"
        if ok:
            try:
                verify_task(task["requirements"], task["calls"])
            except Exception as exc:
                failure = type(exc).__name__
        runtime("result", self.launch, id=task["id"], success=failure is None,
                answer=task["answer"], failure=failure)

    def conversation_thread(self, item, args):
        if "source" not in item:
            return self.request("thread/start", ephemeral=True, **args)["thread"]["id"]
        key = (item["source"], item["conversation"])
        if not all(isinstance(k, str) and k for k in key):
            raise ValueError("Missing human conversation")
        home = Path(os.environ.get("CODEX_HOME") or Path.home() / ".codex")
        with closing(sqlite3.connect(home / "grove-conversations.sqlite")) as db, db:
            db.execute("""CREATE TABLE IF NOT EXISTS conversations(
                source TEXT NOT NULL, conversation TEXT NOT NULL, thread TEXT UNIQUE NOT NULL,
                PRIMARY KEY(source, conversation))""")
            # Serialize first use within this agent home, including across restarts.
            db.execute("BEGIN IMMEDIATE")
            row = db.execute(
                "SELECT thread FROM conversations WHERE source=? AND conversation=?", key
            ).fetchone()
            if row is None:
                thread = self.request("thread/start", ephemeral=False, **args)["thread"]["id"]
                db.execute("INSERT INTO conversations VALUES(?,?,?)", (*key, thread))
                return thread
        thread, = row
        if thread not in self.active:
            result = self.request("thread/resume", threadId=thread, **args)
            if result["thread"]["id"] != thread:
                raise ValueError("Wrong thread")
        return thread

    def submit(self, item, prompt):
        args = dict(
            cwd=os.getcwd(),
            approvalPolicy="never",
            developerInstructions=self.launch["instructions"],
        )
        args["model"] = self.launch["model"]
        thread = self.conversation_thread(item, args)
        content = [dict(type="text", text=prompt)]
        if thread in self.active:
            tid, items = self.active[thread]
            self.request(
                "turn/steer", threadId=thread, expectedTurnId=tid, input=content
            )
            items.append(item)
        else:
            tid = self.request("turn/start", threadId=thread, input=content)["turn"][
                "id"
            ]
            self.active[thread] = tid, [item]
        if "message" in item:
            runtime(
                "accept",
                self.launch,
                id=item.get("id"),
                message=item["message"],
            )

    def handle(self, event, calls):
        params = event.get("params", {})
        thread = params.get("threadId")
        # App-server broadcasts thread status for all clients. self.active only
        # contains the turns submitted by this inbox session.
        if self.launch.get("persistent") and thread and event.get("method") in (
            "thread/status/changed", "thread/closed"
        ):
            was_busy = bool(self.busy_threads)
            if event["method"] == "thread/closed" or params["status"]["type"] in (
                "idle", "notLoaded", "systemError"
            ):
                self.busy_threads.discard(thread)
            else:
                self.busy_threads.add(thread)
            if was_busy != bool(self.busy_threads):
                self.report_status()
        if thread not in self.active:
            return
        tid, items = self.active[thread]
        task = self.scheduled.get(thread)
        if task and event.get("method") == "thread/closed":
            del self.active[thread]
            self.finish_schedule(thread, False)
            return
        if event.get("method") == "item/completed" and params.get("turnId") == tid:
            item = params["item"]
            if item["type"] == "agentMessage":
                if task:
                    task["answer"] = item["text"]
                else:
                    self.answer = item["text"]
            elif item["type"] == "mcpToolCall":
                (task["calls"] if task else calls).append(tool_receipt(item))
        if event.get("method") != "turn/completed" or params["turn"]["id"] != tid:
            return
        del self.active[thread]
        ok = params["turn"]["status"] == "completed"
        if task:
            self.finish_schedule(thread, ok)
            return
        for item in items:
            if "id" in item:
                runtime(
                    "result",
                    self.launch,
                    id=item["id"],
                    message=item["message"],
                    success=ok,
                )
        if not self.launch["persistent"] and not ok:
            raise RuntimeError("Incomplete turn")

    def run(self, prompt, calls):
        self.answer = ""
        persistent = self.launch["persistent"]
        if not persistent:
            item = self.launch.get("wake") or {}
            if item:
                prompt += "\n\n" + message_text(item)
            self.submit(item, prompt)
        else:
            pending = queue.SimpleQueue()
            wake, sender = socket.socketpair()
            threading.Thread(
                target=listen, args=(self.launch, pending, sender), daemon=True
            ).start()
        while persistent or self.active:
            while self.events:
                self.handle(self.events.popleft(), calls)
            if persistent:
                calls.clear()
                ready, _, _ = select.select([self.ws.sock, wake], [], [], self.heartbeat_timeout())
                if not ready:
                    continue
                if wake in ready:
                    wake.recv(1)
                    item = pending.get()
                    if isinstance(item, Exception):
                        raise item
                    self.delivery(item)
                    continue
            elif not self.active:
                break
            self.handle(self.receive(), calls)
        if not self.answer:
            raise RuntimeError("No answer")
        return self.answer


def execute(command, launch, prompt, calls):
    import websocket

    path = Path("/tmp/openshell-codex/codex.sock")
    path.parent.mkdir(mode=0o700, exist_ok=True)
    configured = os.environ.get("GROVE_SERVICE_PORT")
    port = None
    if configured is not None:
        if not (configured.isascii() and configured.isdecimal() and 1 <= int(configured) <= 65535):
            raise ValueError("Invalid service port")
        port = int(configured)
    listener_port = port
    protected = False
    if port:
        companions = launch["companions"]
        if not isinstance(companions, list) or not all(
            isinstance(n, str) for n in companions
        ):
            raise ValueError("Invalid companion list")
        protected = "multiplayer" in companions
        if protected:
            from workload_listener import listener

            # Only the harness binds TCP. Codex and its internal client use UDS.
            port = None
    command[3] = f"ws://127.0.0.1:{port}" if port else "unix://" + str(path)
    proc = subprocess.Popen(
        command, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL
    )
    try:
        with socket.socket(socket.AF_INET if port else socket.AF_UNIX) as peer:
            while proc.poll() is None:
                try:
                    peer.connect(("127.0.0.1", port) if port else str(path))
                    break
                except (FileNotFoundError, ConnectionRefusedError):
                    time.sleep(0.1)
            else:
                raise RuntimeError("App server exited")
            # This is a native local client. Codex rejects browser Origin headers.
            ws = websocket.create_connection(
                f"ws://127.0.0.1:{port}/" if port else "ws://localhost/",
                socket=peer,
                suppress_origin=True,
            )
            if protected:
                with closing(ws), listener(path, listener_port, launch):
                    return Session(ws, launch).run(prompt, calls)
            return Session(ws, launch).run(prompt, calls)
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=6)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()


def app_command(*, shell):
    command = ["/opt/grove/codex", "app-server", "--listen", "stdio://"]
    if not shell:
        command.extend(["--disable", "shell_tool"])
    return command + ["--disable", "multi_agent", "--disable", "memories"]


def mcp_scheme():
    scheme = os.environ.get("MCP_SCHEME", "http")
    if scheme not in ("http", "https"):
        raise ValueError("Invalid MCP scheme")
    return scheme


def inventory(authority):
    if not re.fullmatch(r"[a-zA-Z0-9.-]+:[0-9]{1,5}", authority):
        raise ValueError("Invalid MCP authority")
    connection = http.client.HTTPSConnection if mcp_scheme() == "https" else http.client.HTTPConnection
    start = time.monotonic()
    while (now := time.monotonic()) < start + 125:
        # DNS can be live before the tools route admits this agent. Keep early
        # TCP/TLS attempts short, then allow slower links the full timeout.
        fast = now < start + 4
        with closing(connection(authority, timeout=0.25 if fast else 2)) as client:
            try:
                client.connect()
                client.sock.settimeout(2)
                client.request("GET", "/inventory")
                response = client.getresponse()
                if response.status == 200:
                    groups = json.load(response)["servers"]
                    if not isinstance(groups, list) or not all(
                        isinstance(g, str) and re.fullmatch(r"[a-z][a-z0-9_-]*", g)
                        for g in groups
                    ):
                        raise ValueError("Invalid MCP inventory")
                    return sorted(set(groups))
                if response.status < 500:
                    raise RuntimeError("Inventory rejected")
            except (OSError, http.client.HTTPException):
                pass
        # Count time spent connecting toward the retry interval during startup.
        time.sleep(max(0, now + 0.25 - time.monotonic()) if fast else 0.25)
    raise TimeoutError("MCP inventory unavailable")


def mcp_servers(authority):
    raw = os.environ.get("GROVE_MCP_SERVERS")
    if raw is None:
        return {g: f"{mcp_scheme()}://{authority}/mcp/{g}" for g in inventory(authority)}
    entries = json.loads(raw)
    if (mcp_scheme() != "https" or not isinstance(entries, dict) or len(entries) != 2
            or entries.get("grove") != {"inventory": f"https://{authority}/inventory"}
            or not re.fullmatch(r"[a-z0-9-]+--md-[0-9a-f]{16}[.][a-z0-9.-]+:9443", authority)):
        raise ValueError("Invalid MCP manifest")
    name, spec = next((k, v) for k, v in entries.items() if k != "grove")
    host = "--ms-".join(authority.rsplit("--md-", 1))
    origin = f"https://{host}"
    if spec == {"url": origin + "/mcp"}:
        core = inventory(authority)
        site = {name: spec["url"]}
    elif spec == {"inventory": origin + "/inventory"}:
        from concurrent.futures import ThreadPoolExecutor
        with ThreadPoolExecutor(max_workers=1) as pool:
            primary = pool.submit(inventory, authority)
            site = {g: f"{origin}/mcp/{g}" for g in inventory(host)}
            core = primary.result()
    else:
        raise ValueError("Unexpected MCP endpoint")
    result = {g: f"https://{authority}/mcp/{g}" for g in core}
    for group in site:
        if (not re.fullmatch(r"[a-z][a-z0-9_-]*", group) or group in result
                or group in {"memory", "agents", "grove"}):
            raise ValueError("Unexpected MCP group")
    result.update(site)
    return result


def config(launch, url, authority):
    endpoint = urlsplit(url)
    if (
        endpoint.scheme not in {"http", "https"}
        or not endpoint.hostname
        or endpoint.username is not None
        or endpoint.query
        or endpoint.fragment
    ):
        raise ValueError("Expected provider URL without credentials")
    quote = lambda s: json.dumps(s, ensure_ascii=False)
    text = f"""developer_instructions = {quote(launch["instructions"])}
model = {quote(launch["model"])}
model_provider = "inference"
check_for_update_on_startup = false
approval_policy = "never"
sandbox_mode = "danger-full-access"
web_search = "disabled"
[model_providers.inference]
name = "Inference"
base_url = {quote(url)}
wire_api = "responses"
request_max_retries = 0
stream_max_retries = 0
"""
    key = (launch.get("inference") or {}).get("apiKeyEnv")
    if key is not None:
        if not re.fullmatch(r"[A-Z_][A-Z0-9_]*", key) or not re.fullmatch(
            r"openshell:resolve:env:(?:v[0-9]+_)?" + re.escape(key), os.environ.get(key, "")
        ):
            raise ValueError("Missing inference credential placeholder")
        text += f'env_key = {quote(key)}\n'
    for group, endpoint_url in mcp_servers(authority).items():
        text += f"""
[mcp_servers.{group}]
url = {quote(endpoint_url)}
required = true
startup_timeout_sec = 45
tool_timeout_sec = 150
"""
    return text


def tool_receipt(item):
    call = {key: item[key] for key in ("server", "tool", "status")}
    result = item.get("result") or {}
    if item.get("error") or result.get("isError") or result.get("is_error"):
        call["status"] = "failed"
    return call


def run(launch):
    calls = []
    answer = ""
    failure = None
    try:
        inference = launch.get("inference") or {}
        launch["model"] = inference.get("model") or launch.get("model")
        url = inference.get("baseUrl")
        if not url or not launch["model"]:
            raise ValueError("Set inference.baseUrl and inference.model")
        home = Path(os.environ["HOME"])
        os.chdir(home)
        cfg = home / ".codex"
        cfg.mkdir(exist_ok=True)
        os.environ["CODEX_HOME"] = str(cfg)
        text = config(launch, url, os.environ["MCP_AUTHORITY"])
        (cfg / "config.toml").write_text(text)
        answer = execute(
            app_command(shell=True), launch, launch.get("task") or "", calls
        )
        verify_task(launch.get("requirements"), calls)
    except Exception as error:
        if launch["persistent"]:
            raise
        failure = type(error).__name__
    runtime("result", launch, answer=answer, failure=failure)
    return int(failure is not None)


if __name__ == "__main__":
    os.umask(0o077)
    launch = runtime("launch")
    if launch["run"] != os.environ["RUN_ID"]:
        raise ValueError("Wrong run")
    sys.exit(run(launch))
