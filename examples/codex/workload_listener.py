"""The Codex harness's network boundary for multiplayer runs."""
from contextlib import contextmanager
import hashlib
import json
import os
from threading import Thread

import jwt
from websockets.exceptions import ConnectionClosed
from websockets.sync.client import unix_connect
from websockets.sync.server import serve

TOKEN = "X-Grove-Workload-Token"
VERIFIED = "X-Grove-Workload-Verified"
OPTIONS = dict(compression=None, max_size=64 << 20, close_timeout=2, open_timeout=5)


class Workload:
    def __init__(self, launch):
        self.agent = os.environ["GROVE_AGENT_ID"]
        self.run = os.environ["GROVE_RUN_ID"]
        if (
            not self.agent
            or not self.run
            or (self.agent, self.run) != (launch["agent"], launch["run"])
        ):
            raise ValueError("Workload launch mismatch")
        jwk = json.loads(os.environ["GROVE_IDENTITY_PUBLIC_KEY"])
        self.kid = hashlib.sha256(jwk["x"].encode("ascii")).hexdigest()
        if jwk != dict(
            kty="OKP", crv="Ed25519", alg="EdDSA", use="sig", kid=self.kid, x=jwk["x"]
        ):
            raise ValueError("Invalid workload public key")
        self.key = jwt.PyJWK.from_dict(jwk).key

    def allows(self, token):
        try:
            result = jwt.decode_complete(
                token,
                self.key,
                algorithms=["EdDSA"],
                issuer="grove",
                audience="grove-workload",
                options={"strict_aud": True, "require": ["iat", "sub"]},
            )
            claims = result["payload"]
            return (
                result["header"]
                == dict(alg="EdDSA", typ="grove-workload+jwt", kid=self.kid)
                and claims.get("sub") in ("companion/multiplayer", "gateway")
                and claims.get("agent_uid") == self.agent
                and claims.get("run_uid") == self.run
                and type(claims.get("version")) is int
                and claims["version"] == 1
                and type(claims["iat"]) is int
            )
        except (jwt.PyJWTError, ValueError, TypeError, OverflowError, RecursionError):
            return False

    def authorize(self, connection, request):
        tokens = request.headers.get_all(TOKEN)
        if (
            request.path != "/"
            or "Origin" in request.headers
            or len(tokens) != 1
            or not self.allows(tokens[0])
        ):
            return connection.respond(401, "Unauthorized\n")

    @staticmethod
    def confirm(connection, request, response):
        if response.status_code == 101:
            response.headers[VERIFIED] = "1"
        return response


def copy_messages(source, target):
    try:
        for message in source:
            target.send(message)
    except ConnectionClosed:
        pass
    finally:
        target.close()


@contextmanager
def listener(path, port, launch):
    workload = Workload(launch)

    def relay(peer):
        # Only open a local session after the upgrade passed authentication.
        # No HTTP headers or credentials cross into the app-server protocol.
        with unix_connect(str(path), uri="ws://localhost/", **OPTIONS) as local:
            sender = Thread(target=copy_messages, args=(peer, local), daemon=True)
            sender.start()
            try:
                copy_messages(local, peer)
            finally:
                peer.close()
                sender.join()

    with serve(
        relay,
        "127.0.0.1",
        port,
        process_request=workload.authorize,
        process_response=workload.confirm,
        **OPTIONS
    ) as server:
        thread = Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            yield server.socket.getsockname()[1]
        finally:
            server.shutdown()
            thread.join()
