-- Resync content-change detection for the root `?1`: a listed item that is
-- cached under the SAME parent but whose fingerprint differs becomes a
-- Changed (`?2`). `i.parent IS d.parent` excludes moves (those come from
-- `diff_creates_and_moves.sql`), so a moved item is never also a content
-- change. `IS NOT` is the null-safe distinct comparison; a re-listed
-- unchanged item compares equal and is skipped — that is what makes a
-- second resync over the same listing plan nothing (it converges). The sync
-- root is excluded: its cached `content_hash` is NULL, so a malformed
-- listing that staged it would match `IS NOT` here and churn every resync.
INSERT INTO resync_plan (anchor, phase, depth, kind, uuid, type)
SELECT
	?1 AS anchor,
	2 AS phase,
	0 AS depth,
	?2 AS kind,
	d.uuid,
	d.type
FROM resync_stage AS d
INNER JOIN items AS i ON d.uuid = i.uuid
WHERE
	d.anchor = ?1
	AND d.uuid != ?1
	AND i.parent IS d.parent
	AND d.content_hash IS NOT i.content_hash;
