-- Where the next page of the root `?1`'s listing run `?2` after (`?3`, `?4`)
-- ends: the (uuid, seq) of its `?5`th row in key order, none when fewer rows
-- are left. A sort with a LIMIT keeps only that many rows.
SELECT
	l.uuid,
	l.seq
FROM resync_listing AS l
WHERE
	l.anchor = ?1
	AND l.bucket = ?2
	AND (l.uuid, l.seq) > (?3, ?4)
ORDER BY l.uuid, l.seq
LIMIT 1 OFFSET ?5 - 1;
