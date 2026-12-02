//! Multi-row `VALUES (...),(...),...` upserts for `items` + `files`/`dirs`.
//!
//! The single-row path applied one logical item per `prepare_cached` + `execute`, so a 166k-item
//! resync populate paid 166k×2 single-row executes — which dominated apply time. Here a whole batch
//! goes through ONE prepared statement per table.
//!
//! The FK between `files`/`dirs` and `items` is bridged WITHOUT a per-row subquery (the mistake that
//! made an earlier multi-row attempt SLOWER than single-row): the `items` upsert targets the
//! `uuid` UNIQUE index directly — `ON CONFLICT (uuid) DO UPDATE` — so an existing uuid updates its
//! row IN PLACE (the rowid, hence the `files`/`dirs` FK, stays stable) and a new uuid gets a fresh
//! rowid; `RETURNING id, uuid` then hands every row's `items.id` back. We collect those into a
//! per-batch `uuid -> id` map and bind the ids into the multi-row `files`/`dirs` upsert. No
//! `RETURNING`-order reliance (SQLite leaves that order unspecified), no correlated subquery, no
//! rowid churn.
//!
//! Two further tuning wins (benchmarked on an M4, 166k items, file-backed DB):
//! - The full-`MULTI_ROW_CHUNK`-size statement is prepared ONCE and HELD across every full
//!   sub-batch (only a final partial sub-batch builds a one-off `prepare_cached`). Skipping the
//!   per-sub-batch SQL-string rebuild + `prepare_cached` re-hash is worth ~8-10%.
//! - Transactions are sized at [`CHUNK_SIZE`](super::CHUNK_SIZE) (50k) rather than 10k.
//!
//! PRECONDITION: a single batch must not contain the same `uuid` twice. All callers satisfy this —
//! resync diffs and directory listings key items by uuid (unique by construction), and the live
//! drain applies one event at a time (batch size 1).

use std::borrow::Borrow;
use std::collections::HashMap;
use std::fmt::Write;

use rusqlite::{Connection, Statement};
use uuid::Uuid;

use crate::fs::{dir::cache::CacheableDir, file::cache::CacheableFile};

use super::{
	CHUNK_SIZE,
	columns::{ITEMS_ID, ITEMS_UUID},
	item::ItemType,
};

// Distinct bind parameters per VALUES row.
const ITEM_PARAMS_PER_ROW: usize = 5; // uuid, parent, type, root_id, content_hash
const FILE_PARAMS_PER_ROW: usize = 16; // id + 15 metadata columns
const DIR_PARAMS_PER_ROW: usize = 6; // id + 5 metadata columns

/// Rows per multi-row statement. The widest table (`files`, 16 params/row) stays under
/// `SQLITE_MAX_VARIABLE_NUMBER` (32766 in the bundled SQLite): 1000 × 16 = 16000. Divides
/// `CHUNK_SIZE` evenly so every sub-batch within a transaction is full-size (max held-statement
/// reuse); only the dataset's final sub-batch is partial. Benchmarked sweet spot (≈1024–2048) with
/// 4 KiB pages; with [`PAGE_SIZE`](super::PAGE_SIZE) ones, an 847k-item first resync took
/// 22.9-23.3 s with 1000 rows and 23.4-26.8 s with 500.
///
/// Inside a transaction a statement keeps the original of every page it changes in a statement
/// journal, which is TEMP, so in memory on the web and on Android (`TEMP_STORE` in `sql/mod.rs`).
/// Once the indexes outgrow the page cache, nearly every row of a statement changes a page of its
/// own in `idx_items_parent` and `idx_files_stable_uuid`, so the journal grows to about the rows
/// times the page size.
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
pub(super) const MULTI_ROW_CHUNK: usize = 1_000;
/// On the web the heap the statement journal grows to is never given back, so a statement takes
/// half the rows. In Chromium, over six 800k-item first resyncs each, what SQLite held above its
/// page cache peaked during the upserts at 26.5-27.1 MiB with 2000 rows of 8 KiB pages, at
/// 19.0-20.2 MiB with 1000 rows of `PAGE_SIZE` pages and at 10.4-11.6 MiB with 500, which took
/// the resync about 3% longer than 1000, with the listing keyed in smaller sorts as well
/// (`STAGE_KEY_CHUNK_ROWS` in `sql/diff`).
#[cfg(all(target_family = "wasm", target_os = "unknown"))]
pub(super) const MULTI_ROW_CHUNK: usize = 500;

const _: () = assert!(
	CHUNK_SIZE.is_multiple_of(MULTI_ROW_CHUNK),
	"CHUNK_SIZE must be a multiple of MULTI_ROW_CHUNK so transactions hold only full sub-batches",
);

/// Append `rows` comma-separated `(?, …)` placeholder tuples to `sql`, each `cols` wide with 1-based
/// positional params: row `k` spans `?{k*cols+1} … ?{k*cols+cols}`. Driving the tuple width from the
/// caller's `*_PARAMS_PER_ROW` constant keeps it impossible to desync the placeholder count from the
/// bind order when a column is added (the hazard of hand-spelling 15 `?{}` args).
fn push_values_rows(sql: &mut String, rows: usize, cols: usize) {
	for k in 0..rows {
		if k > 0 {
			sql.push(',');
		}
		let b = k * cols;
		sql.push('(');
		for c in 0..cols {
			if c > 0 {
				sql.push_str(", ");
			}
			let _ = write!(sql, "?{}", b + c + 1);
		}
		sql.push(')');
	}
}

/// `INSERT INTO items (...) VALUES <rows> ON CONFLICT(uuid) DO UPDATE ... RETURNING id, uuid` for
/// `rows` items. Per row k the params are `[uuid, parent, type, root_id, content_hash]` at base
/// `k * 5`. The `id` column is omitted — SQLite assigns a fresh rowid for a new uuid, and the
/// `ON CONFLICT(uuid)` update preserves the existing rowid otherwise; `RETURNING` reports it either
/// way.
fn items_upsert_sql(rows: usize) -> String {
	let mut sql = String::with_capacity(rows * 24 + 320);
	sql.push_str("INSERT INTO items (uuid, parent, type, root_id, content_hash) VALUES ");
	push_values_rows(&mut sql, rows, ITEM_PARAMS_PER_ROW);
	sql.push_str(
		" ON CONFLICT (uuid) DO UPDATE SET parent = excluded.parent, type = excluded.type, \
		 root_id = excluded.root_id, content_hash = excluded.content_hash RETURNING id, uuid",
	);
	sql
}

/// Multi-row `INSERT INTO files (id, ...) VALUES <rows> ON CONFLICT(id) DO UPDATE ...`. Per row k the
/// params are `[id, chunks_size, chunks, favorite, region, bucket, timestamp, size, name, mime,
/// file_key, file_key_version, created, modified, hash, stable_uuid]` at base `k * 16`.
///
/// `superseded` is bound by neither half: a fresh row DEFAULTs it to FALSE and the conflict update
/// forces it back to FALSE — which is exactly right, since a record arriving here IS the content
/// the mid-supersede marker was waiting for.
fn files_upsert_sql(rows: usize) -> String {
	let mut sql = String::with_capacity(rows * 64 + 704);
	sql.push_str(
		"INSERT INTO files (id, chunks_size, chunks, favorite, region, bucket, timestamp, size, \
		 name, mime, file_key, file_key_version, created, modified, hash, stable_uuid) VALUES ",
	);
	push_values_rows(&mut sql, rows, FILE_PARAMS_PER_ROW);
	sql.push_str(
		" ON CONFLICT (id) DO UPDATE SET chunks_size = excluded.chunks_size, \
		 chunks = excluded.chunks, favorite = excluded.favorite, region = excluded.region, \
		 bucket = excluded.bucket, timestamp = excluded.timestamp, size = excluded.size, \
		 name = excluded.name, mime = excluded.mime, file_key = excluded.file_key, \
		 file_key_version = excluded.file_key_version, created = excluded.created, \
		 modified = excluded.modified, hash = excluded.hash, \
		 stable_uuid = excluded.stable_uuid, superseded = FALSE",
	);
	sql
}

/// Multi-row `INSERT INTO dirs (id, ...) VALUES <rows> ON CONFLICT(id) DO UPDATE ...`. Per row k the
/// params are `[id, favorite, color, timestamp, name, created]` at base `k * 6`.
fn dirs_upsert_sql(rows: usize) -> String {
	let mut sql = String::with_capacity(rows * 32 + 320);
	sql.push_str("INSERT INTO dirs (id, favorite, color, timestamp, name, created) VALUES ");
	push_values_rows(&mut sql, rows, DIR_PARAMS_PER_ROW);
	// `color` is intentionally omitted from the conflict update: the `FolderMove` /
	// `FolderRestore` / `FolderSubCreated` socket events carry no color and fabricate
	// `DirColor::Default`, so overwriting on conflict would reset a user's folder color.
	// Color is owned by the dedicated `FolderColorChanged` path (`DIR_UPDATE_COLOR`); the
	// initial INSERT above still seeds it for genuinely new rows.
	sql.push_str(
		" ON CONFLICT (id) DO UPDATE SET favorite = excluded.favorite, \
		 timestamp = excluded.timestamp, name = excluded.name, created = excluded.created",
	);
	sql
}

/// Look up the `items.id` for `uuid` in the map built from an `items` upsert's `RETURNING`. Every
/// upserted uuid is in the map (the upsert just `RETURNING`-ed it), so a miss is a logic error / DB
/// corruption — surfaced as an error, never a panic.
fn id_for(ids: &HashMap<Uuid, i64>, uuid: Uuid) -> rusqlite::Result<i64> {
	ids.get(&uuid)
		.copied()
		.ok_or(rusqlite::Error::QueryReturnedNoRows)
}

/// Bind the file batch into `stmt` (an `items` upsert prepared for `files.len()` rows) and read its
/// `RETURNING id, uuid` into a `uuid -> id` map.
fn file_items_into_map<'a>(
	stmt: &mut Statement<'_>,
	files: &[impl Borrow<CacheableFile<'a>>],
	root_id: i64,
) -> rusqlite::Result<HashMap<Uuid, i64>> {
	let mut idx = 1;
	for file in files {
		let file = file.borrow();
		let content_hash = file.content_fingerprint();
		stmt.raw_bind_parameter(idx, file.uuid)?;
		stmt.raw_bind_parameter(idx + 1, file.parent)?;
		stmt.raw_bind_parameter(idx + 2, ItemType::File as i8)?;
		stmt.raw_bind_parameter(idx + 3, root_id)?;
		stmt.raw_bind_parameter(idx + 4, &content_hash[..])?;
		idx += ITEM_PARAMS_PER_ROW;
	}
	let mut map = HashMap::with_capacity(files.len());
	let mut rows = stmt.raw_query();
	while let Some(row) = rows.next()? {
		map.insert(
			row.get::<_, Uuid>(ITEMS_UUID)?,
			row.get::<_, i64>(ITEMS_ID)?,
		);
	}
	Ok(map)
}

/// As [`file_items_into_map`] but for dirs.
fn dir_items_into_map<'a>(
	stmt: &mut Statement<'_>,
	dirs: &[impl Borrow<CacheableDir<'a>>],
	root_id: i64,
) -> rusqlite::Result<HashMap<Uuid, i64>> {
	let mut idx = 1;
	for dir in dirs {
		let dir = dir.borrow();
		let content_hash = dir.content_fingerprint();
		stmt.raw_bind_parameter(idx, dir.uuid)?;
		stmt.raw_bind_parameter(idx + 1, dir.parent)?;
		stmt.raw_bind_parameter(idx + 2, ItemType::Dir as i8)?;
		stmt.raw_bind_parameter(idx + 3, root_id)?;
		stmt.raw_bind_parameter(idx + 4, &content_hash[..])?;
		idx += ITEM_PARAMS_PER_ROW;
	}
	let mut map = HashMap::with_capacity(dirs.len());
	let mut rows = stmt.raw_query();
	while let Some(row) = rows.next()? {
		map.insert(
			row.get::<_, Uuid>(ITEMS_UUID)?,
			row.get::<_, i64>(ITEMS_ID)?,
		);
	}
	Ok(map)
}

/// Bind + run the `files` rows of a batch into `stmt`, taking each row's `items.id` from `ids`.
fn file_rows_exec<'a>(
	stmt: &mut Statement<'_>,
	files: &[impl Borrow<CacheableFile<'a>>],
	ids: &HashMap<Uuid, i64>,
) -> rusqlite::Result<()> {
	let mut idx = 1;
	for file in files {
		let file = file.borrow();
		let id = id_for(ids, file.uuid)?;
		// `to_str` / the hashed string borrow the key/hash; bound immediately (rusqlite copies via
		// SQLITE_TRANSIENT), so these locals only need to outlive the bind call.
		let key_str = file.key.to_str();
		let hash_str = file.hash.as_ref().map(|h| h.as_sized_str().to_str());
		stmt.raw_bind_parameter(idx, id)?;
		stmt.raw_bind_parameter(idx + 1, file.chunks_size)?;
		stmt.raw_bind_parameter(idx + 2, file.chunks)?;
		stmt.raw_bind_parameter(idx + 3, file.favorited)?;
		stmt.raw_bind_parameter(idx + 4, file.region.as_ref())?;
		stmt.raw_bind_parameter(idx + 5, file.bucket.as_ref())?;
		stmt.raw_bind_parameter(idx + 6, file.timestamp.timestamp_millis())?;
		stmt.raw_bind_parameter(idx + 7, file.size)?;
		stmt.raw_bind_parameter(idx + 8, file.name.as_ref())?;
		stmt.raw_bind_parameter(idx + 9, file.mime.as_ref())?;
		stmt.raw_bind_parameter(idx + 10, key_str.as_ref())?;
		stmt.raw_bind_parameter(idx + 11, file.key.version() as i8)?;
		stmt.raw_bind_parameter(idx + 12, file.created.map(|c| c.timestamp_millis()))?;
		stmt.raw_bind_parameter(idx + 13, file.last_modified.timestamp_millis())?;
		stmt.raw_bind_parameter(idx + 14, hash_str.as_deref())?;
		stmt.raw_bind_parameter(idx + 15, file.stable_uuid)?;
		idx += FILE_PARAMS_PER_ROW;
	}
	stmt.raw_execute()?;
	Ok(())
}

/// As [`file_rows_exec`] but for dirs.
fn dir_rows_exec<'a>(
	stmt: &mut Statement<'_>,
	dirs: &[impl Borrow<CacheableDir<'a>>],
	ids: &HashMap<Uuid, i64>,
) -> rusqlite::Result<()> {
	let mut idx = 1;
	for dir in dirs {
		let dir = dir.borrow();
		let id = id_for(ids, dir.uuid)?;
		stmt.raw_bind_parameter(idx, id)?;
		stmt.raw_bind_parameter(idx + 1, dir.favorited)?;
		stmt.raw_bind_parameter(idx + 2, dir.color.as_ref())?;
		stmt.raw_bind_parameter(idx + 3, dir.timestamp.timestamp_millis())?;
		stmt.raw_bind_parameter(idx + 4, dir.name.as_ref())?;
		stmt.raw_bind_parameter(idx + 5, dir.created.map(|t| t.timestamp_millis()))?;
		idx += DIR_PARAMS_PER_ROW;
	}
	stmt.raw_execute()?;
	Ok(())
}

/// Apply one file sub-batch: upsert its `items` rows (held full-size statement, or a one-off for a
/// partial final sub-batch) then its `files` rows, bridging the FK via the `RETURNING` map.
fn apply_file_subchunk<'a>(
	conn: &Connection,
	sub: &[impl Borrow<CacheableFile<'a>>],
	root_id: i64,
	items_full: &mut Statement<'_>,
	files_full: &mut Statement<'_>,
) -> rusqlite::Result<()> {
	if sub.len() == MULTI_ROW_CHUNK {
		let ids = file_items_into_map(items_full, sub, root_id)?;
		file_rows_exec(files_full, sub, &ids)
	} else {
		let mut items_stmt = conn.prepare_cached(&items_upsert_sql(sub.len()))?;
		let ids = file_items_into_map(&mut items_stmt, sub, root_id)?;
		let mut files_stmt = conn.prepare_cached(&files_upsert_sql(sub.len()))?;
		file_rows_exec(&mut files_stmt, sub, &ids)
	}
}

/// As [`apply_file_subchunk`] but for dirs.
fn apply_dir_subchunk<'a>(
	conn: &Connection,
	sub: &[impl Borrow<CacheableDir<'a>>],
	root_id: i64,
	items_full: &mut Statement<'_>,
	dirs_full: &mut Statement<'_>,
) -> rusqlite::Result<()> {
	if sub.len() == MULTI_ROW_CHUNK {
		let ids = dir_items_into_map(items_full, sub, root_id)?;
		dir_rows_exec(dirs_full, sub, &ids)
	} else {
		let mut items_stmt = conn.prepare_cached(&items_upsert_sql(sub.len()))?;
		let ids = dir_items_into_map(&mut items_stmt, sub, root_id)?;
		let mut dirs_stmt = conn.prepare_cached(&dirs_upsert_sql(sub.len()))?;
		dir_rows_exec(&mut dirs_stmt, sub, &ids)
	}
}

/// Upsert all `files` (and their `items` rows). Prepares the full-size statements ONCE and reuses
/// them across every full sub-batch. When `conn` is already in a transaction (the resync apply's
/// chunk, the drain) the sub-batches run on it directly; otherwise this opens one transaction per
/// [`CHUNK_SIZE`] rows (`unchecked_transaction`, so the held statement borrows coexist — auto
/// rolls back on early return).
pub(super) fn bulk_upsert_files<'a>(
	conn: &Connection,
	files: &[impl Borrow<CacheableFile<'a>>],
	root_id: i64,
) -> rusqlite::Result<()> {
	if files.is_empty() {
		return Ok(());
	}
	let mut items_full = conn.prepare_cached(&items_upsert_sql(MULTI_ROW_CHUNK))?;
	let mut files_full = conn.prepare_cached(&files_upsert_sql(MULTI_ROW_CHUNK))?;

	if conn.is_autocommit() {
		for tx_chunk in files.chunks(CHUNK_SIZE) {
			let tx = conn.unchecked_transaction()?;
			for sub in tx_chunk.chunks(MULTI_ROW_CHUNK) {
				apply_file_subchunk(conn, sub, root_id, &mut items_full, &mut files_full)?;
			}
			tx.commit()?;
		}
	} else {
		for sub in files.chunks(MULTI_ROW_CHUNK) {
			apply_file_subchunk(conn, sub, root_id, &mut items_full, &mut files_full)?;
		}
	}
	Ok(())
}

/// As [`bulk_upsert_files`] but for dirs.
pub(super) fn bulk_upsert_dirs<'a>(
	conn: &Connection,
	dirs: &[impl Borrow<CacheableDir<'a>>],
	root_id: i64,
) -> rusqlite::Result<()> {
	if dirs.is_empty() {
		return Ok(());
	}
	let mut items_full = conn.prepare_cached(&items_upsert_sql(MULTI_ROW_CHUNK))?;
	let mut dirs_full = conn.prepare_cached(&dirs_upsert_sql(MULTI_ROW_CHUNK))?;

	if conn.is_autocommit() {
		for tx_chunk in dirs.chunks(CHUNK_SIZE) {
			let tx = conn.unchecked_transaction()?;
			for sub in tx_chunk.chunks(MULTI_ROW_CHUNK) {
				apply_dir_subchunk(conn, sub, root_id, &mut items_full, &mut dirs_full)?;
			}
			tx.commit()?;
		}
	} else {
		for sub in dirs.chunks(MULTI_ROW_CHUNK) {
			apply_dir_subchunk(conn, sub, root_id, &mut items_full, &mut dirs_full)?;
		}
	}
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn push_values_rows_builds_one_based_placeholder_grid() {
		let mut sql = String::new();
		push_values_rows(&mut sql, 2, 3);
		assert_eq!(sql, "(?1, ?2, ?3),(?4, ?5, ?6)");

		let mut single = String::new();
		push_values_rows(&mut single, 1, 5);
		assert_eq!(single, "(?1, ?2, ?3, ?4, ?5)");

		let mut none = String::new();
		push_values_rows(&mut none, 0, 5);
		assert_eq!(none, "");
	}

	#[test]
	fn upsert_builders_emit_the_expected_values_grid() {
		// Each builder feeds push_values_rows its own column count; pin the resulting grid so a future
		// column add that forgets to update the constant is caught here.
		assert!(
			items_upsert_sql(2)
				.contains("VALUES (?1, ?2, ?3, ?4, ?5),(?6, ?7, ?8, ?9, ?10) ON CONFLICT (uuid)")
		);
		assert!(dirs_upsert_sql(1).contains("VALUES (?1, ?2, ?3, ?4, ?5, ?6) ON CONFLICT (id)"));
		// files has 16 columns, so row 2 starts at param 17.
		assert!(files_upsert_sql(2).contains(
			"(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16),(?17, ?18, \
			 ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26, ?27, ?28, ?29, ?30, ?31, ?32)"
		));
	}
}
