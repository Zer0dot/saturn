-- Urgency becomes its own axis, orthogonal to msg_type. The legacy
-- 'priority' msg_type folds into standard + urgency='priority' so
-- unprocessed pre-upgrade rows keep their queue-jump semantics.
-- BEGIN/COMMIT keeps ALTER+backfill atomic; the runner wraps files in no
-- transaction, and a crash between the two would wedge re-runs on a
-- duplicate-column ALTER.
BEGIN;

ALTER TABLE messages ADD COLUMN urgency TEXT NOT NULL DEFAULT 'normal'
    CHECK (urgency IN ('normal', 'priority'));

UPDATE messages SET urgency = 'priority', msg_type = 'standard'
    WHERE msg_type = 'priority';

COMMIT;
