-- Resync delete detection: cached items under the sync root `?1` that are
-- ABSENT from every root's staged listing were deleted remotely, and become a
-- Removed (`?2`). The recursive CTE walks the cached subtree from the root's
-- direct children downward; UNION (not UNION ALL) dedups, so a corrupt parent
-- cycle terminates instead of looping. The `uuid != ?1` guard keeps the
-- sync-root node itself from ever being emitted as a deletion even if a stray
-- row points at it.
--
-- An item absent from this root's listing but staged under another root
-- moved there: that root's plan moves it (or, unchanged under a moved parent,
-- leaves it be), so deleting it here would drop it, and its subtree with it.
-- `anchors` lists the staged roots by skipping along the stage's key, one
-- lookup per root.
WITH RECURSIVE subtree (uuid, type) AS (
	SELECT
		uuid,
		type
	FROM items
	WHERE parent = ?1
	UNION
	SELECT
		i.uuid,
		i.type
	FROM items AS i
	INNER JOIN subtree AS s ON i.parent = s.uuid
),

anchors (anchor) AS MATERIALIZED (
	SELECT MIN(anchor) FROM resync_stage
	UNION ALL
	SELECT (
		SELECT MIN(r.anchor) FROM resync_stage AS r
		WHERE r.anchor > a.anchor
	)
	FROM anchors AS a
	WHERE a.anchor IS NOT NULL
)

INSERT INTO resync_plan (anchor, phase, depth, kind, uuid, type)
SELECT
	?1 AS anchor,
	1 AS phase,
	0 AS depth,
	?2 AS kind,
	s.uuid,
	s.type
FROM subtree AS s
WHERE
	s.uuid != ?1
	-- CROSS JOIN keeps `anchors` the outer loop, so each staged root is one
	-- lookup in the stage's key rather than the stage scanned for the uuid.
	AND NOT EXISTS (
		SELECT 1
		FROM anchors AS a
		CROSS JOIN resync_stage AS d
		WHERE d.anchor = a.anchor AND d.uuid = s.uuid
	);
