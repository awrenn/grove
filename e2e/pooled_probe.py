"""Synthetic agent for isolated pooled-home installations. No inference calls."""
import http.client
import json
import os
from pathlib import Path
import sqlite3
import time
from urllib.parse import urlsplit


def launch():
    url = urlsplit(os.environ["GROVE_RUNTIME_URL"])
    client = http.client.HTTPConnection(url.hostname, url.port, timeout=45)
    try:
        client.request("POST", url.path, json.dumps(dict(op="launch", run=os.environ["RUN_ID"])),
                       {"Authorization": "Bearer " + os.environ["GROVE_RUNTIME_TOKEN"],
                        "Content-Type": "application/json"})
        response = client.getresponse()
        if response.status != 200:
            raise RuntimeError(f"launch HTTP {response.status}")
        return json.load(response)
    finally:
        client.close()


def isolation():
    if (os.geteuid(), os.getegid()) != (10001, 10001):
        raise RuntimeError("unexpected workload identity")
    status = dict(line.split(":", 1) for line in Path("/proc/self/status").read_text().splitlines())
    if int(status["NoNewPrivs"]) != 1 or int(status["CapEff"], 16) != 0:
        raise RuntimeError("unexpected workload privileges")
    # /sandbox/data is allowed, but its parent is outside the read allowlist.
    try:
        os.listdir("/sandbox")
    except PermissionError:
        return
    raise RuntimeError("unexpected workspace listing outside the home")


def record(home, agent, run):
    if home.joinpath("..", "homes").exists():
        raise RuntimeError("shard directory visible")
    with open("/proc/self/mountinfo") as mounts:
        flags = {line.split()[4]: line.split()[5].split(",") for line in mounts}
    if "ro" not in flags.get(str(home / "memory"), []):
        raise RuntimeError("memory mount is not read-only")
    db = sqlite3.connect(home / "probe.sqlite")
    try:
        if db.execute("PRAGMA journal_mode=WAL").fetchone()[0] != "wal":
            raise RuntimeError("WAL unavailable")
        db.execute("CREATE TABLE IF NOT EXISTS starts (agent TEXT NOT NULL, run TEXT PRIMARY KEY)")
        with db:
            if db.execute("SELECT 1 FROM starts WHERE agent != ?", (agent,)).fetchone():
                raise RuntimeError("neighbor data visible")
            db.execute("INSERT INTO starts VALUES (?, ?)", (agent, run))
        if db.execute("PRAGMA integrity_check").fetchall() != [("ok",)]:
            raise RuntimeError("integrity check failed")
        print(json.dumps(dict(agent=agent, run=run, starts=db.execute("SELECT count(*) FROM starts").fetchone()[0],
                              wal_bytes=(home / "probe.sqlite-wal").stat().st_size)), flush=True)
    except Exception:
        db.close()
        raise
    return db


if __name__ == "__main__":
    isolation()
    assignment = launch()
    if (assignment["agent"], assignment["run"]) != (os.environ["GROVE_AGENT_ID"], os.environ["RUN_ID"]):
        raise RuntimeError("assignment mismatch")
    connection = record(Path(os.environ["HOME"]), assignment["agent"], assignment["run"])
    time.sleep(900)
