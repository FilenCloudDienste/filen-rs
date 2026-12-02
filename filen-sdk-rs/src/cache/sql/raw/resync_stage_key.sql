-- Key the rows of the root `?1`'s listing run `?2` from after (`?3`, `?4`)
-- up to (`?5`, `?6`), in (uuid, seq) order, into the stage. A listing that
-- names one uuid twice keeps its last record, as the maps the listing used to
-- be collected into did: its rows come in listing order, and each replaces
-- the one before. The record a replaced row named stays in `resync_record`,
-- unread, until the stage is emptied.
--
-- The sort holds the rows it keys in memory (on the web TEMP is in memory),
-- so the caller bounds them: the whole run when it is small, else a page of
-- it (`resync_stage_key_bound.sql`).
INSERT OR REPLACE INTO resync_stage (
	anchor, uuid, parent, type, content_hash, record
)
SELECT
	l.anchor,
	l.uuid,
	l.parent,
	l.type,
	l.content_hash,
	l.record
FROM resync_listing AS l
WHERE
	l.anchor = ?1
	AND l.bucket = ?2
	AND (l.uuid, l.seq) > (?3, ?4)
	AND (l.uuid, l.seq) <= (?5, ?6)
ORDER BY l.uuid, l.seq;
