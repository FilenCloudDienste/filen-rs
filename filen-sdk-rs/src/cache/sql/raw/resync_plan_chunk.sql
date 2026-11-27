-- The next `?6` planned events of the root `?1` after the plan key
-- (`?2`, `?3`, `?4`, `?5`) and up to the phase `?7`, in apply order, each
-- with its staged record and that record's rowid. A delete has none: what it
-- removes is absent from the listing.
SELECT
	p.phase,
	p.depth,
	p.kind,
	p.seq,
	p.uuid,
	p.type,
	s.record,
	r.payload
FROM resync_plan AS p
LEFT JOIN resync_stage AS s ON p.anchor = s.anchor AND p.uuid = s.uuid
LEFT JOIN resync_record AS r ON s.record = r.id
WHERE
	p.anchor = ?1
	AND (p.phase, p.depth, p.kind, p.seq) > (?2, ?3, ?4, ?5)
	AND p.phase <= ?7
ORDER BY p.phase, p.depth, p.kind, p.seq
LIMIT ?6;
