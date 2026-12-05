-- The next `?6` planned events of the root `?1` after the plan key
-- (`?2`, `?3`, `?4`, `?5`) and up to the phase `?7`, in apply order, each
-- with the rowid of its staged record. A delete has none: what it removes is
-- absent from the listing. The records themselves are read apart, in rowid
-- order (`read_plan_chunk` in `diff/mod.rs` says why).
SELECT
	p.phase,
	p.depth,
	p.kind,
	p.seq,
	p.uuid,
	p.type,
	s.record
FROM resync_plan AS p
LEFT JOIN resync_stage AS s ON p.anchor = s.anchor AND p.uuid = s.uuid
WHERE
	p.anchor = ?1
	AND (p.phase, p.depth, p.kind, p.seq) > (?2, ?3, ?4, ?5)
	AND p.phase <= ?7
ORDER BY p.phase, p.depth, p.kind, p.seq
LIMIT ?6;
