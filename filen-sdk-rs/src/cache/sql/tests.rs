use std::{borrow::Cow, iter::once};

use crate::{
	cache::open_sqlite,
	crypto::file::FileKey,
	fs::{dir::cache::CacheableDir, file::cache::CacheableFile},
};
use chrono::Utc;
use filen_types::{api::v3::dir::color::DirColor, auth::FileEncryptionVersion, fs::StableUuid};
use rusqlite::params;
use uuid::Uuid;

use super::*;
use crate::cache::sql::columns::{
	CACHE_META_VALUE, COUNT, DIR_FAVORITE, DIR_NAME, DIRS_COLOR, FILE_FAVORITE, FILE_NAME,
	FILES_BUCKET, FILES_CHUNKS, FILES_KEY, FILES_KEY_VERSION, FILES_MIME, FILES_REGION, FILES_SIZE,
	ITEM_EXISTS, ITEMS_CONTENT_HASH, ITEMS_ID, ITEMS_PARENT, ITEMS_TYPE, ITEMS_UUID,
	PRAGMA_FREELIST_COUNT, PRAGMA_JOURNAL_MODE, PRAGMA_PAGE_COUNT, PRAGMA_PAGE_SIZE,
	PRAGMA_USER_VERSION, SQLITE_MASTER_NAME,
};

fn test_cache_state() -> CacheState {
	CacheState::new_in_memory()
}

fn make_file_key() -> FileKey {
	let key_hex = "a".repeat(64);
	FileKey::from_str_with_version(&key_hex, FileEncryptionVersion::V3).unwrap()
}

fn make_cacheable_file(parent: Uuid) -> CacheableFile<'static> {
	let now = Utc::now();
	let uuid = Uuid::new_v4();
	CacheableFile {
		uuid,
		stable_uuid: StableUuid::new_for_test(uuid),
		parent,
		chunks_size: 1024,
		chunks: 1,
		favorited: false,
		region: Cow::Owned("us-east-1".to_string()),
		bucket: Cow::Owned("test-bucket".to_string()),
		timestamp: now,
		name: Cow::Owned("test_file.txt".to_string()),
		size: 1024,
		mime: Cow::Owned("text/plain".to_string()),
		key: make_file_key(),
		last_modified: now,
		created: Some(now),
		hash: None,
	}
}

fn make_cacheable_dir(parent: Uuid) -> CacheableDir<'static> {
	let now = Utc::now();
	CacheableDir {
		uuid: Uuid::new_v4(),
		parent,
		color: DirColor::Default,
		favorited: false,
		timestamp: now,
		name: Cow::Owned("test_dir".to_string()),
		created: Some(now),
	}
}

#[test]
fn test_init_db_creates_all_tables() {
	let state = test_cache_state();
	let tables: Vec<String> = state
		.db
		.prepare("SELECT name FROM sqlite_master WHERE type='table' ORDER BY name")
		.unwrap()
		.query_map([], |row| row.get(SQLITE_MASTER_NAME))
		.unwrap()
		.collect::<Result<_, _>>()
		.unwrap();

	assert!(tables.contains(&"items".to_string()));
	assert!(tables.contains(&"roots".to_string()));
	assert!(tables.contains(&"files".to_string()));
	assert!(tables.contains(&"dirs".to_string()));
}

#[test]
fn test_init_db_inserts_root() {
	let state = test_cache_state();

	let root_exists: bool = state
		.db
		.query_row(
			"SELECT COUNT(*) > 0 AS item_exists FROM items WHERE uuid = ? AND type = 0",
			params![state.root_uuid],
			|row| row.get(ITEM_EXISTS),
		)
		.unwrap();
	assert!(root_exists, "root item should exist");

	let root_in_roots: bool = state
		.db
		.query_row(
			"SELECT COUNT(*) > 0 AS item_exists FROM roots r JOIN items i ON i.id = r.id \
			 WHERE i.uuid = ?",
			params![state.root_uuid],
			|row| row.get(ITEM_EXISTS),
		)
		.unwrap();
	assert!(root_in_roots, "root should be in roots table");
}

#[test]
fn test_init_db_is_idempotent() {
	let mut state = test_cache_state();

	let dir = make_cacheable_dir(state.root_uuid);
	state.upsert_dirs(once(&dir)).unwrap();

	// Re-init should not error (just returns early because version matches)
	state.init_db().unwrap();

	let exists: bool = state
		.db
		.query_row(
			"SELECT COUNT(*) > 0 AS item_exists FROM items WHERE uuid = ?",
			params![dir.uuid],
			|row| row.get(ITEM_EXISTS),
		)
		.unwrap();
	assert!(exists, "data should survive idempotent init");
}

#[test]
fn test_root_has_null_parent() {
	let state = test_cache_state();

	let parent: Option<Vec<u8>> = state
		.db
		.query_row(
			"SELECT parent FROM items WHERE uuid = ?",
			params![state.root_uuid],
			|row| row.get(ITEMS_PARENT),
		)
		.unwrap();
	assert!(parent.is_none(), "root should have NULL parent");
}

#[test]
fn test_upsert_single_dir() {
	let mut state = test_cache_state();
	let dir = make_cacheable_dir(state.root_uuid);

	state.upsert_dirs(once(&dir)).unwrap();

	let (name,): (String,) = state
		.db
		.query_row(
			"SELECT d.name AS dir_name FROM items i JOIN dirs d ON d.id = i.id WHERE i.uuid = ?",
			params![dir.uuid],
			|row| Ok((row.get(DIR_NAME)?,)),
		)
		.unwrap();
	assert_eq!(name, "test_dir");
}

#[test]
fn test_upsert_multiple_dirs() {
	let mut state = test_cache_state();
	let dirs: Vec<_> = (0..10)
		.map(|_| make_cacheable_dir(state.root_uuid))
		.collect();

	state.upsert_dirs(dirs.iter()).unwrap();

	let count: usize = state
		.db
		.query_row("SELECT COUNT(*) AS count FROM dirs", [], |row| {
			row.get(COUNT)
		})
		.unwrap();
	assert_eq!(count, 10);
}

#[test]
fn test_upsert_dir_stores_correct_type() {
	let mut state = test_cache_state();
	let dir = make_cacheable_dir(state.root_uuid);

	state.upsert_dirs(once(&dir)).unwrap();

	let item_type: i8 = state
		.db
		.query_row(
			"SELECT type FROM items WHERE uuid = ?",
			params![dir.uuid],
			|row| row.get(ITEMS_TYPE),
		)
		.unwrap();
	assert_eq!(item_type, 1, "dir should have type 1");
}

#[test]
fn test_upsert_dir_stores_metadata() {
	let mut state = test_cache_state();
	let now = Utc::now();
	let dir = CacheableDir {
		uuid: Uuid::new_v4(),
		parent: state.root_uuid,
		color: DirColor::Blue,
		favorited: true,
		timestamp: now,
		name: Cow::Owned("colored_dir".to_string()),
		created: Some(now),
	};

	state.upsert_dirs(once(&dir)).unwrap();

	let (name, favorite, color): (String, bool, Option<String>) = state
		.db
		.query_row(
			"SELECT d.name AS dir_name, d.favorite AS dir_favorite, d.color \
			 FROM items i JOIN dirs d ON d.id = i.id WHERE i.uuid = ?",
			params![dir.uuid],
			|row| {
				Ok((
					row.get(DIR_NAME)?,
					row.get(DIR_FAVORITE)?,
					row.get(DIRS_COLOR)?,
				))
			},
		)
		.unwrap();
	assert_eq!(name, "colored_dir");
	assert!(favorite);
	assert_eq!(color.as_deref(), Some("blue"));
}

#[test]
fn test_upsert_single_file() {
	let mut state = test_cache_state();
	let file = make_cacheable_file(state.root_uuid);

	state.upsert_files(once(&file)).unwrap();

	let (name, size, mime): (String, i64, String) = state
		.db
		.query_row(
			"SELECT f.name AS file_name, f.size, f.mime \
			 FROM items i JOIN files f ON f.id = i.id WHERE i.uuid = ?",
			params![file.uuid],
			|row| {
				Ok((
					row.get(FILE_NAME)?,
					row.get(FILES_SIZE)?,
					row.get(FILES_MIME)?,
				))
			},
		)
		.unwrap();
	assert_eq!(name, "test_file.txt");
	assert_eq!(size, 1024);
	assert_eq!(mime, "text/plain");
}

#[test]
fn test_upsert_multiple_files() {
	let mut state = test_cache_state();
	let files: Vec<_> = (0..10)
		.map(|_| make_cacheable_file(state.root_uuid))
		.collect();

	state.upsert_files(files.iter()).unwrap();

	let count: usize = state
		.db
		.query_row("SELECT COUNT(*) AS count FROM files", [], |row| {
			row.get(COUNT)
		})
		.unwrap();
	assert_eq!(count, 10);
}

#[test]
fn test_upsert_file_stores_correct_type() {
	let mut state = test_cache_state();
	let file = make_cacheable_file(state.root_uuid);

	state.upsert_files(once(&file)).unwrap();

	let item_type: i8 = state
		.db
		.query_row(
			"SELECT type FROM items WHERE uuid = ?",
			params![file.uuid],
			|row| row.get(ITEMS_TYPE),
		)
		.unwrap();
	assert_eq!(item_type, 2, "file should have type 2");
}

#[test]
fn test_upsert_file_stores_key_and_version() {
	let mut state = test_cache_state();
	let file = make_cacheable_file(state.root_uuid);

	state.upsert_files(once(&file)).unwrap();

	let (key, version): (String, i8) = state
		.db
		.query_row(
			"SELECT f.file_key, f.file_key_version \
			 FROM items i JOIN files f ON f.id = i.id WHERE i.uuid = ?",
			params![file.uuid],
			|row| Ok((row.get(FILES_KEY)?, row.get(FILES_KEY_VERSION)?)),
		)
		.unwrap();
	assert!(!key.is_empty());
	assert_eq!(version, 3, "V3 key should have version 3");
}

#[test]
fn test_upsert_file_with_favorite() {
	let mut state = test_cache_state();
	let mut file = make_cacheable_file(state.root_uuid);
	file.favorited = true;

	state.upsert_files(once(&file)).unwrap();

	let favorite: bool = state
		.db
		.query_row(
			"SELECT f.favorite AS file_favorite \
			 FROM items i JOIN files f ON f.id = i.id WHERE i.uuid = ?",
			params![file.uuid],
			|row| row.get(FILE_FAVORITE),
		)
		.unwrap();
	assert!(favorite);
}

fn item_content_hash(state: &CacheState, uuid: Uuid) -> Option<Vec<u8>> {
	state
		.db
		.query_row(
			"SELECT content_hash FROM items WHERE uuid = ?",
			params![uuid],
			|row| row.get(ITEMS_CONTENT_HASH),
		)
		.unwrap()
}

#[test]
fn test_upsert_dir_populates_content_hash() {
	let mut state = test_cache_state();
	let dir = make_cacheable_dir(state.root_uuid);

	state.upsert_dirs(once(&dir)).unwrap();

	let stored = item_content_hash(&state, dir.uuid).expect("dir should have content_hash");
	assert_eq!(
		stored.as_slice(),
		dir.content_fingerprint().as_slice(),
		"stored content_hash must equal CacheableDir::content_fingerprint"
	);
}

#[test]
fn test_upsert_file_populates_content_hash() {
	let mut state = test_cache_state();
	let file = make_cacheable_file(state.root_uuid);

	state.upsert_files(once(&file)).unwrap();

	let stored = item_content_hash(&state, file.uuid).expect("file should have content_hash");
	assert_eq!(
		stored.as_slice(),
		file.content_fingerprint().as_slice(),
		"stored content_hash must equal CacheableFile::content_fingerprint"
	);
}

#[test]
fn test_root_has_null_content_hash() {
	let state = test_cache_state();
	assert!(
		item_content_hash(&state, state.root_uuid).is_none(),
		"the account root has no cacheable form, so content_hash must be NULL"
	);
}

#[test]
fn test_reupsert_refreshes_content_hash() {
	let mut state = test_cache_state();
	let mut file = make_cacheable_file(state.root_uuid);

	state.upsert_files(once(&file)).unwrap();
	let before = item_content_hash(&state, file.uuid).unwrap();

	// Mutate a content-bearing field and re-upsert the SAME uuid (ON CONFLICT path).
	file.size = 4096;
	file.chunks_size = 4096;
	state.upsert_files(once(&file)).unwrap();
	let after = item_content_hash(&state, file.uuid).unwrap();

	assert_ne!(
		before, after,
		"content_hash must refresh when content changes"
	);
	assert_eq!(
		after.as_slice(),
		file.content_fingerprint().as_slice(),
		"refreshed content_hash must equal the new fingerprint"
	);
}

#[test]
fn test_reupsert_unchanged_keeps_content_hash() {
	let mut state = test_cache_state();
	let dir = make_cacheable_dir(state.root_uuid);

	state.upsert_dirs(once(&dir)).unwrap();
	let before = item_content_hash(&state, dir.uuid).unwrap();

	// Re-upserting an identical row must produce an identical hash (convergence: no spurious diff).
	state.upsert_dirs(once(&dir)).unwrap();
	let after = item_content_hash(&state, dir.uuid).unwrap();

	assert_eq!(
		before, after,
		"re-upserting an unchanged row must not change content_hash"
	);
}

/// When a uuid's type flips (Dir → File), the stale `dirs` row must be cleaned up by the
/// `cleanup_stale_type_row` trigger so it cannot orphan; a `files` row takes its place.
#[test]
fn test_type_change_cleans_up_stale_type_specific_row() {
	let mut state = test_cache_state();
	let dir = make_cacheable_dir(state.root_uuid);
	let uuid = dir.uuid;
	state.upsert_dirs(once(&dir)).unwrap();

	// Re-upsert the SAME uuid as a file (type change).
	let mut file = make_cacheable_file(state.root_uuid);
	file.uuid = uuid;
	state.upsert_files(once(&file)).unwrap();

	let (id, item_type): (i64, i8) = state
		.db
		.query_row(
			"SELECT id, type FROM items WHERE uuid = ?",
			params![uuid],
			|row| Ok((row.get(ITEMS_ID)?, row.get(ITEMS_TYPE)?)),
		)
		.unwrap();
	assert_eq!(item_type, 2, "type flipped to File");
	let dirs_rows: i64 = state
		.db
		.query_row(
			"SELECT COUNT(*) AS count FROM dirs WHERE id = ?",
			params![id],
			|r| r.get(COUNT),
		)
		.unwrap();
	let files_rows: i64 = state
		.db
		.query_row(
			"SELECT COUNT(*) AS count FROM files WHERE id = ?",
			params![id],
			|r| r.get(COUNT),
		)
		.unwrap();
	assert_eq!(dirs_rows, 0, "stale dirs row removed on type change");
	assert_eq!(files_rows, 1, "files row present after type change");
}

#[test]
fn test_delete_file() {
	let mut state = test_cache_state();
	let file = make_cacheable_file(state.root_uuid);
	state.upsert_files(once(&file)).unwrap();

	let count: usize = state
		.db
		.query_row(
			"SELECT COUNT(*) AS count FROM items WHERE uuid = ?",
			params![file.uuid],
			|row| row.get(COUNT),
		)
		.unwrap();
	assert_eq!(count, 1);

	state.delete_items(once(file.uuid)).unwrap();

	let count: usize = state
		.db
		.query_row(
			"SELECT COUNT(*) AS count FROM items WHERE uuid = ?",
			params![file.uuid],
			|row| row.get(COUNT),
		)
		.unwrap();
	assert_eq!(count, 0);

	// Verify cascade: file metadata also gone
	let file_count: usize = state
		.db
		.query_row("SELECT COUNT(*) AS count FROM files", [], |row| {
			row.get(COUNT)
		})
		.unwrap();
	assert_eq!(file_count, 0, "file row should be cascade-deleted");
}

#[test]
fn test_delete_dir() {
	let mut state = test_cache_state();
	let dir = make_cacheable_dir(state.root_uuid);
	state.upsert_dirs(once(&dir)).unwrap();

	state.delete_items(once(dir.uuid)).unwrap();

	let count: usize = state
		.db
		.query_row(
			"SELECT COUNT(*) AS count FROM items WHERE uuid = ?",
			params![dir.uuid],
			|row| row.get(COUNT),
		)
		.unwrap();
	assert_eq!(count, 0);

	let dir_count: usize = state
		.db
		.query_row("SELECT COUNT(*) AS count FROM dirs", [], |row| {
			row.get(COUNT)
		})
		.unwrap();
	assert_eq!(dir_count, 0, "dir row should be cascade-deleted");
}

#[test]
fn test_delete_nonexistent_item() {
	let mut state = test_cache_state();
	// Should not error
	state.delete_items(once(Uuid::new_v4())).unwrap();
}

#[test]
fn test_cascade_delete_dir_removes_children() {
	let mut state = test_cache_state();

	let parent_dir = make_cacheable_dir(state.root_uuid);
	state.upsert_dirs(once(&parent_dir)).unwrap();

	// Insert children with explicit UUIDs via raw SQL so the assertions below can reference
	// them directly (`make_cacheable_*` generates random UUIDs). A dir parent is fine — the
	// upsert path places no root-parent constraint; raw SQL is only for UUID control.
	let child_uuid_1 = Uuid::new_v4();
	let child_uuid_2 = Uuid::new_v4();

	let root_id: i64 = state
		.db
		.query_row(
			"SELECT id FROM items WHERE uuid = ?",
			params![state.root_uuid],
			|row| row.get(ITEMS_ID),
		)
		.unwrap();

	state
		.db
		.execute(
			"INSERT INTO items (root_id, uuid, parent, type) VALUES (?, ?, ?, 2)",
			params![root_id, child_uuid_1, parent_dir.uuid],
		)
		.unwrap();
	state
		.db
		.execute(
			"INSERT INTO items (root_id, uuid, parent, type) VALUES (?, ?, ?, 2)",
			params![root_id, child_uuid_2, parent_dir.uuid],
		)
		.unwrap();

	let count: usize = state
		.db
		.query_row(
			"SELECT COUNT(*) AS count FROM items WHERE parent = ?",
			params![parent_dir.uuid],
			|row| row.get(COUNT),
		)
		.unwrap();
	assert_eq!(count, 2, "should have 2 child items");

	state.delete_items(once(parent_dir.uuid)).unwrap();

	// Children should be cascade-deleted via the trigger
	let count: usize = state
		.db
		.query_row(
			"SELECT COUNT(*) AS count FROM items WHERE parent = ?",
			params![parent_dir.uuid],
			|row| row.get(COUNT),
		)
		.unwrap();
	assert_eq!(count, 0, "children should be cascade-deleted");

	// Verify the specific UUIDs are gone too
	let c1: usize = state
		.db
		.query_row(
			"SELECT COUNT(*) AS count FROM items WHERE uuid = ?",
			params![child_uuid_1],
			|row| row.get(COUNT),
		)
		.unwrap();
	let c2: usize = state
		.db
		.query_row(
			"SELECT COUNT(*) AS count FROM items WHERE uuid = ?",
			params![child_uuid_2],
			|row| row.get(COUNT),
		)
		.unwrap();
	assert_eq!(c1, 0, "child 1 should be gone");
	assert_eq!(c2, 0, "child 2 should be gone");
}

#[test]
fn test_cascade_delete_is_recursive() {
	let mut state = test_cache_state();

	// Create a 3-level hierarchy: root -> dir_a -> dir_b -> file_c
	let dir_a = make_cacheable_dir(state.root_uuid);
	state.upsert_dirs(once(&dir_a)).unwrap();

	let root_id: i64 = state
		.db
		.query_row(
			"SELECT id FROM items WHERE uuid = ?",
			params![state.root_uuid],
			|row| row.get(ITEMS_ID),
		)
		.unwrap();

	let dir_b_uuid = Uuid::new_v4();
	let file_c_uuid = Uuid::new_v4();

	// Insert dir_b under dir_a (type=1 for dir)
	state
		.db
		.execute(
			"INSERT INTO items (root_id, uuid, parent, type) VALUES (?, ?, ?, 1)",
			params![root_id, dir_b_uuid, dir_a.uuid],
		)
		.unwrap();

	// Insert file_c under dir_b (type=2 for file)
	state
		.db
		.execute(
			"INSERT INTO items (root_id, uuid, parent, type) VALUES (?, ?, ?, 2)",
			params![root_id, file_c_uuid, dir_b_uuid],
		)
		.unwrap();

	state.delete_items(once(dir_a.uuid)).unwrap();

	let total: usize = state
		.db
		.query_row(
			// Only root should remain
			"SELECT COUNT(*) AS count FROM items",
			[],
			|row| row.get(COUNT),
		)
		.unwrap();
	assert_eq!(
		total, 1,
		"only root should remain after recursive cascade delete"
	);
}

#[test]
fn test_cascade_delete_does_not_affect_siblings() {
	let mut state = test_cache_state();

	// Create two sibling directories under root
	let dir_a = make_cacheable_dir(state.root_uuid);
	let dir_b = make_cacheable_dir(state.root_uuid);
	state.upsert_dirs([&dir_a, &dir_b].into_iter()).unwrap();

	state.delete_items(once(dir_a.uuid)).unwrap();

	let a_count: usize = state
		.db
		.query_row(
			"SELECT COUNT(*) AS count FROM items WHERE uuid = ?",
			params![dir_a.uuid],
			|row| row.get(COUNT),
		)
		.unwrap();
	let b_count: usize = state
		.db
		.query_row(
			"SELECT COUNT(*) AS count FROM items WHERE uuid = ?",
			params![dir_b.uuid],
			|row| row.get(COUNT),
		)
		.unwrap();
	assert_eq!(a_count, 0, "deleted dir should be gone");
	assert_eq!(b_count, 1, "sibling dir should survive");
}

#[test]
fn test_upsert_file_update_preserves_uuid() {
	let mut state = test_cache_state();
	let file = make_cacheable_file(state.root_uuid);
	state.upsert_files(once(&file)).unwrap();

	// Create an updated version with the same uuid
	let mut updated = make_cacheable_file(state.root_uuid);
	updated.uuid = file.uuid;
	updated.name = Cow::Owned("renamed_file.txt".to_string());
	updated.size = 2048;

	// This exercises the ON CONFLICT path in file_upsert.sql
	state.upsert_files(once(&updated)).unwrap();

	let count: usize = state
		.db
		.query_row(
			"SELECT COUNT(*) AS count FROM items WHERE uuid = ?",
			params![file.uuid],
			|row| row.get(COUNT),
		)
		.unwrap();
	assert_eq!(count, 1, "upsert should not create duplicate");

	let (name, size): (String, i64) = state
		.db
		.query_row(
			"SELECT f.name AS file_name, f.size \
			 FROM items i JOIN files f ON f.id = i.id WHERE i.uuid = ?",
			params![file.uuid],
			|row| Ok((row.get(FILE_NAME)?, row.get(FILES_SIZE)?)),
		)
		.unwrap();
	assert_eq!(name, "renamed_file.txt");
	assert_eq!(size, 2048);
}

#[test]
fn test_interleaved_insert_and_delete() {
	let mut state = test_cache_state();

	let file_1 = make_cacheable_file(state.root_uuid);
	let file_2 = make_cacheable_file(state.root_uuid);
	let dir_1 = make_cacheable_dir(state.root_uuid);

	state.upsert_files([&file_1, &file_2].into_iter()).unwrap();
	state.upsert_dirs(once(&dir_1)).unwrap();

	state.delete_items(once(file_1.uuid)).unwrap();

	// file_1 gone, file_2 and dir_1 still present
	let items: Vec<Vec<u8>> = state
		.db
		.prepare("SELECT uuid FROM items WHERE type != 0")
		.unwrap()
		.query_map([], |row| row.get(ITEMS_UUID))
		.unwrap()
		.collect::<Result<_, _>>()
		.unwrap();

	assert_eq!(items.len(), 2, "should have 2 non-root items remaining");
}

#[test]
fn test_delete_multiple_items_in_one_call() {
	let mut state = test_cache_state();

	let files: Vec<_> = (0..5)
		.map(|_| make_cacheable_file(state.root_uuid))
		.collect();
	state.upsert_files(files.iter()).unwrap();

	let uuids_to_delete = files.iter().take(3).map(|f| f.uuid);
	state.delete_items(uuids_to_delete).unwrap();

	let remaining: usize = state
		.db
		.query_row("SELECT COUNT(*) AS count FROM files", [], |row| {
			row.get(COUNT)
		})
		.unwrap();
	assert_eq!(remaining, 2, "should have 2 files left after deleting 3");
}

#[test]
fn test_update_file_meta() {
	let mut state = test_cache_state();
	let file = make_cacheable_file(state.root_uuid);
	state.upsert_files(once(&file)).unwrap();

	let new_key = make_file_key();
	let new_modified = Utc::now();

	let meta = DecryptedFileMeta {
		name: Cow::Borrowed("renamed.txt"),
		size: 2048,
		mime: Cow::Borrowed("application/octet-stream"),
		key: new_key,
		last_modified: new_modified,
		created: None,
		hash: None,
	};

	state.update_file_meta(file.uuid, &meta).unwrap();

	let (name, size, mime): (String, i64, String) = state
		.db
		.query_row(
			"SELECT f.name AS file_name, f.size, f.mime \
			 FROM items i JOIN files f ON f.id = i.id WHERE i.uuid = ?",
			params![file.uuid],
			|row| {
				Ok((
					row.get(FILE_NAME)?,
					row.get(FILES_SIZE)?,
					row.get(FILES_MIME)?,
				))
			},
		)
		.unwrap();
	assert_eq!(name, "renamed.txt");
	assert_eq!(size, 2048);
	assert_eq!(mime, "application/octet-stream");
}

#[test]
fn test_update_file_meta_preserves_non_meta_fields() {
	let mut state = test_cache_state();
	let file = make_cacheable_file(state.root_uuid);
	state.upsert_files(once(&file)).unwrap();

	let meta = DecryptedFileMeta {
		name: Cow::Borrowed("new_name.txt"),
		size: 999,
		mime: Cow::Borrowed("text/html"),
		key: file.key,
		last_modified: file.last_modified,
		created: file.created,
		hash: None,
	};

	state.update_file_meta(file.uuid, &meta).unwrap();

	// Verify non-meta fields (region, bucket, favorite, chunks) are unchanged
	let (region, bucket, favorite, chunks): (String, String, bool, i64) = state
		.db
		.query_row(
			"SELECT f.region, f.bucket, f.favorite AS file_favorite, f.chunks \
			 FROM items i JOIN files f ON f.id = i.id WHERE i.uuid = ?",
			params![file.uuid],
			|row| {
				Ok((
					row.get(FILES_REGION)?,
					row.get(FILES_BUCKET)?,
					row.get(FILE_FAVORITE)?,
					row.get(FILES_CHUNKS)?,
				))
			},
		)
		.unwrap();
	assert_eq!(region, "us-east-1");
	assert_eq!(bucket, "test-bucket");
	assert!(!favorite);
	assert_eq!(chunks, 1);
}

#[test]
fn test_update_file_meta_nonexistent_is_noop() {
	let mut state = test_cache_state();

	let meta = DecryptedFileMeta {
		name: Cow::Borrowed("ghost.txt"),
		size: 0,
		mime: Cow::Borrowed("text/plain"),
		key: make_file_key(),
		last_modified: Utc::now(),
		created: None,
		hash: None,
	};
	// Updating a nonexistent file should not error (0 rows affected)
	state.update_file_meta(Uuid::new_v4(), &meta).unwrap();
}

#[test]
fn test_update_dir_name() {
	let mut state = test_cache_state();
	let dir = make_cacheable_dir(state.root_uuid);
	state.upsert_dirs(once(&dir)).unwrap();

	let decrypted_meta = DecryptedDirectoryMeta {
		name: Cow::Borrowed("renamed_dir"),
		created: None,
	};

	state.update_dir_name(dir.uuid, &decrypted_meta).unwrap();

	let name: String = state
		.db
		.query_row(
			"SELECT d.name AS dir_name FROM items i JOIN dirs d ON d.id = i.id WHERE i.uuid = ?",
			params![dir.uuid],
			|row| row.get(DIR_NAME),
		)
		.unwrap();
	assert_eq!(name, "renamed_dir");
}

#[test]
fn test_update_dir_name_preserves_other_fields() {
	let mut state = test_cache_state();
	let dir = CacheableDir {
		uuid: Uuid::new_v4(),
		parent: state.root_uuid,
		color: DirColor::Purple,
		favorited: true,
		timestamp: Utc::now(),
		name: Cow::Owned("original".to_string()),
		created: Some(Utc::now()),
	};
	state.upsert_dirs(once(&dir)).unwrap();

	let decrypted_meta = DecryptedDirectoryMeta {
		name: Cow::Borrowed("updated"),
		created: dir.created,
	};

	state.update_dir_name(dir.uuid, &decrypted_meta).unwrap();

	let (name, favorite, color): (String, bool, Option<String>) = state
		.db
		.query_row(
			"SELECT d.name AS dir_name, d.favorite AS dir_favorite, d.color \
			 FROM items i JOIN dirs d ON d.id = i.id WHERE i.uuid = ?",
			params![dir.uuid],
			|row| {
				Ok((
					row.get(DIR_NAME)?,
					row.get(DIR_FAVORITE)?,
					row.get(DIRS_COLOR)?,
				))
			},
		)
		.unwrap();
	assert_eq!(name, "updated");
	assert!(favorite, "favorite should be preserved");
	assert_eq!(
		color.as_deref(),
		Some("purple"),
		"color should be preserved"
	);
}

#[test]
fn test_update_dir_name_nonexistent_is_noop() {
	let mut state = test_cache_state();
	let decrypted_meta = DecryptedDirectoryMeta {
		name: Cow::Borrowed("ghost_dir"),
		created: None,
	};

	state
		.update_dir_name(Uuid::new_v4(), &decrypted_meta)
		.unwrap();
}

#[test]
fn test_update_dir_color() {
	let mut state = test_cache_state();
	let dir = make_cacheable_dir(state.root_uuid);
	state.upsert_dirs(once(&dir)).unwrap();

	state.update_dir_color(dir.uuid, &DirColor::Red).unwrap();

	let color: Option<String> = state
		.db
		.query_row(
			"SELECT d.color FROM items i JOIN dirs d ON d.id = i.id WHERE i.uuid = ?",
			params![dir.uuid],
			|row| row.get(DIRS_COLOR),
		)
		.unwrap();
	assert_eq!(color.as_deref(), Some("red"));
}

#[test]
fn test_update_dir_color_preserves_other_fields() {
	let mut state = test_cache_state();
	let dir = CacheableDir {
		uuid: Uuid::new_v4(),
		parent: state.root_uuid,
		color: DirColor::Blue,
		favorited: true,
		timestamp: Utc::now(),
		name: Cow::Owned("my_dir".to_string()),
		created: Some(Utc::now()),
	};
	state.upsert_dirs(once(&dir)).unwrap();

	state.update_dir_color(dir.uuid, &DirColor::Green).unwrap();

	let (name, favorite, color): (String, bool, Option<String>) = state
		.db
		.query_row(
			"SELECT d.name AS dir_name, d.favorite AS dir_favorite, d.color \
			 FROM items i JOIN dirs d ON d.id = i.id WHERE i.uuid = ?",
			params![dir.uuid],
			|row| {
				Ok((
					row.get(DIR_NAME)?,
					row.get(DIR_FAVORITE)?,
					row.get(DIRS_COLOR)?,
				))
			},
		)
		.unwrap();
	assert_eq!(name, "my_dir", "name should be preserved");
	assert!(favorite, "favorite should be preserved");
	assert_eq!(color.as_deref(), Some("green"));
}

#[test]
fn test_update_dir_color_nonexistent_is_noop() {
	let mut state = test_cache_state();
	state
		.update_dir_color(Uuid::new_v4(), &DirColor::Blue)
		.unwrap();
}

// A `FolderMove` / `FolderRestore` / `FolderSubCreated` socket event carries no color,
// so its builder fabricates `DirColor::Default`. Re-upserting such an event over an
// existing row must not clobber the stored color (it is owned by the dedicated color
// path); the other fields of the event must still apply.
#[test]
fn test_dir_upsert_preserves_color_on_conflict() {
	let mut state = test_cache_state();
	let uuid = Uuid::new_v4();
	let now = Utc::now();

	// Initial row with a real color, as a full listing reports it.
	let colored = CacheableDir {
		uuid,
		parent: state.root_uuid,
		color: DirColor::Red,
		favorited: false,
		timestamp: now,
		name: Cow::Owned("folder".to_string()),
		created: Some(now),
	};
	state.upsert_dirs(once(&colored)).unwrap();

	// A color-less move/restore: DirColor::Default plus a genuinely-updated field
	// (favorite) to prove the conflict-update path actually ran.
	let moved = CacheableDir {
		uuid,
		parent: state.root_uuid,
		color: DirColor::Default,
		favorited: true,
		timestamp: now,
		name: Cow::Owned("folder".to_string()),
		created: Some(now),
	};
	state.upsert_dirs(once(&moved)).unwrap();

	let (favorite, color): (bool, Option<String>) = state
		.db
		.query_row(
			"SELECT d.favorite AS dir_favorite, d.color \
			 FROM items i JOIN dirs d ON d.id = i.id WHERE i.uuid = ?",
			params![uuid],
			|row| Ok((row.get(DIR_FAVORITE)?, row.get(DIRS_COLOR)?)),
		)
		.unwrap();
	assert!(
		favorite,
		"the conflict-update must still apply other fields"
	);
	assert_eq!(
		color.as_deref(),
		Some("red"),
		"a color-less move/restore upsert must not reset the stored color"
	);
}

#[test]
fn test_delete_all_non_root() {
	let mut state = test_cache_state();

	let dirs: Vec<_> = (0..5)
		.map(|_| make_cacheable_dir(state.root_uuid))
		.collect();
	let files: Vec<_> = (0..5)
		.map(|_| make_cacheable_file(state.root_uuid))
		.collect();
	state.upsert_dirs(dirs.iter()).unwrap();
	state.upsert_files(files.iter()).unwrap();

	let total: usize = state
		.db
		.query_row("SELECT COUNT(*) AS count FROM items", [], |row| {
			row.get(COUNT)
		})
		.unwrap();
	assert_eq!(total, 11, "should have 1 root + 5 dirs + 5 files");

	state.delete_all_non_root().unwrap();

	let total: usize = state
		.db
		.query_row("SELECT COUNT(*) AS count FROM items", [], |row| {
			row.get(COUNT)
		})
		.unwrap();
	assert_eq!(total, 1, "only root should remain");

	let root_exists: bool = state
		.db
		.query_row(
			"SELECT COUNT(*) > 0 AS item_exists FROM items WHERE uuid = ? AND type = 0",
			params![state.root_uuid],
			|row| row.get(ITEM_EXISTS),
		)
		.unwrap();
	assert!(root_exists, "root should still exist");
}

#[test]
fn test_delete_all_non_root_cascades_metadata() {
	let mut state = test_cache_state();

	state
		.upsert_dirs(once(&make_cacheable_dir(state.root_uuid)))
		.unwrap();
	state
		.upsert_files(once(&make_cacheable_file(state.root_uuid)))
		.unwrap();

	state.delete_all_non_root().unwrap();

	let file_count: usize = state
		.db
		.query_row("SELECT COUNT(*) AS count FROM files", [], |row| {
			row.get(COUNT)
		})
		.unwrap();
	let dir_count: usize = state
		.db
		.query_row("SELECT COUNT(*) AS count FROM dirs", [], |row| {
			row.get(COUNT)
		})
		.unwrap();
	assert_eq!(file_count, 0, "files table should be empty");
	assert_eq!(dir_count, 0, "dirs table should be empty");
}

#[test]
fn test_delete_all_non_root_on_empty_db() {
	let mut state = test_cache_state();
	// Should not error when only root exists
	state.delete_all_non_root().unwrap();

	let total: usize = state
		.db
		.query_row("SELECT COUNT(*) AS count FROM items", [], |row| {
			row.get(COUNT)
		})
		.unwrap();
	assert_eq!(total, 1, "root should still exist");
}

#[test]
fn test_bulk_insert_many_items() {
	let mut state = test_cache_state();

	let dirs: Vec<_> = (0..500)
		.map(|_| make_cacheable_dir(state.root_uuid))
		.collect();
	// DISTINCT sizes so the uuid->id map linkage can be verified at scale: if the multi-row
	// `RETURNING`-built map ever paired a file's metadata with the wrong `items` row, the size read
	// back by uuid would not match. 1000 files spans multiple `MULTI_ROW_CHUNK` (512) sub-batches.
	let files: Vec<_> = (0..1000)
		.map(|i| {
			let mut f = make_cacheable_file(state.root_uuid);
			f.size = 1_000 + i as u64;
			f
		})
		.collect();

	state.upsert_dirs(dirs.iter()).unwrap();
	state.upsert_files(files.iter()).unwrap();

	let total: usize = state
		.db
		.query_row("SELECT COUNT(*) AS count FROM items", [], |row| {
			row.get(COUNT)
		})
		.unwrap();
	// 1 root + 500 dirs + 1000 files = 1501
	assert_eq!(total, 1501);

	// Every file's metadata must be linked (via its `items.id`) to its OWN uuid — i.e. the
	// `RETURNING`-built uuid->id map paired each row correctly across all sub-batches.
	for (i, f) in files.iter().enumerate() {
		let size: u64 = state
			.db
			.query_row(
				"SELECT fi.size FROM files fi JOIN items i ON i.id = fi.id WHERE i.uuid = ?",
				[f.uuid],
				|row| row.get(FILES_SIZE),
			)
			.unwrap();
		assert_eq!(
			size,
			1_000 + i as u64,
			"file {i}'s metadata is linked to the correct items row"
		);
	}

	// Re-upsert the SAME batch: exercises the multi-row `ON CONFLICT(uuid) DO UPDATE` path where
	// many rows within one statement update existing rows. It must update in place (no new rows) and
	// keep every rowid stable so the `files`/`dirs` FKs hold.
	let sample = files[0].uuid;
	let id_before: i64 = state
		.db
		.query_row("SELECT id FROM items WHERE uuid = ?", [sample], |row| {
			row.get(ITEMS_ID)
		})
		.unwrap();

	state.upsert_dirs(dirs.iter()).unwrap();
	state.upsert_files(files.iter()).unwrap();

	let total_after: usize = state
		.db
		.query_row("SELECT COUNT(*) AS count FROM items", [], |row| {
			row.get(COUNT)
		})
		.unwrap();
	assert_eq!(
		total_after, 1501,
		"re-upsert updates in place, no duplicate rows"
	);
	let id_after: i64 = state
		.db
		.query_row("SELECT id FROM items WHERE uuid = ?", [sample], |row| {
			row.get(ITEMS_ID)
		})
		.unwrap();
	assert_eq!(
		id_before, id_after,
		"re-upsert keeps the items rowid stable"
	);
}

#[test]
fn init_creates_events_and_cache_meta_tables() {
	let state = test_cache_state();

	let tables: Vec<String> = state
		.db
		.prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
		.unwrap()
		.query_map([], |row| row.get(SQLITE_MASTER_NAME))
		.unwrap()
		.collect::<Result<_, _>>()
		.unwrap();

	assert!(
		tables.contains(&"events".to_string()),
		"events table should exist"
	);
	assert!(
		tables.contains(&"cache_meta".to_string()),
		"cache_meta table should exist"
	);
}

#[test]
fn init_seeds_cache_meta() {
	let state = test_cache_state();

	// The watermark starts unset (NULL).
	let watermark: Option<i64> = state
		.db
		.query_row(
			"SELECT value FROM cache_meta WHERE meta_key = 'last_drive_message_id'",
			[],
			|row| row.get(CACHE_META_VALUE),
		)
		.unwrap();
	assert_eq!(watermark, None, "watermark should start NULL");

	// The event format version is seeded.
	let format_version: i64 = state
		.db
		.query_row(
			"SELECT value FROM cache_meta WHERE meta_key = 'event_format_version'",
			[],
			|row| row.get(CACHE_META_VALUE),
		)
		.unwrap();
	assert_eq!(format_version, 3);
}

#[test]
fn init_bumps_user_version_to_current() {
	let state = test_cache_state();
	let version: i64 = state
		.db
		.query_row(statements::GET_USER_VERSION, [], |row| {
			row.get(PRAGMA_USER_VERSION)
		})
		.unwrap();
	assert_eq!(version, statements::SQL_USER_VERSION);
}

fn temp_db_path() -> std::path::PathBuf {
	std::env::temp_dir().join(format!("filen_cache_sql_test_{}.db", Uuid::new_v4()))
}

fn page_size_of(conn: &rusqlite::Connection) -> u32 {
	conn.query_row("PRAGMA page_size", [], |row| row.get(PRAGMA_PAGE_SIZE))
		.unwrap()
}

#[test]
fn a_new_cache_db_has_pages_of_the_cache_page_size() {
	let state = CacheState::new_on_path(&temp_db_path(), Uuid::new_v4());
	assert_eq!(page_size_of(&state.db), PAGE_SIZE);
}

fn auto_vacuum_of(conn: &rusqlite::Connection) -> i64 {
	conn.query_row(statements::GET_AUTO_VACUUM, [], |row| {
		row.get(PRAGMA_AUTO_VACUUM)
	})
	.unwrap()
}

fn free_pages_of(conn: &rusqlite::Connection) -> i64 {
	conn.query_row("PRAGMA freelist_count", [], |row| {
		row.get(PRAGMA_FREELIST_COUNT)
	})
	.unwrap()
}

fn page_count_of(conn: &rusqlite::Connection) -> i64 {
	conn.query_row("PRAGMA page_count", [], |row| row.get(PRAGMA_PAGE_COUNT))
		.unwrap()
}

/// A new cache DB, in a file or in memory, is incremental, so a resync leaves its stage whole and
/// returns its pages afterwards.
#[test]
fn a_new_cache_db_is_incremental_and_releases_its_stage_by_vacuum() {
	for state in [
		CacheState::new_on_path(&temp_db_path(), Uuid::new_v4()),
		test_cache_state(),
	] {
		assert_eq!(auto_vacuum_of(&state.db), 2);
		assert_eq!(state.stage_release, StageRelease::Vacuum);
	}
}

/// A cache DB of the current version that is not incremental is not rebuilt for it, and its
/// resyncs delete their stage row by row: skipping the deletes would leave their pages in its file
/// for good.
#[test]
fn a_cache_db_that_is_not_incremental_releases_its_stage_row_by_row() {
	let path = temp_db_path();
	{
		let state = CacheState::new_on_path(&path, Uuid::new_v4());
		state
			.db
			.execute_batch("PRAGMA auto_vacuum = NONE; VACUUM;")
			.unwrap();
		assert_eq!(auto_vacuum_of(&state.db), 0);
	}

	let state = CacheState::new_on_path(&path, Uuid::new_v4());

	assert_eq!(auto_vacuum_of(&state.db), 0, "not rebuilt");
	assert_eq!(state.stage_release, StageRelease::PerRow);
}

/// Fill a table of `rows` rows of a page each, and drop it: `rows` pages and more go free.
fn free_some_pages(state: &CacheState, rows: u32) {
	state
		.db
		.execute_batch(&format!(
			"CREATE TABLE scratch (payload BLOB); \
			 WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < {rows}) \
			 INSERT INTO scratch SELECT zeroblob({PAGE_SIZE}) FROM n; \
			 DROP TABLE scratch;"
		))
		.unwrap();
}

/// The free pages go back to the file system at most a piece at a time, and a piece that returns
/// fewer than it may has emptied the freelist.
#[test]
fn free_pages_are_returned_a_piece_at_a_time_until_none_is_left() {
	let state = test_cache_state();
	free_some_pages(&state, 40);
	let free = free_pages_of(&state.db);
	assert!(free >= 40, "the dropped table left its pages free: {free}");
	let pages = page_count_of(&state.db);
	let piece = NonZeroU32::new(16).unwrap();

	let mut pieces = Vec::new();
	loop {
		let returned = state.return_free_pages(piece).unwrap();
		pieces.push(returned);
		if returned < piece.get() {
			break;
		}
	}

	assert!(pieces.iter().all(|&returned| returned <= piece.get()));
	assert_eq!(
		i64::from(pieces.iter().sum::<u32>()),
		free,
		"each free page returned once: {pieces:?}"
	);
	assert_eq!(free_pages_of(&state.db), 0);
	assert_eq!(page_count_of(&state.db), pages - free);
}

/// A DB that is not incremental keeps its free pages: the vacuum is a no-op there.
#[test]
fn a_db_that_is_not_incremental_returns_no_free_pages() {
	let state = test_cache_state();
	state
		.db
		.execute_batch("PRAGMA auto_vacuum = NONE; VACUUM;")
		.unwrap();
	free_some_pages(&state, 8);
	let free = free_pages_of(&state.db);

	assert_eq!(
		state
			.return_free_pages(NonZeroU32::new(1024).unwrap())
			.unwrap(),
		0
	);
	assert_eq!(free_pages_of(&state.db), free);
}

/// A DB of the previous version, written in WAL mode with pages of another size, is rebuilt with
/// the cache's page size, which a `VACUUM` in WAL mode would leave as it was.
#[test]
fn a_cache_db_of_an_older_version_is_rebuilt_with_the_cache_page_size() {
	let path = temp_db_path();
	let old_page_size = PAGE_SIZE * 2;
	{
		let old = open_sqlite(&path).unwrap();
		old.execute_batch(&format!(
			"PRAGMA page_size = {old_page_size}; PRAGMA journal_mode = WAL; \
			 CREATE TABLE old_items (uuid BLOB); INSERT INTO old_items VALUES (x'01'); \
			 PRAGMA user_version = {};",
			statements::SQL_USER_VERSION - 1
		))
		.unwrap();
		assert_eq!(page_size_of(&old), old_page_size);
	}

	let state = CacheState::new_on_path(&path, Uuid::new_v4());

	assert_eq!(page_size_of(&state.db), PAGE_SIZE);
	assert_eq!(auto_vacuum_of(&state.db), 2, "rebuilt incremental");
	let old_table: Option<String> = state
		.db
		.query_row(
			"SELECT name FROM sqlite_master WHERE name = 'old_items'",
			[],
			|row| row.get(SQLITE_MASTER_NAME),
		)
		.optional()
		.unwrap();
	assert_eq!(old_table, None);
	let journal_mode: String = state
		.db
		.query_row("PRAGMA journal_mode", [], |row| {
			row.get(PRAGMA_JOURNAL_MODE)
		})
		.unwrap();
	assert_eq!(journal_mode, "wal");
}

/// The drain's batch read and a file root's lookup are not RE-PREPARED when they run again with
/// other values. Each binds a value SQLite would plan with (a `LIMIT`, an equality in a join), so
/// each new binding would parse and plan the statement again without the planner stability
/// guarantee the connection opens with.
#[test]
fn a_cached_statement_runs_again_with_new_values_without_being_prepared_again() {
	let state = test_cache_state();
	let runs: [(&str, [[rusqlite::types::Value; 1]; 2]); 2] = [
		(statements::EVENT_LOAD_BATCH, [[3.into()], [5.into()]]),
		(
			statements::FILE_UUIDS_OF_STABLE,
			[
				[Uuid::from_u128(1).as_bytes().to_vec().into()],
				[Uuid::from_u128(2).as_bytes().to_vec().into()],
			],
		),
	];
	for (sql, bindings) in runs {
		for binding in bindings {
			let mut statement = state.db.prepare_cached(sql).unwrap();
			let mut rows = statement.query(binding).unwrap();
			while rows.next().unwrap().is_some() {}
		}
		let statement = state.db.prepare_cached(sql).unwrap();
		assert_eq!(
			statement.get_status(rusqlite::StatementStatus::RePrepare),
			0,
			"re-prepared on a new binding: {sql}"
		);
		assert!(
			statement.get_status(rusqlite::StatementStatus::VmStep) > 0,
			"the statement never ran, so its counter says nothing: {sql}"
		);
	}
}
