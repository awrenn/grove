import base64
import hashlib
import json
import os
import time
import unittest
from unittest.mock import patch

import jwt
from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey

from workload_listener import Workload


class GatewayIdentityTest(unittest.TestCase):
    def test_direct_and_multiplayer_are_distinct_run_members(self):
        key = Ed25519PrivateKey.generate()
        x = base64.urlsafe_b64encode(key.public_key().public_bytes_raw()).decode().rstrip("=")
        kid = hashlib.sha256(x.encode()).hexdigest()
        public = dict(kty="OKP", crv="Ed25519", alg="EdDSA", use="sig", kid=kid, x=x)
        with patch.dict(os.environ, GROVE_IDENTITY_PUBLIC_KEY=json.dumps(public),
                        GROVE_AGENT_ID="agent", GROVE_RUN_ID="run"):
            workload = Workload(dict(agent="agent", run="run"))

        def token(subject, agent="agent", run="run"):
            return jwt.encode(
                dict(iss="grove", aud="grove-workload", iat=int(time.time()), sub=subject,
                     agent_uid=agent, run_uid=run, version=1),
                key, algorithm="EdDSA", headers=dict(kid=kid, typ="grove-workload+jwt")
            )

        for subject in ("gateway", "companion/multiplayer"):
            self.assertTrue(workload.allows(token(subject)))
            self.assertFalse(workload.allows(token(subject, run="old")))
            self.assertFalse(workload.allows(token(subject, agent="other")))
        for subject in ("tools", "agent", "companion/gateway"):
            self.assertFalse(workload.allows(token(subject)))
