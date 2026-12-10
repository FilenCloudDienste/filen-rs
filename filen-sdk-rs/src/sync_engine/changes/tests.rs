use std::{
	borrow::Cow,
	ffi::OsStr,
	path::{Path, PathBuf},
};

use chrono::{DateTime, Utc};
use filen_types::{api::v3::dir::color::DirColor, auth::FileEncryptionVersion, fs::StableUuid};
use notify::event::{
	CreateKind, DataChange, Flag, MetadataKind, ModifyKind, RemoveKind, RenameMode,
};

use super::{FullPassReason as R, *};
use crate::{
	crypto::file::FileKey,
	fs::{
		dir::{DecryptedDirectoryMeta, cache::CacheableDir},
		file::{cache::CacheableFile, meta::DecryptedFileMeta},
	},
	sync_engine::watch::WatchStatus,
};

const ROOT: &str = "/sync/root";

fn fs_event(kind: EventKind, paths: &[&str]) -> Event {
	Event {
		kind,
		paths: paths.iter().map(PathBuf::from).collect(),
		attrs: Default::default(),
	}
}

/// A kernel-dropped notice: pathless, and flagged for a rescan.
fn rescan() -> Event {
	let mut event = fs_event(EventKind::Other, &[]);
	event.attrs.set_flag(Flag::Rescan);
	event
}

/// The FSEvents notice that the watch root itself was renamed or removed.
fn root_changed() -> Event {
	let mut event = fs_event(
		EventKind::Modify(ModifyKind::Name(RenameMode::From)),
		&[ROOT],
	);
	event.attrs.set_info(ROOT_CHANGED_INFO);
	event
}

/// A WATCHED pair whose changelists are sized for a tree big enough not to collapse.
fn sized_pair() -> PairChanges {
	let changes = PairChanges::new();
	watched(&changes);
	changes.note_tree_size(4_000);
	changes
}

fn note(changes: &PairChanges, event: &Event) {
	changes.note_local_event(Path::new(ROOT), event, |_| false);
}

fn create(name: &str) -> Event {
	fs_event(
		EventKind::Create(CreateKind::File),
		&[&format!("{ROOT}/{name}")],
	)
}

/// A pass's id is minted when it takes the lists, so every take gets its own, one up from the last.
#[test]
fn a_take_mints_increasing_pass_ids() {
	let changes = PairChanges::new();
	assert_eq!(
		[1, 2, 3].map(|_| changes.take().pass_id()),
		[1, 2, 3],
		"each take mints the next id"
	);
}

/// The pairs of one engine share its ids: a take of either pair mints the next one, so no two
/// passes of the engine carry the same id, whichever pairs they sync.
#[test]
fn pairs_sharing_their_ids_interleave() {
	let ids = Arc::new(PassIds::default());
	let first = PairChanges::with_ids(Arc::clone(&ids));
	let second = PairChanges::with_ids(Arc::clone(&ids));
	assert_eq!(
		[
			first.take().pass_id(),
			second.take().pass_id(),
			second.take().pass_id(),
			first.take().pass_id(),
		],
		[1, 2, 3, 4]
	);
	assert_eq!(
		ids.mint(),
		5,
		"an id minted outside a take comes from the same counter"
	);
}

/// A request answers with the first id that can serve it: above every pass that took the lists
/// before it, which did not see it, and at most the id of the first take after it, which is due
/// whole for it. A second request before that take is served by the same pass.
#[test]
fn a_request_returns_a_bound_above_every_earlier_take_and_at_most_every_later_one() {
	let changes = sized_pair();
	let before = changes.take();
	assert_eq!(before.pass_id(), 2, "`watched` took id 1");

	assert_eq!(changes.request(), 3);
	assert_eq!(changes.request(), 3, "no pass took the lists in between");
	let served = changes.take();
	assert_eq!(served.pass_id(), 3);
	assert_eq!(served.full_pass_reason(10), Some(R::Requested));
	assert_eq!(served.wants_current_remote(), Some(CatchUp::Now));
	assert_eq!(
		changes.take().full_pass_reason(10),
		None,
		"the one pass took the request"
	);
}

/// Another pair's take between a request and this pair's take moves the counter on, but leaves the
/// bound intact: this pair's serving pass gets an id above it, and the other pair's pass, which
/// was not asked for, reads only what was announced to it.
#[test]
fn a_take_of_another_pair_between_request_and_take_keeps_the_bound() {
	let ids = Arc::new(PassIds::default());
	let asked = PairChanges::with_ids(Arc::clone(&ids));
	let other = PairChanges::with_ids(Arc::clone(&ids));
	watched(&asked);
	watched(&other);

	let after = asked.request();
	assert_eq!(after, 3);
	let between = other.take();
	assert_eq!((between.pass_id(), between.full_pass_reason(10)), (3, None));
	let served = asked.take();
	assert_eq!(
		(served.pass_id(), served.full_pass_reason(10)),
		(4, Some(R::Requested))
	);
}

/// The carry-over set is not a changelist entry, and the cap must not touch it: [`dirty_cap`]
/// scales with the tree as the pair last RECORDED it, which is nothing before a first sync, so
/// a plan of any size would otherwise collapse the next pass to a whole-tree read and report
/// work as owing that the pass had in fact applied.
#[test]
fn the_carry_over_set_joins_the_next_pass_outside_the_cap() {
	let changes = PairChanges::new();
	watched(&changes);
	// Nothing recorded yet, so `dirty_cap` sits at its floor of one path.
	let owed: BTreeSet<String> = (0..50).map(|i| format!("owed{i:02}.txt")).collect();
	changes.note_owed(owed.iter().map(String::as_str));

	let (paths, full) = taken(&changes);
	assert_eq!(
		paths.len(),
		owed.len(),
		"the cap swallowed the carry-over set"
	);
	assert_eq!(
		full, None,
		"paths the last plan owes are something to look at, not a reason to read everything"
	);
	// Taken with the lists, like everything else a pass consumes.
	assert_eq!(taken(&changes), (Vec::<String>::new(), None));
}

/// A pass rebuilds the set from its own plan, so recording one REPLACES the last.
#[test]
fn each_pass_replaces_what_the_last_one_left_owing() {
	let changes = sized_pair();
	changes.note_owed(["first.txt"]);
	changes.note_owed(["second.txt"]);
	assert_eq!(taken(&changes).0, vec!["second.txt".to_string()]);
}

/// The carry-over set is bounded all the same, by the absolute cap rather than the tree-scaled
/// one: kept, it sits in memory for as long as the pair idles, and after a first sync it names
/// every item in the tree. Up to the cap it is carried path by path; one past it, the next pass
/// reads both sides whole instead and no set is kept.
#[test]
fn a_carry_over_set_past_the_cap_is_a_whole_read_and_keeps_nothing() {
	let paths: Vec<String> = (0..=DIRTY_CAP).map(|i| format!("owed{i:06}.txt")).collect();

	// A plan of uploads names every path twice, as both endpoints of its action: the cap counts
	// paths, not mentions.
	let at_cap = sized_pair();
	at_cap.note_owed(
		paths
			.iter()
			.take(DIRTY_CAP)
			.flat_map(|path| [path.as_str(), path.as_str()]),
	);
	let (carried, full) = taken(&at_cap);
	assert_eq!(
		(carried.len(), full),
		(7_700, None),
		"at the cap the set is carried"
	);

	let past = sized_pair();
	past.note_owed(paths.iter().map(String::as_str));
	assert_eq!(
		past.state().owed.len(),
		0,
		"one past the cap, no set is kept"
	);
	assert!(
		!past.is_idle(),
		"the whole read owed instead is a pass to run"
	);
	let (carried, full) = taken(&past);
	assert_eq!((carried.len(), full), (0, Some(R::CarriedOver)));
}

/// A removal of `uuid`, as the cache announces one.
fn removed(uuid: u128) -> CacheEvent<'static> {
	cache_event(
		Some(u64::try_from(uuid).expect("a test uuid fits an event id")),
		CacheEventType::File(FileEvent::Removed(Uuid::from_u128(uuid))),
	)
}

/// The delta entries a pass takes for those removals — minted the one way a `Gone` can be.
fn minted_delta(uuids: &[u128]) -> Vec<RemoteDeltaEntry> {
	let changes = sized_pair();
	let events: Vec<CacheEvent<'static>> = uuids.iter().copied().map(removed).collect();
	changes.note_remote_batch(&mut events.iter());
	changes.take().take_remote()
}

/// An interrupted pass hands BOTH lists back, and its announced changes lead the ones that
/// arrived while it ran — the order the cache dispatched them in, which is the order the next
/// pass applies them to its derived view.
#[test]
fn an_interrupted_passs_announced_changes_come_back_ahead_of_the_newer_ones() {
	let handed = minted_delta(&[100, 101]);
	let newer = [removed(102)];
	let changes = sized_pair();
	changes.note_owed(["gone.txt"]);
	changes.note_owed_remote(handed.clone());
	changes.note_remote_batch(&mut newer.iter());

	let mut scope = changes.take();
	assert_eq!(
		scope.full_pass_reason(10),
		None,
		"a hand-back is something to look at, not a reason to read everything"
	);
	assert_eq!(
		scope.take_remote(),
		[handed, minted_delta(&[102])].concat(),
		"the replayed changes must lead the ones that arrived while the pass ran"
	);
	assert_eq!(
		scope.take_local(),
		BTreeSet::from(["gone.txt".to_string()]),
		"and the paths that pass's plan owed come with them"
	);
	// Taken with the lists: they belong to the pass that took them now.
	assert!(
		changes.take().take_remote().is_empty(),
		"a handed-back change was replayed to two passes"
	);
}

/// And the cap does not touch them, for the reason it does not touch the owed paths: the
/// hand-back is the previous pass's own list, so collapsing on it would make an interrupted
/// first sync — where `dirty_cap` sits at its floor — read everything for ever.
#[test]
fn the_handed_back_changes_join_the_next_pass_outside_the_cap() {
	let handed = minted_delta(&(200..250).collect::<Vec<u128>>());
	let changes = PairChanges::new();
	watched(&changes);

	changes.note_owed_remote(handed.clone());
	let mut scope = changes.take();
	assert_eq!(
		scope.full_pass_reason(10),
		None,
		"the cap collapsed a pass onto its own hand-back"
	);
	assert_eq!(scope.take_remote().len(), handed.len());
}

/// A run of cut-short passes hands the same changes on with whatever arrived between them, so
/// the hand-back is bounded like the lists are: past the cap it collapses to a whole read
/// rather than growing a queue nothing drains.
#[test]
fn a_hand_back_past_the_cap_collapses_to_a_whole_read() {
	let one = minted_delta(&[300]).remove(0);
	let changes = sized_pair();

	changes.note_owed_remote(vec![one; DIRTY_CAP + 1]);
	let scope = changes.take();
	assert_eq!(
		scope.full_pass_reason(10),
		Some(R::RemoteOverflow),
		"a hand-back past the cap must collapse, not queue"
	);
	assert!(
		scope.remote.is_empty(),
		"a collapsed list hands the pass nothing to narrow itself with"
	);
}

/// What a wake has to look at, and what the pass may therefore skip entirely — asked without
/// taking any of it.
#[test]
fn a_pair_with_nothing_announced_is_idle() {
	let changes = sized_pair();
	assert!(
		changes.is_idle(),
		"a quiet watched pair has nothing to look at"
	);

	note(&changes, &create("a.txt"));
	assert!(!changes.is_idle(), "a changed path is something to look at");
	assert!(!changes.is_idle(), "and asking took nothing");
	let _ = changes.take();
	assert!(changes.is_idle(), "the pass that ran took it");

	changes.note_remote_batch(&mut [removed(1)].iter());
	assert!(
		!changes.is_idle(),
		"an announced remote change is something to look at"
	);
	let _ = changes.take();

	changes.note_owed(["owed.txt"]);
	assert!(
		!changes.is_idle(),
		"a path the last plan left owing is something to look at"
	);
	let _ = changes.take();

	changes.note_owed_remote(minted_delta(&[2]));
	assert!(
		!changes.is_idle(),
		"a change a cut-short pass handed back is something to look at"
	);
	let _ = changes.take();

	changes.force(FullPassReason::SafetyNet);
	assert!(!changes.is_idle(), "a forced whole read is not idle");
	let _ = changes.take();
	assert!(changes.is_idle());

	let unwatched = PairChanges::new();
	assert!(
		!unwatched.is_idle(),
		"with no watcher an empty list is no evidence, so there is always something to read"
	);
}

/// Re-reading two trees nothing has changed in only holds the identical batch again, so a
/// hold by itself gives a wake nothing to do.
#[test]
fn a_held_batch_alone_leaves_the_pair_idle() {
	let changes = sized_pair();
	changes.note_deletion_hold();
	assert!(changes.is_idle());
}

/// A wake that skips its pass leaves the hold for the next pass that runs, which must read
/// whole to offer the same batch again.
#[test]
fn an_idle_check_leaves_the_hold_for_the_next_pass() {
	let changes = sized_pair();
	changes.note_deletion_hold();
	assert!(changes.is_idle());
	assert!(changes.is_idle());
	assert_eq!(taken(&changes).1, Some(R::DeletionHold));
}

/// A change on either side while a batch is held makes the pair due, and the pass it gets reads
/// whole for the hold — a narrowed read could not reproduce the batch.
#[test]
fn a_held_batch_with_an_announced_change_reads_whole() {
	let local = sized_pair();
	local.note_deletion_hold();
	note(&local, &create("a.txt"));
	assert!(!local.is_idle(), "a local change");
	assert_eq!(local.take().full_pass_reason(10), Some(R::DeletionHold));

	let remote = sized_pair();
	remote.note_deletion_hold();
	remote.note_remote_batch(&mut [removed(1)].iter());
	assert!(!remote.is_idle(), "a remote change");
	assert_eq!(remote.take().full_pass_reason(10), Some(R::DeletionHold));
}

/// The safety net still comes due with a hold pending, and is the reason its pass reports: kept
/// in `forced`, the hold would have swallowed it.
#[test]
fn the_safety_net_with_a_hold_pending_reads_whole_for_itself() {
	let changes = sized_pair();
	changes.note_deletion_hold();
	changes.force(R::SafetyNet);
	assert!(!changes.is_idle());
	assert_eq!(taken(&changes).1, Some(R::SafetyNet));
}

/// The pass that runs takes the hold with everything else; only a pass that holds again
/// records it again.
#[test]
fn a_pass_takes_the_hold() {
	let changes = sized_pair();
	changes.note_deletion_hold();
	note(&changes, &create("a.txt"));
	assert_eq!(taken(&changes).1, Some(R::DeletionHold));
	assert_eq!(taken(&changes), (Vec::new(), None));
}

/// What a change-scoped pass asks before it trusts an absence: has anything already made the
/// next pass a whole-tree one, which would say its own narrowed read may be missing something.
#[test]
fn a_pending_whole_read_is_visible_while_a_pass_is_still_reading() {
	let changes = PairChanges::new();
	let watch = watched(&changes);
	changes.note_tree_size(4_000);
	assert!(!changes.full_pending());

	changes.force(FullPassReason::ConflictResolved);
	assert!(changes.full_pending());
	// Taken with the lists, so it belongs to the pass that took it and not to the one after.
	let _ = changes.take();
	assert!(!changes.full_pending());

	changes.uncover_local(watch);
	assert!(
		changes.full_pending(),
		"with no watcher recording them, every pass reads the local side whole"
	);
}

/// The local paths a pass would take, and the reason it cannot narrow down.
fn taken(changes: &PairChanges) -> (Vec<String>, Option<FullPassReason>) {
	let scope = changes.take();
	(scope.local.iter().cloned().collect(), scope.full)
}

pub(crate) fn dt(ms: i64) -> DateTime<Utc> {
	DateTime::from_timestamp_millis(ms).expect("a valid timestamp")
}

pub(crate) fn file_key() -> FileKey {
	FileKey::from_str_with_version(&"a".repeat(64), FileEncryptionVersion::V3).expect("a valid key")
}

pub(crate) fn cacheable_file(uuid: Uuid, parent: Uuid, name: &str) -> CacheableFile<'static> {
	CacheableFile {
		uuid,
		stable_uuid: StableUuid::new_for_test(uuid),
		parent,
		chunks_size: 1024,
		chunks: 1,
		favorited: false,
		region: Cow::Borrowed("de-1"),
		bucket: Cow::Borrowed("bucket-a"),
		timestamp: dt(0),
		name: Cow::Owned(name.to_string()),
		size: 7,
		mime: Cow::Borrowed("text/plain"),
		key: file_key(),
		last_modified: dt(1_234),
		created: None,
		hash: None,
	}
}

pub(crate) fn cacheable_dir(uuid: Uuid, parent: Uuid, name: &str) -> CacheableDir<'static> {
	CacheableDir {
		uuid,
		parent,
		color: DirColor::Default,
		favorited: false,
		timestamp: dt(0),
		name: Cow::Owned(name.to_string()),
		created: Some(dt(99)),
	}
}

pub(crate) fn cache_event(id: Option<u64>, event: CacheEventType<'static>) -> CacheEvent<'static> {
	CacheEvent { id, event }
}

/// Every kind that names a changed path is collected, under the same keys the scan produces;
/// non-mutating access is noise, except the close of a WRITE, which is how inotify announces a
/// finished write.
#[test]
fn every_mutating_event_names_paths_and_reads_are_dropped() {
	let changes = sized_pair();
	let mutating = [
		("create", EventKind::Create(CreateKind::File)),
		(
			"data",
			EventKind::Modify(ModifyKind::Data(DataChange::Content)),
		),
		(
			"meta",
			EventKind::Modify(ModifyKind::Metadata(MetadataKind::WriteTime)),
		),
		(
			"rename",
			EventKind::Modify(ModifyKind::Name(RenameMode::Any)),
		),
		("modify-any", EventKind::Modify(ModifyKind::Any)),
		("remove", EventKind::Remove(RemoveKind::File)),
		("any", EventKind::Any),
		("other", EventKind::Other),
		(
			"close-write",
			EventKind::Access(AccessKind::Close(AccessMode::Write)),
		),
	];
	for (name, kind) in mutating {
		note(&changes, &fs_event(kind, &[&format!("{ROOT}/{name}")]));
	}
	for kind in [
		EventKind::Access(AccessKind::Read),
		EventKind::Access(AccessKind::Open(AccessMode::Read)),
		EventKind::Access(AccessKind::Close(AccessMode::Read)),
		EventKind::Access(AccessKind::Any),
	] {
		note(&changes, &fs_event(kind, &[&format!("{ROOT}/noise")]));
	}

	let (paths, full) = taken(&changes);
	assert_eq!(full, None, "nothing was lost, so nothing may collapse");
	let mut expected: Vec<String> = mutating.iter().map(|(name, _)| name.to_string()).collect();
	expected.sort();
	assert_eq!(paths, expected, "a read must not dirty a path");
}

/// A directory event names the directory, and the root itself is the empty key the pair's own
/// row uses — both are paths to LOOK at, which is all this type can say.
#[test]
fn a_directory_and_the_root_itself_are_ordinary_keys() {
	let changes = sized_pair();
	note(
		&changes,
		&fs_event(
			EventKind::Create(CreateKind::Folder),
			&[&format!("{ROOT}/sub")],
		),
	);
	note(
		&changes,
		&fs_event(
			EventKind::Modify(ModifyKind::Metadata(MetadataKind::WriteTime)),
			&[ROOT],
		),
	);
	assert_eq!(
		taken(&changes),
		(vec![String::new(), "sub".to_string()], None)
	);
}

/// FSEvents' unmount notice on the root.
fn root_unmounted() -> Event {
	let mut event = fs_event(EventKind::Remove(RemoveKind::Other), &[ROOT]);
	event.attrs.set_info(MOUNT_INFO);
	event
}

/// The events that remove or rename the root itself, by label: on every backend FSEvents' notice
/// that the root changed and its unmount, and off macOS a plain removal or rename of the root,
/// which is how inotify and the Windows backend report it.
fn root_removals() -> Vec<(&'static str, Event)> {
	let mut removals = vec![
		("root changed", root_changed()),
		("unmounted", root_unmounted()),
	];
	if cfg!(not(target_os = "macos")) {
		removals.push((
			"removed",
			fs_event(EventKind::Remove(RemoveKind::Folder), &[ROOT]),
		));
		removals.push((
			"renamed away",
			fs_event(
				EventKind::Modify(ModifyKind::Name(RenameMode::From)),
				&[ROOT],
			),
		));
	}
	removals
}

/// An event that removes or renames the root itself has nothing below the root to narrow to: what
/// the watcher reports after it no longer describes the tree, so the set collapses.
#[test]
fn the_root_removed_or_renamed_away_collapses_the_set() {
	for (label, removal) in root_removals() {
		let changes = sized_pair();
		note(&changes, &create("a.txt"));
		note(&changes, &removal);
		assert_eq!(
			taken(&changes),
			(Vec::new(), Some(R::RootChanged)),
			"{label}"
		);
		assert!(removes_root(Path::new(ROOT), &removal), "{label}");
	}
}

/// FSEvents repeats a path's rename and removal flags on its later events for a while after the
/// change, without `ROOT_CHANGED`, which marks every real change to the root: on the root, such an
/// event names the root to re-observe and removes nothing.
#[cfg(target_os = "macos")]
#[test]
fn a_stale_fsevents_rename_or_removal_flag_on_the_root_is_an_ordinary_key() {
	for (label, kind) in [
		(
			"renamed",
			EventKind::Modify(ModifyKind::Name(RenameMode::Any)),
		),
		("removed", EventKind::Remove(RemoveKind::Folder)),
	] {
		let changes = sized_pair();
		let stale = fs_event(kind, &[ROOT]);
		note(&changes, &stale);
		assert_eq!(taken(&changes), (vec![String::new()], None), "{label}");
		assert!(!removes_root(Path::new(ROOT), &stale), "{label}");
	}
}

/// The collapse rows of the local table: a kernel drop, the root changing, and a path that
/// cannot be keyed. Each is sticky until a pass takes it, and each drops the paths it can no
/// longer narrow.
#[test]
fn a_lost_local_event_collapses_the_set_and_stays_collapsed() {
	for (label, lost, reason) in [
		("rescan", rescan(), R::KernelDropped),
		("root changed", root_changed(), R::RootChanged),
		(
			"outside the root",
			fs_event(EventKind::Create(CreateKind::File), &["/elsewhere/x.txt"]),
			R::UnmappedLocalPath,
		),
	] {
		let changes = sized_pair();
		note(&changes, &create("a.txt"));
		note(&changes, &lost);
		// A later ordinary event cannot un-collapse it.
		note(&changes, &create("b.txt"));

		let (paths, full) = taken(&changes);
		assert_eq!(full, Some(reason), "{label}");
		assert!(paths.is_empty(), "{label}: no path can narrow this pass");
		// Taken means taken: the next pass starts clean.
		assert_eq!(taken(&changes), (Vec::new(), None), "{label}");
	}
}

/// The cap scales with the tree the last full pass saw, is never zero, and never exceeds the
/// absolute ceiling.
#[test]
fn the_dirty_cap_is_a_quarter_of_the_tree_within_bounds() {
	assert_eq!(
		dirty_cap(0),
		1,
		"an unknown size must still narrow one path"
	);
	assert_eq!(dirty_cap(4), 1);
	assert_eq!(dirty_cap(400), 100);
	assert_eq!(dirty_cap(usize::MAX), 7_700);
}

/// Past the cap the local set collapses rather than growing without bound.
#[test]
fn too_many_local_paths_collapse_to_a_full_pass() {
	let changes = PairChanges::new();
	watched(&changes);
	changes.note_tree_size(40); // cap: 10
	for i in 0..10 {
		note(&changes, &create(&format!("f{i}")));
	}
	let scope = changes.take();
	assert_eq!(scope.full, None, "the cap itself is not an overflow");
	assert_eq!(scope.sizes().0, 10);

	for i in 0..11 {
		note(&changes, &create(&format!("f{i}")));
	}
	assert_eq!(taken(&changes).1, Some(R::LocalOverflow));
}

/// The engine's own staging writes are dropped from the set, as they are from the wake-up.
#[test]
fn staging_writes_do_not_dirty_a_path() {
	let changes = sized_pair();
	let staged = format!("{ROOT}/sub/x.filendl");
	let real = format!("{ROOT}/sub/x.txt");
	changes.note_local_event(
		Path::new(ROOT),
		&fs_event(EventKind::Create(CreateKind::File), &[&staged, &real]),
		|path| path.extension() == Some(OsStr::new("filendl")),
	);
	assert_eq!(taken(&changes), (vec!["sub/x.txt".to_string()], None));
}

/// Each remote event shape becomes the change the remote view is built from — and a removal is
/// the only shape that can say an item is gone.
#[test]
fn a_remote_batch_becomes_the_projection_the_view_reads() {
	let changes = sized_pair();
	let file = Uuid::from_u128(1);
	let dir = Uuid::from_u128(2);
	let parent = Uuid::from_u128(3);
	let successor = Uuid::from_u128(4);
	let events = [
		cache_event(
			Some(10),
			CacheEventType::File(FileEvent::New(cacheable_file(file, parent, "a.txt"))),
		),
		// A resync synthetic carries no drive message id.
		cache_event(
			None,
			CacheEventType::Dir(DirEvent::New(cacheable_dir(dir, parent, "sub"))),
		),
		cache_event(
			Some(11),
			CacheEventType::File(FileEvent::Trashed {
				uuid: file,
				stable_uuid: StableUuid::new_for_test(file),
				new_uuid: Some(successor),
			}),
		),
		cache_event(Some(12), CacheEventType::Dir(DirEvent::Removed(dir))),
		// Nothing the engine reads.
		cache_event(
			Some(13),
			CacheEventType::Dir(DirEvent::ColorChanged {
				uuid: dir,
				color: DirColor::Blue,
			}),
		),
		cache_event(Some(14), CacheEventType::NoOp),
		cache_event(Some(15), CacheEventType::Global(GlobalEvent::TrashEmpty)),
	];
	changes.note_remote_batch(&mut events.iter());

	let scope = changes.take();
	assert_eq!(scope.full, None);
	assert_eq!(
		scope.sizes().1,
		4,
		"a colour change, a no-op and an emptied trash are not changes to this tree"
	);

	let RemoteChange::Upsert(item) = &scope.remote[0].change else {
		panic!("a new file must upsert the view");
	};
	assert_eq!(scope.remote[0].id, Some(10));
	assert_eq!(
		(item.uuid, item.parent, item.name.as_str(), item.size),
		(file, parent, "a.txt", 7)
	);
	assert!(
		item.stable_uuid.is_some(),
		"a file carries its whole-life id"
	);
	assert_eq!(item.modified_millis, 1_234);

	let RemoteChange::Upsert(item) = &scope.remote[1].change else {
		panic!("a new directory must upsert the view");
	};
	assert_eq!(
		scope.remote[1].id, None,
		"a synthetic has no id to align by"
	);
	assert_eq!(item.stable_uuid, None, "a directory has no whole-life id");
	assert_eq!((item.size, item.modified_millis), (0, 99));

	let RemoteChange::Gone(gone) = &scope.remote[2].change else {
		panic!("a trash must be an absence");
	};
	assert_eq!(gone.uuid(), file);
	assert_eq!(
		gone.successor(),
		Some(successor),
		"a versioning edit re-mints the file rather than deleting it"
	);

	let RemoteChange::Gone(gone) = &scope.remote[3].change else {
		panic!("a removed directory must be an absence");
	};
	assert_eq!((gone.uuid(), gone.successor()), (dir, None));
}

/// A metadata patch is a rename, with the content stamps that ride along for a file and none
/// for a directory — and it names no parent, because the item did not move.
#[test]
fn a_metadata_patch_renames_without_moving() {
	let changes = sized_pair();
	let file = Uuid::from_u128(1);
	let dir = Uuid::from_u128(2);
	let events = [
		cache_event(
			Some(1),
			CacheEventType::File(FileEvent::MetadataChanged {
				uuid: file,
				meta: DecryptedFileMeta {
					name: Cow::Borrowed("new.txt"),
					size: 12,
					mime: Cow::Borrowed("text/plain"),
					key: file_key(),
					last_modified: dt(500),
					created: None,
					hash: None,
				},
			}),
		),
		cache_event(
			Some(2),
			CacheEventType::Dir(DirEvent::MetadataChanged {
				uuid: dir,
				meta: DecryptedDirectoryMeta {
					name: Cow::Borrowed("renamed"),
					created: None,
				},
			}),
		),
	];
	changes.note_remote_batch(&mut events.iter());

	let scope = changes.take();
	assert_eq!(
		scope.remote[0].change,
		RemoteChange::Renamed {
			uuid: file,
			name: "new.txt".to_string(),
			content: Some(FileContent {
				size: 12,
				hash: None,
				modified_millis: 500,
			}),
		}
	);
	assert_eq!(
		scope.remote[1].change,
		RemoteChange::Renamed {
			uuid: dir,
			name: "renamed".to_string(),
			content: None,
		}
	);
}

/// An account-wide wipe cannot be described as a delta, and past the cap the delta collapses.
#[test]
fn a_wipe_or_an_overflow_collapses_the_delta() {
	let changes = sized_pair();
	let wipe = [cache_event(
		Some(1),
		CacheEventType::Global(GlobalEvent::DeleteAll),
	)];
	changes.note_remote_batch(&mut wipe.iter());
	assert_eq!(changes.take().full, Some(R::RemoteWiped));

	let changes = PairChanges::new();
	watched(&changes);
	changes.note_tree_size(40); // cap: 10
	let batch: Vec<CacheEvent<'static>> = (0..11)
		.map(|i| {
			cache_event(
				Some(i),
				CacheEventType::Dir(DirEvent::Removed(Uuid::from_u128(u128::from(i) + 1))),
			)
		})
		.collect();
	changes.note_remote_batch(&mut batch.iter());
	assert_eq!(changes.take().full, Some(R::RemoteOverflow));
}

/// With no filesystem watcher attached, nothing is recording local changes, so an empty local
/// list means "nobody looked" rather than "nothing changed" — every pass reads the local side
/// whole. A watcher that starts clears it once its first pass has read the stretch before it; one
/// that ends brings it back.
#[test]
fn an_unwatched_pair_never_narrows_its_local_half() {
	let changes = PairChanges::new();
	changes.note_tree_size(4_000);
	assert_eq!(
		changes.take().full_pass_reason(10),
		Some(R::LocalEventsUnwatched),
		"a pair nothing is watching cannot narrow a pass down"
	);

	let watch = watched(&changes);
	note(&changes, &create("a.txt"));
	assert_eq!(
		changes.take().full_pass_reason(10),
		None,
		"a watcher that covers the tree is what makes the list evidence"
	);

	changes.uncover_local(watch);
	assert_eq!(
		changes.take().full_pass_reason(10),
		Some(R::LocalEventsUnwatched),
		"a watch that ended stops being evidence for what did NOT change"
	);
}

/// A rule file is not a path to look at: its contents decide what is hidden for its whole
/// directory and below, on both sides, so a change to one on either side collapses that side
/// to a whole-tree read. What the notification cannot show — a removal, which names a uuid and
/// no name — is left to the consuming pass, which holds the baseline.
#[test]
fn a_rule_file_change_collapses_its_side() {
	// Local: at the root, and nested.
	for rel in [FILENIGNORE, "proj/sub/.filenignore"] {
		let changes = sized_pair();
		note(&changes, &create("a.txt"));
		note(
			&changes,
			&fs_event(
				EventKind::Modify(ModifyKind::Data(DataChange::Content)),
				&[&format!("{ROOT}/{rel}")],
			),
		);
		let (paths, full) = taken(&changes);
		assert_eq!(full, Some(R::RulesChanged), "{rel}");
		assert!(
			paths.is_empty(),
			"{rel}: no path set describes a rules change"
		);
	}

	// A file that merely LOOKS like one is an ordinary path.
	let changes = sized_pair();
	note(&changes, &create("sub/.filenignore.bak"));
	note(&changes, &create("sub/filenignore"));
	assert_eq!(taken(&changes).1, None);

	// Remote: a rule file arriving, and one being renamed into that name.
	let dir = Uuid::from_u128(9);
	let rule = Uuid::from_u128(10);
	let arriving = [cache_event(
		Some(1),
		CacheEventType::File(FileEvent::New(cacheable_file(rule, dir, FILENIGNORE))),
	)];
	let changes = sized_pair();
	changes.note_remote_batch(&mut arriving.iter());
	assert_eq!(changes.take().full, Some(R::RulesChanged));

	let renamed = [cache_event(
		Some(2),
		CacheEventType::File(FileEvent::MetadataChanged {
			uuid: rule,
			meta: DecryptedFileMeta {
				name: Cow::Borrowed(FILENIGNORE),
				size: 3,
				mime: Cow::Borrowed("text/plain"),
				key: file_key(),
				last_modified: dt(1),
				created: None,
				hash: None,
			},
		}),
	)];
	let changes = sized_pair();
	changes.note_remote_batch(&mut renamed.iter());
	assert_eq!(changes.take().full, Some(R::RulesChanged));

	// A removal names a uuid and no name, so the event cannot say it was a rule file: it is
	// recorded as the ordinary absence it looks like, and the consuming pass checks the
	// baseline. Pinned so that obligation cannot be forgotten silently.
	let removed = [cache_event(
		Some(3),
		CacheEventType::File(FileEvent::Removed(rule)),
	)];
	let changes = sized_pair();
	changes.note_remote_batch(&mut removed.iter());
	let scope = changes.take();
	assert_eq!(scope.full, None);
	assert_eq!(scope.sizes().1, 1);
}

/// A refused remote subscription forces every pass full: a pass does not clear it, and it
/// outranks every reason but a watcher that lost local coverage.
#[test]
fn a_degraded_source_keeps_every_pass_full() {
	let changes = sized_pair();
	changes.refuse_remote();
	changes.force(R::SafetyNet);
	assert_eq!(changes.take().full, Some(R::RemoteEventsDegraded));
	changes.note_tree_size(4_000);
	assert_eq!(
		changes.take().full,
		Some(R::RemoteEventsDegraded),
		"nothing announces the remote yet"
	);
}

/// A refusal lasts only until the cache grants the subscription: the pass after the grant reads the
/// remote whole for the stretch nothing announced, and the passes after it narrow again.
#[test]
fn a_granted_subscription_ends_the_remote_degrade() {
	let changes = sized_pair();
	changes.refuse_remote();
	assert_eq!(changes.take().full, Some(R::RemoteEventsDegraded));

	changes.announce_remote();
	assert!(changes.full_pending(), "the unannounced stretch is owed");
	assert_eq!(
		changes.take().full,
		Some(R::RemoteEventsDegraded),
		"the pass after the grant reads what nothing announced"
	);
	changes.note_remote_batch(&mut [removed(7)].iter());
	let scope = changes.take();
	assert_eq!(scope.full, None, "announced again, the remote narrows");
	assert_eq!(scope.sizes().1, 1);
}

/// What the remote list held before a grant is not evidence of the stretch before it: a
/// subscription the cache ended and granted again announced nothing in between, so the grant
/// collapses the list, and what is announced after it is the next list.
#[test]
fn a_remote_list_is_evidence_only_from_the_grant_on() {
	let changes = sized_pair();
	changes.note_remote_batch(&mut [removed(7)].iter());
	changes.announce_remote();
	changes.note_remote_batch(&mut [removed(8)].iter());
	let scope = changes.take();
	assert_eq!(scope.full, Some(R::RemoteEventsDegraded));
	assert_eq!(scope.sizes().1, 0, "the collapsed list holds nothing");

	changes.note_remote_batch(&mut [removed(9)].iter());
	let scope = changes.take();
	assert_eq!(scope.full, None);
	assert_eq!(scope.sizes().1, 1);
}

/// A grant on a pair whose next pass is already forced whole, as the subscription an open or an
/// add asks for is, leaves that pass its own reason: it reads the unannounced stretch anyway.
#[test]
fn a_grant_keeps_the_reason_a_pass_was_already_forced_for() {
	let changes = sized_pair();
	changes.force(R::FirstPass);
	changes.announce_remote();
	assert_eq!(changes.take().full, Some(R::FirstPass));
	assert_eq!(changes.take().full, None, "and the one after it narrows");
}

/// Regression guard: a watcher that lost coverage while its watch runs keeps every pass of that
/// watch full, whatever else is recorded, and its reason outranks every other.
#[test]
fn a_watch_that_lost_coverage_stays_degraded_for_its_life() {
	let changes = PairChanges::new();
	let watch = watched(&changes);
	changes.note_tree_size(4_000);
	changes.mark_local_degraded(watch);
	changes.refuse_remote();
	changes.force(R::SafetyNet);
	assert_eq!(changes.take().full, Some(R::LocalEventsDegraded));
	note(&changes, &create("a.txt"));
	assert_eq!(
		changes.take().full,
		Some(R::LocalEventsDegraded),
		"lost coverage does not come back while the watch runs"
	);
	assert!(changes.full_pending());
}

/// Regression guard: a watcher error that arrives while the watch is still setting up, before it
/// covers the tree, degrades that watch just the same: covering it does not make it healthy.
#[test]
fn an_error_before_the_watch_covers_the_tree_still_degrades_it() {
	let changes = PairChanges::new();
	let watch = changes.begin_watch();
	changes.mark_local_degraded(watch);
	changes.cover_local(watch);
	for _ in 0..2 {
		assert_eq!(
			changes.take().full_pass_reason(10),
			Some(R::LocalEventsDegraded)
		);
	}
}

/// A watch that lost coverage costs only that watch: once it ends, a new watch on the pair
/// covers it again and, after its first pass has read the gap, narrows its passes.
#[test]
fn a_degraded_watch_does_not_degrade_the_next_one() {
	let changes = PairChanges::new();
	changes.note_tree_size(4_000);
	let lost = changes.begin_watch();
	changes.mark_local_degraded(lost);
	changes.cover_local(lost);
	assert_eq!(changes.take().full, Some(R::LocalEventsDegraded));
	changes.uncover_local(lost);

	let next = changes.begin_watch();
	changes.cover_local(next);
	assert_eq!(
		changes.take().full,
		Some(R::LocalEventsUnwatched),
		"the new watch is healthy"
	);
	note(&changes, &create("a.txt"));
	assert_eq!(
		taken(&changes),
		(vec!["a.txt".to_string()], None),
		"its list is evidence again"
	);
}

/// A forced reason goes to exactly one pass — the next one to START — keeps the first reason
/// recorded, and is outranked by evidence that events were actually lost.
#[test]
fn a_forced_reason_goes_to_the_next_pass_to_start() {
	let changes = sized_pair();
	changes.force(R::PreviousRefusal);
	changes.force(R::SafetyNet);
	assert_eq!(
		changes.take().full,
		Some(R::PreviousRefusal),
		"the first reason is the one that made the pass mandatory"
	);
	// That pass took it, so the pass after it is free again.
	changes.note_tree_size(4_000);
	assert_eq!(changes.take().full, None);

	let lossy = sized_pair();
	lossy.force(R::RulesChanged);
	note(&lossy, &rescan());
	assert_eq!(
		lossy.take().full,
		Some(R::KernelDropped),
		"lost events are the more specific reason"
	);
}

/// Only the safety net and a caller's request want the remote as it stands now — the passes that
/// have a disconnected cache catch up first — and they want it even behind an earlier reason,
/// which `forced` keeps in their place. It goes to one pass, like the reason; a change-scoped pass
/// and a pass whole for any other reason never want it; and a pass that took it and could not
/// catch up hands it on.
#[test]
fn only_the_safety_net_and_a_request_want_the_remote_as_it_stands() {
	let changes = sized_pair();
	note(&changes, &create("a.txt"));
	assert!(
		changes.take().wants_current_remote().is_none(),
		"a change-scoped pass reads what was announced"
	);
	changes.force(R::UnappliedWork);
	assert!(changes.take().wants_current_remote().is_none());

	for (reason, wants) in [
		(R::SafetyNet, CatchUp::Recent),
		(R::Requested, CatchUp::Now),
	] {
		changes.force(R::UnappliedWork);
		changes.force(reason);
		let mut scope = changes.take();
		assert_eq!(scope.full, Some(R::UnappliedWork), "the first reason stays");
		assert_eq!(scope.wants_current_remote(), Some(wants), "{reason:?}");
		scope.note_remote_events_degraded();
		assert_eq!(scope.full_pass_reason(10), Some(R::RemoteEventsDegraded));
		assert!(
			changes.take().wants_current_remote().is_none(),
			"taken by the one pass"
		);
	}

	changes.force(R::Requested);
	changes.force(R::SafetyNet);
	assert_eq!(
		changes.take().wants_current_remote(),
		Some(CatchUp::Now),
		"a safety-net tick does not weaken a request"
	);

	changes.force(R::SafetyNet);
	let scope = changes.take();
	changes.owe_current_remote(scope.wants_current_remote().unwrap());
	changes.force(R::InterruptedPass);
	assert_eq!(
		changes.take().wants_current_remote(),
		Some(CatchUp::Recent),
		"handed on to the pass after one that could not catch up"
	);
	changes.owe_current_remote(CatchUp::Now);
	changes.force(R::SafetyNet);
	assert_eq!(
		changes.take().wants_current_remote(),
		Some(CatchUp::Now),
		"as currently as it was asked"
	);
}

/// A reason recorded while a pass is already running belongs to the pass AFTER it: the running
/// one took its lists before that demand existed and cannot have covered it. Clearing the
/// reason when the pass ended instead dropped it — the lost-trigger hole, silent by
/// construction.
#[test]
fn a_reason_forced_after_the_take_survives_that_pass() {
	let changes = sized_pair();
	note(&changes, &create("a.txt"));
	let scope = changes.take();
	assert_eq!(scope.full_pass_reason(10), None, "nothing forced it yet");

	// ... and now, mid-pass, the rules change under it.
	changes.force(R::RulesChanged);
	// The pass ends and records the tree it read.
	changes.note_tree_size(4_000);

	assert_eq!(
		changes.take().full,
		Some(R::RulesChanged),
		"a demand that arrived mid-pass must outlive that pass"
	);
}

/// The one row only the pass itself knows: an empty baseline is a first sync whatever the
/// changelists say — and a collapsed list outranks even that.
#[test]
fn the_pass_itself_contributes_the_last_row() {
	let changes = sized_pair();
	note(&changes, &create("a.txt"));
	let scope = changes.take();
	assert_eq!(scope.full_pass_reason(10), None);
	assert_eq!(scope.full_pass_reason(0), Some(R::EmptyBaseline));

	let lossy = sized_pair();
	note(&lossy, &rescan());
	assert_eq!(lossy.take().full_pass_reason(0), Some(R::KernelDropped));
}

/// Every reason renders as a sentence a caller can show.
#[test]
fn every_reason_says_why() {
	for reason in [
		R::FirstPass,
		R::EmptyBaseline,
		R::KernelDropped,
		R::RootChanged,
		R::UnmappedLocalPath,
		R::LocalOverflow,
		R::RemoteOverflow,
		R::RemoteWiped,
		R::LocalEventsDegraded,
		R::RemoteEventsDegraded,
		R::SafetyNet,
		R::Requested,
		R::PreviousRefusal,
		R::NameCollision,
		R::DeletionHold,
		R::InterruptedPass,
		R::RulesChanged,
		R::UnappliedWork,
		R::ConflictResolved,
		R::LocalEventsUnwatched,
		R::OutsideLinkContested,
		R::ProtectedLinkGone,
	] {
		assert!(!reason.to_string().is_empty(), "{reason:?}");
	}
}

/// A watch that ends and a new one that starts with no pass in between: what changed in the gap
/// is on no list, so the new watch's first pass reads the local side whole, and only the pass
/// after it narrows again.
#[test]
fn a_new_watch_reads_its_first_pass_whole() {
	let changes = PairChanges::new();
	let ended = watched(&changes);
	changes.note_tree_size(4_000);
	note(&changes, &create("seen.txt"));
	assert_eq!(changes.take().full_pass_reason(10), None);

	changes.uncover_local(ended);
	// `gap.txt` is written here, with nothing recording it.
	let next = changes.begin_watch();
	changes.cover_local(next);
	note(&changes, &create("after.txt"));
	let (paths, full) = taken(&changes);
	assert_eq!(
		full,
		Some(R::LocalEventsUnwatched),
		"the new watch's first pass narrowed over a stretch nobody recorded"
	);
	assert_eq!(paths, ["after.txt"]);

	note(&changes, &create("later.txt"));
	assert_eq!(
		taken(&changes),
		(vec!["later.txt".to_string()], None),
		"once the gap is read, the running watch's list is evidence again"
	);
}

/// The gap a new watch reads is forced like any other reason, which keeps the first one
/// recorded: the first pass after an open, an add or a resume still says it is the first.
#[test]
fn a_watch_started_after_an_open_keeps_its_first_pass_reason() {
	let changes = PairChanges::new();
	changes.note_tree_size(4_000);
	changes.force(FullPassReason::FirstPass);
	let watch = changes.begin_watch();
	changes.cover_local(watch);
	assert_eq!(changes.take().full_pass_reason(10), Some(R::FirstPass));
	assert_eq!(
		changes.take().full_pass_reason(10),
		None,
		"the first pass read the gap too, so nothing is left over for the next"
	);
}

/// A pass that narrowed under a watch which has since stopped covering the pair reads whole, and
/// says why as a pass taking its lists now would: the watch degraded, or no watch, or a newer one
/// that has not read its first pass yet, covering it.
#[test]
fn a_pass_whose_watch_stopped_covering_reads_whole_for_the_pairs_current_reason() {
	let ended = PairChanges::new();
	let watch = watched(&ended);
	ended.uncover_local(watch);

	let superseded = PairChanges::new();
	let older = watched(&superseded);
	let newer = superseded.begin_watch();
	superseded.cover_local(newer);

	let degraded = PairChanges::new();
	let lost = watched(&degraded);
	degraded.mark_local_degraded(lost);

	for (label, changes, watch, reason) in [
		("ended", &ended, watch, R::LocalEventsUnwatched),
		("superseded", &superseded, older, R::LocalEventsUnwatched),
		("degraded", &degraded, lost, R::LocalEventsDegraded),
	] {
		assert_eq!(
			changes.degrade_if_root_replaced(watch),
			Some(reason),
			"{label}"
		);
	}
}

/// A degraded watch never compares its root again, so it lets go of it: on Windows the handle it
/// holds would keep a deleted root delete-pending until the watch ends.
#[test]
fn a_degraded_watch_lets_go_of_its_root() {
	let dir = tempfile::tempdir().unwrap();
	let changes = PairChanges::new();
	let watch = changes.begin_watch();
	let (status, _health) = tokio::sync::watch::channel(WatchStatus::default());
	changes.watch_root(WatchedRoot::open(1, watch, dir.path().to_path_buf(), status).unwrap());
	changes.cover_local(watch);
	assert!(changes.state().watched_root.is_some());

	changes.mark_local_degraded(watch);
	assert!(changes.state().watched_root.is_none());
}

/// Whether `path` names an unlisted short name below [`ROOT`], against a fake file system whose
/// directories list `listings` and nothing else: a directory not in it cannot be listed.
fn unlisted_short_name(path: &str, listings: &[(&str, &[&str])]) -> bool {
	names_unlisted_short_name(Path::new(ROOT), Path::new(path), |dir| {
		listings
			.iter()
			.find(|(listed, _)| Path::new(listed) == dir)
			.map(|(_, names)| names.iter().map(OsString::from))
			.ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
	})
}

/// A component shaped like a short name that its directory lists under that very name is a long
/// name of its own, and is keyed as it stands.
#[test]
fn a_short_looking_name_its_directory_lists_is_its_own_name() {
	assert!(!unlisted_short_name(
		"/sync/root/report~1.txt",
		&[("/sync/root", &["report~1.txt", "other.txt"])]
	));
}

/// One its directory does not list under that name is a short name for something else, or for
/// nothing any more, so it cannot be keyed.
#[test]
fn a_short_name_its_directory_does_not_list_cannot_be_keyed() {
	assert!(unlisted_short_name(
		"/sync/root/LONGFI~1.TXT",
		&[("/sync/root", &["Long file name.txt"])]
	));
}

/// Names are compared as NTFS compares them, case-insensitively.
#[test]
fn a_listed_name_differing_only_in_case_vouches_for_the_component() {
	assert!(!unlisted_short_name(
		"/sync/root/LONGFI~1.TXT",
		&[("/sync/root", &["longfi~1.txt"])]
	));
	assert!(!unlisted_short_name(
		"/sync/root/ÄRGER~1.TXT",
		&[("/sync/root", &["ärger~1.txt"])]
	));
}

/// A `~` that no digit follows is no short name: nothing is listed for it.
#[test]
fn a_tilde_without_a_digit_lists_nothing() {
	for path in [
		"/sync/root/a~b.txt",
		"/sync/root/backup~",
		"/sync/root/~$document.docx",
	] {
		assert!(!unlisted_short_name(path, &[]), "{path}");
	}
}

/// Every component below the root is checked in its own directory, and the first one its
/// directory does not list decides.
#[test]
fn each_nested_component_is_checked_in_its_own_directory() {
	let listings: &[(&str, &[&str])] = &[
		("/sync/root", &["DIRECT~1"]),
		("/sync/root/DIRECT~1", &["notes~2.md"]),
	];
	assert!(!unlisted_short_name(
		"/sync/root/DIRECT~1/notes~2.md",
		listings
	));
	assert!(unlisted_short_name(
		"/sync/root/DIRECT~1/LONGFI~1.TXT",
		listings
	));
	assert!(unlisted_short_name(
		"/sync/root/PROGRA~1/plain.txt",
		listings
	));
}

/// A directory that cannot be listed vouches for no name below it.
#[test]
fn an_unlistable_directory_vouches_for_no_name() {
	assert!(unlisted_short_name("/sync/root/gone/LONGFI~1.TXT", &[]));
}

/// The root's own spelling is the one the watch was given, short names and all, and a path
/// outside the root is another check's: neither lists anything.
#[test]
fn only_components_below_the_root_are_considered() {
	let root = Path::new("/home/RUNNER~1/sync");
	let never = |dir: &Path| -> io::Result<std::iter::Empty<OsString>> {
		panic!("listed {}", dir.display())
	};
	assert!(!names_unlisted_short_name(root, &root.join("a.txt"), never));
	assert!(!names_unlisted_short_name(
		root,
		Path::new("/elsewhere/LONGFI~1.TXT"),
		never
	));
}
