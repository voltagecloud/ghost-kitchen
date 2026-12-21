"""Trusted bridge composing the durable Store with injected service ports. Never load in an agent.

Implements the bridge methods `accepted`, `access`, `reply_private` and `request` that
buzz_staging.handle/progress call, so the host only supplies four narrow ports:

  relay.get(event_id)               -> original signed event dict, or None
  relay.delivered(event_id, agent)  -> True only for a live local delivery to that agent
  directory.access(owner, agent, channel) -> buzz_staging.Access or None (current state)
  sender.send(agent, channel, root, message)  posts as the agent to that channel and root only
  controller.call(proof, method, path, body)  PR 140's authenticated local staging route

Every method fails closed: a missing, mismatched or erroring port raises. No port is ever
reachable from a model, tool or job. The release principal lives only inside `controller`.
"""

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
        return self.store.resolve(origin, scope)

    def bound_release(self, origin):
        return self.store.bound_release(origin)

    def submission_event(self, run):
        return self.store.submission_event(run)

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
        release = self.store.bound_release(origin)
        if (release.decision != "approved" or release.owner != origin.owner
                or release.expires <= self.clock() or str(UUID(release.run)) != release.run
                or path != bs.PATH + release.run
                or (method == "POST") != (body is not None)
                or (body is not None and body != release.scope)):
            raise PermissionError
        proof = dict(entry="buzz", owner=origin.owner, agent=origin.agent, channel=origin.channel,
                     root=origin.root, event=origin.event, run=release.run)
        status = self.controller.call(proof, method, path, body)
        if not isinstance(status, dict):
            raise PermissionError
        return status
