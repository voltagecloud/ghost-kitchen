SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '30s';

-- A durable record that an agent-sharing grant (kind 30180) was stored with a
-- person allowlist. The relay refuses a version 1 enabled grant at the same
-- coordinate while a row exists; only a version 2 grant without `people`
-- deletes it. Written in the grant write's own transaction and coordinate
-- lock. No backfill: no restricted grant exists before this table.
CREATE TABLE agent_grant_restrictions (
    community_id UUID NOT NULL,
    owner BYTEA NOT NULL,
    coordinate TEXT NOT NULL,
    restricted_at TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (community_id, owner, coordinate)
);
