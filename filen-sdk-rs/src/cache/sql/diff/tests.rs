use std::borrow::Cow;

use crate::{crypto::file::FileKey, fs::dir::cache::CacheableDir};
use chrono::Utc;
use filen_types::{api::v3::dir::color::DirColor, auth::FileEncryptionVersion, fs::StableUuid};

use super::*;
use crate::cache::sql::columns::{COUNT, ITEM_EXISTS};

fn make_dir(uuid: u128, parent: Uuid) -> CacheableDir<'static> {
	let now = Utc::now();
	CacheableDir {
		uuid: Uuid::from_u128(uuid),
		parent,
		color: DirColor::Default,
		favorited: false,
		timestamp: now,
		name: Cow::Owned(format!("dir_{uuid}")),
		created: Some(now),
	}
}

fn make_file(uuid: u128, parent: Uuid) -> CacheableFile<'static> {
	let now = Utc::now();
	CacheableFile {
		uuid: Uuid::from_u128(uuid),
		stable_uuid: StableUuid::new_for_test(Uuid::from_u128(uuid)),
		parent,
		chunks_size: 1024,
		chunks: 1,
		favorited: false,
		region: Cow::Borrowed("us-east-1"),
		bucket: Cow::Borrowed("bucket"),
		timestamp: now,
		name: Cow::Owned(format!("file_{uuid}.txt")),
		size: 1024,
		mime: Cow::Borrowed("text/plain"),
		key: FileKey::from_str_with_version(&"a".repeat(64), FileEncryptionVersion::V3).unwrap(),
		last_modified: now,
		created: Some(now),
		hash: None,
	}
}

/// How many rows are staged for `anchor`, and how many of them carry their record.
fn staged_rows(state: &CacheState, anchor: Uuid) -> (i64, i64) {
	let count = |sql: &str| -> i64 {
		state
			.db
			.query_row(sql, params![anchor], |r| r.get(COUNT))
			.unwrap()
	};
	(
		count("SELECT COUNT(*) AS count FROM resync_stage WHERE anchor = ?1"),
		count(
			"SELECT COUNT(*) AS count FROM resync_stage WHERE anchor = ?1 AND record IS NOT NULL",
		),
	)
}

/// How many records are staged, across every root.
fn staged_records(state: &CacheState) -> i64 {
	state
		.db
		.query_row("SELECT COUNT(*) AS count FROM resync_record", [], |r| {
			r.get(COUNT)
		})
		.unwrap()
}

fn stage_table_exists(state: &CacheState) -> bool {
	state
		.db
		.query_row(
			"SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE name = 'resync_stage') AS item_exists",
			[],
			|r| r.get(ITEM_EXISTS),
		)
		.unwrap()
}

/// Upsert the given dirs+files into the cached `items` (the "before" state).
fn put_items(
	state: &mut CacheState,
	dirs: &[CacheableDir<'static>],
	files: &[CacheableFile<'static>],
) {
	state.upsert_dirs(dirs.iter()).unwrap();
	state.upsert_files(files.iter()).unwrap();
}

/// Stage the given dirs+files as `anchor`'s fresh listing (the "after" state), with `sync_roots`
/// registered, and key it as a resync does once every root is listed.
fn stage_under(
	state: &CacheState,
	anchor: Uuid,
	dirs: &[CacheableDir<'static>],
	files: &[CacheableFile<'static>],
	sync_roots: &[Uuid],
) {
	let items: Vec<StagedItem> = dirs
		.iter()
		.map(|dir| StagedItem::dir(dir).unwrap())
		.chain(files.iter().map(|file| StagedItem::file(file).unwrap()))
		.collect();
	write_stage(&state.db, anchor, true, &items, sync_roots).unwrap();
	state.key_resync_stage().unwrap();
}

/// Append the given dirs+files to `anchor`'s listing as one batch, without keying it: a listing
/// still in progress.
fn list_batch(
	state: &CacheState,
	anchor: Uuid,
	replace: bool,
	dirs: &[CacheableDir<'static>],
	files: &[CacheableFile<'static>],
) {
	let items: Vec<StagedItem> = dirs
		.iter()
		.map(|dir| StagedItem::dir(dir).unwrap())
		.chain(files.iter().map(|file| StagedItem::file(file).unwrap()))
		.collect();
	write_stage(&state.db, anchor, replace, &items, &[]).unwrap();
}

/// How many listed rows wait to be keyed, across every root.
fn unkeyed_rows(state: &CacheState) -> i64 {
	state
		.db
		.query_row("SELECT COUNT(*) AS count FROM resync_listing", [], |r| {
			r.get(COUNT)
		})
		.unwrap()
}

/// What is staged for `anchor`, in key order: each uuid with its parent and whether it has a
/// record.
fn stage_contents(state: &CacheState, anchor: Uuid) -> Vec<(Uuid, Uuid, bool)> {
	state
		.db
		.prepare(
			"SELECT uuid, parent, record FROM resync_stage WHERE anchor = ?1 ORDER BY anchor, uuid",
		)
		.unwrap()
		.query_map(params![anchor], |r| {
			Ok((
				r.get(ITEMS_UUID)?,
				r.get(ITEMS_PARENT)?,
				r.get::<_, Option<i64>>(RESYNC_STAGE_RECORD)?.is_some(),
			))
		})
		.unwrap()
		.collect::<Result<_, _>>()
		.unwrap()
}

/// A uuid in listing run `run` (its top four bits), `n` apart from the others in it.
fn uuid_in_run(run: u128, n: u128) -> Uuid {
	Uuid::from_u128((run << 124) | n)
}

/// Stage the given dirs+files as the account root's fresh listing, in a fresh stage.
fn stage_diff(
	state: &mut CacheState,
	dirs: &[CacheableDir<'static>],
	files: &[CacheableFile<'static>],
) {
	state.reset_resync_stage().unwrap();
	stage_under(state, state.root_uuid, dirs, files, &[]);
}

/// What the plan of `anchor` holds, in apply order.
fn planned(state: &CacheState, anchor: Uuid) -> Vec<CacheEvent<'static>> {
	PlanPass::ALL
		.into_iter()
		.flat_map(|pass| {
			let chunk = state
				.read_plan_chunk(anchor, pass, pass.start(), usize::MAX)
				.unwrap();
			assert_eq!(
				chunk.events.len(),
				chunk.staged.len() + removed(&chunk.events)
			);
			chunk.events
		})
		.collect()
}

fn removed(events: &[CacheEvent<'static>]) -> usize {
	events
		.iter()
		.filter(|event| {
			matches!(
				event.event,
				CacheEventType::Dir(DirEvent::Removed(_))
					| CacheEventType::File(FileEvent::Removed(_))
			)
		})
		.count()
}

/// Classify a synthetic into `(kind, uuid)` and assert it carries `id: None`.
fn summarize(event: &CacheEvent<'static>) -> (&'static str, Uuid) {
	assert!(event.id.is_none(), "resync synthetics must have id = None");
	match &event.event {
		CacheEventType::Dir(DirEvent::New(d)) => ("dir_new", d.uuid),
		CacheEventType::Dir(DirEvent::Move(d)) => ("dir_move", d.uuid),
		CacheEventType::Dir(DirEvent::Changed(d)) => ("dir_changed", d.uuid),
		CacheEventType::Dir(DirEvent::Removed(u)) => ("dir_removed", *u),
		CacheEventType::File(FileEvent::New(f)) => ("file_new", f.uuid),
		CacheEventType::File(FileEvent::Move(f)) => ("file_move", f.uuid),
		CacheEventType::File(FileEvent::Changed(f)) => ("file_changed", f.uuid),
		CacheEventType::File(FileEvent::Removed(u)) => ("file_removed", *u),
		other => panic!("unexpected synthetic event: {other:?}"),
	}
}

fn summaries(events: &[CacheEvent<'static>]) -> Vec<(&'static str, Uuid)> {
	events.iter().map(summarize).collect()
}

#[test]
fn reset_creates_empty_tables() {
	let state = CacheState::new_in_memory();
	state.reset_resync_stage().unwrap();
	assert_eq!(staged_rows(&state, state.root_uuid), (0, 0));
}

#[test]
fn staging_records_the_projection_with_its_fingerprint() {
	let mut state = CacheState::new_in_memory();
	let root = state.root_uuid;
	let dir = make_dir(1, root);
	let file = make_file(2, dir.uuid);
	stage_diff(&mut state, &[dir.clone()], &[file.clone()]);
	assert_eq!(staged_rows(&state, root), (2, 2));

	let (parent, ty, hash): (Uuid, i8, Vec<u8>) = state
		.db
		.query_row(
			"SELECT parent, type, content_hash FROM resync_stage WHERE anchor = ?1 AND uuid = ?2",
			params![root, file.uuid],
			|r| {
				Ok((
					r.get(ITEMS_PARENT)?,
					r.get(ITEMS_TYPE)?,
					r.get(ITEMS_CONTENT_HASH)?,
				))
			},
		)
		.unwrap();
	assert_eq!(parent, dir.uuid);
	assert_eq!(ty, ItemType::File as i8);
	assert_eq!(hash.as_slice(), file.content_fingerprint().as_slice());
}

#[test]
fn a_reset_clears_the_previous_resync_and_a_replace_one_root() {
	let mut state = CacheState::new_in_memory();
	let root = state.root_uuid;
	let other = Uuid::from_u128(0x0A);
	stage_diff(&mut state, &[make_dir(1, root)], &[]);
	stage_under(&state, other, &[make_dir(2, other)], &[], &[]);
	assert_eq!(staged_rows(&state, root), (1, 1));

	// Replacing one root's listing leaves the other root's alone.
	stage_under(&state, root, &[make_dir(9, root)], &[], &[]);
	assert_eq!(staged_rows(&state, root), (1, 1));
	assert_eq!(staged_rows(&state, other), (1, 1));
	assert_eq!(
		staged_records(&state),
		2,
		"and drops the records it replaced"
	);

	state.reset_resync_stage().unwrap();
	assert_eq!(staged_rows(&state, root), (0, 0));
	assert_eq!(staged_rows(&state, other), (0, 0));
	assert_eq!(staged_records(&state), 0);
}

#[test]
fn an_item_that_matches_the_cache_is_staged_without_its_record() {
	let mut state = CacheState::new_in_memory();
	let root = state.root_uuid;
	let same = make_dir(1, root);
	let mut grown = make_file(2, root);
	put_items(&mut state, &[same.clone()], &[grown.clone()]);
	grown.size = 4242;
	grown.chunks_size = 4242;
	stage_diff(&mut state, &[same.clone()], &[grown.clone()]);

	assert_eq!(
		staged_rows(&state, root),
		(2, 1),
		"only the changed file keeps it"
	);
	let record: Option<i64> = state
		.db
		.query_row(
			"SELECT record FROM resync_stage WHERE uuid = ?1",
			params![same.uuid],
			|r| r.get(RESYNC_STAGE_RECORD),
		)
		.unwrap();
	assert_eq!(record, None);
	assert_eq!(
		staged_records(&state),
		1,
		"only the changed file's record is written"
	);
}

#[test]
fn a_registered_sync_root_keeps_its_record_though_it_matches_the_cache() {
	let mut state = CacheState::new_in_memory();
	let root = state.root_uuid;
	let nested = make_dir(1, root);
	put_items(&mut state, &[nested.clone()], &[]);
	state.reset_resync_stage().unwrap();
	stage_under(&state, root, &[nested.clone()], &[], &[root, nested.uuid]);
	assert_eq!(staged_rows(&state, root), (1, 1));
}

#[test]
fn pass1_emits_removed_for_subtree_items_absent_from_listing() {
	let mut state = CacheState::new_in_memory();
	let root = state.root_uuid;
	let dir = make_dir(1, root);
	let file = make_file(2, dir.uuid);
	put_items(&mut state, &[dir.clone()], &[file.clone()]);

	// Listing still has the dir, but the file vanished.
	stage_diff(&mut state, &[dir.clone()], &[]);

	assert_eq!(state.plan_deletes(root).unwrap(), 1);
	assert_eq!(
		summaries(&planned(&state, root)),
		vec![("file_removed", file.uuid)]
	);
}

#[test]
fn pass1_emits_removed_for_every_vanished_node() {
	let mut state = CacheState::new_in_memory();
	let root = state.root_uuid;
	let dir = make_dir(1, root);
	let file = make_file(2, dir.uuid);
	put_items(&mut state, &[dir.clone()], &[file.clone()]);

	// Empty listing: the whole subtree vanished. Every node is emitted (cascade dedups at apply).
	stage_diff(&mut state, &[], &[]);

	assert_eq!(state.plan_deletes(root).unwrap(), 2);
	let mut got = summaries(&planned(&state, root));
	got.sort();
	let mut want = vec![("dir_removed", dir.uuid), ("file_removed", file.uuid)];
	want.sort();
	assert_eq!(got, want);
}

#[test]
fn pass1_keeps_present_items() {
	let mut state = CacheState::new_in_memory();
	let root = state.root_uuid;
	let dir = make_dir(1, root);
	let file = make_file(2, dir.uuid);
	put_items(&mut state, &[dir.clone()], &[file.clone()]);
	stage_diff(&mut state, &[dir.clone()], &[file.clone()]);

	assert_eq!(
		state.plan_deletes(root).unwrap(),
		0,
		"nothing vanished, so no deletions"
	);
}

#[test]
fn pass1_never_emits_the_sync_root() {
	// Even with an empty listing, the root row is never a deletion target.
	let mut state = CacheState::new_in_memory();
	stage_diff(&mut state, &[], &[]);
	assert_eq!(state.plan_deletes(state.root_uuid).unwrap(), 0);
}

#[test]
fn pass1_orphan_sweep_removes_unreachable_absent_items() {
	let mut state = CacheState::new_in_memory();
	// An orphan: parent points at a uuid that is not in `items`, so the subtree CTE can't reach it.
	let orphan_parent = Uuid::from_u128(0xDEAD);
	let orphan = make_dir(1, orphan_parent);
	put_items(&mut state, &[orphan.clone()], &[]);
	stage_diff(&mut state, &[], &[]); // absent from the listing

	assert_eq!(state.plan_deletes(state.root_uuid).unwrap(), 1);
	assert_eq!(
		summaries(&planned(&state, state.root_uuid)),
		vec![("dir_removed", orphan.uuid)]
	);
}

/// A root's deletes skip an item its own listing lacks but another root's has: it moved into that
/// root, whose plan places it.
#[test]
fn pass1_keeps_an_item_another_root_listed() {
	let mut state = CacheState::new_in_memory();
	let root = state.root_uuid;
	let sub = make_dir(1, root);
	let file = make_file(2, sub.uuid);
	put_items(&mut state, &[sub.clone()], &[file.clone()]);
	state.reset_resync_stage().unwrap();
	// Another root lists the file; this root's listing does not.
	stage_under(&state, Uuid::from_u128(0x0B), &[], &[file.clone()], &[]);
	stage_under(&state, sub.uuid, &[], &[], &[]);

	assert_eq!(state.plan_deletes(sub.uuid).unwrap(), 0);
}

/// Another root's listing spares only what it lists: the rest of what this root's listing lacks is
/// still deleted.
#[test]
fn pass1_deletes_what_no_root_listed() {
	let mut state = CacheState::new_in_memory();
	let root = state.root_uuid;
	let sub = make_dir(1, root);
	let moved = make_file(2, sub.uuid);
	let gone = make_file(3, sub.uuid);
	put_items(&mut state, &[sub.clone()], &[moved.clone(), gone.clone()]);
	state.reset_resync_stage().unwrap();
	// Two other roots staged, so the walk over the staged roots takes more than one step.
	stage_under(&state, Uuid::from_u128(0x0B), &[], &[moved.clone()], &[]);
	stage_under(
		&state,
		Uuid::from_u128(0x0C),
		&[make_dir(4, Uuid::from_u128(0x0C))],
		&[],
		&[],
	);
	stage_under(&state, sub.uuid, &[], &[], &[]);

	assert_eq!(state.plan_deletes(sub.uuid).unwrap(), 1);
	assert_eq!(
		summaries(&planned(&state, sub.uuid)),
		vec![("file_removed", gone.uuid)]
	);
}

#[test]
fn pass2_emits_new_for_listed_items_not_cached() {
	let mut state = CacheState::new_in_memory();
	let root = state.root_uuid;
	let dir = make_dir(1, root);
	let file = make_file(2, dir.uuid);
	// Nothing cached; listing has both.
	stage_diff(&mut state, &[dir.clone()], &[file.clone()]);

	state.plan_creates_and_moves(root).unwrap();
	assert_eq!(
		summaries(&planned(&state, root)),
		vec![("dir_new", dir.uuid), ("file_new", file.uuid)]
	);
}

/// The listing hands children over before their parents (here, every child's uuid sorts first), and
/// the plan still applies each parent before its child.
#[test]
fn pass2_orders_creates_parent_before_child() {
	let mut state = CacheState::new_in_memory();
	let root = state.root_uuid;
	let a = make_dir(6, root);
	let b = make_dir(5, a.uuid);
	let c = make_dir(4, b.uuid);
	let f = make_file(3, c.uuid);
	let g = make_file(2, root);
	stage_diff(
		&mut state,
		&[c.clone(), b.clone(), a.clone()],
		&[f.clone(), g.clone()],
	);

	state.plan_creates_and_moves(root).unwrap();
	assert_eq!(
		summaries(&planned(&state, root)),
		vec![
			("file_new", g.uuid),
			("dir_new", a.uuid),
			("dir_new", b.uuid),
			("dir_new", c.uuid),
			("file_new", f.uuid),
		]
	);
}

/// A dir the listing could not stage (its metadata did not decode) leaves its children without a
/// parent in the stage: they are still created, parent-first among themselves.
#[test]
fn pass2_creates_the_children_of_a_dir_missing_from_the_listing() {
	let mut state = CacheState::new_in_memory();
	let root = state.root_uuid;
	let undecodable = make_dir(1, root);
	let child = make_dir(3, undecodable.uuid);
	let grandchild = make_dir(2, child.uuid);
	let file = make_file(4, grandchild.uuid);
	let loose = make_file(5, undecodable.uuid);
	stage_diff(
		&mut state,
		&[child.clone(), grandchild.clone()],
		&[file.clone(), loose.clone()],
	);

	state.plan_creates_and_moves(root).unwrap();
	let got = summaries(&planned(&state, root));
	let pos = |u: Uuid| got.iter().position(|(_, x)| *x == u).unwrap();
	assert_eq!(got.len(), 4, "{got:?}");
	assert!(pos(child.uuid) < pos(grandchild.uuid), "{got:?}");
	assert!(pos(grandchild.uuid) < pos(file.uuid), "{got:?}");
	assert!(got.contains(&("file_new", loose.uuid)), "{got:?}");
}

/// A malformed listing whose dirs are each other's parents reaches neither from the root: the walk
/// ends, and both are still planned, after the rest.
#[test]
fn pass2_plans_a_parent_cycle_last_and_terminates() {
	let mut state = CacheState::new_in_memory();
	let root = state.root_uuid;
	let x = make_dir(1, Uuid::from_u128(2));
	let y = make_dir(2, Uuid::from_u128(1));
	let under_x = make_file(3, x.uuid);
	let top = make_dir(9, root);
	stage_diff(
		&mut state,
		&[x.clone(), y.clone(), top.clone()],
		&[under_x.clone()],
	);

	state.plan_creates_and_moves(root).unwrap();
	let got = summaries(&planned(&state, root));
	assert_eq!(got.first(), Some(&("dir_new", top.uuid)), "{got:?}");
	let mut rest: Vec<_> = got.into_iter().skip(1).collect();
	rest.sort();
	assert_eq!(
		rest,
		vec![
			("dir_new", x.uuid),
			("dir_new", y.uuid),
			("file_new", under_x.uuid)
		]
	);
}

/// A malformed listing that stages the sync root with a non-NULL parent would match the move query
/// via `i.parent (NULL) IS NOT d.parent`. The `d.uuid != ?1` guard keeps the root out of the move
/// set, so it is never emitted (and never churns every resync).
#[test]
fn pass2_query_excludes_the_sync_root() {
	let mut state = CacheState::new_in_memory();
	let root = state.root_uuid;
	stage_diff(
		&mut state,
		&[make_dir(root.as_u128(), Uuid::from_u128(0xBEEF))],
		&[],
	);

	state.plan_creates_and_moves(root).unwrap();
	let got = planned(&state, root);
	assert!(
		got.is_empty(),
		"the sync root must not be planned, got {got:?}"
	);
}

#[test]
fn pass2_emits_move_when_parent_changed() {
	let mut state = CacheState::new_in_memory();
	let root = state.root_uuid;
	let p1 = make_dir(1, root);
	let p2 = make_dir(2, root);
	let moved = make_dir(3, p1.uuid);
	put_items(&mut state, &[p1.clone(), p2.clone(), moved.clone()], &[]);

	// `moved` now lives under p2.
	let moved_new = make_dir(3, p2.uuid);
	stage_diff(
		&mut state,
		&[p1.clone(), p2.clone(), moved_new.clone()],
		&[],
	);

	state.plan_creates_and_moves(root).unwrap();
	let events = planned(&state, root);
	assert_eq!(summaries(&events), vec![("dir_move", moved.uuid)]);
	// The Move carries the NEW parent.
	match &events[0].event {
		CacheEventType::Dir(DirEvent::Move(d)) => assert_eq!(d.parent, p2.uuid),
		other => panic!("expected dir move, got {other:?}"),
	}
}

#[test]
fn pass3_emits_changed_when_fingerprint_differs() {
	let mut state = CacheState::new_in_memory();
	let root = state.root_uuid;
	let mut file = make_file(1, root);
	put_items(&mut state, &[], &[file.clone()]);

	// Same uuid + parent, larger size → fingerprint differs.
	file.size = 9999;
	file.chunks_size = 9999;
	stage_diff(&mut state, &[], &[file.clone()]);

	state.plan_content_changes(root).unwrap();
	let events = planned(&state, root);
	assert_eq!(summaries(&events), vec![("file_changed", file.uuid)]);
	match &events[0].event {
		CacheEventType::File(FileEvent::Changed(f)) => assert_eq!(f.size, 9999),
		other => panic!("expected file changed, got {other:?}"),
	}
}

#[test]
fn pass3_ignores_unchanged_items() {
	let mut state = CacheState::new_in_memory();
	let root = state.root_uuid;
	let file = make_file(1, root);
	let dir = make_dir(2, root);
	put_items(&mut state, &[dir.clone()], &[file.clone()]);
	stage_diff(&mut state, &[dir], &[file]);

	state.plan_content_changes(root).unwrap();
	assert!(
		planned(&state, root).is_empty(),
		"identical fingerprints → no content-change synthetics"
	);
}

#[test]
fn move_and_content_change_emits_only_one_move() {
	// A moved item whose content also changed must be a single Move (pass 2), never a double-emit.
	let mut state = CacheState::new_in_memory();
	let root = state.root_uuid;
	let p2 = make_dir(1, root);
	let mut file = make_file(2, root); // cached under root
	put_items(&mut state, &[p2.clone()], &[file.clone()]);

	// Now under p2 AND larger.
	file.parent = p2.uuid;
	file.size = 5555;
	file.chunks_size = 5555;
	stage_diff(&mut state, &[p2.clone()], &[file.clone()]);

	state.plan_resync(root).unwrap();
	assert_eq!(
		summaries(&planned(&state, root)),
		vec![("file_move", file.uuid)],
		"a moved item must not also emit Changed"
	);
}

#[test]
fn plan_resync_orders_creates_then_deletes_then_changes() {
	let mut state = CacheState::new_in_memory();
	let root = state.root_uuid;
	let keep = make_dir(1, root); // unchanged
	let gone = make_file(2, root); // will vanish → delete
	let mut changed = make_file(3, root); // will change → changed
	put_items(
		&mut state,
		&[keep.clone()],
		&[gone.clone(), changed.clone()],
	);

	let created = make_dir(4, root); // new → create
	let created_child = make_file(5, created.uuid);
	changed.size = 7777;
	changed.chunks_size = 7777;
	stage_diff(
		&mut state,
		&[keep, created.clone()],
		&[changed.clone(), created_child.clone()],
	);

	assert_eq!(state.plan_resync(root).unwrap(), 1);
	assert_eq!(
		summaries(&planned(&state, root)),
		vec![
			("dir_new", created.uuid),
			("file_new", created_child.uuid),
			("file_removed", gone.uuid),
			("file_changed", changed.uuid),
		]
	);
}

/// A chunk reads its records in their rowid order, which is the listing's, and still hands its
/// events back in apply order: here the listing runs against the plan's uuid order, and one pass
/// holds deletes beside content changes.
#[test]
fn a_chunk_returns_its_events_in_apply_order_whatever_order_its_records_were_listed_in() {
	let mut state = CacheState::new_in_memory();
	let root = state.root_uuid;
	let gone: Vec<_> = (20..=21).map(|n| make_file(n, root)).collect();
	let mut changed: Vec<_> = (30..=32).map(|n| make_file(n, root)).collect();
	put_items(&mut state, &[], &[gone.clone(), changed.clone()].concat());
	for file in &mut changed {
		file.size = 4242;
	}
	let created: Vec<_> = (10..=13).map(|n| make_file(n, root)).collect();
	let listed: Vec<_> = created.iter().chain(&changed).rev().cloned().collect();
	stage_diff(&mut state, &[], &listed);

	assert_eq!(state.plan_resync(root).unwrap(), 2);
	assert_eq!(
		summaries(&planned(&state, root)),
		vec![
			("file_new", Uuid::from_u128(10)),
			("file_new", Uuid::from_u128(11)),
			("file_new", Uuid::from_u128(12)),
			("file_new", Uuid::from_u128(13)),
			("file_removed", Uuid::from_u128(20)),
			("file_removed", Uuid::from_u128(21)),
			("file_changed", Uuid::from_u128(30)),
			("file_changed", Uuid::from_u128(31)),
			("file_changed", Uuid::from_u128(32)),
		]
	);
}

#[test]
fn put_in_slot_order_moves_each_item_to_its_slot() {
	let mut items = ['a', 'b', 'c', 'd', 'e', 'f'];
	let mut slots = [3, 0, 4, 1, 2, 5];
	put_in_slot_order(&mut items, &mut slots);
	assert_eq!(items, ['b', 'd', 'e', 'a', 'c', 'f']);
	assert_eq!(slots, [0, 1, 2, 3, 4, 5]);
}

#[test]
fn plan_resync_is_empty_when_converged() {
	let mut state = CacheState::new_in_memory();
	let root = state.root_uuid;
	let dir = make_dir(1, root);
	let file = make_file(2, dir.uuid);
	put_items(&mut state, &[dir.clone()], &[file.clone()]);
	stage_diff(&mut state, &[dir], &[file]);

	assert_eq!(state.plan_resync(root).unwrap(), 0);
	assert!(
		planned(&state, root).is_empty(),
		"a listing identical to the cache must emit zero synthetics"
	);
}

/// Two roots whose listings overlap (the account root and a dir under it) each plan the items
/// they share, against the same cache.
#[test]
fn overlapping_roots_each_plan_what_they_share() {
	let mut state = CacheState::new_in_memory();
	let root = state.root_uuid;
	let sub = make_dir(1, root);
	let file = make_file(2, sub.uuid);
	put_items(&mut state, &[sub.clone()], &[]);
	state.reset_resync_stage().unwrap();
	stage_under(
		&state,
		root,
		&[sub.clone()],
		&[file.clone()],
		&[root, sub.uuid],
	);
	stage_under(&state, sub.uuid, &[], &[file.clone()], &[root, sub.uuid]);

	state.plan_resync(root).unwrap();
	state.plan_resync(sub.uuid).unwrap();
	assert_eq!(
		summaries(&planned(&state, root)),
		vec![("file_new", file.uuid)]
	);
	assert_eq!(
		summaries(&planned(&state, sub.uuid)),
		vec![("file_new", file.uuid)]
	);
}

/// The plan reads back in chunks from where the last one ended, and the staged records a chunk
/// consumed can be dropped without touching another root's.
#[test]
fn the_plan_reads_back_in_chunks_and_a_chunk_drops_its_records() {
	let mut state = CacheState::new_in_memory();
	let root = state.root_uuid;
	let files: Vec<_> = (1..=5).map(|n| make_file(n, root)).collect();
	stage_diff(&mut state, &[], &files);
	stage_under(&state, Uuid::from_u128(0x0C), &[], &files, &[]);
	state.plan_resync(root).unwrap();

	let pass = PlanPass::CreatesAndMoves;
	let mut after = pass.start();
	let mut seen = Vec::new();
	loop {
		let chunk = state.read_plan_chunk(root, pass, after, 2).unwrap();
		let Some(last) = chunk.last else { break };
		assert!(chunk.events.len() <= 2);
		state.drop_staged(root, &chunk.staged).unwrap();
		seen.extend(summaries(&chunk.events));
		after = last;
	}
	assert_eq!(
		seen,
		files
			.iter()
			.map(|f| ("file_new", f.uuid))
			.collect::<Vec<_>>()
	);
	assert_eq!(staged_rows(&state, root), (0, 0));
	assert_eq!(staged_rows(&state, Uuid::from_u128(0x0C)), (5, 5));
	assert_eq!(staged_records(&state), 5, "the records went with the rows");
}

/// An upsert whose record was left out of the stage (the cache changed under the item after it was
/// staged) is found before any apply, and reading it is an error rather than a skip.
#[test]
fn a_planned_upsert_without_its_record_is_found_and_fails_to_read() {
	let mut state = CacheState::new_in_memory();
	let root = state.root_uuid;
	let dir = make_dir(1, root);
	put_items(&mut state, &[dir.clone()], &[]);
	stage_diff(&mut state, &[dir.clone()], &[]);
	assert_eq!(staged_rows(&state, root), (1, 0));
	// The cache loses the row between staging and the diff.
	state.delete_items(std::iter::once(dir.uuid)).unwrap();

	state.plan_resync(root).unwrap();
	assert_eq!(state.first_unstaged_upsert(root).unwrap(), Some(dir.uuid));
	assert!(matches!(
		*state
			.read_plan_chunk(
				root,
				PlanPass::CreatesAndMoves,
				PlanPass::CreatesAndMoves.start(),
				10
			)
			.err()
			.unwrap(),
		CacheError::DB(_)
	));
	state.clear_resync_plan(root).unwrap();
	assert!(planned(&state, root).is_empty());
}

#[test]
fn dropping_the_stage_removes_its_tables_and_a_reset_brings_them_back() {
	let mut state = CacheState::new_in_memory();
	let root = state.root_uuid;
	stage_diff(&mut state, &[make_dir(1, root)], &[]);
	state.drop_resync_stage().unwrap();
	assert!(!stage_table_exists(&state));
	state.reset_resync_stage().unwrap();
	assert!(stage_table_exists(&state));
	assert_eq!(staged_rows(&state, root), (0, 0));
}

/// A resync that never committed (a crash, a stop) leaves its stage, which the next open drops.
#[test]
fn opening_the_db_drops_a_leftover_stage() {
	let mut state = CacheState::new_in_memory();
	let root = state.root_uuid;
	stage_diff(&mut state, &[make_dir(1, root)], &[]);
	state.init_db().unwrap();
	assert!(!stage_table_exists(&state));
}

#[test]
fn a_listing_waits_unkeyed_until_it_is_keyed() {
	let state = CacheState::new_in_memory();
	let root = state.root_uuid;
	state.reset_resync_stage().unwrap();
	list_batch(
		&state,
		root,
		true,
		&[make_dir(1, root)],
		&[make_file(2, root)],
	);
	assert_eq!(unkeyed_rows(&state), 2);
	assert_eq!(staged_rows(&state, root), (0, 0));

	state.key_resync_stage().unwrap();
	assert_eq!(unkeyed_rows(&state), 0, "keying empties the listing");
	assert_eq!(staged_rows(&state, root), (2, 2));
}

/// A listing that names one uuid twice, in one batch or in two, keeps its last row, as a stage keyed
/// by uuid as it was written did.
#[test]
fn a_uuid_listed_twice_keeps_its_last_row() {
	let state = CacheState::new_in_memory();
	let root = state.root_uuid;
	let first = make_dir(10, root);
	let second = make_dir(20, root);
	state.reset_resync_stage().unwrap();
	list_batch(
		&state,
		root,
		true,
		&[make_dir(1, first.uuid), make_dir(1, second.uuid)],
		&[make_file(2, first.uuid)],
	);
	list_batch(&state, root, false, &[], &[make_file(2, second.uuid)]);
	state.key_resync_stage().unwrap();

	assert_eq!(
		stage_contents(&state, root),
		vec![
			(Uuid::from_u128(1), second.uuid, true),
			(Uuid::from_u128(2), second.uuid, true)
		]
	);
	assert_eq!(
		staged_records(&state),
		4,
		"the replaced rows' records stay until the stage is emptied"
	);
}

/// Keying a run larger than a chunk, in sorts of a few rows each, stages what keying it whole
/// stages, though a uuid's rows straddle the chunks.
#[test]
fn keying_a_run_in_chunks_stages_what_keying_it_whole_does() {
	let state = CacheState::new_in_memory();
	let root = state.root_uuid;
	let parents: Vec<Uuid> = (100..103).map(Uuid::from_u128).collect();
	let list = |state: &CacheState| {
		state.reset_resync_stage().unwrap();
		// Each uuid three times, each time under the next parent, in batches that interleave them.
		for (batch, parent) in parents.iter().enumerate() {
			let files: Vec<_> = (1..=7)
				.map(|n| make_file(uuid_in_run(3, n).as_u128(), *parent))
				.collect();
			list_batch(state, root, batch == 0, &[], &files);
		}
	};
	let mut whole = Vec::new();
	for chunk in [1, 2, 3, 5, 64] {
		list(&state);
		key_stage(&state.db, NonZeroU32::new(chunk).unwrap()).unwrap();
		let staged = stage_contents(&state, root);
		assert_eq!(staged.len(), 7, "chunks of {chunk}");
		assert!(
			staged.iter().all(|(_, parent, _)| *parent == parents[2]),
			"chunks of {chunk} keep each uuid's last row"
		);
		assert_eq!(unkeyed_rows(&state), 0);
		if whole.is_empty() {
			whole = staged;
		} else {
			assert_eq!(staged, whole, "chunks of {chunk}");
		}
	}
}

/// A listing restarted mid-way (its request retried) drops what its earlier attempt staged, keyed or
/// not, and the next resync's reset drops a listing that was never keyed.
#[test]
fn a_restarted_listing_stages_only_its_last_attempt() {
	let state = CacheState::new_in_memory();
	let root = state.root_uuid;
	state.reset_resync_stage().unwrap();
	list_batch(&state, root, true, &[make_dir(1, root)], &[]);
	list_batch(&state, root, false, &[make_dir(2, root)], &[]);
	list_batch(&state, root, true, &[make_dir(3, root)], &[]);
	assert_eq!(unkeyed_rows(&state), 1);
	assert_eq!(staged_records(&state), 1, "and the records it staged");
	state.key_resync_stage().unwrap();
	assert_eq!(
		stage_contents(&state, root),
		vec![(Uuid::from_u128(3), root, true)]
	);

	// A resync stopped mid-listing leaves rows that were never keyed; the next one starts clean.
	list_batch(&state, root, true, &[make_dir(4, root)], &[]);
	state.reset_resync_stage().unwrap();
	assert_eq!(unkeyed_rows(&state), 0);
	assert_eq!(staged_rows(&state, root), (0, 0));
	assert_eq!(staged_records(&state), 0);
}

/// A root dropped after it was listed (failed, or skipped) leaves nothing to key, and the other
/// roots' listings stay.
#[test]
fn clearing_a_listed_root_before_keying_drops_its_rows_and_records() {
	let state = CacheState::new_in_memory();
	let root = state.root_uuid;
	let other = Uuid::from_u128(0x0A);
	state.reset_resync_stage().unwrap();
	list_batch(&state, root, true, &[make_dir(1, root)], &[]);
	list_batch(&state, other, true, &[make_dir(2, other)], &[]);
	state.clear_resync_stage(other).unwrap();
	assert_eq!(staged_records(&state), 1);
	state.key_resync_stage().unwrap();
	assert_eq!(staged_rows(&state, root), (1, 1));
	assert_eq!(staged_rows(&state, other), (0, 0));
}

/// An empty listing keys into nothing, and its root's diff deletes what is cached under it.
#[test]
fn an_empty_listing_keys_into_nothing() {
	let mut state = CacheState::new_in_memory();
	let root = state.root_uuid;
	let dir = make_dir(1, root);
	put_items(&mut state, &[dir.clone()], &[]);
	state.reset_resync_stage().unwrap();
	list_batch(&state, root, true, &[], &[]);
	state.key_resync_stage().unwrap();
	assert_eq!(staged_rows(&state, root), (0, 0));
	assert_eq!(state.plan_resync(root).unwrap(), 1);
	assert_eq!(
		summaries(&planned(&state, root)),
		vec![("dir_removed", dir.uuid)]
	);
}

/// Several roots' listings, spread over every run and sharing uuids, key into each root's own rows.
#[test]
fn every_roots_listing_keys_into_its_own_rows() {
	let state = CacheState::new_in_memory();
	let root = state.root_uuid;
	let sub = Uuid::from_u128(0x0B);
	let shared: Vec<_> = (0..16)
		.map(|run| make_file(uuid_in_run(run, 1).as_u128(), sub))
		.collect();
	let only_root: Vec<_> = (0..16)
		.rev()
		.map(|run| make_file(uuid_in_run(run, 2).as_u128(), root))
		.collect();
	state.reset_resync_stage().unwrap();
	list_batch(&state, sub, true, &[], &shared);
	list_batch(&state, root, true, &[], &only_root);
	list_batch(&state, root, false, &[], &shared);
	state.key_resync_stage().unwrap();

	let mut expected_root: Vec<_> = only_root
		.iter()
		.map(|f| (f.uuid, root, true))
		.chain(shared.iter().map(|f| (f.uuid, sub, true)))
		.collect();
	expected_root.sort();
	assert_eq!(stage_contents(&state, root), expected_root);
	assert_eq!(
		stage_contents(&state, sub),
		shared
			.iter()
			.map(|f| (f.uuid, sub, true))
			.collect::<Vec<_>>()
	);
	assert_eq!(unkeyed_rows(&state), 0);
}
