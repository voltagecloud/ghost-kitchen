# Private dispatch control (kind 30184, draft)

A controller may take one explicitly approved request through the existing
authenticated POST /events bridge. The relay never schedules work. A signed
kind 9 message remains visible to its channel under the normal rules. The
control event and its acknowledgement are private to the authenticated POST.
There is no subscription, history, search, notification or broadcast for this
kind. Do not put decisions into the message.

## Authority

The operator pins an empty-by-default array of DispatchScope values in
`BUZZ_DISPATCH_SCOPES`. Each installation has its own destination UUID and
dedicated gateway key. A scope binds community UUID, channel UUID, destination,
gateway, human owner key, owner name, registry target and repository. Use the
same values on the controller. The host selects the community. A role, channel
membership or delegation alone never authorizes execution.

Use the canonical DispatchRequest builder in buzz-core. It serializes compact
JSON in field order with exactly one d tag. The signer must authenticate the
same POST with NIP-98 and UsersWrite. Commands have at most 60 seconds of
clock skew. The bridge returns the signed event ID and a JSON decision encoded
in the acknowledgement message. Match the ID and require accepted=true.
Use authenticated TLS outside loopback. The acknowledgement is transport
bound and cannot serve as a transferable credential.

The owner signs a kind 9 thread reply with one h tag, an unambiguous NIP-10
root and a JSON task containing operation `order-up.enqueue.v1`, channel,
root, owner, target, repository, title and instructions. Its signed event ID
is handoff_id. The relay checks the stored signature and scope on each use.
Both parties must still be active members and able to post. The signed
kind 30181 gateway delegation must be live with channel-members or
channel-admins. Reserve commits to the exact current grant event ID and creation second.
Replacement even within the same second invalidates the approval.

## Commands and durability

The owner signs reserve with grant_id, grant_created, an explicit result_read boolean,
nil UUID nonce and null delivery_id. All other commands use fresh UUID nonces.
Reserve authorizes only this intent and scope, expiring at the earlier of
one hour after signing or delegation expiry. The first approval wins. Its
first 16 event ID bytes form a correlation UUID. Reposting the same approval
cannot extend its lifetime. Owner revoke_dispatch and revoke_read are
independent terminal withdrawals, including when they arrive before reserve.

The controller signs pending with zero root and handoff_id and null delivery_id.
It receives null or a pointer to a pending approval. Only a successful take
on that exact pointer can establish original delivery. Original returns the
receipt after take for reconciliation. Dispatch, lookup and read_run carry the
receipt. Lookup and read_run require result_read and the native controller
must bind the requested run to that exact intent. Channel checks only membership
and delegation. Time-limited decisions last at most ten seconds. Check again
immediately before launch. Withdrawal cannot recall an already released launch.

The admitted writer transaction serializes on the owner's approval coordinate.
The existing parameterized_event_watermarks primary key makes approve, stop,
hide (owner) and take (gateway) immutable per handoff_id. Each d tag is the
verb, a colon and the lowercase event ID. Approval and withdrawal storage keys also include the root. Withdrawals
include a SHA-256 digest of the canonical scope. Checks use check plus the nonce and
leave no row. The stored timestamp and event ID let the writer reconstruct
the approval commitment without storing the decision payload in events.
Storage failures return a generic 5xx. Treat delivery_unknown as potentially
committed, including an approval. Withdraw if work must not start.
Never delete individual marks to recover a lost response. A lost take before
native commit may leave zero runs. Reconcile by lookup only. A new attempt
after an unresolved delivery needs independent operator reconciliation and
a newly signed intent. Restore or loss of either store requires stopping
dispatch until continuity is independently established.
