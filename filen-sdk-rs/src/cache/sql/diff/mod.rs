//! Resync diff. The worker lists each sync root's remote subtree under the drive lock and stages it
//! a batch at a time into `resync_listing` (`raw/resync_stage_reset.sql`): each item's
//! `(uuid, parent, type, content_hash)` projection under its root (the anchor), appended in listing
//! order, plus its [`CacheableDir`]/[`CacheableFile`] record, appended to `resync_record`. No
//! listing is held in memory whole: the stage lives in the DB file, and memory per resync grows
//! with a listing batch, not with the drive.
//!
//! Once every root is listed, the listing is keyed by root and uuid into `resync_stage`
//! ([`CacheState::key_resync_stage`]), and the diff queries (creates and moves / deletes / content changes) compare
//! each root's stage against the cached `items` and record what they find in `resync_plan`, without
//! payloads. Every root's diff runs before any apply, so no root is diffed against a cache another
//! root's apply already changed, and an item one root no longer lists is deleted only when no root
//! lists it. The apply then reads each root's plan in apply order a chunk at a time, every root's
//! creates and moves before any root's deletes ([`PlanPass`]), joined to the staged records, and
//! emits the synthetic events onto the same apply rail live socket events take, so convergence
//! reuses the apply and dispatch machinery instead of mutating `items` directly.
//!
//! The staged `content_hash` is the same `content_fingerprint()` written to `items.content_hash`, so
//! the content-change query is a direct hash comparison rather than a field-by-field one.

use std::num::NonZeroU32;

use rusqlite::{CachedStatement, Connection, OptionalExtension, params};
use uuid::Uuid;

use crate::fs::{dir::cache::CacheableDir, file::cache::CacheableFile};

use super::{
	columns::{
		COUNT, EVENTS_PAYLOAD, EVENTS_SEQ, ITEMS_CONTENT_HASH, ITEMS_PARENT, ITEMS_TYPE,
		ITEMS_UUID, RESYNC_LISTING_ANCHOR, RESYNC_LISTING_RUN, RESYNC_PLAN_DEPTH, RESYNC_PLAN_KIND,
		RESYNC_PLAN_PHASE, RESYNC_STAGE_RECORD,
	},
	item::ItemType,
	statements,
};
use crate::cache::{
	CacheError, CacheState,
	state::{CacheEvent, CacheEventType, DirEvent, FileEvent},
};

/// Most rows of one root's listing [`key_stage`] sorts at once. The sort runs in memory on the web
/// (TEMP is in memory there, `cache/sql/mod.rs`), and wasm memory never shrinks, so this bounds
/// what keying can add to the heap, at about 100 bytes a row. A run holds about a sixteenth of its
/// root's listing ([`listing_run`]), so a listing of up to about 250k items keys each run in one
/// sort, and a larger one in a few. In Chromium, keying an 800k-item listing (runs of about 50k
/// rows) took the heap's live bytes 8.8-9.0 MiB above what they were before in 2.1-2.7 s with
/// 65,536 rows a sort, and 5.1-5.2 MiB above in 5.9-6.2 s with 16,384.
const STAGE_KEY_CHUNK_ROWS: NonZeroU32 = NonZeroU32::new(16_384).unwrap();

/// The run of its root's listing an item is appended to: its uuid's top four bits, so that a batch
/// appends to 16 places in `resync_listing` and each run covers one slice of the stage's key.
fn listing_run(uuid: Uuid) -> u8 {
	uuid.as_bytes()[0] >> 4
}

/// The depth the plan gives an item on no path from its root (see `diff_creates_and_moves.sql`):
/// past any real depth, so it applies last.
const UNREACHABLE_DEPTH: i64 = i64::MAX;

/// Which upsert-shaped synthetic to emit for a listed item that differs from the cache. All three
/// resolve to the same `items` upsert at apply time (so they converge identically); the distinction is
/// kept because it is semantically correct and the per-root dispatch reports the right kind of change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UpsertKind {
	New,
	Move,
	Changed,
}

/// The synthetic event a plan row builds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PlanKind {
	Upsert(UpsertKind),
	Removed,
}

impl PlanKind {
	const ALL: [Self; 4] = [
		Self::Upsert(UpsertKind::New),
		Self::Upsert(UpsertKind::Move),
		Self::Removed,
		Self::Upsert(UpsertKind::Changed),
	];

	/// What `resync_plan.kind` stores for it. The values order the rows of one phase and depth (a
	/// create before a move), as the diff ordered them before it was staged.
	fn stored(self) -> i8 {
		match self {
			Self::Upsert(UpsertKind::New) => 0,
			Self::Upsert(UpsertKind::Move) => 1,
			Self::Removed => 2,
			Self::Upsert(UpsertKind::Changed) => 3,
		}
	}

	fn from_stored(kind: i64) -> Option<Self> {
		Self::ALL
			.into_iter()
			.find(|known| i64::from(known.stored()) == kind)
	}
}

/// Where a chunked read of one root's plan stands: the order key of the last row it returned
/// (`resync_plan`'s `(phase, depth, kind, seq)`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PlanCursor {
	phase: i64,
	depth: i64,
	kind: i64,
	seq: i64,
}

impl PlanCursor {
	/// Before the first row of any plan.
	const START: Self = Self {
		phase: i64::MIN,
		depth: i64::MIN,
		kind: i64::MIN,
		seq: i64::MIN,
	};
}

/// The `resync_plan.phase` of the creates and moves (`diff_creates_and_moves.sql`); the deletes and
/// the content changes come after it.
const CREATES_AND_MOVES_PHASE: i64 = 0;

/// A part of a root's plan the apply reads on its own. Every root's creates and moves land before
/// any root's deletes: an item can move from one sync root into another, out of a dir the root it
/// left deletes in the same resync, and that dir's cascade must find it gone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PlanPass {
	CreatesAndMoves,
	DeletesAndChanges,
}

impl PlanPass {
	/// The passes, in apply order. The apply runs them one at a time, the secondary indexes built
	/// in between when it deferred them (`SecondaryIndexes` in `state/mod.rs`).
	#[cfg(test)]
	pub(crate) const ALL: [Self; 2] = [Self::CreatesAndMoves, Self::DeletesAndChanges];

	/// Before the pass's first row.
	pub(crate) fn start(self) -> PlanCursor {
		match self {
			Self::CreatesAndMoves => PlanCursor::START,
			Self::DeletesAndChanges => PlanCursor {
				phase: CREATES_AND_MOVES_PHASE,
				depth: i64::MAX,
				kind: i64::MAX,
				seq: i64::MAX,
			},
		}
	}

	/// The pass's last phase.
	fn last_phase(self) -> i64 {
		match self {
			Self::CreatesAndMoves => CREATES_AND_MOVES_PHASE,
			Self::DeletesAndChanges => i64::MAX,
		}
	}
}

/// One chunk of a root's plan, as the apply takes it.
pub(crate) struct PlanChunk {
	/// The chunk's synthetic events, in apply order.
	pub(crate) events: Vec<CacheEvent<'static>>,
	/// The items whose staged records the events carry, to be dropped from the stage once the chunk
	/// is applied.
	pub(crate) staged: Vec<StagedRecord>,
	/// The order key of the chunk's last row; `None` when no row was left to read.
	pub(crate) last: Option<PlanCursor>,
}

/// A staged item an applied chunk consumed: its stage key under the chunk's root, and its record's
/// rowid in `resync_record`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct StagedRecord {
	pub(crate) uuid: Uuid,
	pub(crate) record: i64,
}

/// A listed item ready to stage: its diff projection and its cacheable record.
pub(crate) struct StagedItem {
	uuid: Uuid,
	parent: Uuid,
	item_type: ItemType,
	content_hash: [u8; 32],
	/// The rkyv archive of its [`CacheableDir`]/[`CacheableFile`].
	payload: Vec<u8>,
}

impl StagedItem {
	pub(crate) fn dir(dir: &CacheableDir<'_>) -> Result<Self, rkyv::rancor::Error> {
		Ok(Self {
			uuid: dir.uuid,
			parent: dir.parent,
			item_type: ItemType::Dir,
			content_hash: dir.content_fingerprint(),
			payload: rkyv::to_bytes::<rkyv::rancor::Error>(dir)?.to_vec(),
		})
	}

	pub(crate) fn file(file: &CacheableFile<'_>) -> Result<Self, rkyv::rancor::Error> {
		Ok(Self {
			uuid: file.uuid,
			parent: file.parent,
			item_type: ItemType::File,
			content_hash: file.content_fingerprint(),
			payload: rkyv::to_bytes::<rkyv::rancor::Error>(file)?.to_vec(),
		})
	}
}

/// Stage `items` under `anchor` in one transaction, after dropping what was staged for `anchor`
/// before when `replace` is set (a listing attempt that starts over, or one that failed). They are
/// appended to the listing in their order; [`CacheState::key_resync_stage`] keys it for the diff
/// once every root is listed.
///
/// An item whose `(parent, type, content_hash)` equals its cached row is staged without its record:
/// the diff selects only items that differ from the cache, so it never needs one. That holds only
/// while the cache does not change under the item before the diff, and the one write in between
/// that could make it select one is the materialization of a sync root's own node, so a uuid in
/// `sync_roots` always keeps its record. Anything else is caught when the diff runs (see
/// [`CacheState::first_unstaged_upsert`]).
///
/// Synchronous on purpose: the worker serves read tasks between the listing's batches, and none
/// may run inside this transaction.
pub(crate) fn write_stage(
	db: &Connection,
	anchor: Uuid,
	replace: bool,
	items: &[StagedItem],
	sync_roots: &[Uuid],
) -> rusqlite::Result<()> {
	let transaction = db.unchecked_transaction()?;
	if replace {
		clear_stage(&transaction, anchor)?;
	}
	{
		let mut cached = transaction.prepare_cached(statements::RESYNC_STAGE_CACHED)?;
		let mut insert_record = transaction.prepare_cached(statements::RESYNC_RECORD_INSERT)?;
		let mut insert = transaction.prepare_cached(statements::RESYNC_LISTING_INSERT)?;
		for item in items {
			let unchanged = !sync_roots.contains(&item.uuid) && matches_cached(&mut cached, item)?;
			let record = if unchanged {
				None
			} else {
				Some(insert_record.insert(params![item.payload.as_slice()])?)
			};
			insert.execute(params![
				anchor,
				listing_run(item.uuid),
				item.uuid,
				item.parent,
				item.item_type as i8,
				item.content_hash.as_slice(),
				record
			])?;
		}
	}
	transaction.commit()
}

/// Drop what is staged for `anchor`, keyed or not, its records first, while the stage still names
/// them.
fn clear_stage(db: &Connection, anchor: Uuid) -> rusqlite::Result<()> {
	db.execute(statements::RESYNC_RECORD_CLEAR_ROOT, params![anchor])?;
	db.execute(statements::RESYNC_LISTING_CLEAR_ROOT, params![anchor])?;
	db.execute(statements::RESYNC_STAGE_CLEAR_ROOT, params![anchor])?;
	Ok(())
}

/// Key what is in the listing into the stage, in one transaction, and empty the listing: each run in
/// key order, so the stage is written at its end, and each in sorts of at most `chunk_rows` rows
/// (see [`STAGE_KEY_CHUNK_ROWS`]). A uuid listed twice under one root keeps its last row, and a row
/// already keyed is replaced, as a later stage write replaced it before.
fn key_stage(db: &Connection, chunk_rows: NonZeroU32) -> rusqlite::Result<()> {
	// Before every (uuid, seq) of a run: `seq` starts at 1.
	const RUN_START: (Uuid, i64) = (Uuid::nil(), 0);
	// After every (uuid, seq) of a run.
	const RUN_END: (Uuid, i64) = (Uuid::max(), i64::MAX);
	let chunk_rows = i64::from(chunk_rows.get());
	let transaction = db.unchecked_transaction()?;
	{
		let mut next_run = transaction.prepare_cached(statements::RESYNC_LISTING_NEXT_RUN)?;
		let mut run_end = transaction.prepare_cached(statements::RESYNC_LISTING_RUN_END)?;
		let mut bound = transaction.prepare_cached(statements::RESYNC_STAGE_KEY_BOUND)?;
		let mut key = transaction.prepare_cached(statements::RESYNC_STAGE_KEY)?;
		// Before every (anchor, bucket): a bucket is at least 0.
		let mut run: (Uuid, i64) = (Uuid::nil(), -1);
		while let Some(next) = next_run
			.query_row(params![run.0, run.1], |row| {
				Ok((
					row.get(RESYNC_LISTING_ANCHOR)?,
					row.get(RESYNC_LISTING_RUN)?,
				))
			})
			.optional()?
		{
			run = next;
			let (anchor, bucket) = run;
			let rows: Option<i64> =
				run_end.query_row(params![anchor, bucket], |row| row.get(EVENTS_SEQ))?;
			let mut after = RUN_START;
			loop {
				// A run no longer than a chunk sorts whole, without the scan that finds the bound.
				let upto = if rows.is_none_or(|rows| rows <= chunk_rows) {
					None
				} else {
					bound
						.query_row(
							params![anchor, bucket, after.0, after.1, chunk_rows],
							|row| Ok((row.get(ITEMS_UUID)?, row.get(EVENTS_SEQ)?)),
						)
						.optional()?
				};
				let (end_uuid, end_seq) = upto.unwrap_or(RUN_END);
				key.execute(params![anchor, bucket, after.0, after.1, end_uuid, end_seq])?;
				match upto {
					Some(upto) => after = upto,
					None => break,
				}
			}
		}
	}
	transaction.execute(statements::RESYNC_LISTING_CLEAR, [])?;
	transaction.commit()
}

/// Whether `item`'s projection equals its cached row.
fn matches_cached(cached: &mut CachedStatement<'_>, item: &StagedItem) -> rusqlite::Result<bool> {
	let row = cached
		.query_row(params![item.uuid], |row| {
			Ok((
				row.get::<_, Option<Uuid>>(ITEMS_PARENT)?,
				row.get::<_, i8>(ITEMS_TYPE)?,
				row.get::<_, Option<Vec<u8>>>(ITEMS_CONTENT_HASH)?,
			))
		})
		.optional()?;
	Ok(row.is_some_and(|(parent, item_type, content_hash)| {
		parent == Some(item.parent)
			&& item_type == item.item_type as i8
			&& content_hash.as_deref() == Some(item.content_hash.as_slice())
	}))
}

/// Whether a plan row of `item_type` is a dir (`Some(true)`) or a file (`Some(false)`). `None` for
/// a row of an unexpected type (the diff never plans type 0, the root), which is logged.
fn planned_is_dir(uuid: Uuid, item_type: i8) -> Option<bool> {
	if item_type == ItemType::Dir as i8 {
		Some(true)
	} else if item_type == ItemType::File as i8 {
		Some(false)
	} else {
		tracing::error!("resync: unexpected item type {item_type} for {uuid}; skipping it");
		None
	}
}

/// The synthetic event for a planned delete.
fn removed_event(uuid: Uuid, is_dir: bool) -> CacheEvent<'static> {
	let event = if is_dir {
		CacheEventType::Dir(DirEvent::Removed(uuid))
	} else {
		CacheEventType::File(FileEvent::Removed(uuid))
	};
	CacheEvent { id: None, event }
}

/// The synthetic event for a planned upsert, decoded from its staged record (`payload`).
fn upsert_event(
	is_dir: bool,
	upsert: UpsertKind,
	payload: &[u8],
) -> Result<CacheEvent<'static>, rkyv::rancor::Error> {
	let event = if is_dir {
		let dir = rkyv::from_bytes::<CacheableDir<'static>, rkyv::rancor::Error>(payload)?;
		CacheEventType::Dir(match upsert {
			UpsertKind::New => DirEvent::New(dir),
			UpsertKind::Move => DirEvent::Move(dir),
			UpsertKind::Changed => DirEvent::Changed(dir),
		})
	} else {
		let file = rkyv::from_bytes::<CacheableFile<'static>, rkyv::rancor::Error>(payload)?;
		CacheEventType::File(match upsert {
			UpsertKind::New => FileEvent::New(file),
			UpsertKind::Move => FileEvent::Move(file),
			UpsertKind::Changed => FileEvent::Changed(file),
		})
	};
	Ok(CacheEvent { id: None, event })
}

/// The error for the staged record of `uuid`, read from the column `payload_column`, that did not
/// decode.
fn undecodable_error(uuid: Uuid, payload_column: usize, e: rkyv::rancor::Error) -> CacheError {
	CacheError::db(
		rusqlite::Error::FromSqlConversionFailure(
			payload_column,
			rusqlite::types::Type::Blob,
			Box::new(e),
		),
		format!("resync: decoding the staged record of {uuid}"),
	)
}

/// A planned upsert of a chunk, whose staged record the chunk reads once its plan rows are read
/// (see [`CacheState::read_plan_chunk`]).
struct RecordRead {
	/// The record's rowid in `resync_record`.
	record: i64,
	/// Where its event goes among the chunk's events, in apply order.
	slot: u32,
	upsert: UpsertKind,
	is_dir: bool,
}

/// Put `items` in the order `slots` gives, in place: `slots[k]` is where `items[k]` goes, and
/// `slots` holds each of `0..items.len()` once. Each swap puts one item where it goes, so this takes
/// fewer swaps than there are items, and no second vector.
fn put_in_slot_order<T>(items: &mut [T], slots: &mut [u32]) {
	for k in 0..items.len() {
		while let Some(&slot) = slots.get(k)
			&& slot as usize != k
		{
			items.swap(k, slot as usize);
			slots.swap(k, slot as usize);
		}
	}
}

/// Where `record` sits in `resync_stage` (`raw/resync_stage_reset.sql`).
const STAGE_RECORD_COLUMN: usize = 5;

/// The error for a planned upsert of `uuid` whose item was staged without its record (see
/// [`write_stage`]), as [`CacheState::first_unstaged_upsert`] finds it.
pub(crate) fn unstaged_upsert_error(uuid: Uuid) -> CacheError {
	unstaged_error(uuid, STAGE_RECORD_COLUMN)
}

/// The error for a planned upsert whose item was staged without its record (see [`write_stage`]).
/// `payload_column` is the index of the column that read NULL.
fn unstaged_error(uuid: Uuid, payload_column: usize) -> CacheError {
	CacheError::db(
		rusqlite::Error::InvalidColumnType(
			payload_column,
			EVENTS_PAYLOAD.to_string(),
			rusqlite::types::Type::Null,
		),
		format!(
			"resync: the listing of {uuid} was staged without its record, as it matched the cache, \
			 but the cache changed under it before the diff"
		),
	)
}

impl CacheState {
	/// Create the resync's staging tables if they are missing, and empty them, so each resync starts
	/// from a clean stage.
	pub(crate) fn reset_resync_stage(&self) -> rusqlite::Result<()> {
		self.db.execute_batch(statements::RESYNC_STAGE_RESET)
	}

	/// Key every root's listing into the stage, once every root is listed and before any diff: the
	/// diff and the apply read the stage, which until then holds nothing. A listing staged after
	/// this needs keying again.
	pub(crate) fn key_resync_stage(&self) -> rusqlite::Result<()> {
		key_stage(&self.db, STAGE_KEY_CHUNK_ROWS)
	}

	/// Drop the resync's staging tables: once a resync committed, and when the DB opens (what a
	/// resync that never committed left).
	pub(crate) fn drop_resync_stage(&self) -> rusqlite::Result<()> {
		self.db.execute_batch(statements::RESYNC_STAGE_DROP)
	}

	/// Drop what is staged for the root `anchor`: a root that failed or was skipped after it was
	/// listed, which the diff must not see.
	pub(crate) fn clear_resync_stage(&self, anchor: Uuid) -> rusqlite::Result<()> {
		let transaction = self.db.unchecked_transaction()?;
		clear_stage(&transaction, anchor)?;
		transaction.commit()
	}

	/// Diff the root `anchor`'s staged listing against the cache into `resync_plan`, in apply order:
	/// creates/moves (parent-first), THEN deletions, THEN content changes. Returns how many deletions
	/// it planned.
	///
	/// Creates/moves MUST precede deletions: a descendant that moves OUT of a directory deleted in the
	/// same resync would otherwise be cascade-deleted (the cascade trigger removes a deleted dir's
	/// children) before its `Move` re-parents it — losing the subtree and breaking item-id stability.
	/// Re-parenting first leaves the doomed directory childless, so its delete cascades into nothing.
	/// Content changes are same-parent upserts on surviving items, so their position relative to deletes
	/// is irrelevant (the two never touch the same uuid).
	pub(crate) fn plan_resync(&self, anchor: Uuid) -> rusqlite::Result<usize> {
		self.plan_creates_and_moves(anchor)?;
		let removals = self.plan_deletes(anchor)?;
		self.plan_content_changes(anchor)?;
		Ok(removals)
	}

	/// Creates and moves: listed items not cached → `New`; cached under a different parent → `Move`.
	/// Ordered parent-before-child by listed-tree depth, so a child's create never lands before its
	/// parent's create/move.
	fn plan_creates_and_moves(&self, anchor: Uuid) -> rusqlite::Result<()> {
		// The walk's depth bound.
		let staged_dirs: i64 = self
			.db
			.prepare_cached(statements::RESYNC_STAGE_DIR_COUNT)?
			.query_row(params![anchor], |row| row.get(COUNT))?;
		self.db
			.prepare_cached(statements::RESYNC_DEPTH)?
			.execute(params![anchor, staged_dirs])?;
		self.db
			.prepare_cached(statements::DIFF_CREATES_AND_MOVES)?
			.execute(params![
				anchor,
				UNREACHABLE_DEPTH,
				PlanKind::Upsert(UpsertKind::New).stored(),
				PlanKind::Upsert(UpsertKind::Move).stored()
			])?;
		Ok(())
	}

	/// Deletions: cached items under the sync root that are absent from every root's listing →
	/// `Removed`, plus an orphan sweep for items the subtree walk cannot reach. An item that moved
	/// under another root is not removed: that root lists it, and its plan places it. Plans one
	/// `Removed` per vanished row; the cascade trigger makes any redundant child-deletes no-ops.
	/// Returns how many it planned.
	fn plan_deletes(&self, anchor: Uuid) -> rusqlite::Result<usize> {
		let mut removals = self
			.db
			.prepare_cached(statements::DIFF_SUBTREE_ABSENT)?
			.execute(params![anchor, PlanKind::Removed.stored()])?;

		// Orphan sweep ONLY for the account-root resync. A broken-ancestry orphan cannot be attributed
		// to a sync root (its parent chain is gone), so a per-subdir-root resync cannot tell
		// whether an orphan belongs to THIS root or another — deleting it could wipe another root's item.
		// When `anchor` is the account root the whole account is in scope, so an orphan absent from the
		// listing is unambiguously gone. (A live orphan under a subdir root is instead re-created by
		// the creates pass, since the listing carries it with its correct parent.)
		if anchor == self.root_uuid {
			let orphans = self
				.db
				.prepare_cached(statements::DIFF_ORPHANS_ABSENT)?
				.execute(params![anchor, PlanKind::Removed.stored()])?;
			if orphans > 0 {
				tracing::warn!(
					"resync: sweeping {orphans} orphaned cached item(s) (broken ancestry, absent from \
					 listing)"
				);
			}
			removals += orphans;
		}
		Ok(removals)
	}

	/// Content changes: listed items cached at the SAME parent whose fingerprint differs → `Changed`.
	/// Mutually exclusive with the move query, so no item is planned twice.
	fn plan_content_changes(&self, anchor: Uuid) -> rusqlite::Result<()> {
		self.db
			.prepare_cached(statements::DIFF_CONTENT_CHANGES)?
			.execute(params![
				anchor,
				PlanKind::Upsert(UpsertKind::Changed).stored()
			])?;
		Ok(())
	}

	/// A planned upsert of the root `anchor` whose item was staged without its record (see
	/// [`write_stage`]), if there is one: the root cannot be applied this resync.
	pub(crate) fn first_unstaged_upsert(&self, anchor: Uuid) -> rusqlite::Result<Option<Uuid>> {
		self.db
			.prepare_cached(statements::RESYNC_PLAN_UNSTAGED)?
			.query_row(params![anchor], |row| row.get(ITEMS_UUID))
			.optional()
	}

	/// Drop the root `anchor`'s plan, which is not to be applied.
	pub(crate) fn clear_resync_plan(&self, anchor: Uuid) -> rusqlite::Result<()> {
		self.db
			.execute(statements::RESYNC_PLAN_CLEAR_ROOT, params![anchor])?;
		Ok(())
	}

	/// Read up to `limit` planned events of the root `anchor` in `pass` after `after` (from
	/// [`PlanPass::start`]), in apply order.
	///
	/// The plan rows come first, each with the rowid of its staged record, and then the records, in
	/// rowid order, one point read each; their events are put back in apply order in place. The plan
	/// is in apply order and `resync_record` in listing order, so reading each record beside its plan
	/// row read the records' table in no order: once it outgrew the page cache, about one page read
	/// for each row. In rowid order each page is read once. In Chromium, an 800k-item first
	/// resync's apply spent 16.1 s reading its plan instead of 54.1 s (means of four runs each,
	/// measured with the events then sorted by parent, which changes the writes, not these reads).
	pub(crate) fn read_plan_chunk(
		&self,
		anchor: Uuid,
		pass: PlanPass,
		after: PlanCursor,
		limit: usize,
	) -> Result<PlanChunk, Box<CacheError>> {
		let db_err = |e: rusqlite::Error| {
			Box::new(CacheError::db(
				e,
				format!("resync: reading the plan of sync root {anchor}"),
			))
		};
		// A chunk's events are placed by `u32` slots, which keeps a record read at 16 bytes; the
		// apply asks for `CHUNK_SIZE` rows.
		let limit = u32::try_from(limit).unwrap_or(u32::MAX);
		let mut chunk = PlanChunk {
			events: Vec::new(),
			staged: Vec::new(),
			last: None,
		};
		// Where each of `chunk.events` goes, in apply order.
		let mut slots: Vec<u32> = Vec::new();
		let mut reads: Vec<RecordRead> = Vec::new();
		{
			let mut stmt = self
				.db
				.prepare_cached(statements::RESYNC_PLAN_CHUNK)
				.map_err(db_err)?;
			let kind_column = stmt.column_index(RESYNC_PLAN_KIND).map_err(db_err)?;
			let mut rows = stmt
				.query(params![
					anchor,
					after.phase,
					after.depth,
					after.kind,
					after.seq,
					i64::from(limit),
					pass.last_phase()
				])
				.map_err(db_err)?;
			let mut slot = 0_u32;
			while let Some(row) = rows.next().map_err(db_err)? {
				let read = || -> rusqlite::Result<_> {
					Ok((
						PlanCursor {
							phase: row.get(RESYNC_PLAN_PHASE)?,
							depth: row.get(RESYNC_PLAN_DEPTH)?,
							kind: row.get(RESYNC_PLAN_KIND)?,
							seq: row.get(EVENTS_SEQ)?,
						},
						row.get::<_, Uuid>(ITEMS_UUID)?,
						row.get::<_, i8>(ITEMS_TYPE)?,
						row.get::<_, Option<i64>>(RESYNC_STAGE_RECORD)?,
					))
				};
				let (cursor, uuid, item_type, record) = read().map_err(db_err)?;
				chunk.last = Some(cursor);
				let kind = PlanKind::from_stored(cursor.kind).ok_or_else(|| {
					db_err(rusqlite::Error::IntegralValueOutOfRange(
						kind_column,
						cursor.kind,
					))
				})?;
				let Some(is_dir) = planned_is_dir(uuid, item_type) else {
					continue;
				};
				match kind {
					PlanKind::Removed => {
						chunk.events.push(removed_event(uuid, is_dir));
						slots.push(slot);
					}
					PlanKind::Upsert(upsert) => {
						let record = record.ok_or_else(|| Box::new(unstaged_upsert_error(uuid)))?;
						chunk.staged.push(StagedRecord { uuid, record });
						reads.push(RecordRead {
							record,
							slot,
							upsert,
							is_dir,
						});
					}
				}
				// No more rows than `limit`, a `u32`, so this never saturates.
				slot = slot.saturating_add(1);
			}
		}
		reads.sort_unstable_by_key(|read| read.record);
		let mut payloads = self
			.db
			.prepare_cached(statements::RESYNC_RECORD_PAYLOAD)
			.map_err(db_err)?;
		let payload_column = payloads.column_index(EVENTS_PAYLOAD).map_err(db_err)?;
		chunk.events.reserve_exact(reads.len());
		slots.reserve_exact(reads.len());
		for read in reads {
			let payload: Option<Vec<u8>> = payloads
				.query_row(params![read.record], |row| row.get(EVENTS_PAYLOAD))
				.optional()
				.map_err(db_err)?;
			// The uuid only names the item in an error: the record carries it.
			let uuid = || {
				chunk
					.staged
					.iter()
					.find(|staged| staged.record == read.record)
					.map(|staged| staged.uuid)
					.expect("every record read has its staged item (should be impossible)")
			};
			let payload =
				payload.ok_or_else(|| Box::new(unstaged_error(uuid(), payload_column)))?;
			let event = upsert_event(read.is_dir, read.upsert, &payload)
				.map_err(|e| Box::new(undecodable_error(uuid(), payload_column, e)))?;
			chunk.events.push(event);
			slots.push(read.slot);
		}
		put_in_slot_order(&mut chunk.events, &mut slots);
		Ok(chunk)
	}

	/// Drop the staged records of the root `anchor` that an applied chunk consumed, inside the chunk's
	/// transaction, so the stage gives its pages back to the items the apply writes.
	pub(crate) fn drop_staged(
		&self,
		anchor: Uuid,
		staged: &[StagedRecord],
	) -> rusqlite::Result<()> {
		let mut record = self.db.prepare_cached(statements::RESYNC_RECORD_DELETE)?;
		let mut stage = self.db.prepare_cached(statements::RESYNC_STAGE_DELETE)?;
		for staged in staged {
			record.execute(params![staged.record])?;
			stage.execute(params![anchor, staged.uuid])?;
		}
		Ok(())
	}
}

#[cfg(test)]
// Tests pass fixtures as `&[x.clone()]` list literals; the uniform array form reads better than
// mixing in `std::slice::from_ref` for the single-element cases.
#[allow(clippy::cloned_ref_to_slice_refs)]
mod tests;
