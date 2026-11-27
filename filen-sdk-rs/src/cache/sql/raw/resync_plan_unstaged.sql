-- A planned upsert of the root `?1` whose staged record was left out (a NULL
-- `record`): the cache changed under the item after its listing was staged.
SELECT p.uuid
FROM resync_plan AS p
INNER JOIN resync_stage AS s ON p.anchor = s.anchor AND p.uuid = s.uuid
WHERE p.anchor = ?1 AND p.phase != 1 AND s.record IS NULL
ORDER BY p.seq
LIMIT 1;
