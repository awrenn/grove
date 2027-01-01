"""Run actual Grove CLI sign-ins against a temporary loopback Keycloak realm."""
from playwright.sync_api import sync_playwright
import json
import os
from pathlib import Path
import secrets
import subprocess
import sys
import tempfile
import time
import urllib.request

REPO = Path(__file__).resolve().parents[2]
IMAGE = "quay.io/keycloak/keycloak:26.4.7@sha256:9409c59bdfb65dbffa20b11e6f18b8abb9281d480c7ca402f51ed3d5977e6007"


def run(*cmd, **kwargs):
    return subprocess.run(cmd, check=True, text=True, stdout=subprocess.PIPE,
                          timeout=kwargs.pop("timeout", 30), **kwargs).stdout.strip()


def exercise():
    run("cargo", "build", "--locked", "--manifest-path", "agent-tui/Cargo.toml",
        "--bin", "grove", timeout=600)
    password = secrets.token_urlsafe(32)
    realm = {"realm": "grove", "enabled": True, "sslRequired": "none",
             "clients": [{"clientId": "cli", "publicClient": True, "standardFlowEnabled": True,
                          "redirectUris": ["http://127.0.0.1/callback"],
                          "attributes": {"pkce.code.challenge.method": "S256"}}],
             "users": [{"username": "alice", "enabled": True, "firstName": "Alice",
                        "lastName": "Example", "email": "alice@example.org",
                        "credentials": [{"type": "password", "value": password, "temporary": False}]}]}
    with tempfile.TemporaryDirectory() as tmp:
        src = Path(tmp) / "grove-realm.json"
        src.write_text(json.dumps(realm))
        src.chmod(0o644)
        cid = run("docker", "create", "--publish", "127.0.0.1::8080",
                  "--volume", f"{src}:/opt/keycloak/data/import/grove-realm.json:ro", IMAGE,
                  "start-dev", "--import-realm", timeout=300)
        try:
            run("docker", "start", cid)
            host = run("docker", "port", cid, "8080/tcp")
            assert host.startswith("127.0.0.1:")
            issuer = f"http://{host}/realms/grove"
            for _ in range(120):
                try:
                    with urllib.request.urlopen(issuer + "/.well-known/openid-configuration", timeout=2) as response:
                        assert json.load(response)["issuer"] == issuer
                    break
                except OSError:
                    time.sleep(1)
            else:
                raise RuntimeError("Keycloak did not start")
            providers = {"local": {"issuer": issuer, "clientId": "cli", "allowLoopbackHttp": True}}
            env = dict(os.environ, GROVE_TEST_CLI=str(REPO/"agent-tui/target/debug/grove"),
                       GROVE_TEST_LOGIN_SCRIPT=str(Path(__file__).resolve()),
                       GROVE_TEST_PASSWORD=password, GROVE_OIDC_PROVIDERS=json.dumps(providers))
            subprocess.run(["cargo", "test", "--locked", "--manifest-path",
                            "agent-operator/controller/Cargo.toml", "network_cli_enrollment",
                            "--", "--ignored", "--nocapture"], env=env, check=True, timeout=600)
        except Exception:
            for line in run("docker","logs",cid).splitlines():
                if "error=" in line:
                    print("Keycloak error",line.split("error=")[1].split(",")[0])
            raise
        finally:
            run("docker", "rm", "-f", cid)


def interactive(cli):
    with tempfile.TemporaryDirectory() as temp:
        key = Path(temp) / "id"
        sock = str(key) + ".sock"
        run("ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-f", key)
        env = dict(os.environ, SSH_AUTH_SOCK=sock)
        agent = subprocess.Popen(["ssh-agent", "-D", "-a", sock], stdout=subprocess.DEVNULL)
        try:
            for _ in range(100):
                if Path(sock).exists():
                    break
                time.sleep(0.05)
            run("ssh-add", key, env=env)
            public = str(key) + ".pub"
            run(cli, "credentials", "add", "ssh", public, env=env)
            key.unlink()
            assert "human:alice" in run(cli, "login", "ssh", public, env=env)
            assert json.loads(run(cli, "identity", "status"))["user"] == "human:alice"
        finally:
            agent.terminate()
            agent.wait(timeout=5)
    for step,args in enumerate([("login", "oidc", "local"), ("credentials", "link", "local"),
                                ("login", "oidc", "local")]):
        with subprocess.Popen([cli, *args], stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True) as p:
            try:
                assert "Open this URL" in p.stderr.readline()
                url = p.stderr.readline().strip()
                issuer = json.loads(os.environ["GROVE_OIDC_PROVIDERS"])["local"]["issuer"]
                assert url.startswith(issuer + "/")
                with sync_playwright() as playwright:
                    browser = playwright.chromium.launch(channel="chrome",headless=True)
                    page = browser.new_page()
                    page.goto(url)
                    page.locator("#username").fill("alice")
                    page.locator("#password").fill(os.environ["GROVE_TEST_PASSWORD"])
                    page.locator("#kc-login").click()
                    page.get_by_text("Return to Grove").wait_for(timeout=10000)
                    browser.close()
                output, err = p.communicate(timeout=20)
                if step == 0:
                    assert p.returncode != 0 and "denied" in err, "Unlinked provider account admitted"
                    continue
                assert p.returncode == 0, err
                if args[0] == "login":
                    assert "human:alice" in output
            finally:
                if p.poll() is None:
                    p.kill()
    assert json.loads(run(cli, "identity", "status"))["user"] == "human:alice"
    roots = json.loads(run(cli, "credentials", "list"))
    assert {r["kind"] for r in roots} == {"ssh", "certificate", "api", "oidc"}
    assert all("secret" not in r for r in roots)
    assert json.loads(run(cli, "identity", "status"))["device"] == next(r["id"] for r in roots if r["kind"] == "oidc")
    run(cli, "--once")
    print("SSH agent, Keycloak linking and OIDC sign-in passed")


if __name__ == "__main__":
    os.chdir(REPO)
    if len(sys.argv) == 1:
        exercise()
    else:
        interactive(sys.argv[1])
