-- Match count for a subtree-scoped search, counting at most ?5 rows (see
-- search_count_account.sql); the WHERE clause mirrors
-- search_window_subtree.sql exactly. ?1 = anchor uuid, ?2 = type filter
-- (0/1/2), ?3 = needle, ?4 = case-insensitive flag, ?5 = how many matches
-- to count at most.
WITH RECURSIVE subtree (uuid) AS (
	SELECT uuid FROM items
	WHERE parent = ?1
	UNION
	SELECT i.uuid
	FROM items AS i
	INNER JOIN subtree AS s ON i.parent = s.uuid
)

SELECT count(*) AS count
FROM (
	SELECT i.id
	FROM items AS i
	INNER JOIN subtree AS s ON i.uuid = s.uuid
	LEFT JOIN files AS f ON i.id = f.id
	LEFT JOIN dirs AS d ON i.id = d.id
	WHERE
		(?2 = 0 OR i.type = ?2)
		AND filen_name_matches(coalesce(f.name, d.name), ?3, ?4)
		-- A row mid-supersede carries the PREDECESSOR's content under the
		-- successor's uuid, so handing it out would hand out an undownloadable
		-- file (see files.superseded). Dirs have no such row, hence the LEFT
		-- JOIN's NULL passing.
		AND coalesce(f.superseded, FALSE) = FALSE
	-- Which rows the cap keeps does not matter, only how many: an ORDER BY
	-- would make the count scan every match again.
	LIMIT ?5 -- noqa: AM09
) AS capped;
