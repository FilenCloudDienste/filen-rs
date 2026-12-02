-- Append one listed item to its run of the root `?1`'s listing: the run of
-- its uuid's bucket (`?2`), after the run's last row. A listing that names
-- one uuid twice keeps both rows here; keying the stage keeps the last.
INSERT INTO resync_listing (
	anchor, bucket, seq, uuid, parent, type, content_hash, record
)
VALUES (
	?1,
	?2,
	coalesce(
		(
			SELECT max(l.seq) FROM resync_listing AS l
			WHERE l.anchor = ?1 AND l.bucket = ?2
		),
		0
	) + 1,
	?3,
	?4,
	?5,
	?6,
	?7
);
