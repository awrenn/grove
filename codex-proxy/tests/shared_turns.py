"""Feed two authenticated proxy turns through the deployed router code locally."""
import base64
import http.client
import json
import os
import sys
import threading
from unittest.mock import patch

from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey
from cryptography.hazmat.primitives.serialization import Encoding, PublicFormat

import inference
import router

users = ["alice", "bob"]
agent = "00000000-0000-0000-0000-000000000001"
key = Ed25519PrivateKey.from_private_bytes(bytes([9]) * 32).public_key()
public = base64.b64encode(key.public_bytes(Encoding.Raw, PublicFormat.Raw)).decode()
os.environ[inference.CONFIG] = json.dumps(
    {
        "agents": {agent: {"publicKey": public, "users": users}},
        "users": {
            u: {"host": "inference.example.invalid", "model": "shared-test"}
            for u in users
        },
    }
)
for user in users:
    os.environ[
        inference.credential(user)
    ] = "openshell:resolve:env:v7_" + inference.credential(user)
router.DIRECTORY = router.load_directory()
with router.ThreadingHTTPServer(
    ("127.0.0.1", 0), router.Handler
) as server, patch.object(
    router.http.client, "HTTPSConnection"
) as upstream, patch.object(
    router.urllib.request, "getproxies", return_value={}
):
    threading.Thread(target=server.serve_forever, daemon=True).start()
    try:
        for user, turn, params in zip(
            users, ["one", "two"], json.load(sys.stdin), strict=True
        ):
            meta = dict(
                params["responsesapiClientMetadata"], thread_id="new", turn_id=turn
            )
            payload = {
                "model": params["model"],
                "input": params["input"],
                "client_metadata": {"x-codex-turn-metadata": json.dumps(meta)},
            }
            response = upstream.return_value.getresponse.return_value
            response.status = 200
            response.getheader.return_value = "application/json"
            response.read1.side_effect = [b"{}", b""]
            response.length = 0
            client = http.client.HTTPConnection(
                "127.0.0.1", server.server_port, timeout=3
            )
            client.request("POST", "/v1/responses", json.dumps(payload))
            result = client.getresponse()
            result.read()
            client.close()
            assert result.status == 200
            sent = upstream.return_value.request.call_args.kwargs
            assert (
                sent["headers"]["Authorization"]
                == "Bearer " + os.environ[inference.credential(user)]
            )
            assert json.loads(sent["body"]) == {
                "model": "shared-test",
                "input": params["input"],
            }
        assert upstream.return_value.request.call_count == 2
    finally:
        server.shutdown()
