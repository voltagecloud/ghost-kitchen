CREATE TABLE agent_grant_restrictions (
    community_id UUID NOT NULL,
    owner BYTEA NOT NULL,
    coordinate TEXT NOT NULL,
    restricted_at TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (community_id, owner, coordinate)
);
