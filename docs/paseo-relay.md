# Paseo relay

The [Paseo relay](https://github.com/getpaseo/paseo-relay) carries encrypted
frames between a paired client and its daemon. Both connect outbound.
The Buzz relay stores signed channel events separately.

Use a trusted TLS endpoint reachable by both peers. If you share a hostname,
route the WebSocket path `/ws` to Paseo, `/pair` to the pairing service and
the remaining Buzz traffic to the Buzz relay. Preserve WebSocket upgrades.
Keep the daemon, its administrative endpoints and agent services private.

Verify pairing and reconnection with a disposable account. A relay restart
can break active connections. Check that a previously paired device reconnects
to the same daemon before rolling out a replacement.
