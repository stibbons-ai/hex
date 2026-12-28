CREATE TABLE intakes (
    id BLOB PRIMARY KEY CHECK (length(id) = 16),
    -- The current attempt; a retry (#86) replaces it.
    run BLOB NOT NULL UNIQUE CHECK (length(run) = 16),
    -- Completion (#89) adds its state.
    state TEXT NOT NULL CHECK (state IN ('pending')),
    source TEXT NOT NULL,
    uid_validity INTEGER NOT NULL CHECK (uid_validity BETWEEN 1 AND 4294967295),
    uid INTEGER NOT NULL CHECK (uid BETWEEN 1 AND 4294967295),
    category TEXT NOT NULL CHECK (category IN ('ER')),
    raw BLOB NOT NULL,
    accepted_at INTEGER NOT NULL CHECK (accepted_at >= 0),
    UNIQUE (source, uid_validity, uid)
) STRICT;
CREATE TABLE acceptance_failures (
    run BLOB PRIMARY KEY CHECK (length(run) = 16),
    source TEXT NOT NULL,
    uid_validity INTEGER NOT NULL CHECK (uid_validity BETWEEN 1 AND 4294967295),
    uid INTEGER NOT NULL CHECK (uid BETWEEN 1 AND 4294967295),
    cause TEXT NOT NULL CHECK (cause IN ('too-large')),
    size INTEGER NOT NULL CHECK (size >= 0),
    size_limit INTEGER NOT NULL CHECK (size_limit >= 0),
    failed_at INTEGER NOT NULL CHECK (failed_at >= 0),
    UNIQUE (source, uid_validity, uid)
) STRICT;
CREATE TABLE intake_events (
    id BLOB PRIMARY KEY CHECK (length(id) = 16),
    kind TEXT NOT NULL CHECK (kind IN ('accepted', 'refused')),
    -- The Intake an `accepted` event registered; absent for `refused`.
    intake BLOB REFERENCES intakes (id),
    run BLOB NOT NULL CHECK (length(run) = 16),
    occurred_at INTEGER NOT NULL CHECK (occurred_at >= 0),
    CHECK ((kind = 'accepted') = (intake IS NOT NULL))
) STRICT;
CREATE TRIGGER intake_events_never_change BEFORE UPDATE ON intake_events
BEGIN SELECT RAISE(ABORT, 'intake events are immutable'); END;
CREATE TRIGGER intake_events_never_vanish BEFORE DELETE ON intake_events
BEGIN SELECT RAISE(ABORT, 'intake events are immutable'); END;
PRAGMA user_version = 1;
