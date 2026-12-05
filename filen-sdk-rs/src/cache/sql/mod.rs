use std::{borrow::Borrow, num::NonZeroU32};

use crate::fs::{
	dir::{DecryptedDirectoryMeta, cache::CacheableDir},
	file::{cache::CacheableFile, meta::DecryptedFileMeta},
};
use filen_types::{api::v3::dir::color::DirColor, fs::StableUuid};
use itertools::Itertools;
use rusqlite::{OptionalExtension, config::DbConfig};
use uuid::Uuid;

use crate::cache::{
	CacheState, keep_plans_across_bindings,
	sql::{
		columns::{
			COUNT, FILES_STABLE_UUID, ITEMS_ID, ITEMS_UUID, PRAGMA_AUTO_VACUUM,
			PRAGMA_JOURNAL_MODE, PRAGMA_TEMP_STORE, PRAGMA_USER_VERSION,
		},
		statements::VACUUM,
	},
};

mod bulk;
pub(in crate::cache) mod columns;
pub(crate) mod diff;
mod event;
pub(crate) use event::PersistedEvent;
// Read by `cache::enumerate`, compiled under the same gate.
#[cfg(all(
	feature = "sync-engine",
	not(all(target_family = "wasm", target_os = "unknown"))
))]
pub(in crate::cache) use event::converged_generation_on;
mod item;
mod membership;
mod root;
// `pub(in crate::cache)` so `cache::enumerate` can reuse the watermark + enumeration SQL constants
// (the rest of the cache reaches them via `super::statements`).
pub(in crate::cache) mod statements;

// Per-transaction row budget (the commit / WAL-fsync granularity for bulk applies). Benchmarked:
// raising this from 10k to 50k cut a 166k-item populate's apply by ~19% (fewer commits); past 50k
// there is no further apply gain. It does shift some cost to the end-of-resync `wal_checkpoint`
// (a larger WAL to fold), so the net is smaller than the apply delta alone. The longer-held write
// transaction during a bulk populate is acceptable for this cache (a populate is
// server-reconstructible; the DB is per-device, so the write lock is uncontended). `bulk.rs`
// requires CHUNK_SIZE to be a multiple of its `MULTI_ROW_CHUNK`.
pub(crate) const CHUNK_SIZE: usize = 50_000;

/// The page cache each connection to the cache DB keeps, in KiB (a negative `cache_size` counts
/// KiB, not pages).
///
/// A ceiling, paid per connection for as long as it is open, and at scale every one of them
/// fills: a million-item cache DB is ~450 MiB, so the 32 MiB this used to be was 32 MiB of heap
/// per connection, the transient ones a sync pass opens included. What a statement revisits is
/// the interior pages of the b-trees it walks, under a hundredth of the file by a 4 KiB page's
/// fan-out, and less by a [`PAGE_SIZE`] one's; the leaves under them are read through the OS page
/// cache, which is the kernel's to evict and not this process's. Twice SQLite's stock default. At
/// a million items, with 4 KiB pages, a warm whole-subtree read took 7.5-7.8 s with it, 7.1 s with
/// 8 MiB and 6.4-8.9 s with 32: 8 MiB bought that read 5-9%, at twice the ceiling on every
/// connection that fills it. The worker's connection lives as long as the client, so it gives its
/// cache back once each resync, which pages the whole listing through it, is over.
const PAGE_CACHE_KIB: i64 = 4 * 1024;

/// The cache DB's page size, in bytes: 16 KiB, four times SQLite's native default (4 KiB) and twice
/// the bundled wasm SQLite's (8 KiB). [`PAGE_CACHE_KIB`] sizes the page cache in KiB, not in pages,
/// so it holds fewer, larger pages in the same memory.
///
/// On the web every read or write of the DB is a call on an OPFS access handle, at a fixed cost
/// whatever its size (`cache/opfs.rs`), so larger pages do the same work in fewer calls. In
/// Chromium, a first resync of 800k items took 515-545 s, against 566-575 s with 8 KiB pages,
/// 2000-row upserts and keying sorts of 65,536 rows (`MULTI_ROW_CHUNK` in `sql/bulk.rs`,
/// `STAGE_KEY_CHUNK_ROWS` in `sql/diff`).
/// On native it is no slower: in one session, with 500-row upserts, a first resync of 847k items
/// took 23.4-26.8 s against 24.7-26.4 s with 4 KiB pages, and 200k point lookups by uuid in the
/// result 0.36-0.40 s against 0.37-0.41 s.
///
/// The page size is the file's own, so a DB of another size takes this one only when `init_db`
/// rebuilds it on a version change.
const PAGE_SIZE: u32 = 16 * 1024;

/// `PRAGMA auto_vacuum`'s value for INCREMENTAL, the mode `init_db` builds the cache DB in: its free
/// pages stay in the file until `PRAGMA incremental_vacuum` returns them to the file system. Like
/// [`PAGE_SIZE`], the file's own, which a DB of another mode takes only when `init_db` rebuilds it.
const AUTO_VACUUM_INCREMENTAL: i64 = 2;

/// How many free pages one transaction of [`CacheState::return_free_pages`] returns, 16 MiB of the
/// file at [`PAGE_SIZE`].
///
/// A transaction's rollback journal holds about as many pages as it returns, and on the web it is
/// a second file in the OPFS pool. In Chromium, an 800k-item resync that skipped the deletes and
/// returned its free pages in one transaction peaked 149 MiB above one that deleted row by row,
/// about 17 MiB of it the apply's and the rest that journal's. In pieces, the DB shrinks by
/// each piece as it commits and its journal is deleted: natively, after an 847k-item resync left
/// 24.7k free pages, a piece of 1024 pages journaled 16.4 MiB and one of 4096 64.5 MiB, and all of
/// them went back in 0.44-0.49 s whatever the piece.
pub(crate) const VACUUM_PIECE_PAGES: NonZeroU32 = NonZeroU32::new(1024).unwrap();

/// How a resync gives back the pages its stage held, by the DB's `auto_vacuum` mode as `init_db`
/// reads it back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StageRelease {
	/// The DB is not incremental, so a free page stays in the file for good: each chunk of the apply
	/// deletes the staged rows it consumed, and the items the apply writes next reuse their pages.
	PerRow,
	/// The DB is [`AUTO_VACUUM_INCREMENTAL`]: the apply leaves the stage whole, the stage is dropped
	/// once the resync committed, and its pages go back to the file system in pieces of
	/// [`VACUUM_PIECE_PAGES`]. A stage deleted row by row costs the apply a scattered page read and
	/// write for each row: in Chromium, 201.3 s of an 800k-item first resync's 547.5. Natively
	/// an 847k-item first resync took 12.7-13.0 s instead of 20.6-23.1 s, and its DB ended at
	/// 262 MiB with no free page instead of 487 MiB with 14.4k. The price is room while it runs: the
	/// stage keeps its pages instead of handing them to the items, and that native resync's DB file
	/// peaked 161 MiB larger.
	Vacuum,
}

/// Where SQLite keeps TEMP tables (an eviction's protected roots), transient indexes (the
/// recursive walks' de-duplication) and the spill of a large sort. In a file, so that they page
/// through a bounded cache (SQLite's stock ~2 MB each) instead of growing in RAM, where they stay at
/// their high-water mark after the next `DELETE`. The read connections
/// already had this, SQLite's native default; the worker's kept them in memory. The price is
/// their file I/O: with TEMP in memory, a warm whole-subtree read of a million items took
/// 4.0-5.2 s instead of 7.5-7.8 s, holding its de-duplication index in RAM. That read no longer
/// de-duplicates (`raw/enumerate_subtree.sql` says why); `diff_subtree_absent.sql` and the subtree
/// search still do. On unix the files go to `SQLITE_TMPDIR`, `TMPDIR` or the first of `/var/tmp`,
/// `/usr/tmp` and `/tmp`; where that is a tmpfs, they are held in RAM after all. Not on Android,
/// where the bundled SQLite is built with `SQLITE_TEMP_STORE=3` and keeps TEMP in memory whatever
/// this says: it has no temp directory it can find.
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
const TEMP_STORE: &str = "FILE";
/// On the web TEMP stays in memory. The DB and its journal live in OPFS (`cache/opfs.rs`), in a
/// pool with a fixed number of file slots, and TEMP files are opened in that pool too. The one
/// exception is the build of the secondary indexes
/// ([`ensure_secondary_indexes`](CacheState::ensure_secondary_indexes)), whose sort grows with the
/// drive and spills to the pool, which has room for it.
#[cfg(all(target_family = "wasm", target_os = "unknown"))]
const TEMP_STORE: &str = "MEMORY";

/// `PRAGMA temp_store`'s value for FILE.
const TEMP_STORE_FILE: i64 = 1;

/// Bound what one connection to the cache DB holds in memory: a [`PAGE_CACHE_KIB`] page cache,
/// [`TEMP_STORE`], and no memory map of the DB file.
///
/// A mapped page of the DB counts in the process's resident set, up to the whole map: it was
/// 256 MiB a connection, and a million-item DB fills it. SQLite maps the file from its first byte
/// up to the limit and reads the rest through `pread`, so a bound small enough to fit a memory
/// target still reads most of a large walk without it (64 MiB is a seventh of a million-item DB).
/// The price of none is time: the DB's pages come through `pread` and this page cache instead of
/// in place, and a warm whole-subtree read of a million items took 7.5-7.8 s, against 4.7-4.9 s
/// with the same page cache and the 256 MiB map. Those mapped pages were clean and file-backed,
/// pages the kernel can drop under pressure, but they are counted in the resident set, which is
/// what the sync probe reports.
///
/// TEMP databases and transient indexes are never mapped whatever this says: their pager opens its
/// file on the first page it writes out, after the limit was applied. With TEMP in a file, a sort
/// that outgrows its in-memory budget, which is this connection's `cache_size`, spills to files
/// the sorter maps whatever `mmap_size` says.
///
/// None of it persists in the file, so every connection applies it when it opens: the worker's in
/// [`CacheState::init_db`], every read connection in `open_read_connection`.
pub(in crate::cache) fn bound_memory(conn: &rusqlite::Connection) -> rusqlite::Result<()> {
	conn.execute_batch(&format!(
		"PRAGMA cache_size = -{PAGE_CACHE_KIB}; PRAGMA mmap_size = 0; \
		 PRAGMA temp_store = {TEMP_STORE};"
	))
}

/// A listed record whose metadata did not decrypt or decode, so it has no cacheable form. Kept (see
/// `undecodable_items` in `raw/init.sql`) so a reader can tell an item that still exists from one
/// that is gone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct UndecodableItem {
	pub(crate) uuid: Uuid,
	pub(crate) parent: Uuid,
	/// `Some` for a file — its whole-life id, which the listing carries in plain text — and `None`
	/// for a directory, which has none.
	pub(crate) stable_uuid: Option<StableUuid>,
}

/// Every undecodable record whose uuid is not an item again, across all sync roots.
#[cfg(all(
	feature = "sync-engine",
	not(all(target_family = "wasm", target_os = "unknown"))
))]
pub(crate) fn list_undecodable(
	conn: &rusqlite::Connection,
) -> rusqlite::Result<Vec<UndecodableItem>> {
	let mut stmt = conn.prepare_cached(statements::UNDECODABLE_LIST)?;
	let rows = stmt.query_map((), |row| {
		Ok(UndecodableItem {
			uuid: row.get(ITEMS_UUID)?,
			parent: row.get(columns::ITEMS_PARENT)?,
			stable_uuid: row.get(FILES_STABLE_UUID)?,
		})
	})?;
	rows.collect()
}

impl CacheState {
	/// Run `for_chunk` over `items` in `CHUNK_SIZE` batches, each batch in its OWN transaction (so a huge
	/// bulk op commits incrementally instead of holding one giant transaction). `for_chunk` prepares its
	/// statements on the connection and applies the chunk. Collapses the chunk/loop/commit scaffolding
	/// that the bulk methods below would otherwise each duplicate.
	///
	/// NESTING-AWARE: when the caller already holds an open transaction (the drain's batched
	/// fast path), everything runs bare on that transaction — the caller's commit is the
	/// durability boundary — since SQLite cannot nest `BEGIN`.
	fn execute_chunked<T>(
		&mut self,
		items: impl Iterator<Item = T>,
		mut for_chunk: impl FnMut(
			&rusqlite::Connection,
			&mut dyn Iterator<Item = T>,
		) -> rusqlite::Result<()>,
	) -> rusqlite::Result<()> {
		let mut items = items;
		if !self.db.is_autocommit() {
			return for_chunk(&self.db, &mut items);
		}
		let chunks = items.chunks(CHUNK_SIZE);
		for mut chunk in &chunks {
			let transaction = self.db.transaction()?;
			for_chunk(&transaction, &mut chunk)?;
			transaction.commit()?;
		}
		Ok(())
	}

	pub(crate) fn upsert_dirs<'a>(
		&mut self,
		dirs: impl Iterator<Item = impl Borrow<CacheableDir<'a>>>,
	) -> rusqlite::Result<()> {
		// `bulk_upsert_dirs` owns the transaction + sub-batch chunking (it holds the full-size
		// prepared statements across sub-batches, which needs `&Connection`, not a `&mut`-borrowed
		// `Transaction`). It is NESTING-AWARE: when the caller already holds a transaction (the
		// resync apply chunk, the drain) it runs the sub-batches on it directly.
		let dirs: Vec<_> = dirs.collect();
		bulk::bulk_upsert_dirs(&self.db, &dirs, self.root_id)
	}

	pub(crate) fn upsert_files<'a>(
		&mut self,
		files: impl Iterator<Item = impl Borrow<CacheableFile<'a>>>,
	) -> rusqlite::Result<()> {
		let files: Vec<_> = files.collect();
		bulk::bulk_upsert_files(&self.db, &files, self.root_id)
	}

	pub(crate) fn delete_items(
		&mut self,
		items: impl Iterator<Item = Uuid>,
	) -> rusqlite::Result<()> {
		self.execute_chunked(items, |transaction, chunk| {
			let mut delete_item_stmt = transaction.prepare_cached(statements::ITEM_DELETE)?;
			// A removal event names the uuid whatever the cache made of it, so an undecodable record
			// goes with it; otherwise it would stand for an item that is gone until the next resync.
			let mut delete_undecodable_stmt =
				transaction.prepare_cached(statements::UNDECODABLE_DELETE)?;
			for uuid in chunk {
				item::delete_item_with_stmt(uuid, &mut delete_item_stmt)?;
				item::delete_item_with_stmt(uuid, &mut delete_undecodable_stmt)?;
			}
			Ok(())
		})
	}

	/// Replace `root`'s undecodable records with the ones its fresh listing produced.
	pub(crate) fn replace_undecodable(
		&mut self,
		root: Uuid,
		items: &[UndecodableItem],
	) -> rusqlite::Result<()> {
		self.db
			.execute(statements::UNDECODABLE_CLEAR_ROOT, rusqlite::params![root])?;
		let mut stmt = self.db.prepare_cached(statements::UNDECODABLE_INSERT)?;
		for item in items {
			stmt.execute(rusqlite::params![
				root,
				item.uuid,
				item.parent,
				item.stable_uuid
			])?;
		}
		Ok(())
	}

	/// The cached uuid(s) currently filed under a file lineage's whole-life id. Normally one row;
	/// two while a versioning-disabled edit's `fileTrash`/`fileNew` pair is half-applied. Empty when
	/// the lineage is not cached at all.
	pub(crate) fn uuids_of_stable(&self, stable_uuid: StableUuid) -> rusqlite::Result<Vec<Uuid>> {
		let mut stmt = self.db.prepare_cached(statements::FILE_UUIDS_OF_STABLE)?;
		let rows = stmt.query_map(rusqlite::params![stable_uuid], |row| row.get(ITEMS_UUID))?;
		rows.collect()
	}

	/// The whole-life id of the cached file `uuid`, or `None` when it is not cached (or is a dir).
	/// The reverse of [`uuids_of_stable`](Self::uuids_of_stable) — the uuid-only events
	/// (`Removed`/`Archived`/`MetadataChanged`) carry no stable id, so this is how they resolve to a
	/// file sync root.
	pub(crate) fn stable_of_uuid(&self, uuid: Uuid) -> rusqlite::Result<Option<StableUuid>> {
		self.db
			.query_row(
				statements::FILE_STABLE_OF_UUID,
				rusqlite::params![uuid],
				|row| row.get(FILES_STABLE_UUID),
			)
			.optional()
	}

	/// Apply an edit's identity change to a cached file: `old` is superseded by `new`, same file.
	/// The successor's own record arrives as a SEPARATE `fileNew` whose order against the
	/// `fileTrash`/`fileArchived` is not guaranteed, so both orders are handled here:
	///
	/// - successor not cached yet (trash first) → re-file the existing row under `new` IN PLACE, so
	///   the tracked identity survives without a delete + re-create. The row's CONTENT is still the
	///   predecessor's, so it is marked `superseded` until the paired `fileNew` (or any other
	///   upsert) replaces it — see `files.superseded` in `raw/init.sql`;
	/// - successor already cached (`fileNew` first) → the fresh row is the identity; drop the
	///   superseded one (`items.uuid` is UNIQUE, so an in-place rename would collide anyway).
	///
	/// Idempotent either way: a replayed event finds `old` already gone and updates/deletes nothing.
	pub(crate) fn supersede_file_uuid(&mut self, old: Uuid, new: Uuid) -> rusqlite::Result<()> {
		let successor_cached = self
			.db
			.query_row(
				statements::FILE_STABLE_OF_UUID,
				rusqlite::params![new],
				|_| Ok(()),
			)
			.optional()?
			.is_some();
		if successor_cached {
			self.delete_items(std::iter::once(old))
		} else {
			self.db
				.execute(statements::ITEM_UPDATE_UUID, rusqlite::params![old, new])?;
			self.db
				.execute(statements::FILE_MARK_SUPERSEDED, rusqlite::params![new])?;
			Ok(())
		}
	}

	/// Wipe every non-root item (cascading to `dirs`/`files` via FK + trigger). The account-root item,
	/// the `events` store, and the `cache_meta` watermark are intentionally left intact — so the caller
	/// is responsible for scheduling a resync to re-converge the now-empty item cache. No sync root is
	/// held whole or converged afterwards, so the listed-roots and converged-roots records are cleared
	/// first.
	pub(crate) fn delete_all_non_root(&mut self) -> rusqlite::Result<()> {
		event::forget_listed_roots_on(&self.db)?;
		event::reset_converged_roots_on(&self.db)?;
		self.db.execute(statements::ITEM_DELETE_ALL_NON_ROOT, [])?;
		self.db.execute(statements::UNDECODABLE_DELETE_ALL, [])?;
		Ok(())
	}

	/// KNOWN LIMITATION: this patches the metadata columns but does NOT recompute `items.content_hash`,
	/// which then goes stale relative to the new name/size/etc. A later resync therefore emits ONE
	/// spurious `Changed` for this item (the listing's fingerprint differs from the stale hash); applying
	/// it re-upserts the row and refreshes the hash, so the cache self-heals after that single resync. We
	/// accept this bounded churn rather than reconstruct the full `CacheableFile` here just to recompute
	/// the fingerprint — that reconstruction is exactly what the fingerprint column exists to avoid.
	pub(crate) fn update_file_meta(
		&mut self,
		uuid: Uuid,
		meta: &DecryptedFileMeta<'_>,
	) -> rusqlite::Result<()> {
		self.db.execute(
			statements::FILE_UPDATE_META,
			rusqlite::params![
				meta.size,
				meta.name,
				meta.mime,
				meta.key.to_str().as_ref(),
				meta.key.version() as i8,
				meta.created.map(|c| c.timestamp_millis()),
				meta.last_modified.timestamp_millis(),
				meta.hash
					.as_ref()
					.map(|h| h.as_sized_str().to_str())
					.as_deref(),
				uuid,
			],
		)?;
		Ok(())
	}

	/// Like [`update_file_meta`](Self::update_file_meta), this patches `name`/`created` without
	/// refreshing `items.content_hash` (both fields participate in the dir fingerprint), so a later
	/// resync emits one self-healing `Changed`. Bounded churn, accepted for the same reason.
	pub(crate) fn update_dir_name(
		&mut self,
		uuid: Uuid,
		meta: &DecryptedDirectoryMeta<'_>,
	) -> rusqlite::Result<()> {
		self.db.execute(
			statements::DIR_UPDATE_NAME,
			rusqlite::params![meta.name, meta.created.map(|c| c.timestamp_millis()), uuid],
		)?;
		Ok(())
	}

	pub(crate) fn update_dir_color(
		&mut self,
		uuid: Uuid,
		color: &DirColor<'_>,
	) -> rusqlite::Result<()> {
		self.db.execute(
			statements::DIR_UPDATE_COLOR,
			rusqlite::params![color.as_ref(), uuid],
		)?;
		Ok(())
	}

	pub(crate) fn init_db(&mut self) -> rusqlite::Result<()> {
		// These settings are PER-CONNECTION (not persisted in the DB file), so they must be applied on
		// EVERY open — before the version check below, which early-returns on a matching reopen without
		// running `INIT`. `foreign_keys` + `recursive_triggers` are what make the cascade-on-delete
		// trigger recurse through a whole subtree (and the `files`/`dirs` FK cascades fire); skipping them
		// on a reopen would silently leave the cascade non-recursive after a restart. `busy_timeout`
		// retries a transient `SQLITE_BUSY` instead of surfacing it as a mis-quarantined poison event
		// in the drain. The journal mode is set after the version check, on every open too.
		//
		// `synchronous=NORMAL` is the canonical WAL pairing (fsync per checkpoint, not per
		// commit — the bundled SQLite defaults to FULL, which dominated bulk-apply cost). Safe
		// here: WAL guarantees the DB stays CONSISTENT across power loss either way, and since
		// the watermark/needs_resync commit only after the rows they describe, rolling back to
		// an earlier consistent state just re-applies or re-lists — the cache is
		// server-reconstructible by design. With the web's rollback journal it skips the sync of
		// the journal's header, so a power loss mid-commit can lose more than that commit, which
		// the same argument covers. The memory bounds are `bound_memory`'s.
		self.db
			.busy_timeout(std::time::Duration::from_millis(5000))?;
		self.db.execute_batch(
			"PRAGMA foreign_keys = ON; PRAGMA recursive_triggers = ON; PRAGMA synchronous = NORMAL;",
		)?;
		bound_memory(&self.db)?;
		// Per connection too, here and in `open_read_connection`: the drain's batch, the resync's
		// pages and the search windows bind a `LIMIT` or a key, and would otherwise be prepared
		// again on every call. No bound value can choose a better plan on this DB: it is never
		// `ANALYZE`d, its partial indexes' conditions are literals in the statements that use them
		// (`resync_stage_dirs`'s `type = 1`) or follow from an equality whatever its value
		// (`idx_events_unique_id`'s `drive_message_id IS NOT NULL`), and search matches names with
		// `filen_name_matches`, never a `LIKE` or `GLOB`.
		keep_plans_across_bindings(&self.db)?;

		let version: i64 = self.db.query_one(statements::GET_USER_VERSION, (), |row| {
			row.get(PRAGMA_USER_VERSION)
		})?;

		if version != statements::SQL_USER_VERSION {
			// The page size is the file's, and a DB that has pages keeps it until a `VACUUM`
			// rebuilds it, which it does not do in WAL mode. Leaving WAL first (the WAL is
			// checkpointed into the file as it goes) lets the `VACUUM` below rebuild a DB of an
			// older version with `PAGE_SIZE` pages; a new, empty file takes it as it is created.
			let journal_mode: String =
				self.db
					.query_one("PRAGMA journal_mode = DELETE;", (), |row| {
						row.get(PRAGMA_JOURNAL_MODE)
					})?;
			// SQLite keeps WAL, and says so, while another connection has the DB open. The DB
			// then works as before but keeps its page size, and once stamped with this version it
			// is not rebuilt again.
			if journal_mode == "wal" {
				tracing::warn!(
					"cache: could not leave WAL before rebuilding the DB, so it keeps its page size \
					 instead of {PAGE_SIZE} bytes"
				);
			}
			// The `auto_vacuum` mode is the file's too, and the same `VACUUM` applies it.
			self.db.execute_batch(&format!(
				"PRAGMA page_size = {PAGE_SIZE}; PRAGMA auto_vacuum = {AUTO_VACUUM_INCREMENTAL};"
			))?;
			self.db
				.set_db_config(DbConfig::SQLITE_DBCONFIG_RESET_DATABASE, true)?;
			self.db.execute(VACUUM, [])?;
			self.db
				.set_db_config(DbConfig::SQLITE_DBCONFIG_RESET_DATABASE, false)?;
			// SQLite turns a negative `cache_size` into a number of pages by the page size of the
			// moment, and keeps that number when the page size changes, so after the `VACUUM` this
			// connection's cache held `PAGE_CACHE_KIB` worth of the old, smaller pages, each now
			// `PAGE_SIZE` bytes: twice the bound on the web and four times on native, for as long as
			// the connection lives. Setting it again counts in `PAGE_SIZE` pages.
			bound_memory(&self.db)?;

			self.db.execute_batch(statements::INIT)?;
			self.db
				.execute_batch(statements::SECONDARY_INDEXES_CREATE)?;

			self.db.execute(statements::SET_USER_VERSION, [])?;

			// Propagate a root-insert failure instead of panicking — `init_db` already returns
			// `rusqlite::Result`, so a SQLite error surfaces to the caller (`CacheState::new`/test
			// ctors).
			root::insert_root(self.root_uuid, &mut self.db)?;
		}
		// WAL on native. It persists in the file header, so setting it again on a reopen does
		// nothing; setting it on every open, after the reset above (which leaves it), rather than in
		// `INIT` is what lets it depend on the target. The web's OPFS pool has no shared memory, so
		// WAL cannot work there and the DB keeps SQLite's default rollback journal, a second file in
		// the pool.
		#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
		self.db.execute_batch("PRAGMA journal_mode = WAL;")?;
		// Read back, not assumed from the rebuild: a DB left at another mode would keep for good
		// every page a resync that skips its stage's deletes added.
		let auto_vacuum: i64 = self.db.query_one(statements::GET_AUTO_VACUUM, (), |row| {
			row.get(PRAGMA_AUTO_VACUUM)
		})?;
		self.stage_release = if auto_vacuum == AUTO_VACUUM_INCREMENTAL {
			StageRelease::Vacuum
		} else {
			StageRelease::PerRow
		};

		// Cache the lone account-root rowid (fixed for the DB's lifetime — set once at bootstrap and
		// never reassigned) so the bulk upsert binds it directly rather than re-deriving it via a
		// `roots` subquery on every row. Set on BOTH paths: a fresh init just created it, a
		// version-matching reopen already has it.
		self.root_id = self
			.db
			.query_one(statements::SELECT_ROOT_ID, (), |row| row.get(ITEMS_ID))?;
		// A worker starting on this DB converged nothing yet: the drive may have moved on while no
		// worker listened, and each root converges again once it is registered.
		event::reset_converged_roots_on(&self.db)?;
		// A resync that never committed left its stage behind: nothing reads it again.
		self.drop_resync_stage()?;
		// A first resync of an empty cache that stopped before it built the secondary indexes left
		// them missing. Not fatal: the cache answers without them, only slower, and each resync
		// builds them before it lists.
		if let Err(e) = self.ensure_secondary_indexes() {
			tracing::warn!(
				"cache: could not build the missing secondary indexes (the next resync builds them): \
				 {e}"
			);
		}
		Ok(())
	}

	/// How many rows `items` holds, counting at most `up_to`.
	pub(crate) fn item_count_up_to(&self, up_to: usize) -> rusqlite::Result<usize> {
		let count: i64 = self.db.query_one(
			statements::ITEM_COUNT_UP_TO,
			rusqlite::params![i64::try_from(up_to).unwrap_or(i64::MAX)],
			|row| row.get(COUNT),
		)?;
		// Never negative, and never more than `up_to`.
		Ok(usize::try_from(count).unwrap_or(up_to))
	}

	/// Drop the secondary indexes of `items` and `files` (`raw/secondary_indexes.sql`), for a
	/// first resync of an empty cache that builds them once its creates are applied. Both or
	/// neither: a failed drop leaves no index missing for the apply's error path to build.
	pub(crate) fn drop_secondary_indexes(&self) -> rusqlite::Result<()> {
		let transaction = self.db.unchecked_transaction()?;
		transaction.execute_batch(statements::SECONDARY_INDEXES_DROP)?;
		transaction.commit()
	}

	/// Create the secondary indexes of `items` and `files` (`raw/secondary_indexes.sql`) if either
	/// is missing. Outside a transaction: TEMP is set to a file for the build and set back after it,
	/// which SQLite refuses inside one, and which drops every TEMP table of the connection (the
	/// eviction's is created again whenever it is used).
	///
	/// The build sorts every row of `items` and `files`. With TEMP in memory, as on the web, that
	/// sort grows with the drive, and wasm memory never shrinks; in a file it holds this
	/// connection's page cache and spills the rest to temp files. In Chromium, building both after
	/// an 800k-item first resync's creates took 2.2 s, with a 16.3 MiB temp file in the OPFS pool.
	/// On Android the bundled SQLite keeps TEMP in memory whatever this says (see [`TEMP_STORE`]).
	pub(crate) fn ensure_secondary_indexes(&self) -> rusqlite::Result<()> {
		let present: i64 = self
			.db
			.query_one(statements::SECONDARY_INDEXES_COUNT, (), |row| {
				row.get(COUNT)
			})?;
		if present == statements::SECONDARY_INDEXES {
			return Ok(());
		}
		let temp_store: i64 = self.db.query_one(statements::GET_TEMP_STORE, (), |row| {
			row.get(PRAGMA_TEMP_STORE)
		})?;
		if temp_store == TEMP_STORE_FILE {
			return self.db.execute_batch(statements::SECONDARY_INDEXES_CREATE);
		}
		self.db
			.execute_batch(&format!("PRAGMA temp_store = {TEMP_STORE_FILE};"))?;
		let built = self.db.execute_batch(statements::SECONDARY_INDEXES_CREATE);
		let restored = self
			.db
			.execute_batch(&format!("PRAGMA temp_store = {temp_store};"));
		if let (Err(_), Err(e)) = (&built, &restored) {
			tracing::warn!(
				"cache: could not set TEMP storage back after a failed index build: {e}"
			);
		}
		built.and(restored)
	}

	/// Return up to `pages` of the DB's free pages to the file system, in one transaction, and how
	/// many it returned: fewer than `pages` once none is left. A no-op on a DB that is not
	/// [`StageRelease::Vacuum`].
	pub(crate) fn return_free_pages(&self, pages: NonZeroU32) -> rusqlite::Result<u32> {
		let transaction = self.db.unchecked_transaction()?;
		let mut returned = 0_u32;
		{
			let mut statement =
				transaction.prepare_cached(&format!("PRAGMA incremental_vacuum({pages});"))?;
			// The pragma returns one row for each page it returns, and returns the next only when
			// stepped again: run once, it returns one.
			let mut rows = statement.query(())?;
			while rows.next()?.is_some() {
				returned = returned.saturating_add(1);
			}
		}
		transaction.commit()?;
		Ok(returned)
	}
}

#[cfg(test)]
mod tests;
