-- The secondary indexes of `items` and `files`, created where they are
-- missing. `init_db` runs this on every open and a resync before it lists:
-- the first resync of an empty cache drops them and builds them once its
-- creates are applied (`SecondaryIndexes` in `state/mod.rs`), so one that
-- stopped in between leaves them missing.

-- Critical for every recursive parent-walk (evict_sync_root,
-- diff_subtree_absent, enumerate_subtree, the subtree searches) and the
-- cascade_on_delete trigger's `DELETE ... WHERE parent = old.uuid`. Without
-- it each walk first builds a transient index of items by parent, and the
-- trigger scans items for each dir it deletes.
CREATE INDEX IF NOT EXISTS idx_items_parent ON items (parent);

-- A file sync root is keyed by the whole-life id, so its cached row is
-- looked up (and evicted) by stable_uuid. Deliberately NOT unique: while a
-- versioning-disabled edit's fileTrash/fileNew pair is only half-applied,
-- the superseded row and its successor both carry the lineage's id.
CREATE INDEX IF NOT EXISTS idx_files_stable_uuid ON files (stable_uuid);
