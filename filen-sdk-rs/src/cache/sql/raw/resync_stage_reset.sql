-- The resync's staging tables, in the main schema so that a listing pages
-- through the DB file instead of the heap. Created on demand and emptied as
-- each resync starts; dropped once a resync ends and when the DB opens, so a
-- crash mid-resync leaves nothing behind for long. None of them is cache
-- state: readers never query them, and no FK ties them to `items`.
--
-- `resync_stage`: each listed item of each sync root (`anchor`), projected to
-- the columns the diff compares against `items`, plus the rowid of its
-- cacheable record in `resync_record` (`record`) for the apply. `record` is
-- NULL when the item matched its cached row when it was staged: the diff
-- should never select it, and a NULL that it does select fails the resync of
-- that root instead of being skipped.
CREATE TABLE IF NOT EXISTS resync_stage (
	anchor BLOB NOT NULL,
	uuid BLOB NOT NULL,
	parent BLOB NOT NULL,
	type SMALLINT NOT NULL CHECK (type IN (1, 2)),
	content_hash BLOB NOT NULL,
	record INTEGER,
	PRIMARY KEY (anchor, uuid)
) WITHOUT ROWID;

-- The staged records (`payload`, rkyv), apart from the stage: a listing
-- arrives in no uuid order, so each stage insert lands on a random page of
-- its key, and with the records inline those pages were the size of the
-- whole listing. Appended here by rowid, a record is written once at the end
-- of the table, and the stage's pages stay small enough to cache.
CREATE TABLE IF NOT EXISTS resync_record (
	id INTEGER PRIMARY KEY,
	payload BLOB NOT NULL
);

-- The staged dirs by parent, for the depth walk down from each root.
CREATE INDEX IF NOT EXISTS resync_stage_dirs ON resync_stage (
	anchor, parent
)
WHERE type = 1;

-- Each staged dir's depth under its root (see `resync_depth.sql`).
CREATE TABLE IF NOT EXISTS resync_depth (
	anchor BLOB NOT NULL,
	uuid BLOB NOT NULL,
	depth INTEGER NOT NULL,
	PRIMARY KEY (anchor, uuid)
) WITHOUT ROWID;

-- What the diff found for each root, without payloads: applied in
-- (`phase`, `depth`, `kind`, `seq`) order, where `phase` is 0 for the
-- creates and moves, 1 for the deletes and 2 for the content changes, and
-- `kind` is the synthetic event to build (`PlanKind` in `diff/mod.rs`).
CREATE TABLE IF NOT EXISTS resync_plan (
	seq INTEGER PRIMARY KEY,
	anchor BLOB NOT NULL,
	phase SMALLINT NOT NULL,
	depth INTEGER NOT NULL,
	kind SMALLINT NOT NULL,
	uuid BLOB NOT NULL,
	type SMALLINT NOT NULL
);

CREATE INDEX IF NOT EXISTS resync_plan_order ON resync_plan (
	anchor, phase, depth, kind, seq
);

DELETE FROM resync_stage;
DELETE FROM resync_record;
DELETE FROM resync_depth;
DELETE FROM resync_plan;
