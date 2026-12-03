import asyncio
import json
import unittest
from types import SimpleNamespace
from unittest.mock import AsyncMock, Mock, patch
from relay.app import MatchFriendPresenceBody, internal_match_friend_presence
from relay.actions import validate_match_friend_presence_payload
from fastapi import HTTPException

class FakeRedis:
    def __init__(self):
        self.data = {}
        self.ttl = {}
    async def set(self, key, value, ex=None, nx=False):
        if nx and key in self.data:
            return False
        self.data[key] = value
        self.ttl[key] = ex
        return True
    async def get(self, key):
        return self.data.get(key)
    async def mget(self, keys):
        return [self.data.get(key) for key in keys]
    async def delete(self, key):
        self.data.pop(key, None)

class FriendPresenceTests(unittest.TestCase):
    def test_payload(self):
        self.assertTrue(validate_match_friend_presence_payload({"riot_ids":["A#KR1"]}))
        for ids in ([],["A#B#C"],["A#"],["A#KR1"]*51,["A\n#KR1"],[2]):
            self.assertFalse(validate_match_friend_presence_payload({"riot_ids":ids}))
    def test_private_view_requires_own_agent_and_is_never_shared(self):
        async def run():
            r = FakeRedis()
            conn = Mock()
            online = {1: True, 2: False, 3: False}
            connection = {1: "c1", 2: None, 3: None}
            conn.is_online.side_effect = lambda did: online.get(did, False)
            conn.connection_quality.side_effect = lambda did: {"connection_id": connection.get(did)}
            conn.trust_level_for_discord.return_value = "trusted"
            conn.agent_info.return_value = {"lcu_ready": True, "capabilities": {"match_friend_presence_v1": True}}
            request = SimpleNamespace(app=SimpleNamespace(state=SimpleNamespace(connections=conn, redis=r)))

            async def call(actor, mode="read", match="m1", ids=None, **kwargs):
                body = MatchFriendPresenceBody(match_id=match, actor=str(actor), ids=ids or ["1", "2", "3"], mode=mode, **kwargs)
                return json.loads((await internal_match_friend_presence(request, body, "test")).body)

            with patch("relay.app._verify_internal_secret", new=AsyncMock()):
                # Neither viewer nor targets have consented; the viewer can still
                # privately inspect only their own authenticated LCU observation.
                lease = (await call(1, "lease"))["lease"]
                self.assertTrue(lease)
                self.assertIsNone((await call(1, "lease"))["lease"])
                await call(1, "store", lease=lease,
                           online={"2": "Alt#KR1", "3": "NoConsent#KR1", "4": "Outside#KR1", "1": "Self#KR1"},
                           offline={"2": "Alt#KR1"}, addable={"3": "NoConsent#KR1"})
                own = await call(1)
                self.assertEqual(own["privateViewer"], "1")
                self.assertEqual(own["observations"], {"2": ["Alt#KR1"], "3": ["NoConsent#KR1"]})
                self.assertEqual(own["offline"], {"2": ["Alt#KR1"]})
                self.assertEqual(own["addable"], {"3": ["NoConsent#KR1"]})
                self.assertEqual((await call(2))["observations"], {})
                self.assertEqual((await call(3))["observations"], {})
                self.assertIsNone((await call(3, "lease"))["lease"])
                self.assertEqual((await call(1, match="m2"))["observations"], {})
                self.assertEqual((await call(1, ids=["1", "3"]))["observations"], {"3": ["NoConsent#KR1"]})
                self.assertTrue(any(value == 40 for value in r.ttl.values()))
                self.assertTrue(any(value == 15 for value in r.ttl.values()))
                with self.assertRaises(HTTPException) as denied:
                    await call(4)
                self.assertEqual(denied.exception.status_code, 400)

                # A different user's Agent gets its own independently scoped view.
                online[3] = True
                connection[3] = "c3"
                lease3 = (await call(3, "lease"))["lease"]
                self.assertTrue(lease3)
                await call(3, "store", lease=lease3, online={"1": "Main#KR1"})
                self.assertEqual((await call(3))["observations"], {"1": ["Main#KR1"]})
                self.assertEqual((await call(1))["observations"], {"2": ["Alt#KR1"], "3": ["NoConsent#KR1"]})

                # The viewer's old Agent connection and legacy shared key never grant access.
                connection[1] = "c1-new"
                self.assertEqual((await call(1))["observations"], {})
                connection[1] = "c1"
                key = "lcu:match_friend_presence:v1:m1:private-observed:1:c1"
                saved = r.data.pop(key)
                r.data["lcu:match_friend_presence:v1:m1:observed:1:c1"] = saved
                self.assertEqual((await call(1))["observations"], {})
                r.data[key] = saved
                # Changing another person's historic consent cannot affect the private view.
                await call(2, "consent", enabled=False)
                self.assertEqual((await call(1))["observations"], {"2": ["Alt#KR1"], "3": ["NoConsent#KR1"]})
        asyncio.run(run())
