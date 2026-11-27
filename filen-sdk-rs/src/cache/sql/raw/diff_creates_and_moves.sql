-- Resync create and move detection for the root `?1`: a listed item that is
-- not cached becomes a New (`?3`), one cached under a DIFFERENT parent a Move
-- (`?4`; the Move upsert rewrites every column, so a rename or content
-- change rides along). `IS NOT` is the null-safe distinct comparison. An item
-- whose parent is unchanged is left to the content-change query, which keeps
-- the two disjoint. The sync root itself is never a move, even if a malformed
-- listing stages it with a parent: its cached parent is NULL, so `IS NOT`
-- would match and the apply would churn on it every resync.
--
-- Each gets its depth in the listed tree, so the apply lands a parent before
-- its child: a dir its own (`resync_depth.sql`), a file one more than its
-- parent's. An item on no path from the root (a dir on a parent cycle, a file
-- under one or under an undecodable dir) gets `?2` and comes last.
INSERT INTO resync_plan (anchor, phase, depth, kind, uuid, type)
SELECT
	?1 AS anchor,
	0 AS phase,
	CASE
		WHEN d.type = 1 THEN coalesce(own.depth, ?2)
		WHEN d.parent = ?1 THEN 0
		ELSE coalesce(up.depth + 1, ?2)
	END AS depth,
	iif(i.uuid IS NULL, ?3, ?4) AS kind,
	d.uuid,
	d.type
FROM resync_stage AS d
LEFT JOIN items AS i ON d.uuid = i.uuid
LEFT JOIN resync_depth AS own ON own.anchor = ?1 AND d.uuid = own.uuid
LEFT JOIN resync_depth AS up ON up.anchor = ?1 AND d.parent = up.uuid
WHERE
	d.anchor = ?1
	AND (i.uuid IS NULL OR (d.uuid != ?1 AND i.parent IS NOT d.parent));
