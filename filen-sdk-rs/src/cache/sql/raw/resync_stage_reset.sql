-- The resync's staging tables, in the main schema so that a listing pages
-- through the DB file instead of the heap. Created on demand and emptied as
-- each resync starts; dropped once a resync ends and when the DB opens, so a
-- crash mid-resync leaves nothing behind for long. None of them is cache
-- state: readers never query them, and no FK ties them to `items`.
--
-- `resync_listing`: each listed item of each sync root (`anchor`) as the
-- listing delivered it, projected to the columns the diff compares against
-- `items`, plus the rowid of its cacheable record in `resync_record`
-- (`record`) for the apply. `record` is NULL when the item matched its cached
-- row when it was staged: the diff should never select it, and a NULL that it
-- does select fails the resync of that root instead of being skipped.
--
-- A listing arrives in no uuid order, so it is not written in the uuid's
-- order: keyed by uuid, each batch dirtied as many pages of the key as it held
-- items, each read, journaled and written back once the stage outgrew the
-- page cache. Here each row goes to the end of one of 16 runs per root, by
-- the uuid's top four bits (`bucket`), in the order it was listed (`seq`, one
-- more than the run's last): a batch dirties the last page of each run, and
-- the pages after them are new to the file, which SQLite does not journal.
CREATE TABLE IF NOT EXISTS resync_listing (
	anchor BLOB NOT NULL,
	bucket SMALLINT NOT NULL,
	seq INTEGER NOT NULL,
	uuid BLOB NOT NULL,
	parent BLOB NOT NULL,
	type SMALLINT NOT NULL CHECK (type IN (1, 2)),
	content_hash BLOB NOT NULL,
	record INTEGER,
	PRIMARY KEY (anchor, bucket, seq)
) WITHOUT ROWID;

-- `resync_stage`: the listing keyed by root and uuid, which the diff and the
-- apply read. Built from `resync_listing` once every root is listed
-- (`resync_stage_key.sql`), one run at a time in the key's order, so it too
-- is written at its end.
CREATE TABLE IF NOT EXISTS resync_stage (
	anchor BLOB NOT NULL,
	uuid BLOB NOT NULL,
	parent BLOB NOT NULL,
	type SMALLINT NOT NULL CHECK (type IN (1, 2)),
	content_hash BLOB NOT NULL,
	record INTEGER,
	PRIMARY KEY (anchor, uuid)
) WITHOUT ROWID;

-- The staged records (`payload`, rkyv), apart from the stage: appended here
-- by rowid, a record is written once at the end of the table, and keying the
-- stage moves only its projection.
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

DELETE FROM resync_listing;
DELETE FROM resync_stage;
DELETE FROM resync_record;
DELETE FROM resync_depth;
DELETE FROM resync_plan;
