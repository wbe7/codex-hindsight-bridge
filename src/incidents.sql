-- Keep one row per episode across process restarts. No payloads, paths or raw errors.
CREATE TABLE IF NOT EXISTS incidents(
    seq INTEGER PRIMARY KEY, kind TEXT NOT NULL, subject TEXT NOT NULL,
    started INTEGER NOT NULL DEFAULT(unixepoch()), last_seen INTEGER NOT NULL DEFAULT(unixepoch()),
    observations INTEGER NOT NULL DEFAULT 1, detail TEXT NOT NULL DEFAULT '-',
    notified INTEGER, notified_detail TEXT, covered INTEGER DEFAULT 0, resolved INTEGER, closed_seq INTEGER
);
CREATE UNIQUE INDEX IF NOT EXISTS current_incident ON incidents(kind,subject) WHERE resolved IS NULL;
CREATE INDEX IF NOT EXISTS closed_incident ON incidents(closed_seq) WHERE resolved IS NOT NULL;

CREATE TRIGGER IF NOT EXISTS incident_open AFTER INSERT ON issues BEGIN
    INSERT INTO incidents(kind,subject,started) VALUES(NEW.kind,NEW.subject,NEW.since);
END;
CREATE TRIGGER IF NOT EXISTS incident_repeat AFTER UPDATE ON issues BEGIN
    UPDATE incidents SET last_seen=unixepoch(),observations=observations+1
    WHERE kind=NEW.kind AND subject=NEW.subject AND resolved IS NULL;
END;
CREATE TRIGGER IF NOT EXISTS incident_close AFTER DELETE ON issues BEGIN
    UPDATE incidents SET resolved=unixepoch()
    WHERE kind=OLD.kind AND subject=OLD.subject AND resolved IS NULL;
END;

-- The delivery worker writes sessions.err in the same transaction as the queue.
CREATE TRIGGER IF NOT EXISTS incident_delivery AFTER UPDATE OF err ON sessions BEGIN
    UPDATE incidents SET resolved=unixepoch()
    WHERE OLD.err!='' AND OLD.err!=NEW.err AND kind=OLD.err AND subject=NEW.id AND resolved IS NULL;
    INSERT INTO incidents(kind,subject) SELECT NEW.err,NEW.id WHERE NEW.err!=''
    ON CONFLICT(kind,subject) WHERE resolved IS NULL DO UPDATE
        SET last_seen=unixepoch(),observations=observations+1;
END;
-- A retry and its 30-minute stall are one outage while they overlap.
-- Do not invent a notification timestamp for a suppressed sibling.
CREATE TRIGGER IF NOT EXISTS incident_cover AFTER INSERT ON incidents
WHEN NEW.kind IN ('delivery','stalled') BEGIN
    UPDATE incidents SET covered=1 WHERE seq=NEW.seq AND EXISTS(
        SELECT 1 FROM incidents WHERE subject=NEW.subject AND resolved IS NULL
        AND kind IN ('delivery','stalled') AND (notified IS NOT NULL OR covered=1)
    );
END;

-- A stall can qualify before an existing retry has crossed its own threshold.
CREATE TRIGGER IF NOT EXISTS incident_cover_existing AFTER UPDATE OF notified ON incidents
WHEN NEW.kind IN ('delivery','stalled') AND NEW.notified IS NOT NULL BEGIN
    UPDATE incidents SET covered=1 WHERE subject=NEW.subject AND resolved IS NULL
        AND kind IN ('delivery','stalled') AND notified IS NULL;
END;

-- Order by recovery, even when a long-running failure ends in a burst.
CREATE TRIGGER IF NOT EXISTS incident_prune AFTER UPDATE OF resolved ON incidents
WHEN NEW.resolved IS NOT NULL BEGIN
    UPDATE incidents SET closed_seq=(
        SELECT coalesce(max(closed_seq),0)+1 FROM incidents WHERE resolved IS NOT NULL
    ) WHERE seq=NEW.seq;
    DELETE FROM incidents WHERE resolved IS NOT NULL AND closed_seq <= (
        SELECT closed_seq FROM incidents WHERE resolved IS NOT NULL ORDER BY closed_seq DESC LIMIT 1 OFFSET 500
    );
END;

-- Adopt already-open problems on upgrade without inventing repeat observations.
INSERT OR IGNORE INTO incidents(kind,subject,started,last_seen) SELECT kind,subject,since,since FROM issues;
INSERT OR IGNORE INTO incidents(kind,subject) SELECT err,id FROM sessions WHERE err!='';

-- An idle clock cannot promote a single failure. Integrity and stalled already
-- have independent confirmation gates (two audits and 30 minutes respectively).
CREATE VIEW IF NOT EXISTS actionable AS
SELECT seq FROM incidents WHERE resolved IS NULL AND (
    kind IN ('blocked','partial','overlap','stalled','integrity')
    OR (observations>=2 AND last_seen-started>=300 AND (kind!='delivery' OR observations>=5))
);
