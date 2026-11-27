-- Match count for an account-root-scoped search, counting at most ?4 rows;
-- the WHERE clause mirrors search_window_account.sql exactly. The inner
-- LIMIT stops the scan at the cap, and nothing is sorted or buffered: a
-- common needle on a huge drive costs ?4 matches, not every match.
-- ?1 = type filter (0/1/2), ?2 = needle, ?3 = case-insensitive flag,
-- ?4 = how many matches to count at most.
SELECT count(*) AS count
FROM (
	SELECT i.id
	FROM items AS i
	LEFT JOIN files AS f ON i.id = f.id
	LEFT JOIN dirs AS d ON i.id = d.id
	WHERE
		i.type != 0
		AND (?1 = 0 OR i.type = ?1)
		AND filen_name_matches(coalesce(f.name, d.name), ?2, ?3)
		-- A row mid-supersede carries the PREDECESSOR's content under the
		-- successor's uuid, so handing it out would hand out an undownloadable
		-- file (see files.superseded). Dirs have no such row, hence the LEFT
		-- JOIN's NULL passing.
		AND coalesce(f.superseded, FALSE) = FALSE
	-- Which rows the cap keeps does not matter, only how many: an ORDER BY
	-- would make the count scan every match again.
	LIMIT ?4 -- noqa: AM09
) AS capped;
