CREATE TABLE IF NOT EXISTS messages (
    id INTEGER PRIMARY KEY,
    source TEXT NOT NULL,
    sender_run TEXT REFERENCES runs(uid),
    destination TEXT NOT NULL CHECK(destination <> source),
    -- First message ID is the thread key. Roots store NULL.
    root INTEGER REFERENCES messages(id),
    reply_to INTEGER REFERENCES messages(id),
    subject TEXT NOT NULL,
    body TEXT NOT NULL,
    hops INTEGER NOT NULL CHECK(hops BETWEEN 0 AND 255),
    sent_at INTEGER NOT NULL DEFAULT (unixepoch()),
    CHECK((sender_run IS NULL) = (source GLOB 'human:*')),
    CHECK((root IS NULL) = (reply_to IS NULL))
) STRICT;

CREATE INDEX IF NOT EXISTS inbox ON messages(destination, id);
CREATE INDEX IF NOT EXISTS outbox ON messages(source, id);
CREATE INDEX IF NOT EXISTS threads ON messages(coalesce(root, id), id);

CREATE TABLE IF NOT EXISTS receipts (
    message INTEGER PRIMARY KEY REFERENCES messages(id),
    reader_run TEXT REFERENCES runs(uid),
    read_at INTEGER NOT NULL DEFAULT (unixepoch())
) STRICT;

-- Clients can open independent conversations without advancing the Main cutoff.
-- A conversation is allocated atomically with its first human message.
CREATE TABLE IF NOT EXISTS human_conversations (
    agent TEXT NOT NULL,
    human TEXT NOT NULL,
    conversation TEXT NOT NULL,
    root INTEGER NOT NULL UNIQUE REFERENCES messages(id),
    thread TEXT UNIQUE,
    PRIMARY KEY(agent, human, conversation)
) STRICT;
