"""Trusted bridge composing the durable Store with injected service ports. Never load in an agent.

The host supplies a relay, directory, private sender and controller for
buzz_staging.handle and buzz_staging.progress.

  relay.get(event_id)               -> original signed event dict, or None
  relay.delivered(event_id, agent)  -> True only for a live local delivery to that agent
  directory.access(owner, agent, channel) -> buzz_staging.Access or None (current state)
  sender.send(agent, channel, root, message)  posts as the agent to that channel and root only
  controller.call(proof, method, path, body)  authenticated local staging route
  controller.submission_events(run) -> signed event IDs admitted by the route

Every method fails closed: a missing, mismatched or erroring port raises. No port is ever
reachable from a model, tool or job. The release principal lives only inside `controller`.
"""

from dataclasses import replace
import json
import time
from uuid import UUID

import buzz_staging as bs

MAX_REPLY = 4000


class Bridge:
    def __init__(self, store, relay, directory, sender, controller, clock=time.time):
        self.store, self.relay, self.directory = store, relay, directory
        self.sender, self.controller, self.clock = sender, controller, clock

    # Durable state, straight from the Store.
    def claim(self, origin):
        return self.store.claim(origin)

    def resolve(self, origin, scope):
        release = self.store.resolve(origin, scope)
        return self._current(origin, release)

    def _current(self, origin, release):
        # Before the first POST the route has not yet populated approvals.
        if release.decision in ("pending", "approved") and isinstance(self.controller, StagingRoute):
            event = self.store.request_event(origin, release.run, writing=False)
            return self.controller.check_approval(origin, event, release)
        return release

    def bound_release(self, origin):
        return self._current(origin, self.store.bound_release(origin))

    def submission_events(self, run):
        return self.controller.submission_events(run)

    def accepted(self, event_id):
        """Original unmodified event from the trusted relay; never a caller-supplied copy."""
        event = self.relay.get(event_id)
        if not isinstance(event, dict) or event.get("id") != event_id:
            raise PermissionError
        return event

    def access(self, origin):
        """Current human authentication, ownership, eligibility and membership, plus delivery."""
        if self.relay.delivered(origin.event, origin.agent) is not True:
            raise PermissionError  # shared history, other audiences or a forwarded copy
        access = self.directory.access(origin.owner, origin.agent, origin.channel)
        if access is None:
            raise PermissionError
        access.checked_name(origin)
        return access

    def reply_private(self, origin, message):
        """Recheck access, then send as the agent to the origin channel and root only."""
        if not isinstance(message, str) or not 0 < len(message) <= MAX_REPLY:
            raise ValueError
        self.access(origin)
        self.sender.send(origin.agent, origin.channel, origin.root, message)

    def request(self, origin, method, path, body):
        """Call the shared staging route with a server-built origin proof.

        Rechecks claim, access, binding and active exact approval on every call. The caller
        chooses nothing but the method and body; both must match the bound release.
        """
        if method not in ("GET", "POST") or not self.store.claimed(origin):
            raise PermissionError
        self.access(origin)
        release = self.bound_release(origin)
        if (release.decision != "approved" or release.owner != origin.owner
                or release.expires <= self.clock() or str(UUID(release.run)) != release.run
                or path != bs.PATH + release.run
                or (method == "POST") != (body is not None)
                or (body is not None and body != release.scope)):
            raise PermissionError
        proof = dict(entry="buzz", owner=origin.owner, agent=origin.agent, channel=origin.channel,
                     root=origin.root, event=origin.event, run=release.run)
        proof["request_event"] = self.store.request_event(origin, release.run, writing=method == "POST")
        status = self.controller.call(proof, method, path, body)
        if not isinstance(status, dict):
            raise PermissionError
        return status


class StagingRoute:
    """Local staging route adapter. Host authenticates the signed ingress, never a JSON principal."""

    def __init__(self, db, controller, issue):
        if db.isolation_level is None or db.in_transaction:
            raise RuntimeError("require dedicated transactional connection")
        self.db, self.controller, self.issue = db, controller, issue

    @staticmethod
    def identity(agent, channel, root, event):
        return ("buzz", agent, channel + "/" + root, event)

    def submission_events(self, run):
        """Only admitted POST origins can receive progress, including after a restart."""
        # Close the cursor before callbacks use the store's second connection.
        result = []
        for (encoded,) in self.db.execute("SELECT origin FROM submissions WHERE run=?", (run,)):
            surface, _, _, event = json.loads(encoded)
            if surface == "buzz":
                result.append(event)
        return result

    def check_approval(self, origin, event, release):
        approval = self.controller.verified_approval(release.run, origin.owner)
        if approval is None and release.decision == "pending":
            return release
        identity = self.identity(origin.agent, origin.channel, origin.root, event)
        if (approval.run != release.run or approval.owner != origin.owner
                or approval.request != release.scope or approval.revoked is not False
                or type(approval.expires) is not int or approval.expires <= time.time()):
            raise PermissionError
        if identity not in approval.origins:
            return replace(release, decision="pending", expires=min(release.expires, approval.expires))
        return replace(release, decision="approved", expires=approval.expires)

    def call(self, proof, method, path, body):
        from staging import release_route

        origin = self.identity(proof["agent"], proof["channel"], proof["root"],
                               proof["request_event"])
        credentials = self.issue(origin, proof, method, path, body)
        if credentials is None:
            raise PermissionError
        return release_route(self.db, method, path, body, credentials, self.controller)
