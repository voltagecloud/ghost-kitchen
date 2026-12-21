import hashlib
import json
import sqlite3
import tempfile
import threading
import time
import unittest
from dataclasses import replace
from uuid import uuid4

from coincurve import PrivateKey

import buzz_staging as buzz
from buzz_store import Store

SHA = "a" * 40
SCOPE = dict(repository=buzz.REPO, environment="staging", sha=SHA, images=["buzz-agent", "buzz-sandbox-reaper"])
EXACT = f"Brokkr, deploy Ghost Kitchen to staging {SHA} buzz-sandbox-reaper buzz-agent"
STATUS = "Brokkr, staging status"
LINK = "https://github.com/voltagecloud/ghost-kitchen/actions/runs/42"


def connect(path):
    return sqlite3.connect(path, isolation_level=None, timeout=10)


class Base(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.path = tmp.name + "/c.db"
        self.db = connect(self.path)
        self.addCleanup(self.db.close)
        self.now = int(time.time())
        self.store = Store(self.db, clock=lambda: self.now)
        self.owner = PrivateKey().public_key_xonly.format().hex()
        self.agent = PrivateKey().public_key_xonly.format().hex()
        self.channel, self.root = str(uuid4()), "r" * 64

    def origin(self, event=None, owner=None, agent=None, channel=None, root=None):
        return buzz.Origin(owner or self.owner, agent or self.agent, channel or self.channel,
                           root or self.root, event or uuid4().hex * 2)

    def approve(self, run, owner=None, expires=None, revoked=0, scope=SCOPE):
        self.db.execute("INSERT INTO approvals VALUES(?,?,?,?,?)",
                        (run, owner or self.owner, json.dumps(scope, sort_keys=True),
                         expires or self.now + 300, revoked))


class Claims(Base):
    def test_first_delivery_only(self):
        o = self.origin()
        self.assertTrue(self.store.claim(o))
        self.assertFalse(self.store.claim(o))
        self.assertFalse(self.store.claim(replace(o, root="other")))  # same event id, any origin

    def test_concurrent_deliveries_claim_once(self):
        o = self.origin()
        wins = []

        def go():
            db = connect(self.path)
            wins.append(Store(db).claim(o))
            db.close()

        threads = [threading.Thread(target=go) for _ in range(8)]
        [t.start() for t in threads]
        [t.join() for t in threads]
        self.assertEqual(wins.count(True), 1)


class Resolve(Base):
    def test_pending_then_approved_by_service_same_run(self):
        first = self.store.resolve(self.origin(), SCOPE)
        self.assertEqual((first.decision, first.scope), ("pending", SCOPE))
        again = self.store.resolve(self.origin(), SCOPE)
        self.assertEqual(again.run, first.run)
        self.approve(first.run)  # only the approval service can do this
        self.assertEqual(self.store.resolve(self.origin(), None).decision, "approved")

    def test_reuses_paseo_approval_and_records_both_entries(self):
        run = str(uuid4())
        self.approve(run)
        release = self.store.resolve(self.origin(), SCOPE)
        self.assertEqual((release.run, release.decision), (run, "approved"))
        self.assertEqual(self.db.execute("SELECT COUNT(*) FROM buzz_pending").fetchone()[0], 0)

    def test_two_threads_and_clients_converge_on_one_run(self):
        runs = []

        def go(i):
            db = connect(self.path)
            runs.append(Store(db).resolve(self.origin(root=f"{i:064x}"), SCOPE).run)
            db.close()

        threads = [threading.Thread(target=go, args=(i,)) for i in range(8)]
        [t.start() for t in threads]
        [t.join() for t in threads]
        self.assertEqual(len(set(runs)), 1)
        self.assertEqual(self.db.execute("SELECT COUNT(*) FROM buzz_pending").fetchone()[0], 1)

    def test_owners_never_share_runs_or_bindings(self):
        other = PrivateKey().public_key_xonly.format().hex()
        mine = self.store.resolve(self.origin(), SCOPE)
        theirs = self.store.resolve(self.origin(owner=other), SCOPE)
        self.assertNotEqual(mine.run, theirs.run)
        self.approve(mine.run)
        self.assertEqual(self.store.resolve(self.origin(owner=other), None).decision, "pending")

    def test_read_without_binding_or_from_other_thread_denied(self):
        self.store.resolve(self.origin(), SCOPE)
        for o in (self.origin(root="x" * 64), self.origin(agent="9" * 64),
                  self.origin(channel=str(uuid4())), self.origin(owner="9" * 64)):
            with self.assertRaises(PermissionError):
                self.store.resolve(o, None)

    def test_conflicting_thread_scope_rejected(self):
        self.store.resolve(self.origin(), SCOPE)
        with self.assertRaises(PermissionError):
            self.store.resolve(self.origin(), dict(SCOPE, images=["buzz-agent"]))

    def test_partial_scope_does_not_reuse_wider_approval(self):
        self.approve(str(uuid4()))
        release = self.store.resolve(self.origin(), dict(SCOPE, images=["buzz-agent"]))
        self.assertEqual(release.decision, "pending")

    def test_expiry_and_revocation_need_fresh_approval(self):
        release = self.store.resolve(self.origin(), SCOPE)
        self.approve(release.run, revoked=1)
        self.assertEqual(self.store.resolve(self.origin(), None).decision, "revoked")
        fresh = self.store.resolve(self.origin(), SCOPE)  # same thread, same scope
        self.assertNotEqual(fresh.run, release.run)
        self.assertEqual(fresh.decision, "pending")
        self.approve(fresh.run, expires=self.now + 10)
        self.now += 11
        self.assertEqual(self.store.resolve(self.origin(), None).decision, "expired")

    def test_pending_window_expires(self):
        first = self.store.resolve(self.origin(), SCOPE)
        self.now += 601
        self.assertEqual(self.store.resolve(self.origin(), None).decision, "expired")
        self.assertNotEqual(self.store.resolve(self.origin(), SCOPE).run, first.run)

    def test_tampered_approval_scope_or_owner_denied(self):
        release = self.store.resolve(self.origin(), SCOPE)
        self.approve(release.run, owner="someone-else")
        with self.assertRaises(PermissionError):
            self.store.resolve(self.origin(), None)

    def test_binding_survives_out_of_order_claims(self):
        a, b = self.origin(), self.origin()
        self.assertTrue(self.store.claim(a))
        self.assertTrue(self.store.claim(b))
        run = self.store.resolve(b, SCOPE).run
        self.assertEqual(self.store.request_event(b, run, writing=True), b.event)
        self.assertEqual(self.store.resolve(a, SCOPE).run, run)
        self.assertEqual(self.store.request_event(a, run, writing=True), b.event)
        with self.assertRaises(PermissionError):
            self.store.request_event(a, str(uuid4()), writing=False)


class EndToEnd(Base):
    """Signed event through buzz_staging.handle with the durable Store as the bridge state."""

    def setUp(self):
        super().setUp()
        self.key = PrivateKey()
        self.owner = self.key.public_key_xonly.format().hex()
        self.auth = buzz.Access(self.owner, self.agent, self.channel, "Brokkr", True, True, True)
        self.events, self.calls, self.messages = {}, [], []

    def sign(self, content, root=None, age=0):
        tags = [["h", self.channel], ["p", self.agent]] + ([["e", root, "", "reply"]] if root else [])
        fields = [self.owner, int(time.time()) - age, 9, tags, content]
        digest = hashlib.sha256(json.dumps([0, *fields], separators=(",", ":")).encode()).digest()
        event = dict(zip(("pubkey", "created_at", "kind", "tags", "content"), fields))
        event.update(id=digest.hex(), sig=self.key.sign_schnorr(digest).hex())
        self.events[event["id"]] = event
        return event["id"]

    # bridge surface: durable parts from Store, the rest fixtures
    def accepted(self, event):
        return self.events[event]

    def access(self, origin):
        return self.auth

    def __getattr__(self, name):
        if name in ("claim", "resolve", "bound_release"):
            return getattr(self.store, name)
        raise AttributeError(name)

    def reply_private(self, origin, message):
        self.messages.append((origin.root, message))

    def request(self, origin, method, path, body):
        run = path.split("/")[-1]
        self.calls.append((method, run, body))
        return dict(run=run, approver=origin.owner, workflows=[LINK], prs=[], step="workflow running",
                    publication="pending", deployment="pending", verification="pending", recovery=None)

    def test_replay_and_cross_client_duplicates_one_effect(self):
        bridge = self
        root = self.sign(EXACT)
        self.assertTrue(buzz.handle(bridge, root))
        self.assertIn("Approve run", self.messages[-1][1])
        row = self.db.execute("SELECT run FROM buzz_pending").fetchone()[0]
        self.assertEqual(self.calls, [])
        self.approve(row, owner=self.owner)
        event = self.sign(EXACT, root)
        self.assertTrue(buzz.handle(bridge, event))
        self.assertFalse(buzz.handle(bridge, event))  # replay: no second POST
        self.assertEqual(self.calls, [("POST", row, SCOPE)])
        # Same request arriving in a second thread reuses the run; the service dedupes the effect.
        other = self.sign(EXACT, age=3)
        self.assertTrue(buzz.handle(bridge, other))
        self.assertEqual({c[1] for c in self.calls}, {row})
        self.assertEqual(self.db.execute("SELECT COUNT(*) FROM buzz_pending").fetchone()[0], 1)
        buzz.handle(bridge, self.sign(STATUS, root))
        self.assertEqual(self.calls[-1], ("GET", row, None))
        for expected in (root, other):
            origin = buzz.verify(self.events[expected], expected)
            self.assertEqual(self.store.request_event(origin, row, writing=True), expected)

    def test_revoked_approval_blocks_status_and_submit(self):
        bridge = self
        root = self.sign(EXACT)
        buzz.handle(bridge, root)
        row = self.db.execute("SELECT run FROM buzz_pending").fetchone()[0]
        self.approve(row, owner=self.owner, revoked=1)
        buzz.handle(bridge, self.sign(EXACT, root, age=2))
        self.assertIn("Approve run", self.messages[-1][1])
        self.assertNotIn(row, self.messages[-1][1])  # a fresh run, never the revoked one
        buzz.handle(bridge, self.sign(STATUS, root, age=1))
        self.assertIn("Approve run", self.messages[-1][1])
        self.assertEqual(self.calls, [])


if __name__ == "__main__":
    unittest.main()
