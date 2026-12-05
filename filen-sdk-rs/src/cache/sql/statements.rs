macro_rules! def_sql_user_version {
	($ver:literal) => {
		pub(crate) const SQL_USER_VERSION: i64 = $ver;
		pub(crate) const SET_USER_VERSION: &str = concat!("PRAGMA user_version = ", $ver, ";");
	};
}

// Bumped whenever the schema changes. `init_db` reacts to a mismatch with a destructive wipe + rebuild
// (the cache is fully reconstructible from the server, so this is safe). A non-destructive migration is
// only worth building once the DB holds non-reconstructible local state (conflicts, local trash, etc.).
// 3: files gained stable_uuid (and the CacheEvent rkyv payload layout changed with it).
// 4: file sync roots — idx_files_stable_uuid and files.superseded, plus the `FileEvent::Trashed`
//    variant (and the reshaped `Archived`), which again change the CacheEvent rkyv payload layout.
// 5: undecodable_items — the listed records whose metadata did not decode.
// 6: 16 KiB pages (`PAGE_SIZE` in `sql/mod.rs`), which only a rebuild gives a DB.
def_sql_user_version!(6);

pub(crate) const VACUUM: &str = "VACUUM;";
pub(crate) const GET_USER_VERSION: &str = "PRAGMA user_version;";
pub(crate) const GET_AUTO_VACUUM: &str = "PRAGMA auto_vacuum;";
pub(crate) const GET_TEMP_STORE: &str = "PRAGMA temp_store;";

pub(crate) const EVENT_INSERT: &str = include_str!("raw/event_insert.sql");
pub(crate) const EVENT_LOAD_BATCH: &str = include_str!("raw/event_load_batch.sql");
#[cfg(test)] // only used by the test-only `delete_event`; the drain deletes inline
pub(crate) const EVENT_DELETE: &str = include_str!("raw/event_delete.sql");

pub(crate) const CACHE_META_GET: &str = include_str!("raw/cache_meta_get.sql");
pub(crate) const CACHE_META_SET: &str = include_str!("raw/cache_meta_set.sql");

// Resync staging tables. RESET and DROP are batches (CREATE TABLE IF NOT EXISTS + DELETE FROM,
// DROP TABLE IF EXISTS).
pub(crate) const RESYNC_STAGE_RESET: &str = include_str!("raw/resync_stage_reset.sql");
pub(crate) const RESYNC_STAGE_DROP: &str = include_str!("raw/resync_stage_drop.sql");
pub(crate) const RESYNC_LISTING_INSERT: &str = include_str!("raw/resync_listing_insert.sql");
pub(crate) const RESYNC_STAGE_KEY: &str = include_str!("raw/resync_stage_key.sql");
pub(crate) const RESYNC_STAGE_KEY_BOUND: &str = include_str!("raw/resync_stage_key_bound.sql");
pub(crate) const RESYNC_STAGE_CACHED: &str = include_str!("raw/resync_stage_cached.sql");
pub(crate) const RESYNC_DEPTH: &str = include_str!("raw/resync_depth.sql");
pub(crate) const RESYNC_PLAN_CHUNK: &str = include_str!("raw/resync_plan_chunk.sql");
pub(crate) const RESYNC_PLAN_UNSTAGED: &str = include_str!("raw/resync_plan_unstaged.sql");
// Single trivial clauses, inlined like the protected-roots ones below.
pub(crate) const RESYNC_STAGE_CLEAR_ROOT: &str = "DELETE FROM resync_stage WHERE anchor = ?1";
pub(crate) const RESYNC_LISTING_CLEAR_ROOT: &str = "DELETE FROM resync_listing WHERE anchor = ?1";
// Run before RESYNC_STAGE_CLEAR_ROOT and RESYNC_LISTING_CLEAR_ROOT, while they still name the
// root's records.
pub(crate) const RESYNC_RECORD_CLEAR_ROOT: &str = "DELETE FROM resync_record WHERE id IN (SELECT \
	 record FROM resync_listing WHERE anchor = ?1 UNION ALL SELECT record FROM resync_stage WHERE \
	 anchor = ?1)";
// The first listing run after (`?1`, `?2`), as (anchor, bucket): one seek per run.
pub(crate) const RESYNC_LISTING_NEXT_RUN: &str = "SELECT anchor, bucket AS run FROM resync_listing \
	 WHERE (anchor, bucket) > (?1, ?2) ORDER BY anchor, bucket LIMIT 1";
// The last `seq` of a listing run, at least its row count.
pub(crate) const RESYNC_LISTING_RUN_END: &str =
	"SELECT max(seq) AS seq FROM resync_listing WHERE anchor = ?1 AND bucket = ?2";
pub(crate) const RESYNC_LISTING_CLEAR: &str = "DELETE FROM resync_listing";
pub(crate) const RESYNC_RECORD_INSERT: &str = "INSERT INTO resync_record (payload) VALUES (?1)";
pub(crate) const RESYNC_RECORD_DELETE: &str = "DELETE FROM resync_record WHERE id = ?1";
pub(crate) const RESYNC_RECORD_PAYLOAD: &str = "SELECT payload FROM resync_record WHERE id = ?1";
pub(crate) const RESYNC_STAGE_DELETE: &str =
	"DELETE FROM resync_stage WHERE anchor = ?1 AND uuid = ?2";
pub(crate) const RESYNC_STAGE_DIR_COUNT: &str =
	"SELECT COUNT(*) AS count FROM resync_stage WHERE anchor = ?1 AND type = 1";
pub(crate) const RESYNC_PLAN_CLEAR_ROOT: &str = "DELETE FROM resync_plan WHERE anchor = ?1";

// Sync-root membership: the upward ancestor chain of one item.
pub(crate) const ANCESTRY_OF_UUID: &str = include_str!("raw/ancestry_of_uuid.sql");

// Sync-root eviction: delete the evicted root's subtree minus the protected nested roots.
pub(crate) const EVICT_SYNC_ROOT: &str = include_str!("raw/evict_sync_root.sql");
// The protected-roots TEMP table is populated then read by EVICT_SYNC_ROOT. These three are single
// trivial clauses, so they are inlined here rather than each given a dedicated `raw/*.sql` file.
pub(crate) const EVICT_PROTECTED_ROOTS_CREATE: &str =
	"CREATE TEMP TABLE IF NOT EXISTS evict_protected_roots (uuid BLOB PRIMARY KEY NOT NULL)";
pub(crate) const EVICT_PROTECTED_ROOTS_CLEAR: &str = "DELETE FROM evict_protected_roots";
pub(crate) const EVICT_PROTECTED_ROOTS_INSERT: &str =
	"INSERT OR IGNORE INTO evict_protected_roots (uuid) VALUES (?1)";

// Resync diff queries: compare the staged listing against cached `items`, into `resync_plan`.
pub(crate) const DIFF_SUBTREE_ABSENT: &str = include_str!("raw/diff_subtree_absent.sql");
pub(crate) const DIFF_ORPHANS_ABSENT: &str = include_str!("raw/diff_orphans_absent.sql");
pub(crate) const DIFF_CREATES_AND_MOVES: &str = include_str!("raw/diff_creates_and_moves.sql");
pub(crate) const DIFF_CONTENT_CHANGES: &str = include_str!("raw/diff_content_changes.sql");

// The listed records whose metadata did not decode (see `undecodable_items` in `raw/init.sql`).
// Single trivial clauses, inlined like the protected-roots ones above.
pub(crate) const UNDECODABLE_CLEAR_ROOT: &str = "DELETE FROM undecodable_items WHERE root = ?1";
pub(crate) const UNDECODABLE_INSERT: &str = "INSERT OR IGNORE INTO undecodable_items \
	 (root, uuid, parent, stable_uuid) VALUES (?1, ?2, ?3, ?4)";
pub(crate) const UNDECODABLE_DELETE: &str = "DELETE FROM undecodable_items WHERE uuid = ?1";
pub(crate) const UNDECODABLE_DELETE_ALL: &str = "DELETE FROM undecodable_items";
// A uuid a later event or listing made decodable is an item again, not an undecodable record.
#[cfg(all(
	feature = "sync-engine",
	not(all(target_family = "wasm", target_os = "unknown"))
))]
pub(crate) const UNDECODABLE_LIST: &str = "SELECT DISTINCT uuid, parent, stable_uuid \
	 FROM undecodable_items WHERE uuid NOT IN (SELECT uuid FROM items)";

// Whole-subtree enumeration for the sync engine's remote snapshot (read via `cache::enumerate`,
// which is compiled under the same gate). It projects only the columns the engine's remote view
// reads, in the order `enumerate::slim_item` reads them by index; the full payload of the few
// items a pass ACTS on comes from HYDRATE_BY_UUIDS below.
#[cfg(all(
	feature = "sync-engine",
	not(all(target_family = "wasm", target_os = "unknown"))
))]
pub(crate) const ENUMERATE_SUBTREE: &str = include_str!("raw/enumerate_subtree.sql");

// Full-payload hydration of named items by uuid, for the few a sync pass acts on (read via
// `cache::enumerate`, under the same gate). Its column NAMES are `row_to_result`'s contract. It
// carries a single `(?1)` so that the file stays SQL the linter can parse;
// `enumerate::hydrate_by_uuids` rewrites that into one numbered parameter per uuid of the chunk it
// is about to bind, so it is never bound as-is.
#[cfg(all(
	feature = "sync-engine",
	not(all(target_family = "wasm", target_os = "unknown"))
))]
pub(crate) const HYDRATE_BY_UUIDS: &str = include_str!("raw/hydrate_by_uuids.sql");

/// Key for the contiguous-prefix watermark stored in `cache_meta`.
pub(crate) const WATERMARK_KEY: &str = "last_drive_message_id";
/// Key for the durable "a resync is needed" flag in `cache_meta` (set when an event is lost — a hole,
/// a corrupt row, or a failed persist — so a resync recovers it even across a restart). Set to `1`;
/// cleared by the resync.
pub(crate) const NEEDS_RESYNC_KEY: &str = "needs_resync";
/// Key for the epoch of the latest tab that owned this web cache DB (see `cache::tabs`): each new
/// owner claims one above it. No seed row; absent reads as none.
#[cfg(any(test, all(target_family = "wasm", target_os = "unknown")))]
pub(crate) const OWNER_EPOCH_KEY: &str = "owner_epoch";
/// Key for the sync roots whose whole subtree the cache holds, and the watermark it holds them at
/// (see `listed_roots_on` in `sql/event`). Absent or NULL when it holds none. Like `needs_resync` it has
/// no seed row, so a DB written before it existed reads as holding none.
pub(crate) const LISTED_ROOTS_KEY: &str = "listed_roots";
/// Key for the sync roots whose cached subtree is a whole, current view of the remote, and the
/// generation of that record (see `converged_roots_on` in `sql/event`). Absent reads as generation
/// 0 holding none.
pub(crate) const CONVERGED_ROOTS_KEY: &str = "converged_roots";

pub(crate) const DIR_UPDATE_COLOR: &str = include_str!("raw/dir_update_color.sql");
pub(crate) const DIR_UPDATE_NAME: &str = include_str!("raw/dir_update_name.sql");
// `items`/`files`/`dirs` upserts are built dynamically as multi-row `VALUES` statements in `bulk.rs`
// (one prepared statement per batch instead of one per row), so there are no static *_UPSERT consts.

pub(crate) const FILE_UPDATE_META: &str = include_str!("raw/file_update_meta.sql");

pub(crate) const INIT: &str = include_str!("raw/init.sql");
// The secondary indexes of `items` and `files`, which the first resync of an empty cache builds
// after its creates (see `SecondaryIndexes` in `state/mod.rs`).
pub(crate) const SECONDARY_INDEXES_CREATE: &str = include_str!("raw/secondary_indexes.sql");
pub(crate) const SECONDARY_INDEXES_DROP: &str =
	"DROP INDEX IF EXISTS idx_items_parent; DROP INDEX IF EXISTS idx_files_stable_uuid;";
pub(crate) const SECONDARY_INDEXES_COUNT: &str = "SELECT count(*) AS count FROM sqlite_schema \
	 WHERE type = 'index' AND name IN ('idx_items_parent', 'idx_files_stable_uuid')";
/// How many indexes `SECONDARY_INDEXES_CREATE` creates.
pub(crate) const SECONDARY_INDEXES: i64 = 2;
// How many rows `items` holds, counting at most `?1`.
pub(crate) const ITEM_COUNT_UP_TO: &str =
	"SELECT count(*) AS count FROM (SELECT 1 FROM items LIMIT ?1)";

pub(crate) const ITEM_DELETE: &str = include_str!("raw/item_delete.sql");
pub(crate) const ITEM_DELETE_ALL_NON_ROOT: &str = include_str!("raw/item_delete_all_non_root.sql");
pub(crate) const ITEM_UPDATE_OWN_ROOT_ID: &str = include_str!("raw/item_update_own_root_id.sql");

// The single account-root rowid (the lone `roots` row), cached on `CacheState` at open so the bulk
// upsert binds it directly instead of re-deriving it per row.
pub(crate) const SELECT_ROOT_ID: &str = "SELECT id FROM roots ORDER BY id LIMIT 1";

// File sync roots. Three trivial single clauses, inlined here like the evict-protection ones
// above rather than each given a `raw/*.sql` file. Both lookups ride `idx_files_stable_uuid` /
// `items.uuid`'s unique index.
pub(crate) const FILE_UUIDS_OF_STABLE: &str =
	"SELECT i.uuid FROM items AS i INNER JOIN files AS f ON f.id = i.id WHERE f.stable_uuid = ?1";
pub(crate) const FILE_STABLE_OF_UUID: &str =
	"SELECT f.stable_uuid FROM items AS i INNER JOIN files AS f ON f.id = i.id WHERE i.uuid = ?1";
/// Re-file a tracked file row under its successor uuid — the edit's identity update, in place, so
/// the tracked row is never deleted and re-created.
pub(crate) const ITEM_UPDATE_UUID: &str = "UPDATE items SET uuid = ?2 WHERE uuid = ?1";
/// Mark the just-re-filed row as carrying the PREDECESSOR's content until the paired `fileNew`
/// lands. See `files.superseded` in `raw/init.sql` for why a reader must refuse it.
pub(crate) const FILE_MARK_SUPERSEDED: &str =
	"UPDATE files SET superseded = TRUE WHERE id = (SELECT id FROM items WHERE uuid = ?1)";

pub(crate) const ROOT_INSERT: &str = include_str!("raw/root_insert.sql");
pub(crate) const ROOT_ITEM_INSERT: &str = include_str!("raw/root_item_insert.sql");
