"""Disposable Grove workload for the operator restart test. Run inside OpenShell."""
import http.client
import json
import os
import sys
import time
from contextlib import closing

sys.path.insert(0, "/opt/grove")
from harness import inventory, runtime


def probe():
    launch = runtime("launch")
    authority = os.environ["MCP_AUTHORITY"]
    if "agents" not in inventory(authority):
        raise RuntimeError("No agents inventory")
    # Open a fresh TLS connection per call so a persistent socket cannot mask
    # loss of the Service or a change to the ingress policy.
    samples = []
    deadline = time.monotonic() + 75
    while time.monotonic() < deadline:
        stamp = time.time()
        status = "ok"
        try:
            with closing(http.client.HTTPSConnection(authority, timeout=2)) as conn:
                body = dict(jsonrpc="2.0", id=len(samples), method="tools/list", params={})
                conn.request("POST", "/mcp/agents", json.dumps(body), {"Content-Type": "application/json"})
                response = conn.getresponse()
                if response.status != 200 or not json.load(response)["result"]["tools"]:
                    status = f"invalid response ({response.status})"
        except Exception as exc:
            status = type(exc).__name__
        samples.append([round(stamp, 3), status])
        time.sleep(0.5)
    runtime("result", launch, answer=json.dumps(samples),
            failure="MCP interruption" if any(s != "ok" for _, s in samples) else None)


if __name__ == "__main__":
    probe()
