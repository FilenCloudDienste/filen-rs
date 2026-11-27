-- The cached projection of one listed item, which staging compares the
-- listed one with.
SELECT
	parent,
	type,
	content_hash
FROM items
WHERE uuid = ?1;
