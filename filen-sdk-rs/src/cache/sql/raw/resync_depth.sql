-- Record each staged dir's depth under the root `?1`: 0 for its direct
-- children, one more than its parent below them. The walk starts from the
-- root's children and from every dir whose parent is not a staged dir (a
-- child of an undecodable dir, which the listing could not stage), at
-- depth 1, so such a dir and what is under it still come in parent-first
-- order. A dir on a parent cycle is reached from neither and gets no depth;
-- the plan puts it last. Each staged dir has one parent, so the walk reaches
-- a dir at most once and ends; the depth bound `?2`, the root's staged dir
-- count, only backs that up.
WITH RECURSIVE tree (uuid, depth) AS (
	SELECT
		s.uuid,
		iif(s.parent = ?1, 0, 1) AS depth
	FROM resync_stage AS s
	WHERE
		s.anchor = ?1
		AND s.type = 1
		AND s.uuid != ?1
		AND (
			s.parent = ?1
			OR NOT EXISTS (
				SELECT 1
				FROM resync_stage AS p
				WHERE p.anchor = ?1 AND p.uuid = s.parent AND p.type = 1
			)
		)
	UNION ALL
	SELECT
		c.uuid,
		t.depth + 1 AS depth
	FROM tree AS t
	-- CROSS JOIN keeps `t` outer, so each step looks its children up by
	-- (anchor, parent). Left to choose, SQLite read every staged dir of the
	-- root for each dir the walk reached.
	CROSS JOIN resync_stage AS c
		ON c.anchor = ?1 AND t.uuid = c.parent AND c.type = 1
	WHERE c.uuid != ?1 AND t.depth < ?2
)

INSERT OR IGNORE INTO resync_depth (anchor, uuid, depth)
SELECT
	?1 AS anchor,
	tree.uuid,
	tree.depth
FROM tree;
