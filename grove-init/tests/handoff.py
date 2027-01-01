"""Exercise the actual executable with a disposable provider endpoint."""
import json
import os
import subprocess
import tempfile
from pathlib import Path
import sys
import threading
import unittest
from http.server import BaseHTTPRequestHandler, HTTPServer
from uuid import uuid4

BINARY = sys.argv.pop(1)
AGENT, RUN, ATTEMPT = [str(uuid4()) for _ in range(3)]


class Operator(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.server.requests.append((self.path, self.headers["Authorization"], request))
        status, body = self.server.responses.pop(0)
        self.send_response(status)
        if status == 307:
            self.send_header("Location", "/untrusted")
        self.end_headers()
        self.wfile.write(json.dumps(body).encode())


def reply(member, **changes):
    return dict(dict(agent=AGENT, run=RUN, attempt=ATTEMPT, member=member, public_key="public",
                     settings=dict(task="task", uid=os.geteuid(), gid=os.getegid(), inference_key="MODEL_API_KEY", authority="tools:1234", ports={"app":4500}, direct=True),
                     workload_token="workload"), **changes)


class Handoff(unittest.TestCase):
    def invoke(self, role, *responses, command=None, pass_fds=(), prefix=()):
        with HTTPServer(("127.0.0.1", 0), Operator) as server:
            server.requests = []
            server.responses = list(responses)
            worker = threading.Thread(target=server.serve_forever, args=(0.01,))
            worker.start()
            base = f"http://127.0.0.1:{server.server_port}"
            env = dict(GROVE_RUNTIME_URL=base + "/v1/runtime",
                       GROVE_RUNTIME_TOKEN="agent-secret", GROVE_OPERATOR_URL=base + "/v1/call",
                       AGENT_OPERATOR_TOKEN="tools-secret", STALE="previous-agent",
                       MODEL_API_KEY="placeholder", PATH="/opt/model/bin:/usr/bin",
                       HTTP_PROXY="http://127.0.0.1:1")
            try:
                ids = [AGENT, RUN, ATTEMPT]
                p = subprocess.run([*prefix, BINARY, role, *ids, "--", *(command or ["/usr/bin/env"])], pass_fds=pass_fds,
                                   capture_output=True, timeout=8, env=env)
            finally:
                server.shutdown()
                worker.join()
            self.assertNotIn(b"secret", p.stderr)
            return p, server.requests

    def test_agent(self):
        p, requests = self.invoke("agent", (202, {}), (200, reply("agent")))
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(requests, [("/v1/runtime", "Bearer agent-secret",
            {"op":"handoff","agent":AGENT,"run":RUN,"attempt":ATTEMPT})] * 2)
        env = dict(line.split("=", 1) for line in p.stdout.decode().splitlines())
        self.assertEqual(env["GROVE_WORKLOAD_TOKEN"], "workload")
        self.assertEqual(env["RUN_ID"], RUN)
        self.assertEqual(env["GROVE_SERVICE_PORT"], "4500")
        self.assertEqual(env["MCP_SCHEME"], "https")
        self.assertEqual(env["PATH"], "/opt/model/bin:/usr/bin")
        self.assertEqual(env["MODEL_API_KEY"], "placeholder")
        self.assertNotIn("STALE", env)
        self.assertNotIn("AGENT_OPERATOR_TOKEN", env)

    def test_exec_seals_inherited_descriptors(self):
        with open("/dev/null", "rb") as inherited:
            fd = inherited.fileno()
            program = ("import os; assert not os.path.exists('/proc/self/fd/%d'); "
                       "assert 'NoNewPrivs: 1' in open('/proc/self/status').read().replace(chr(9),' ')" % fd)
            p, _ = self.invoke("agent", (200, reply("agent")), command=["/usr/bin/python3", "-c", program],
                               pass_fds=(fd,))
            self.assertEqual(p.returncode, 0, p.stderr)

    def test_landlock_survives_handoff_and_exec(self):
        with tempfile.TemporaryDirectory() as tmp:
            wrapper = Path(tmp) / "launch"
            subprocess.run(["cc", "-Wall", "-Wextra", "-Werror", Path(__file__).with_name("landlock.c"),
                            "-o", wrapper], check=True)
            home, memory, neighbor = [Path(tmp) / name for name in ("home", "memory", "neighbor")]
            for root in (home, memory, neighbor):
                root.mkdir()
                (root / "sample").write_text("synthetic")
            program = """
import sqlite3, sys
from pathlib import Path
home, memory, neighbor = map(Path,sys.argv[1:])
assert (memory / 'sample').read_text() == 'synthetic'
for operation in [lambda: (neighbor / 'sample').read_bytes(),
                  lambda: (neighbor / 'sample').write_text('changed'),
                  lambda: (memory / 'sample').write_text('changed')]:
    try:
        operation()
    except PermissionError:
        continue
    raise AssertionError('unexpected filesystem access')
db = sqlite3.connect(home / 'probe.db')
assert db.execute('pragma journal_mode=wal').fetchone() == ('wal',)
db.execute('create table probe (n integer)')
db.execute('insert into probe values(1)')
db.commit()
assert (home / 'probe.db-wal').stat().st_size > 0
"""
            p, requests = self.invoke("agent", (200, reply("agent")),
                prefix=[wrapper, home, memory],
                command=["/usr/bin/python3", "-IB", "-c", program, home, memory, neighbor])
            self.assertEqual(p.returncode, 0, p.stderr)
            self.assertEqual(len(requests), 1)
            self.assertEqual((neighbor / "sample").read_text(), "synthetic")

    def test_rejected_before_exec(self):
        for status, body in [(200, reply("agent", settings=dict(reply("agent")["settings"], uid=os.geteuid()+1))),
                             (200, reply("agent", settings=dict(reply("agent")["settings"], gid=os.getegid()+1))),
                             (200, reply("agent", attempt=str(uuid4()))), (403, {}), (307, {}), (200, reply("tools")),
                             (200, reply("agent", run=str(uuid4()))),
                             (200, reply("agent", agent=str(uuid4()))),
                             (200, reply("agent", settings=dict(reply("agent")["settings"], inference_key="AGENT_OPERATOR_TOKEN"))),
                             (200, reply("agent", env={"LD_PRELOAD":"bad"})),
                             (200, reply("agent", workload_token="x"*17000))]:
            p, requests = self.invoke("agent", (status, body))
            self.assertEqual(len(requests), 1)
            self.assertEqual((p.returncode, p.stdout), (125, b""))


if __name__ == "__main__":
    unittest.main()
