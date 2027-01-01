PRAGMA foreign_keys = ON;
PRAGMA synchronous = FULL;

CREATE TABLE IF NOT EXISTS runs (
    uid TEXT PRIMARY KEY,
    agent TEXT NOT NULL,
    parent TEXT REFERENCES runs(uid),
    phase TEXT NOT NULL,
    hops INTEGER NOT NULL CHECK(hops BETWEEN 0 AND 255)
) STRICT;

CREATE TABLE IF NOT EXISTS transitions (
    id INTEGER PRIMARY KEY,
    run TEXT NOT NULL REFERENCES runs(uid),
    event TEXT NOT NULL,
    phase TEXT NOT NULL,
    at INTEGER NOT NULL DEFAULT (unixepoch())
) STRICT;

-- The active human conversation contains only roots newer than this cursor.
CREATE TABLE IF NOT EXISTS conversation_starts (
    human TEXT NOT NULL,
    agent TEXT NOT NULL,
    cutoff INTEGER NOT NULL,
    PRIMARY KEY(human, agent)
) STRICT;

-- One immutable reservation per agent. Dormant homes still consume capacity.
CREATE TABLE IF NOT EXISTS home_shards (
    agent TEXT PRIMARY KEY,
    shard INTEGER NOT NULL CHECK (shard >= 0),
    slot INTEGER NOT NULL CHECK (slot >= 0),
    pvc_uid TEXT NOT NULL,
    home_uid TEXT,
    UNIQUE(shard, slot)
) STRICT;

CREATE TABLE IF NOT EXISTS memory_routes(agent TEXT PRIMARY KEY, server TEXT NOT NULL, remote TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS memory_capacity(server TEXT PRIMARY KEY, used INTEGER NOT NULL);
