-- MUST only be called for the account-root resync (`?1`, whose staged
-- listing spans the WHOLE account). With a subdir anchor, the listing would
-- not contain items from other roots, so a still-live item would look absent
-- and be wrongly emitted as an orphan deletion. (The Rust caller enforces
-- this.)
--
-- Resync orphan sweep: a cached non-root item whose parent row is gone
-- (broken ancestry — e.g. an intermediate create event was lost) is
-- UNREACHABLE by the subtree walk, so the normal subtree-absent query would
-- never sweep it. Catch any such orphan that is also absent from the fresh
-- listing and emit a synthetic deletion (`?2`; the cascade trigger removes
-- its descendants). This is safe because the listing is an ancestor-closed
-- subtree: an orphan absent from the listing cannot have a listed
-- (still-live) descendant, so cascading its deletion never removes a live
-- item.
INSERT INTO resync_plan (anchor, phase, depth, kind, uuid, type)
SELECT
	?1 AS anchor,
	1 AS phase,
	0 AS depth,
	?2 AS kind,
	i.uuid,
	i.type
FROM items AS i
WHERE
	i.type != 0
	AND i.parent IS NOT NULL
	AND i.parent NOT IN (SELECT p.uuid FROM items AS p)
	-- A lookup per row in the stage's key, rather than a list of every
	-- staged uuid built up front.
	AND NOT EXISTS (
		SELECT 1 FROM resync_stage AS d
		WHERE d.anchor = ?1 AND d.uuid = i.uuid
	);
