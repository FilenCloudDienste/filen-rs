#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::{
	collections::BTreeSet,
	panic::AssertUnwindSafe,
	path::{Path, PathBuf},
	sync::Arc,
	time::Duration,
};

use futures::FutureExt;
#[cfg(unix)]
use notify::RecommendedWatcher;
use notify::{
	EventHandler, EventKind, RecursiveMode, WatchedPath, Watcher, WatcherKind,
	event::{CreateKind, DataChange, Flag, MetadataKind, ModifyKind, RemoveKind, RenameMode},
};
use tokio::sync::Notify;

use super::{
	BASE_BACKOFF, Backoff, DEBOUNCE, FullPassReason, LocalWatch, MAX_BACKOFF, MAX_DEBOUNCE_BURST,
	MAX_SAFETY_NET, PairChanges, PairRoot, RemoteDoorbell, RemoteLiveness, SAFETY_NET,
	SAFETY_NET_DUTY, SOCKET_CONNECT_GRACE, SOCKET_NOT_CONNECTED, Stop, SyncReport, WatchConfig,
	WatchState, WatchStatus, WatchedRoot, backoff, local_event_handler, net_due, net_interval,
	owes_a_pass, pass_outcome, publish_pass, reached_no_server, read_both_sides_whole, settle_pass,
	start_local_watch, start_local_watcher, triggers_pass, wait_for_next_pass, wait_while_paused,
};
use crate::{
	Error, ErrorKind,
	cache::SyncRootCallback,
	sync_engine::{
		HaltReason, SyncFailure, SyncFailureStep,
		apply::{
			LOCK_FAILURE, STORE_FAILURE, StoreFailure, UNREAD_PLAN, note_lock_failure,
			test_support::{failure, halt_failure},
		},
		changes::{ROOT_CHANGED_INFO, WatchId, watched},
	},
};

fn watch_limit() -> notify::Error {
	notify::Error::new(notify::ErrorKind::MaxFilesWatch)
}

/// A watcher the OS refuses to create at all.
struct Unstartable;

impl Watcher for Unstartable {
	fn new<F: EventHandler>(_: F, _: notify::Config) -> notify::Result<Self> {
		Err(notify::Error::generic("no watcher backend"))
	}
	fn watch(&mut self, _: &Path, _: RecursiveMode) -> notify::Result<()> {
		unreachable!("never created")
	}
	fn unwatch(&mut self, _: &Path) -> notify::Result<()> {
		unreachable!("never created")
	}
	fn kind() -> WatcherKind {
		WatcherKind::NullWatcher
	}
}

/// A watcher that starts, then runs out of OS watches part-way through the tree.
struct OverLimit;

impl Watcher for OverLimit {
	fn new<F: EventHandler>(_: F, _: notify::Config) -> notify::Result<Self> {
		Ok(Self)
	}
	fn watch(&mut self, _: &Path, _: RecursiveMode) -> notify::Result<()> {
		Err(watch_limit())
	}
	fn unwatch(&mut self, _: &Path) -> notify::Result<()> {
		Ok(())
	}
	fn kind() -> WatcherKind {
		WatcherKind::NullWatcher
	}
}

/// A watcher that starts and covers the whole tree. It keeps its handler where a test can reach
/// it, to deliver what the OS would, even after the watch it served has ended: notify's own
/// backends deliver from a thread that a dropped watcher does not wait for.
struct Healthy {
	handler: Option<Box<dyn EventHandler>>,
}

impl Watcher for Healthy {
	fn new<F: EventHandler>(handler: F, _: notify::Config) -> notify::Result<Self> {
		Ok(Self {
			handler: Some(Box::new(handler)),
		})
	}
	fn watch(&mut self, _: &Path, _: RecursiveMode) -> notify::Result<()> {
		Ok(())
	}
	fn unwatch(&mut self, _: &Path) -> notify::Result<()> {
		Ok(())
	}
	fn kind() -> WatcherKind {
		WatcherKind::NullWatcher
	}
}

/// Start a watch's local half on `changes` at `root` the way the watch itself does, with watcher
/// `W`, and the receiving end of its status.
fn start_local<W: Watcher>(
	changes: &Arc<PairChanges>,
	root: &Path,
) -> (LocalWatch<W>, tokio::sync::watch::Receiver<WatchStatus>) {
	start_local_reading::<W>(changes, root, root)
}

/// [`start_local`] for a pair whose passes read the root as `read_root`, a link to `root`.
fn start_local_reading<W: Watcher>(
	changes: &Arc<PairChanges>,
	root: &Path,
	read_root: &Path,
) -> (LocalWatch<W>, tokio::sync::watch::Receiver<WatchStatus>) {
	let (local, _status, health) =
		start_watching::<W>(changes, root, read_root, Arc::new(Notify::new()));
	(local, health)
}

/// [`start_local_reading`] with the doorbell `dirty` the watcher rings, keeping both ends of the
/// status: the sending end is what the loop hands every later call of the watch.
fn start_watching<W: Watcher>(
	changes: &Arc<PairChanges>,
	root: &Path,
	read_root: &Path,
	dirty: Arc<Notify>,
) -> (
	LocalWatch<W>,
	tokio::sync::watch::Sender<WatchStatus>,
	tokio::sync::watch::Receiver<WatchStatus>,
) {
	let (status, health) = tokio::sync::watch::channel(WatchStatus::default());
	let local = start_local_watch::<W>(
		1,
		root.to_path_buf(),
		read_root.to_path_buf(),
		PairRoot::Directory,
		dirty,
		&status,
		Arc::clone(changes),
	);
	(local, status, health)
}

/// A watch that lost local coverage costs only that watch: the next one on the same pair starts
/// healthy, says so on its status, and narrows its passes again once its first has read the gap
/// before it.
#[test]
fn a_new_watch_after_a_degraded_one_starts_healthy() {
	let root = tempfile::tempdir().unwrap();
	let changes = Arc::new(PairChanges::new());
	let (lost, health) = start_local::<OverLimit>(&changes, root.path());
	assert_eq!(
		health.borrow().local_events_degraded.as_deref(),
		Some("OS file watch limit reached.")
	);
	assert_eq!(
		changes.take().full_pass_reason(10),
		Some(FullPassReason::LocalEventsDegraded)
	);
	drop(lost);

	let (_watching, health) = start_local::<Healthy>(&changes, root.path());
	assert_eq!(
		health.borrow().local_events_degraded,
		None,
		"the coverage the last watch lost is this one's"
	);
	assert_eq!(
		changes.take().full_pass_reason(10),
		Some(FullPassReason::LocalEventsUnwatched),
		"its first pass reads the stretch before it"
	);
	assert_eq!(
		changes.take().full_pass_reason(10),
		None,
		"and the passes after it narrow again"
	);
}

/// A watcher error delivered after its watch ended (notify's delivery thread is not joined when
/// its watcher is dropped) belongs to that watch, not to the one started since.
#[test]
fn a_stopped_watchers_late_error_does_not_degrade_the_next_watch() {
	let root = tempfile::tempdir().unwrap();
	let changes = Arc::new(PairChanges::new());
	let (mut ended, _ended_health) = start_local::<Healthy>(&changes, root.path());
	let mut late = ended
		.watcher
		.as_mut()
		.and_then(|watcher| watcher.handler.take())
		.expect("a watcher that started");
	drop(ended);

	let (_watching, health) = start_local::<Healthy>(&changes, root.path());
	late.handle_event(Err(watch_limit()));
	assert_eq!(health.borrow().local_events_degraded, None);
	assert_eq!(
		changes.take().full_pass_reason(10),
		Some(FullPassReason::LocalEventsUnwatched)
	);
	assert_eq!(
		changes.take().full_pass_reason(10),
		None,
		"the running watch lost nothing"
	);
}

/// A watch that ends after a newer one on the same pair started gives up its own coverage, not
/// the newer watch's.
#[test]
fn an_ended_watch_does_not_uncover_the_one_started_after_it() {
	let root = tempfile::tempdir().unwrap();
	let changes = Arc::new(PairChanges::new());
	let (ended, _ended_health) = start_local::<Healthy>(&changes, root.path());
	let (_watching, _health) = start_local::<Healthy>(&changes, root.path());
	drop(ended);
	assert_eq!(
		changes.take().full_pass_reason(10),
		Some(FullPassReason::LocalEventsUnwatched)
	);
	assert_eq!(
		changes.take().full_pass_reason(10),
		None,
		"the newer watch still records every local change"
	);
}

/// A remote subscription the cache refused reads the remote half whole, and is not a local
/// problem: the watch's local status stays clear.
#[test]
fn a_refused_remote_subscription_never_reads_as_a_local_degrade() {
	let root = tempfile::tempdir().unwrap();
	let changes = Arc::new(PairChanges::new());
	changes.refuse_remote();
	let (_watching, health) = start_local::<Healthy>(&changes, root.path());
	assert_eq!(health.borrow().local_events_degraded, None);
	assert_eq!(
		changes.take().full_pass_reason(10),
		Some(FullPassReason::RemoteEventsDegraded)
	);
}

/// A watcher that reports its own overflow (notify's rescan notice, as inotify, FSEvents and,
/// since notify 9, Windows give one) costs the one pass that reads the tree whole, and nothing
/// more: the watch still covers the tree, so it is not degraded and the passes after narrow again.
#[test]
fn a_reported_overflow_costs_one_whole_pass_and_leaves_the_watch_healthy() {
	let root = tempfile::tempdir().unwrap();
	let changes = Arc::new(PairChanges::new());
	let (mut watching, health) = start_local::<Healthy>(&changes, root.path());
	assert_eq!(
		changes.take().full_pass_reason(10),
		Some(FullPassReason::LocalEventsUnwatched)
	);

	watching
		.watcher
		.as_mut()
		.and_then(|watcher| watcher.handler.as_mut())
		.expect("a watcher that started")
		.handle_event(Ok(
			notify::Event::new(EventKind::Other).set_flag(Flag::Rescan)
		));
	assert_eq!(
		changes.take().full_pass_reason(10),
		Some(FullPassReason::KernelDropped)
	);
	assert_eq!(
		changes.take().full_pass_reason(10),
		None,
		"the watcher still sees every change after the one it lost"
	);
	assert_eq!(health.borrow().local_events_degraded, None);
}

/// A watch whose root is removed or renamed away stops covering the tree without an error of its own
/// (inotify drops the watch with the directory, notify's Windows backend reports the removal and
/// stops watching), so it is degraded from then on, and says so on its status: the passes after
/// it read the local side whole even though no error arrived.
#[test]
fn a_removed_watch_root_degrades_the_watch() {
	// FSEvents marks a real change to the root with `ROOT_CHANGED` (a plain rename or removal on
	// the root there may be a stale flag, see
	// `a_stale_rename_or_removal_flag_on_the_root_leaves_the_watch_healthy`); inotify and the
	// Windows backend report it plainly.
	let mut removals = vec![(
		"root changed",
		notify::Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::From)))
			.set_info(ROOT_CHANGED_INFO),
	)];
	if cfg!(not(target_os = "macos")) {
		removals.push((
			"removed",
			notify::Event::new(EventKind::Remove(RemoveKind::Folder)),
		));
		removals.push((
			"renamed away",
			notify::Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::From))),
		));
	}
	for (label, event) in removals {
		let root = tempfile::tempdir().unwrap();
		let changes = Arc::new(PairChanges::new());
		let (mut watching, health) = start_local::<Healthy>(&changes, root.path());
		assert_eq!(
			changes.take().full_pass_reason(10),
			Some(FullPassReason::LocalEventsUnwatched),
			"{label}"
		);

		watching
			.watcher
			.as_mut()
			.and_then(|watcher| watcher.handler.as_mut())
			.expect("a watcher that started")
			.handle_event(Ok(event.add_path(root.path().into())));
		for _ in 0..2 {
			assert_eq!(
				changes.take().full_pass_reason(10),
				Some(FullPassReason::LocalEventsDegraded),
				"{label}"
			);
		}
		assert_eq!(
			health.borrow().local_events_degraded.as_deref(),
			Some("the watch root itself was renamed or removed"),
			"{label}"
		);
	}
}

/// FSEvents keeps a path's rename and removal flags for a while after the change and repeats them
/// on that path's later events, without `ROOT_CHANGED`. On a root renamed into place shortly before
/// the watch started, such an event (a permission or tag change on the root) is no change to the
/// root, which a `WatchRoot` stream always reports with `ROOT_CHANGED`: the watch stays healthy,
/// and the pass after it narrows to the root.
#[cfg(target_os = "macos")]
#[test]
fn a_stale_rename_or_removal_flag_on_the_root_leaves_the_watch_healthy() {
	for (label, kind) in [
		(
			"renamed",
			EventKind::Modify(ModifyKind::Name(RenameMode::Any)),
		),
		("removed", EventKind::Remove(RemoveKind::Folder)),
	] {
		let root = tempfile::tempdir().unwrap();
		let changes = Arc::new(PairChanges::new());
		changes.note_tree_size(100);
		let (mut watching, health) = start_local::<Healthy>(&changes, root.path());
		changes.take();

		handler_of(&mut watching)
			.handle_event(Ok(notify::Event::new(kind).add_path(root.path().into())));
		assert_eq!(changes.take().full_pass_reason(10), None, "{label}");
		assert_eq!(health.borrow().local_events_degraded, None, "{label}");
	}
}

/// A change to a directory below the root, or to the root's own metadata, is an ordinary event:
/// the watch stays healthy and the pass after it narrows to it.
#[test]
fn a_change_below_the_root_or_to_its_metadata_leaves_the_watch_healthy() {
	let root = tempfile::tempdir().unwrap();
	let changes = Arc::new(PairChanges::new());
	// A tree big enough that two changed paths stay under the changelist's cap.
	changes.note_tree_size(100);
	let (mut watching, health) = start_local::<Healthy>(&changes, root.path());
	changes.take();

	let handler = watching
		.watcher
		.as_mut()
		.and_then(|watcher| watcher.handler.as_mut())
		.expect("a watcher that started");
	handler.handle_event(Ok(notify::Event::new(EventKind::Remove(
		RemoveKind::Folder,
	))
	.add_path(root.path().join("sub"))));
	handler.handle_event(Ok(notify::Event::new(EventKind::Modify(
		ModifyKind::Metadata(MetadataKind::WriteTime),
	))
	.add_path(root.path().into())));
	assert_eq!(changes.take().full_pass_reason(10), None);
	assert_eq!(health.borrow().local_events_degraded, None);
}

/// A directory `root` of its own inside `dir`, so a test can rename it away and put another at its
/// path.
fn root_in(dir: &tempfile::TempDir) -> PathBuf {
	let root = dir.path().join("root");
	std::fs::create_dir(&root).unwrap();
	root
}

/// Rename `root` away and create a new directory at its path. On Windows that is a folder deleted
/// in Explorer (a move to the Recycle Bin) and made again, and the watcher reports neither.
fn replace(root: &Path) {
	std::fs::rename(root, root.with_file_name("moved")).unwrap();
	std::fs::create_dir(root).unwrap();
}

/// Take the first pass's lists, and with them the watch that covers the pair, as a narrowed pass
/// would.
fn covering(changes: &PairChanges) -> WatchId {
	changes
		.take()
		.narrowed_under()
		.expect("a watch covers the pair")
}

/// The handler of a watch's fake watcher, to deliver what the OS would.
fn handler_of(watching: &mut LocalWatch<Healthy>) -> &mut Box<dyn EventHandler> {
	watching
		.watcher
		.as_mut()
		.and_then(|watcher| watcher.handler.as_mut())
		.expect("a watcher that started")
}

/// A watch whose root was renamed away and replaced by a new directory at the same path, with no
/// event on the root (a Windows rename or move of the root, a renamed ancestor on Linux), is
/// degraded by the check a narrowed pass makes first: that pass and every later one read the local
/// side whole, and the status says the root changed. What the watcher goes on reporting under the
/// old paths, about the moved tree, narrows nothing.
#[test]
fn a_watch_root_replaced_without_an_event_degrades_the_watch() {
	let dir = tempfile::tempdir().unwrap();
	let root = root_in(&dir);
	let changes = Arc::new(PairChanges::new());
	changes.note_tree_size(100);
	let (mut watching, health) = start_local::<Healthy>(&changes, &root);
	let watch = covering(&changes);

	replace(&root);
	handler_of(&mut watching).handle_event(Ok(notify::Event::new(EventKind::Modify(
		ModifyKind::Data(DataChange::Content),
	))
	.add_path(root.join("a.txt"))));
	assert_eq!(
		changes.degrade_if_root_replaced(watch),
		Some(FullPassReason::LocalEventsDegraded)
	);
	for _ in 0..2 {
		assert_eq!(
			changes.take().full_pass_reason(10),
			Some(FullPassReason::LocalEventsDegraded)
		);
	}
	assert_eq!(
		health.borrow().local_events_degraded.as_deref(),
		Some("the watch root itself was renamed or removed")
	);
}

/// A watch root that is gone when a narrowed pass checks it, with nothing at its path, degrades
/// the watch the same way.
#[test]
fn a_watch_root_missing_at_the_check_degrades_the_watch() {
	let dir = tempfile::tempdir().unwrap();
	let root = root_in(&dir);
	let changes = Arc::new(PairChanges::new());
	let (_watching, health) = start_local::<Healthy>(&changes, &root);
	let watch = covering(&changes);

	std::fs::rename(&root, dir.path().join("moved")).unwrap();
	assert_eq!(
		changes.degrade_if_root_replaced(watch),
		Some(FullPassReason::LocalEventsDegraded)
	);
	assert_eq!(
		changes.take().full_pass_reason(10),
		Some(FullPassReason::LocalEventsDegraded)
	);
	assert_eq!(
		health.borrow().local_events_degraded.as_deref(),
		Some("the watch root itself was renamed or removed")
	);
}

/// On Linux a renamed ancestor of the root gives no event either: inotify watches the tree's own
/// directories, which keep their identity, and goes on reporting it under the old paths. Unix only:
/// Windows refuses to rename a directory with anything open below it, and the watcher holds the
/// root open.
#[cfg(unix)]
#[test]
fn a_renamed_ancestor_of_the_watch_root_degrades_the_watch() {
	let dir = tempfile::tempdir().unwrap();
	let parent = dir.path().join("parent");
	let root = parent.join("root");
	std::fs::create_dir_all(&root).unwrap();
	let changes = Arc::new(PairChanges::new());
	let (_watching, _health) = start_local::<Healthy>(&changes, &root);
	let watch = covering(&changes);

	std::fs::rename(&parent, dir.path().join("renamed")).unwrap();
	assert_eq!(
		changes.degrade_if_root_replaced(watch),
		Some(FullPassReason::LocalEventsDegraded)
	);
	assert_eq!(
		changes.take().full_pass_reason(10),
		Some(FullPassReason::LocalEventsDegraded)
	);
}

/// A root that is still the directory the watch started on passes the check, changes below it
/// included, and the pass narrows to what the watcher reported.
#[test]
fn an_unchanged_watch_root_still_narrows_the_pass() {
	let dir = tempfile::tempdir().unwrap();
	let root = root_in(&dir);
	let changes = Arc::new(PairChanges::new());
	changes.note_tree_size(100);
	let (mut watching, health) = start_local::<Healthy>(&changes, &root);
	let watch = covering(&changes);

	std::fs::write(root.join("a.txt"), b"a").unwrap();
	handler_of(&mut watching)
		.handle_event(Ok(
			notify::Event::new(EventKind::Create(CreateKind::File)).add_path(root.join("a.txt"))
		));
	assert_eq!(changes.degrade_if_root_replaced(watch), None);
	let scope = changes.take();
	assert_eq!(scope.full_pass_reason(10), None);
	assert_eq!(scope.sizes(), (1, 0));
	assert_eq!(health.borrow().local_events_degraded, None);
}

/// A pass that narrowed under a watch which then lost its root, by the root's own event, still
/// fails the check it makes after reading: the event degrades the watch, which no longer vouches
/// for the list the pass narrowed to, and the paths it re-observed sit in whatever replaced the
/// root.
#[test]
fn a_pass_whose_watch_lost_its_root_after_it_narrowed_fails_the_check() {
	let dir = tempfile::tempdir().unwrap();
	let root = root_in(&dir);
	let changes = Arc::new(PairChanges::new());
	changes.note_tree_size(100);
	let (mut watching, _health) = start_local::<Healthy>(&changes, &root);
	changes.take();
	std::fs::write(root.join("a.txt"), b"a").unwrap();
	handler_of(&mut watching)
		.handle_event(Ok(
			notify::Event::new(EventKind::Create(CreateKind::File)).add_path(root.join("a.txt"))
		));
	let scope = changes.take();
	assert_eq!(scope.full_pass_reason(10), None);

	replace(&root);
	handler_of(&mut watching).handle_event(Ok(notify::Event::new(EventKind::Modify(
		ModifyKind::Name(RenameMode::From),
	))
	.add_path(root.clone())));
	assert_eq!(
		changes.degrade_if_root_replaced(scope.narrowed_under().unwrap()),
		Some(FullPassReason::LocalEventsDegraded)
	);
}

/// A pair whose stored root is a link, retargeted after the watch started, has its passes reading
/// the new target while the watcher reports the old one: the check follows the link as the passes
/// do, and degrades the watch. Unix only: the test makes a symbolic link, which Windows lets only
/// an elevated or developer-mode process make.
#[cfg(unix)]
#[test]
fn a_watch_whose_root_link_is_retargeted_is_degraded_by_the_check() {
	let dir = tempfile::tempdir().unwrap();
	let (first, second) = (dir.path().join("first"), dir.path().join("second"));
	std::fs::create_dir(&first).unwrap();
	std::fs::create_dir(&second).unwrap();
	let link = dir.path().join("root");
	std::os::unix::fs::symlink(&first, &link).unwrap();
	let changes = Arc::new(PairChanges::new());
	let (_watching, health) =
		start_local_reading::<Healthy>(&changes, &std::fs::canonicalize(&first).unwrap(), &link);
	let watch = covering(&changes);

	std::fs::remove_file(&link).unwrap();
	std::os::unix::fs::symlink(&second, &link).unwrap();
	assert_eq!(
		changes.degrade_if_root_replaced(watch),
		Some(FullPassReason::LocalEventsDegraded)
	);
	assert_eq!(
		health.borrow().local_events_degraded.as_deref(),
		Some("the watch root itself was renamed or removed")
	);
}

/// A watch reads its root's identity without holding the root open: an open descriptor would keep
/// the volume holding it from being unmounted or ejected while the watch runs.
#[cfg(unix)]
#[test]
fn a_watch_holds_no_descriptor_on_its_root() {
	let dir = tempfile::tempdir().unwrap();
	let root = root_in(&dir);
	let held = std::fs::File::open(&root).unwrap();
	assert_eq!(descriptors_on(&root), 1, "a descriptor on the root is seen");
	drop(held);

	let changes = Arc::new(PairChanges::new());
	let (_watching, health) = start_local::<Healthy>(&changes, &root);
	assert_eq!(health.borrow().local_events_degraded, None);
	assert_eq!(descriptors_on(&root), 0);
}

/// How many of this process's open descriptors are on `path`, matched by inode alone: macOS reports
/// a directory descriptor's inode through `/dev/fd` but the device of `/dev` itself.
#[cfg(unix)]
fn descriptors_on(path: &Path) -> usize {
	let inode = std::fs::metadata(path).unwrap().ino();
	std::fs::read_dir("/dev/fd")
		.unwrap()
		.filter_map(Result::ok)
		.filter(|fd| std::fs::metadata(fd.path()).is_ok_and(|open| open.ino() == inode))
		.count()
}

/// A watch superseded by a newer one has no root to answer for: its root replaced, or offered
/// late, degrades neither the newer watch nor its own status.
#[test]
fn a_superseded_watchs_root_never_degrades_the_newer_watch() {
	let dir = tempfile::tempdir().unwrap();
	let (old_root, new_root) = (dir.path().join("old"), dir.path().join("new"));
	std::fs::create_dir(&old_root).unwrap();
	std::fs::create_dir(&new_root).unwrap();
	let changes = Arc::new(PairChanges::new());
	let (ended, ended_health) = start_local::<Healthy>(&changes, &old_root);
	let (_watching, health) = start_local::<Healthy>(&changes, &new_root);
	let watch = covering(&changes);

	let (status, late_health) = tokio::sync::watch::channel(WatchStatus::default());
	changes.watch_root(WatchedRoot::open(1, ended.id, old_root.clone(), status).unwrap());
	replace(&old_root);
	assert_eq!(changes.degrade_if_root_replaced(watch), None);
	drop(ended);
	assert_eq!(changes.take().full_pass_reason(10), None);
	assert_eq!(health.borrow().local_events_degraded, None);
	assert_eq!(ended_health.borrow().local_events_degraded, None);
	assert_eq!(late_health.borrow().local_events_degraded, None);
}

/// A root the watch cannot open when it starts leaves nothing to check its passes against, so the
/// watch starts degraded and says why, as for a watcher that could not cover the tree.
#[test]
fn a_watch_whose_root_cannot_be_opened_starts_degraded() {
	let dir = tempfile::tempdir().unwrap();
	let changes = Arc::new(PairChanges::new());
	let (_watching, health) = start_local::<Healthy>(&changes, &dir.path().join("missing"));
	assert!(health.borrow().local_events_degraded.is_some());
	assert_eq!(
		changes.take().full_pass_reason(10),
		Some(FullPassReason::LocalEventsDegraded)
	);
}

/// Regression guard: a watch whose loop unwinds still gives up the pair's local coverage, so the
/// passes after it read the local side whole rather than trust a list nothing fills.
#[test]
fn a_watch_that_unwinds_gives_its_coverage_up() {
	let root = tempfile::tempdir().unwrap();
	let changes = Arc::new(PairChanges::new());
	let unwound = std::panic::catch_unwind(AssertUnwindSafe(|| {
		let _watching = start_local::<Healthy>(&changes, root.path());
		panic!("the loop panicked");
	}));
	assert!(unwound.is_err());
	for _ in 0..2 {
		assert_eq!(
			changes.take().full_pass_reason(10),
			Some(FullPassReason::LocalEventsUnwatched)
		);
	}
}

/// A watcher that cannot be set up must not take the watch down with it: the watch starts on
/// the safety net alone, and says so on its status instead of failing.
#[test]
fn a_watcher_that_cannot_start_leaves_the_watch_degraded_not_failed() {
	let (status, health) = tokio::sync::watch::channel(WatchStatus::default());
	assert!(
		start_local_watcher::<Unstartable>(1, Path::new("/sync/root"), |_| {}, &status).is_none()
	);
	let degraded = health.borrow().local_events_degraded.clone();
	assert_eq!(degraded.as_deref(), Some("no watcher backend"));
	assert_eq!(health.borrow().remote_events_degraded, None);
}

/// A watcher that covered only part of the tree is kept, since it still reports that part, and
/// the watch is marked degraded.
#[test]
fn a_watcher_over_the_watch_limit_is_kept_and_reported() {
	let (status, health) = tokio::sync::watch::channel(WatchStatus::default());
	assert!(
		start_local_watcher::<OverLimit>(1, Path::new("/sync/root"), |_| {}, &status).is_some()
	);
	assert_eq!(
		health.borrow().local_events_degraded.as_deref(),
		Some("OS file watch limit reached.")
	);
}

/// A watcher error at runtime wakes the loop (whatever the watcher lost is caught one debounce
/// later, not at the safety net), marks the watch degraded, and keeps the first error.
#[tokio::test(start_paused = true)]
async fn a_watcher_error_wakes_the_loop_and_marks_the_watch_degraded() {
	let (_shutdown_tx, _removed_tx, mut stop) = stop();
	let dirty = Arc::new(Notify::new());
	let mut safety_net = safety_net().await;
	let (_rules_tx, mut rules) = user_ignore();
	let (status, health) = tokio::sync::watch::channel(WatchStatus::default());
	let changes = Arc::new(PairChanges::new());
	let watch = watched(&changes);
	let mut handler = local_event_handler(
		1,
		PathBuf::from("/sync/root"),
		PairRoot::Directory,
		Arc::clone(&dirty),
		status.clone(),
		Arc::clone(&changes),
		watch,
	);

	handler(Err(watch_limit()));
	assert_eq!(
		changes.take().full_pass_reason(10),
		Some(FullPassReason::LocalEventsDegraded),
		"a watcher error costs coverage nothing can narrow down again"
	);
	let start = tokio::time::Instant::now();
	assert!(
		wait_for_next_pass(
			&mut stop,
			&dirty,
			&Notify::new(),
			&mut safety_net,
			&mut rules,
			DEBOUNCE,
			None
		)
		.await
	);
	assert_eq!(
		start.elapsed(),
		DEBOUNCE,
		"a watcher error must wake the loop, not wait for the safety net"
	);
	assert_eq!(
		health.borrow().local_events_degraded.as_deref(),
		Some("OS file watch limit reached.")
	);

	handler(Err(notify::Error::generic("read failed")));
	assert_eq!(
		health.borrow().local_events_degraded.as_deref(),
		Some("OS file watch limit reached."),
		"the first error is the one that cost the coverage"
	);

	// A pass finishing afterwards does not clear it: the lost coverage does not come back.
	let boom = failure("", SyncFailureStep::Pass, ErrorKind::Reqwest, "boom");
	publish_pass(&status, 1, Some(boom.clone()));
	let WatchStatus {
		consecutive_failures,
		last_failure,
		state,
		local_events_degraded,
		remote_events_degraded,
	} = health.borrow().clone();
	assert_eq!(
		(
			consecutive_failures,
			state,
			local_events_degraded.as_deref(),
			remote_events_degraded
		),
		(
			1,
			WatchState::Running,
			Some("OS file watch limit reached."),
			None
		)
	);
	assert!(
		last_failure.is_some_and(|published| Arc::ptr_eq(&published.error, &boom.error)),
		"the pass's failure is published"
	);
}

/// A safety-net interval as `run_loop` sets one up: the immediate first tick consumed, so the
/// next one is a full [`SAFETY_NET`] away.
async fn safety_net() -> tokio::time::Interval {
	let mut interval = tokio::time::interval(SAFETY_NET);
	interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
	interval.tick().await;
	interval
}

/// The device-wide user ignore signal as the loop holds one, plus the sender the engine's
/// `set_user_ignore` fires.
fn user_ignore() -> (
	tokio::sync::watch::Sender<u64>,
	tokio::sync::watch::Receiver<u64>,
) {
	tokio::sync::watch::channel(0)
}

/// A [`Stop`] as the loop holds one, plus the two senders that can trip it: the handle's
/// shutdown, and the engine's per-pair removal signal.
fn stop() -> (
	tokio::sync::oneshot::Sender<()>,
	tokio::sync::watch::Sender<bool>,
	Stop,
) {
	let (shutdown_tx, handle) = tokio::sync::oneshot::channel();
	let (removed_tx, removed) = tokio::sync::watch::channel(false);
	(
		shutdown_tx,
		removed_tx,
		Stop {
			handle,
			removed,
			handle_gone: false,
		},
	)
}

fn event(kind: EventKind, paths: &[&str]) -> notify::Event {
	notify::Event {
		kind,
		paths: paths.iter().map(PathBuf::from).collect(),
		attrs: Default::default(),
	}
}

#[test]
fn only_the_engines_own_staging_writes_are_filtered_out() {
	let root = Path::new("/sync/root");
	// Real changes wake the loop.
	assert!(triggers_pass(
		root,
		PairRoot::Directory,
		&event(EventKind::Create(CreateKind::File), &["/sync/root/a.txt"])
	));
	// The rename that commits a download does too — it is the real file appearing.
	assert!(triggers_pass(
		root,
		PairRoot::Directory,
		&event(
			EventKind::Modify(ModifyKind::Name(RenameMode::Any)),
			&["/sync/root/a.txt"]
		)
	));
	// A pathless rescan notice always counts.
	assert!(triggers_pass(
		root,
		PairRoot::Directory,
		&event(EventKind::Other, &[])
	));
	// A path outside the root is not ours to classify.
	assert!(triggers_pass(
		root,
		PairRoot::Directory,
		&event(
			EventKind::Create(CreateKind::File),
			&["/elsewhere/x.filendl"]
		)
	));
	// The engine's own staging writes do not.
	assert!(!triggers_pass(
		root,
		PairRoot::Directory,
		&event(
			EventKind::Create(CreateKind::File),
			&["/sync/root/sub/dee76e0e-0000-0000-0000-000000000000.filendl"]
		)
	));
	assert!(!triggers_pass(
		root,
		PairRoot::Directory,
		&event(
			EventKind::Create(CreateKind::File),
			&["/sync/root/.filen-sync-trash/gone.txt"]
		)
	));
	// Nor does anything in filen-sync's trash, at the root or nested, the folder itself included.
	for path in [
		"/sync/root/.filen.trash.local",
		"/sync/root/.filen.trash.local/old.txt",
		"/sync/root/Photos/.filen.trash.local/deep/x.jpg",
	] {
		assert!(
			!triggers_pass(
				root,
				PairRoot::Directory,
				&event(EventKind::Create(CreateKind::File), &[path])
			),
			"{path}"
		);
	}
	// Only the exact name is filen-sync's.
	for path in [
		"/sync/root/.filen.trash.local.txt",
		"/sync/root/Photos/.Filen.Trash.Local/y.txt",
	] {
		assert!(
			triggers_pass(
				root,
				PairRoot::Directory,
				&event(EventKind::Create(CreateKind::File), &[path])
			),
			"{path}"
		);
	}
	// Nor does anything in the account's data directory of a pair rooted at the drive, in any case,
	// the directory itself included; a `.filen` deeper down, a longer name, and the same paths in a
	// pair rooted at a directory do.
	for path in [
		"/sync/root/.filen",
		"/sync/root/.filen/chats/a.bin",
		"/sync/root/.FILEN/y.txt",
	] {
		let created = event(EventKind::Create(CreateKind::File), &[path]);
		assert!(!triggers_pass(root, PairRoot::Drive, &created), "{path}");
		assert!(triggers_pass(root, PairRoot::Directory, &created), "{path}");
	}
	for path in ["/sync/root/Photos/.filen/x.jpg", "/sync/root/.filen.txt"] {
		assert!(
			triggers_pass(
				root,
				PairRoot::Drive,
				&event(EventKind::Create(CreateKind::File), &[path])
			),
			"{path}"
		);
	}
	// A batch that mentions both still wakes the loop, for the real path.
	assert!(triggers_pass(
		root,
		PairRoot::Directory,
		&event(
			EventKind::Create(CreateKind::File),
			&["/sync/root/.filen-sync-trash/gone.txt", "/sync/root/a.txt"]
		)
	));
}

/// The retry after a failed pass must be governed by the backoff alone. Nothing wakes the loop
/// during an outage that leaves the tree quiescent — no local writes, no remote batches — so if
/// the backoff is only a *prefix* to the usual wait, the retry lands on the safety-net cadence
/// and the backoff schedule is decoration. New device-wide patterns are no exception: a loop
/// backing off is applying nothing for them to stop, and letting them cut the timer short would
/// turn a setter call into an on-demand retry against whatever is failing.
#[tokio::test(start_paused = true)]
async fn a_failed_pass_retries_on_the_backoff_schedule() {
	let (_shutdown_tx, _removed_tx, mut stop) = stop();
	let dirty = Notify::new();
	let mut safety_net = safety_net().await;
	let (rules_tx, mut rules) = user_ignore();

	let start = tokio::time::Instant::now();
	assert!(
		wait_for_next_pass(
			&mut stop,
			&dirty,
			&Notify::new(),
			&mut safety_net,
			&mut rules,
			DEBOUNCE,
			Some(Backoff {
				delay: BASE_BACKOFF,
				reconnected: None,
			})
		)
		.await,
		"a backoff that elapsed means retry, not stop"
	);
	assert_eq!(
		start.elapsed(),
		BASE_BACKOFF,
		"the backoff is the whole wait before the retry"
	);

	rules_tx.send_modify(|version| *version += 1);
	let start = tokio::time::Instant::now();
	assert!(
		wait_for_next_pass(
			&mut stop,
			&dirty,
			&Notify::new(),
			&mut safety_net,
			&mut rules,
			DEBOUNCE,
			Some(Backoff {
				delay: BASE_BACKOFF,
				reconnected: None,
			})
		)
		.await
	);
	assert_eq!(
		start.elapsed(),
		BASE_BACKOFF,
		"new patterns must not turn the backoff into an on-demand retry"
	);
}

/// A caller's request for a pass ends a healthy wait at the debounce, like a change, and cuts a
/// failure backoff short where a change cannot: a "sync now" pressed after fixing what failed
/// must not wait out up to [`MAX_BACKOFF`] doing nothing.
#[tokio::test(start_paused = true)]
async fn a_requested_pass_runs_at_the_debounce_and_through_a_backoff() {
	let (_shutdown_tx, _removed_tx, mut stop) = stop();
	let dirty = Notify::new();
	let requested = Notify::new();
	let mut safety_net = safety_net().await;
	let (_rules_tx, mut rules) = user_ignore();

	requested.notify_one();
	let start = tokio::time::Instant::now();
	assert!(
		wait_for_next_pass(
			&mut stop,
			&dirty,
			&requested,
			&mut safety_net,
			&mut rules,
			DEBOUNCE,
			None
		)
		.await
	);
	assert_eq!(
		start.elapsed(),
		DEBOUNCE,
		"a request waits out the debounce"
	);

	requested.notify_one();
	dirty.notify_one();
	let start = tokio::time::Instant::now();
	assert!(
		wait_for_next_pass(
			&mut stop,
			&dirty,
			&requested,
			&mut safety_net,
			&mut rules,
			DEBOUNCE,
			Some(Backoff {
				delay: MAX_BACKOFF,
				reconnected: None,
			})
		)
		.await
	);
	assert_eq!(
		start.elapsed(),
		Duration::ZERO,
		"a request must cut the backoff short"
	);
	assert!(
		dirty.notified().now_or_never().is_some(),
		"the change event must still be pending, not consumed by the backoff"
	);
}

/// After a pass that could not reach the server, the socket connecting again ends the backoff:
/// the network is back, and the retry must not wait out up to [`MAX_BACKOFF`] for it.
#[tokio::test(start_paused = true)]
async fn an_offline_backoff_ends_when_the_socket_connects() {
	let (_shutdown_tx, _removed_tx, mut stop) = stop();
	let mut safety_net = safety_net().await;
	let (_rules_tx, mut rules) = user_ignore();
	let (connection, mut connected) = tokio::sync::watch::channel(());

	let (dirty, requested) = (Notify::new(), Notify::new());
	let start = tokio::time::Instant::now();
	let (retry, ()) = tokio::join!(
		wait_for_next_pass(
			&mut stop,
			&dirty,
			&requested,
			&mut safety_net,
			&mut rules,
			DEBOUNCE,
			Some(Backoff {
				delay: MAX_BACKOFF,
				reconnected: Some(&mut connected),
			})
		),
		async {
			tokio::time::sleep(Duration::from_secs(3)).await;
			connection.send_replace(());
		}
	);
	assert!(retry, "a connection means retry, not stop");
	assert_eq!(
		start.elapsed(),
		Duration::from_secs(3),
		"the retry runs as the socket connects"
	);
}

/// Only a connection the wait has not seen ends it: one from before the failed pass, which the
/// loop marks seen as the pass starts, says nothing about what that pass failed on. Nor does a
/// listener the socket dropped: a closed channel must not turn the backoff into a hot loop.
#[tokio::test(start_paused = true)]
async fn a_seen_connection_or_a_dropped_listener_leaves_the_backoff_whole() {
	let (_shutdown_tx, _removed_tx, mut stop) = stop();
	let mut safety_net = safety_net().await;
	let (_rules_tx, mut rules) = user_ignore();
	let (connection, mut connected) = tokio::sync::watch::channel(());

	connection.send_replace(());
	connected.mark_unchanged();
	let start = tokio::time::Instant::now();
	assert!(
		wait_for_next_pass(
			&mut stop,
			&Notify::new(),
			&Notify::new(),
			&mut safety_net,
			&mut rules,
			DEBOUNCE,
			Some(Backoff {
				delay: BASE_BACKOFF,
				reconnected: Some(&mut connected),
			})
		)
		.await
	);
	assert_eq!(
		start.elapsed(),
		BASE_BACKOFF,
		"a connection already seen must not end the wait"
	);

	drop(connection);
	let start = tokio::time::Instant::now();
	assert!(
		wait_for_next_pass(
			&mut stop,
			&Notify::new(),
			&Notify::new(),
			&mut safety_net,
			&mut rules,
			DEBOUNCE,
			Some(Backoff {
				delay: BASE_BACKOFF,
				reconnected: Some(&mut connected),
			})
		)
		.await
	);
	assert_eq!(
		start.elapsed(),
		BASE_BACKOFF,
		"a dropped listener must not end the wait"
	);
}

/// A failure that was not the server being out of reach hears no connection: its backoff is the
/// whole wait however often the socket connects, since a connection fixes nothing it failed on.
#[tokio::test(start_paused = true)]
async fn any_other_failure_waits_out_its_whole_backoff() {
	let (_shutdown_tx, _removed_tx, mut stop) = stop();
	let mut safety_net = safety_net().await;
	let (_rules_tx, mut rules) = user_ignore();
	let (connection, _connected) = tokio::sync::watch::channel(());

	let (dirty, requested) = (Notify::new(), Notify::new());
	let start = tokio::time::Instant::now();
	let (retry, ()) = tokio::join!(
		wait_for_next_pass(
			&mut stop,
			&dirty,
			&requested,
			&mut safety_net,
			&mut rules,
			DEBOUNCE,
			Some(Backoff {
				delay: BASE_BACKOFF,
				reconnected: None,
			})
		),
		async {
			tokio::time::sleep(Duration::from_millis(500)).await;
			connection.send_replace(());
		}
	);
	assert!(retry);
	assert_eq!(start.elapsed(), BASE_BACKOFF);
}

/// A watch whose cache subscription was refused as it started, offline, asks for it again once
/// the network is back and a pass succeeds: it subscribes exactly once, its status hears remote
/// changes again, and a remote change then wakes it at the debounce rather than on the safety net.
#[tokio::test(start_paused = true)]
async fn a_subscription_refused_at_the_start_is_taken_once_the_network_is_back() {
	let (_shutdown_tx, _removed_tx, mut stop) = stop();
	let mut safety_net = safety_net().await;
	let (_rules_tx, mut rules) = user_ignore();
	let (status, health) = tokio::sync::watch::channel(WatchStatus::default());
	let (dirty, requested) = (Arc::new(Notify::new()), Notify::new());
	let mut remote = RemoteDoorbell::<()>::new(1, Arc::clone(&dirty));

	remote
		.subscribe(
			|_| {
				std::future::ready(Err(Error::custom(
					ErrorKind::Reqwest,
					"error sending request",
				)))
			},
			&status,
		)
		.await;
	assert_eq!(
		health.borrow().remote_events_degraded.as_deref(),
		Some("Error of kind Reqwest: context: error sending request")
	);

	// The first pass failed as the server could not be reached; the socket connects.
	let (connection, mut connected) = tokio::sync::watch::channel(());
	connection.send_replace(());
	let start = tokio::time::Instant::now();
	assert!(
		wait_for_next_pass(
			&mut stop,
			&dirty,
			&requested,
			&mut safety_net,
			&mut rules,
			DEBOUNCE,
			Some(Backoff {
				delay: MAX_BACKOFF,
				reconnected: Some(&mut connected),
			})
		)
		.await
	);
	assert_eq!(start.elapsed(), Duration::ZERO);

	// The pass that follows succeeds, and so does the one after it.
	let mut asked = 0;
	let mut granted: Option<SyncRootCallback> = None;
	for _ in 0..2 {
		remote
			.subscribe(
				|callback| {
					asked += 1;
					granted = Some(callback);
					std::future::ready(Ok::<(), Error>(()))
				},
				&status,
			)
			.await;
	}
	assert_eq!(asked, 1, "a subscribed watch never subscribes again");
	assert_eq!(health.borrow().remote_events_degraded, None);

	let ring = granted.expect("the subscription carries the doorbell");
	ring(&mut std::iter::empty());
	let start = tokio::time::Instant::now();
	assert!(
		wait_for_next_pass(
			&mut stop,
			&dirty,
			&requested,
			&mut safety_net,
			&mut rules,
			DEBOUNCE,
			None
		)
		.await
	);
	assert_eq!(
		start.elapsed(),
		DEBOUNCE,
		"a remote change wakes the loop at the debounce"
	);
}

/// A watch whose subscription was refused at the start, after a run of failed passes: the pass
/// that succeeds publishes its result before the grant it brings, so no published status says
/// remote changes are heard while still carrying the failures that pass ended.
#[tokio::test]
async fn a_pass_that_succeeds_publishes_its_result_before_the_subscription_it_grants() {
	let (status, health) = tokio::sync::watch::channel(WatchStatus::default());
	let mut remote = RemoteDoorbell::<()>::new(1, Arc::new(Notify::new()));
	remote
		.subscribe(
			|_| {
				std::future::ready(Err(Error::custom(
					ErrorKind::Reqwest,
					"error sending request",
				)))
			},
			&status,
		)
		.await;
	publish_pass(
		&status,
		4,
		Some(failure(
			"",
			SyncFailureStep::Pass,
			ErrorKind::Reqwest,
			"error sending request",
		)),
	);

	// Every value published from here on. The grant is published right after the cache answers,
	// with nothing in between on this single thread, so what it publishes is the status as the
	// cache is asked with the refusal cleared.
	let mut published = Vec::new();
	settle_pass(
		&mut remote,
		|_| {
			let mut granted = health.borrow().clone();
			granted.remote_events_degraded = None;
			published.push(granted);
			std::future::ready(Ok::<(), Error>(()))
		},
		&status,
		0,
		None,
	)
	.await;
	published.push(health.borrow().clone());

	assert_eq!(published.len(), 2, "the subscription is asked for once");
	for value in &published {
		assert!(
			value.remote_events_degraded.is_some()
				|| (value.consecutive_failures == 0 && value.last_failure.is_none()),
			"a granted subscription published with the previous failure: {value:?}"
		);
	}
	let last = published.last().expect("the pass's result is published");
	assert_eq!(last.consecutive_failures, 0);
	assert!(last.last_failure.is_none());
	assert_eq!(last.remote_events_degraded, None);
}

/// The failures that wait for the network as well as for their backoff are exactly the ones that
/// could not reach the server, which is also what a host shows as offline: the transport's own
/// error, a pass halted on an unavailable remote, and a lock request that got no answer.
#[test]
fn only_a_server_out_of_reach_waits_for_the_network() {
	let failed_outright = failure(
		"",
		SyncFailureStep::Pass,
		ErrorKind::Reqwest,
		"error sending request",
	);
	assert!(reached_no_server(Some(&failed_outright)));

	let unavailable = SyncReport {
		halted: Some(HaltReason::RemoteUnavailable),
		halted_by: Some(halt_failure(HaltReason::RemoteUnavailable)),
		..SyncReport::default()
	};
	assert!(reached_no_server(pass_outcome(&unavailable).error.as_ref()));

	let mut unanswered_lock = SyncReport::default();
	let cause = Arc::new(Error::custom(ErrorKind::Reqwest, "error sending request"));
	note_lock_failure(&mut unanswered_lock, 1, &cause, &mut |_| {});
	assert!(reached_no_server(
		pass_outcome(&unanswered_lock).error.as_ref()
	));

	for halted in [
		HaltReason::LocalStorageFull,
		HaltReason::RemoteStorageFull,
		HaltReason::Unauthenticated,
	] {
		let report = SyncReport {
			halted: Some(halted),
			halted_by: Some(halt_failure(halted)),
			..SyncReport::default()
		};
		let end = pass_outcome(&report);
		assert!(end.error.is_some(), "{halted:?} failed the pass");
		assert!(!reached_no_server(end.error.as_ref()), "{halted:?}");
	}
	let invalid = failure(
		"",
		SyncFailureStep::Pass,
		ErrorKind::InvalidState,
		"unknown sync pair",
	);
	assert!(!reached_no_server(Some(&invalid)));
	assert!(!reached_no_server(None));
}

/// A healthy wait is unchanged: a change event, coalesced over [`DEBOUNCE`], or the safety net.
#[tokio::test(start_paused = true)]
async fn a_healthy_wait_ends_on_a_debounced_change_or_the_safety_net() {
	let (_shutdown_tx, _removed_tx, mut stop) = stop();
	let dirty = Notify::new();
	let mut safety_net = safety_net().await;
	let (_rules_tx, mut rules) = user_ignore();

	dirty.notify_one();
	let start = tokio::time::Instant::now();
	assert!(
		wait_for_next_pass(
			&mut stop,
			&dirty,
			&Notify::new(),
			&mut safety_net,
			&mut rules,
			DEBOUNCE,
			None
		)
		.await
	);
	assert_eq!(start.elapsed(), DEBOUNCE, "a change waits out the debounce");

	let start = tokio::time::Instant::now();
	assert!(
		wait_for_next_pass(
			&mut stop,
			&dirty,
			&Notify::new(),
			&mut safety_net,
			&mut rules,
			DEBOUNCE,
			None
		)
		.await
	);
	assert_eq!(
		start.elapsed(),
		SAFETY_NET - DEBOUNCE,
		"with nothing happening, the safety net is what ends the wait"
	);
}

/// A burst that never goes quiet must not starve the pass. Something writing into the tree
/// continuously restarts the quiet window with every event, so the wait is capped: the pass
/// runs after [`MAX_DEBOUNCE_BURST`] debounces whatever the stream does, and a safety-net tick
/// coming due during a burst ends it too rather than being kept waiting behind it.
#[tokio::test(start_paused = true)]
async fn a_burst_that_never_goes_quiet_still_runs_a_pass() {
	let (_shutdown_tx, _removed_tx, mut stop) = stop();
	let dirty = Arc::new(Notify::new());
	let mut safety_net = safety_net().await;
	let (_rules_tx, mut rules) = user_ignore();

	// An event every half debounce, for ever: the quiet window never elapses.
	let stream = tokio::spawn({
		let dirty = Arc::clone(&dirty);
		async move {
			loop {
				tokio::time::sleep(DEBOUNCE / 2).await;
				dirty.notify_one();
			}
		}
	});

	dirty.notify_one();
	let start = tokio::time::Instant::now();
	assert!(
		tokio::time::timeout(
			DEBOUNCE * (MAX_DEBOUNCE_BURST + 4),
			wait_for_next_pass(
				&mut stop,
				&dirty,
				&Notify::new(),
				&mut safety_net,
				&mut rules,
				DEBOUNCE,
				None
			)
		)
		.await
		.expect("a burst that never goes quiet must not hold the pass off for ever")
	);
	assert_eq!(
		start.elapsed(),
		DEBOUNCE * MAX_DEBOUNCE_BURST,
		"the burst is coalesced for at most that long, and then the pass runs"
	);

	// And the net is an arm of that wait: a tick due mid-burst ends it at the tick.
	let mut net = tokio::time::interval(DEBOUNCE / 4);
	net.tick().await;
	let start = tokio::time::Instant::now();
	dirty.notify_one();
	assert!(
		tokio::time::timeout(
			DEBOUNCE * MAX_DEBOUNCE_BURST,
			wait_for_next_pass(
				&mut stop,
				&dirty,
				&Notify::new(),
				&mut net,
				&mut rules,
				DEBOUNCE,
				None
			)
		)
		.await
		.expect("a safety-net tick must not wait out the burst")
	);
	assert_eq!(
		start.elapsed(),
		DEBOUNCE / 4,
		"the periodic pass is due, so it runs — the burst does not postpone it"
	);

	stream.abort();
}

/// Stopping the watch is never delayed by a backoff.
#[tokio::test(start_paused = true)]
async fn a_stop_interrupts_the_backoff() {
	let (shutdown_tx, _removed_tx, mut stop) = stop();
	let dirty = Notify::new();
	let mut safety_net = safety_net().await;
	let (_rules_tx, mut rules) = user_ignore();

	drop(shutdown_tx);
	let start = tokio::time::Instant::now();
	assert!(
		!wait_for_next_pass(
			&mut stop,
			&dirty,
			&Notify::new(),
			&mut safety_net,
			&mut rules,
			DEBOUNCE,
			Some(Backoff {
				delay: MAX_BACKOFF,
				reconnected: None,
			})
		)
		.await,
		"a stopped watch must not wait out the backoff"
	);
	assert_eq!(start.elapsed(), Duration::ZERO);
}

/// A pair removed underneath the loop ends every wait at once, whichever one the loop is in —
/// the failure backoff included, which is exactly where a watch on a removed pair ends up
/// (every pass fails with "unknown sync pair") and where it used to sit forever.
#[tokio::test(start_paused = true)]
async fn a_removed_pair_ends_the_wait_wherever_the_loop_is() {
	let (_shutdown_tx, removed_tx, mut stop) = stop();
	let dirty = Notify::new();
	let mut safety_net = safety_net().await;
	let (_rules_tx, mut rules) = user_ignore();

	removed_tx.send(true).unwrap();
	let start = tokio::time::Instant::now();
	assert!(
		!wait_for_next_pass(
			&mut stop,
			&dirty,
			&Notify::new(),
			&mut safety_net,
			&mut rules,
			DEBOUNCE,
			Some(Backoff {
				delay: MAX_BACKOFF,
				reconnected: None,
			})
		)
		.await,
		"a removed pair must not wait out the backoff"
	);
	assert!(
		!wait_for_next_pass(
			&mut stop,
			&dirty,
			&Notify::new(),
			&mut safety_net,
			&mut rules,
			DEBOUNCE,
			None
		)
		.await,
		"a removed pair must not wait for the next trigger either"
	);
	assert!(
		!wait_while_paused(&mut stop, Duration::from_secs(600)).await,
		"a removed pair must not keep polling its pause"
	);
	assert_eq!(start.elapsed(), Duration::ZERO);
}

/// The engine dropping the signal (with the pair, or with itself) stops the loop just as a
/// removal does: there is nothing left to sync either way.
#[tokio::test(start_paused = true)]
async fn a_dropped_removal_signal_stops_the_loop_too() {
	let (_shutdown_tx, removed_tx, mut stop) = stop();
	let dirty = Notify::new();
	let mut safety_net = safety_net().await;
	let (_rules_tx, mut rules) = user_ignore();

	drop(removed_tx);
	let start = tokio::time::Instant::now();
	assert!(
		!wait_for_next_pass(
			&mut stop,
			&dirty,
			&Notify::new(),
			&mut safety_net,
			&mut rules,
			DEBOUNCE,
			None
		)
		.await
	);
	assert_eq!(start.elapsed(), Duration::ZERO);
}

/// A paused pair polls, and never consumes the change signal — nor the device-wide pattern one:
/// what a paused loop walked past is still there for the first wait after the resume, so the
/// backlog syncs then rather than waiting out a whole safety-net interval.
#[tokio::test(start_paused = true)]
async fn a_paused_loop_leaves_the_change_signal_pending() {
	let (shutdown_tx, _removed_tx, mut stop) = stop();
	let dirty = Notify::new();
	let mut safety_net = safety_net().await;
	let (rules_tx, mut rules) = user_ignore();
	let poll = Duration::from_millis(200);

	// A change lands while the pair is paused; two paused polls walk past it.
	dirty.notify_one();
	let start = tokio::time::Instant::now();
	assert!(wait_while_paused(&mut stop, poll).await);
	assert!(wait_while_paused(&mut stop, poll).await);
	assert_eq!(
		start.elapsed(),
		poll * 2,
		"a paused poll waits its interval"
	);

	// Resumed: the pending notification is what ends the very next wait, one debounce later —
	// not the safety net, which is far away.
	let start = tokio::time::Instant::now();
	assert!(
		wait_for_next_pass(
			&mut stop,
			&dirty,
			&Notify::new(),
			&mut safety_net,
			&mut rules,
			DEBOUNCE,
			None
		)
		.await
	);
	assert_eq!(
		start.elapsed(),
		DEBOUNCE,
		"the change made during the pause was swallowed"
	);

	// New user patterns behave the same: the paused loop walks past them, and they end the first
	// wait after the resume — at once, since they are not debounced.
	rules_tx.send_modify(|version| *version += 1);
	let start = tokio::time::Instant::now();
	assert!(wait_while_paused(&mut stop, poll).await);
	assert_eq!(
		start.elapsed(),
		poll,
		"a paused loop must not run a pass for new patterns"
	);
	let start = tokio::time::Instant::now();
	assert!(
		wait_for_next_pass(
			&mut stop,
			&dirty,
			&Notify::new(),
			&mut safety_net,
			&mut rules,
			DEBOUNCE,
			None
		)
		.await
	);
	assert_eq!(
		start.elapsed(),
		Duration::ZERO,
		"the patterns set during the pause were swallowed"
	);

	// And stopping the watch is never delayed by a paused poll.
	drop(shutdown_tx);
	let start = tokio::time::Instant::now();
	assert!(!wait_while_paused(&mut stop, Duration::from_secs(600)).await);
	assert_eq!(start.elapsed(), Duration::ZERO);
}

/// A pause that lands on a pass BEFORE it has a plan to count leaves the same debt as one that
/// cut a plan in half: the pass applied nothing, and the trigger that started it is spent. The
/// loop must re-arm that trigger, or the first pass after the resume is whichever safety-net
/// tick happens to come next — a pair the user just un-paused sitting idle for minutes.
#[tokio::test(start_paused = true)]
async fn a_pause_that_beat_the_plan_still_owes_a_pass() {
	// The loop's tail for such a pass: re-arm the trigger, leave the safety net alone.
	let (_shutdown_tx, _removed_tx, mut stop) = stop();
	let dirty = Notify::new();
	let mut safety_net = safety_net().await;
	let (_rules_tx, mut rules) = user_ignore();
	let report = SyncReport {
		paused: true,
		..SyncReport::default()
	};
	if owes_a_pass(&report) {
		dirty.notify_one();
	}

	let start = tokio::time::Instant::now();
	assert!(
		wait_for_next_pass(
			&mut stop,
			&dirty,
			&Notify::new(),
			&mut safety_net,
			&mut rules,
			DEBOUNCE,
			None
		)
		.await
	);
	assert_eq!(
		start.elapsed(),
		DEBOUNCE,
		"the loop waited out the safety net instead of owning the pass the pause cut short"
	);

	// A pass that ran to the end is the only one that owes nothing.
	assert!(!owes_a_pass(&SyncReport::default()));
	assert!(owes_a_pass(&SyncReport {
		interrupted: 1,
		..SyncReport::default()
	}));
}

/// `failure`, a failure a watch publishes, as the line it reads as and the kind of its error.
fn line_of(failure: Option<&SyncFailure>) -> Option<(String, ErrorKind)> {
	failure.map(|failure| (failure.to_string(), failure.error.kind()))
}

/// A pass that could not take the drive lock still returns a report, but it applied nothing.
/// The loop must count it as a failed pass — so the health shows it and the next pass waits out
/// the backoff — instead of resetting its failure count as though the pass had run. The backoff
/// is the retry timer, so no re-armed trigger is owed on top of it.
#[test]
fn a_pass_that_could_not_take_the_drive_lock_counts_as_a_failure() {
	let mut report = SyncReport {
		full_pass: Some(FullPassReason::SafetyNet),
		..SyncReport::default()
	};
	let cause = Arc::new(Error::custom(
		ErrorKind::RetryFailed,
		"held by another device",
	));
	note_lock_failure(&mut report, 3, &cause, &mut |_| {});
	let end = pass_outcome(&report);
	assert_eq!(
		line_of(end.error.as_ref()),
		Some((format!("{LOCK_FAILURE}: {cause}"), ErrorKind::RetryFailed)),
		"a pass that could not take the drive lock must publish its cause"
	);
	let published = end.error.as_ref().expect("the lock failed the pass");
	assert_eq!(
		(published.rel_path.as_str(), published.step),
		("", SyncFailureStep::DriveLock)
	);
	assert!(
		Arc::ptr_eq(&published.error, &cause),
		"the lock's own error is published"
	);
	assert!(
		!end.owed,
		"a failed pass is retried on the backoff, not re-armed at the debounce"
	);
	assert!(
		end.read_whole,
		"the lock is only asked for once the pass has read both sides and planned"
	);
}

/// A pass whose drive lock the server refused because it no longer accepts the session fails
/// with that kind, and the watch publishes it beside the line: a revoked key reads as
/// `Unauthenticated` without matching the message. The gateway answers such a request with
/// `api_key_not_found`.
#[test]
fn a_pass_failing_unauthenticated_reports_the_kind() {
	let mut report = SyncReport::default();
	let cause = Arc::new(Error::from(filen_types::error::ResponseError::ApiError {
		message: Some("API key not found.".to_owned()),
		code: Some("api_key_not_found".to_owned()),
	}));
	note_lock_failure(&mut report, 1, &cause, &mut |_| {});
	let end = pass_outcome(&report);
	let line = Some((
		format!("{LOCK_FAILURE}: {cause}"),
		ErrorKind::Unauthenticated,
	));
	assert_eq!(line_of(end.error.as_ref()), line);

	let (status, health) = tokio::sync::watch::channel(WatchStatus::default());
	publish_pass(&status, 1, end.error);
	{
		let published = health.borrow();
		assert_eq!(published.consecutive_failures, 1);
		assert_eq!(line_of(published.last_failure.as_ref()), line);
		assert_eq!(
			published
				.last_failure
				.as_ref()
				.and_then(|failure| failure.error.server_code()),
			Some("api_key_not_found".to_owned()),
			"the server's answer is still in it"
		);
	}

	// The next pass that succeeds clears it.
	publish_pass(&status, 0, None);
	let published = health.borrow();
	assert_eq!(published.consecutive_failures, 0);
	assert!(published.last_failure.is_none());
}

/// A pass that applied its actions but could not RECORD one of them ran the act without its
/// record. The loop must count it as a failed pass — the same way it counts a lock it could not
/// take — so the next one waits out the backoff instead of losing the next record to the same
/// wedged store.
#[test]
fn a_pass_whose_record_did_not_land_counts_as_a_failure() {
	let report = SyncReport {
		uploaded: 1,
		store_failed: Some(StoreFailure::record_not_written(&failure(
			"a.txt",
			SyncFailureStep::Upload,
			ErrorKind::IO,
			"disk I/O error",
		))),
		..SyncReport::default()
	};
	let end = pass_outcome(&report);
	assert_eq!(
		line_of(end.error.as_ref()),
		Some((STORE_FAILURE.to_string(), ErrorKind::IO)),
		"a pass that lost a record must publish a cause, not read as healthy"
	);
	let published = end.error.as_ref().expect("the lost record failed the pass");
	assert_eq!(
		(published.rel_path.as_str(), published.step),
		("a.txt", SyncFailureStep::Upload),
		"it is published at the failure that stopped the pass"
	);
	assert_eq!(
		std::error::Error::source(published.error.as_ref())
			.and_then(std::error::Error::source)
			.map(ToString::to_string),
		Some("Error of kind IO: context: disk I/O error".to_owned()),
		"the store's own error is in it"
	);
	assert!(
		!end.owed,
		"a failed pass is retried on the backoff, not re-armed at the debounce"
	);
}

/// A pass that could not read its staged plan is a failed pass too, and publishes that it could
/// not READ its plan: no record of work it did went missing.
#[test]
fn a_pass_whose_plan_could_not_be_read_counts_as_a_failure_of_its_own() {
	let report = SyncReport {
		uploaded: 1,
		store_failed: Some(StoreFailure::unread_plan(&failure(
			"",
			SyncFailureStep::ReadPlan,
			ErrorKind::IO,
			"disk I/O error",
		))),
		..SyncReport::default()
	};
	let end = pass_outcome(&report);
	assert_eq!(
		line_of(end.error.as_ref()),
		Some((UNREAD_PLAN.to_string(), ErrorKind::IO))
	);
	assert!(
		!end.owed,
		"a failed pass is retried on the backoff, not re-armed at the debounce"
	);
}

/// The safety net measures from the last pass that READ both sides whole, not from the last
/// pass to run: a pass a pause cut short before it read anything leaves the net owed, so a
/// pair being paused and resumed repeatedly cannot starve the backstop.
#[tokio::test(start_paused = true)]
async fn the_safety_net_measures_from_the_last_whole_read() {
	let start = tokio::time::Instant::now();
	assert!(!net_due(start, start, SAFETY_NET));
	assert!(!net_due(start, start + SAFETY_NET - DEBOUNCE, SAFETY_NET));
	assert!(net_due(start, start + SAFETY_NET, SAFETY_NET));
	assert!(net_due(start, start + SAFETY_NET * 3, SAFETY_NET));

	// A pass that READ BOTH SIDES counts, whether or not its actions all landed — and it is
	// the one that recorded why it had to read them.
	assert!(read_both_sides_whole(&SyncReport {
		full_pass: Some(FullPassReason::SafetyNet),
		..SyncReport::default()
	}));
	assert!(read_both_sides_whole(&SyncReport {
		full_pass: Some(FullPassReason::FirstPass),
		interrupted: 2,
		..SyncReport::default()
	}));
	assert!(
		!read_both_sides_whole(&SyncReport::default()),
		"a change-scoped pass read one dirty set, not the tree the net is the backstop for"
	);
	assert!(
		!read_both_sides_whole(&SyncReport {
			paused: true,
			..SyncReport::default()
		}),
		"a pause that beat the read leaves the net owed a whole-tree pass"
	);
}

/// The net scales by what READING both sides cost, never by how long the pass took. A pass that
/// read a ten-item tree in milliseconds and then spent twenty minutes uploading — or queueing
/// for the drive-write lock, or parked on a suspension — has learnt nothing about the tree, so
/// the backstop stays at the floor instead of being pushed out towards the ceiling.
#[test]
fn the_net_scales_by_the_read_not_by_the_whole_pass() {
	let after_a_long_upload = pass_outcome(&SyncReport {
		full_pass: Some(FullPassReason::SafetyNet),
		read_cost: Duration::from_millis(10),
		uploaded: 1,
		..SyncReport::default()
	});
	assert!(after_a_long_upload.read_whole);
	assert_eq!(
		net_interval(SAFETY_NET, after_a_long_upload.read_cost),
		SAFETY_NET,
		"a 10 ms read keeps the floor however long the pass itself ran"
	);

	// A read that genuinely costs seconds is what scales the net out.
	let big_tree = pass_outcome(&SyncReport {
		full_pass: Some(FullPassReason::SafetyNet),
		read_cost: Duration::from_secs(30),
		..SyncReport::default()
	});
	assert_eq!(
		net_interval(SAFETY_NET, big_tree.read_cost),
		Duration::from_secs(30) * SAFETY_NET_DUTY
	);

	// A pass that failed outright measured no read at all, so it cannot rescale anything.
	assert_eq!(
		net_interval(
			SAFETY_NET,
			pass_outcome(&SyncReport {
				paused: true,
				..SyncReport::default()
			})
			.read_cost
		),
		SAFETY_NET
	);
}

/// The handler records what changed for the next pass to narrow itself with, keyed as the scan
/// keys it — and the engine's own staging writes dirty nothing.
#[test]
fn the_handler_records_what_changed_for_the_next_pass() {
	let (status, _health) = tokio::sync::watch::channel(WatchStatus::default());
	let dirty = Arc::new(Notify::new());
	let changes = Arc::new(PairChanges::new());
	// A watch that is running and has read the gap before it: only then is the list evidence.
	let watch = watched(&changes);
	let root = PathBuf::from("/sync/root");
	let mut handler = local_event_handler(
		1,
		root.clone(),
		PairRoot::Directory,
		Arc::clone(&dirty),
		status,
		Arc::clone(&changes),
		watch,
	);

	handler(Ok(event(
		EventKind::Create(CreateKind::File),
		&["/sync/root/sub/a.txt"],
	)));
	handler(Ok(event(
		EventKind::Create(CreateKind::File),
		&["/sync/root/sub/dee76e0e-0000-0000-0000-000000000000.filendl"],
	)));
	handler(Ok(event(
		EventKind::Create(CreateKind::File),
		&["/sync/root/.filen-sync-trash/gone.txt"],
	)));

	let scope = changes.take();
	assert_eq!(
		scope.sizes(),
		(1, 0),
		"only the real change is worth re-observing"
	);
	assert_eq!(
		scope.full_pass_reason(10),
		None,
		"one named path does not force a whole-tree read"
	);
}

/// A stop that already fired ends every later wait, and can be awaited any number of times: the
/// loop races it against the running pass and then against whatever it waits on next, and a
/// `oneshot::Receiver` polled again after it completed PANICS.
#[tokio::test(start_paused = true)]
async fn a_stop_that_already_fired_ends_every_later_wait() {
	let (shutdown_tx, _removed_tx, mut stop) = stop();
	let dirty = Notify::new();
	let mut safety_net = safety_net().await;
	let (_rules_tx, mut rules) = user_ignore();

	drop(shutdown_tx);
	stop.ended().await;
	stop.ended().await;
	assert!(!wait_while_paused(&mut stop, Duration::from_secs(600)).await);
	assert!(
		!wait_for_next_pass(
			&mut stop,
			&dirty,
			&Notify::new(),
			&mut safety_net,
			&mut rules,
			DEBOUNCE,
			None
		)
		.await
	);
	assert!(
		!stop.pair_removed(),
		"the handle went away, not the pair — the loop must report the right end"
	);
}

/// A device-wide user ignore change wakes a running loop, so the pass that applies it runs now
/// rather than at a safety-net tick up to minutes away. A burst of setter calls is ONE wake-up,
/// not one per call, and a watch on its way out is not woken at all.
#[tokio::test(start_paused = true)]
async fn a_user_ignore_change_wakes_the_loop() {
	let (shutdown_tx, _removed_tx, mut stop) = stop();
	let dirty = Notify::new();
	let mut safety_net = safety_net().await;
	let (rules_tx, mut rules) = user_ignore();

	rules_tx.send_modify(|version| *version += 1);
	let start = tokio::time::Instant::now();
	assert!(
		wait_for_next_pass(
			&mut stop,
			&dirty,
			&Notify::new(),
			&mut safety_net,
			&mut rules,
			DEBOUNCE,
			None
		)
		.await
	);
	assert_eq!(
		start.elapsed(),
		Duration::ZERO,
		"new user ignore patterns must wake the loop, not wait for the safety net"
	);

	// Two calls in a row wake the loop once — the pass that follows reads the latest text ...
	rules_tx.send_modify(|version| *version += 1);
	rules_tx.send_modify(|version| *version += 1);
	let start = tokio::time::Instant::now();
	assert!(
		wait_for_next_pass(
			&mut stop,
			&dirty,
			&Notify::new(),
			&mut safety_net,
			&mut rules,
			DEBOUNCE,
			None
		)
		.await
	);
	assert_eq!(start.elapsed(), Duration::ZERO);

	// ... and the wait after it is the ordinary one, rather than a spin on the second call.
	let start = tokio::time::Instant::now();
	assert!(
		wait_for_next_pass(
			&mut stop,
			&dirty,
			&Notify::new(),
			&mut safety_net,
			&mut rules,
			DEBOUNCE,
			None
		)
		.await
	);
	assert_eq!(
		start.elapsed(),
		SAFETY_NET,
		"a change the loop has already picked up must not wake it again"
	);

	// A watch being stopped or its pair removed ends the wait, change pending or not.
	drop(shutdown_tx);
	rules_tx.send_modify(|version| *version += 1);
	assert!(
		!wait_for_next_pass(
			&mut stop,
			&dirty,
			&Notify::new(),
			&mut safety_net,
			&mut rules,
			DEBOUNCE,
			None
		)
		.await
	);
}

/// The safety net's interval scales with what a whole-tree pass costs: the configured floor for
/// a pair small enough that a pass is nearly free, a 1 % duty cycle above it, and a ceiling so
/// the backstop never drifts out to most of a day.
#[test]
fn the_safety_net_scales_with_what_a_whole_tree_pass_costs() {
	// Floor: a 10-item pair measures its pass in microseconds and keeps today's cadence.
	assert_eq!(net_interval(SAFETY_NET, Duration::ZERO), SAFETY_NET);
	assert_eq!(
		net_interval(SAFETY_NET, Duration::from_millis(1)),
		SAFETY_NET
	);
	// The floor is exactly where the scaling takes over.
	assert_eq!(
		net_interval(SAFETY_NET, SAFETY_NET / SAFETY_NET_DUTY),
		SAFETY_NET
	);

	// Scaling: 100x the cost, so the pair spends about a hundredth of its life on the net.
	assert_eq!(
		net_interval(SAFETY_NET, Duration::from_secs(10)),
		Duration::from_secs(1_000)
	);
	assert_eq!(
		net_interval(SAFETY_NET, Duration::from_secs(31)),
		Duration::from_secs(3_100),
		"the measured 1M pass polls about every 52 minutes"
	);

	// Cap, including a cost absurd enough to overflow a naive multiply.
	assert_eq!(
		net_interval(SAFETY_NET, Duration::from_secs(600)),
		MAX_SAFETY_NET
	);
	assert_eq!(net_interval(SAFETY_NET, Duration::MAX), MAX_SAFETY_NET);

	// A floor above the ceiling is the caller's own choice of a slower backstop, and must not
	// panic the way a max-below-min clamp would.
	let slow = MAX_SAFETY_NET * 2;
	assert_eq!(net_interval(slow, Duration::from_secs(1)), slow);
	assert_eq!(net_interval(slow, Duration::MAX), slow);
}

/// A configured debounce, not the default one, is what a burst is coalesced over.
#[tokio::test(start_paused = true)]
async fn the_configured_debounce_is_what_a_burst_waits_out() {
	let (_shutdown_tx, _removed_tx, mut stop) = stop();
	let dirty = Notify::new();
	let mut safety_net = safety_net().await;
	let (_rules_tx, mut rules) = user_ignore();
	let debounce = Duration::from_millis(50);

	dirty.notify_one();
	let start = tokio::time::Instant::now();
	assert!(
		wait_for_next_pass(
			&mut stop,
			&dirty,
			&Notify::new(),
			&mut safety_net,
			&mut rules,
			debounce,
			None
		)
		.await
	);
	assert_eq!(start.elapsed(), debounce);
}

#[test]
fn a_watch_config_the_loop_cannot_honour_is_refused() {
	let default = WatchConfig::default();
	assert_eq!(default.debounce, DEBOUNCE);
	assert_eq!(default.safety_net, SAFETY_NET);
	default.validate().expect("the defaults must be valid");

	// A zero debounce turns every filesystem event into its own pass.
	assert!(
		WatchConfig {
			debounce: Duration::ZERO,
			..default
		}
		.validate()
		.is_err()
	);
	// A safety net inside the coalescing window fires before a burst can ever settle — equal
	// counts, since the tick would land exactly as the debounce expires.
	assert!(
		WatchConfig {
			debounce: Duration::from_secs(10),
			safety_net: Duration::from_secs(5),
		}
		.validate()
		.is_err()
	);
	assert!(
		WatchConfig {
			debounce: Duration::from_secs(5),
			safety_net: Duration::from_secs(5),
		}
		.validate()
		.is_err()
	);
	WatchConfig {
		debounce: Duration::from_millis(1),
		safety_net: Duration::from_millis(2),
	}
	.validate()
	.expect("a tight but ordered pair is fine");
}

#[test]
fn backoff_grows_then_caps_and_resets() {
	assert_eq!(backoff(0), None, "a healthy loop must not wait");
	assert_eq!(backoff(1), Some(BASE_BACKOFF));
	assert_eq!(backoff(2), Some(BASE_BACKOFF * 2));
	assert_eq!(backoff(3), Some(BASE_BACKOFF * 4));
	// Capped, and never panicking on an absurd failure count.
	assert_eq!(backoff(40), Some(MAX_BACKOFF));
	assert_eq!(backoff(u32::MAX), Some(MAX_BACKOFF));
}

/// A stand-in subscription whose cache's socket liveness the test drives.
struct Liveness(tokio::sync::watch::Receiver<bool>);

impl RemoteLiveness for Liveness {
	fn liveness(&self) -> Option<tokio::sync::watch::Receiver<bool>> {
		Some(self.0.clone())
	}
}

/// Once subscribed, the status says whether the cache's socket is connected, as it changes and
/// with no pass in between: degraded while it is down — from the start, for a socket a firewall
/// never lets connect, once its first connect has had [`SOCKET_CONNECT_GRACE`] — clear once it
/// connects, degraded again when it drops. A refusal before the subscription is replaced by what
/// the socket says.
#[tokio::test(start_paused = true)]
async fn the_status_says_while_the_caches_socket_is_not_connected() {
	let (status, mut health) = tokio::sync::watch::channel(WatchStatus::default());
	let mut remote = RemoteDoorbell::<Liveness>::new(1, Arc::new(Notify::new()));
	remote
		.subscribe(
			|_| {
				std::future::ready(Err(Error::custom(
					ErrorKind::Reqwest,
					"error sending request",
				)))
			},
			&status,
		)
		.await;
	assert!(health.borrow_and_update().remote_events_degraded.is_some());

	let (socket, live) = tokio::sync::watch::channel(false);
	remote
		.subscribe(
			|_| std::future::ready(Ok::<_, Error>(Liveness(live))),
			&status,
		)
		.await;
	let degraded = |health: &tokio::sync::watch::Receiver<WatchStatus>| {
		health.borrow().remote_events_degraded.clone()
	};
	tokio::time::sleep(SOCKET_CONNECT_GRACE / 2).await;
	assert_eq!(
		degraded(&health),
		None,
		"a socket still making its first connect is not reported down"
	);
	let waited = tokio::time::Instant::now();
	health
		.wait_for(|status| status.remote_events_degraded.as_deref() == Some(SOCKET_NOT_CONNECTED))
		.await
		.unwrap();
	assert!(waited.elapsed() >= SOCKET_CONNECT_GRACE / 2);

	socket.send_replace(true);
	health
		.wait_for(|status| status.remote_events_degraded.is_none())
		.await
		.unwrap();

	socket.send_replace(false);
	health
		.wait_for(|status| status.remote_events_degraded.is_some())
		.await
		.unwrap();
	assert_eq!(degraded(&health).as_deref(), Some(SOCKET_NOT_CONNECTED));

	// The doorbell going away (the watch ending) stops the task: nothing writes the status after.
	drop(remote);
	tokio::task::yield_now().await;
	socket.send_replace(true);
	tokio::task::yield_now().await;
	assert_eq!(degraded(&health).as_deref(), Some(SOCKET_NOT_CONNECTED));
}

/// A socket that connects within [`SOCKET_CONNECT_GRACE`] of the watch subscribing — every launch
/// on a working network — never shows as down.
#[tokio::test(start_paused = true)]
async fn a_socket_that_connects_within_the_grace_never_shows_as_down() {
	let (status, mut health) = tokio::sync::watch::channel(WatchStatus::default());
	let mut remote = RemoteDoorbell::<Liveness>::new(1, Arc::new(Notify::new()));
	let (socket, live) = tokio::sync::watch::channel(false);
	remote
		.subscribe(
			|_| std::future::ready(Ok::<_, Error>(Liveness(live))),
			&status,
		)
		.await;
	health.mark_unchanged();
	tokio::time::sleep(SOCKET_CONNECT_GRACE / 2).await;
	socket.send_replace(true);
	tokio::time::sleep(SOCKET_CONNECT_GRACE * 2).await;
	assert!(
		!health.has_changed().unwrap(),
		"the status never said the socket was down"
	);
	assert_eq!(health.borrow().remote_events_degraded, None);
}

/// On Windows the handler collapses the local list for an event path naming a short name its
/// directory does not list, and keys a short-looking name that is a real entry as it stands. The
/// short name is made up: no volume is relied on to generate one.
#[cfg(windows)]
#[test]
fn an_event_path_named_by_an_unlisted_short_name_collapses_the_local_list() {
	let root = tempfile::tempdir().unwrap();
	let (status, _health) = tokio::sync::watch::channel(WatchStatus::default());
	let changes = Arc::new(PairChanges::new());
	changes.note_tree_size(100);
	let watch = watched(&changes);
	let mut handler = local_event_handler(
		1,
		root.path().to_path_buf(),
		PairRoot::Directory,
		Arc::new(Notify::new()),
		status,
		Arc::clone(&changes),
		watch,
	);

	std::fs::write(root.path().join("report~1.txt"), b"a").unwrap();
	handler(Ok(notify::Event::new(EventKind::Create(CreateKind::File))
		.add_path(root.path().join("report~1.txt"))));
	let scope = changes.take();
	assert_eq!(scope.full_pass_reason(10), None);
	assert_eq!(scope.sizes(), (1, 0));

	handler(Ok(notify::Event::new(EventKind::Modify(ModifyKind::Data(
		DataChange::Content,
	)))
	.add_path(root.path().join("LONGFI~1.TXT"))));
	assert_eq!(
		changes.take().full_pass_reason(10),
		Some(FullPassReason::UnmappedLocalPath)
	);
}

/// A watcher that records every watch and unwatch it is asked for, keeps what it watches by the
/// paths it was given, as inotify and Windows do, and refuses the watch of one path, or every
/// unwatch, with the error a test gives it.
struct Recording {
	/// What it watches now.
	watching: BTreeSet<PathBuf>,
	/// Every watch it began, in order.
	watched: Vec<PathBuf>,
	/// Every watch it took off, in order.
	unwatched: Vec<PathBuf>,
	refused: Option<(PathBuf, fn() -> notify::Error)>,
	unwatch_fails: Option<fn() -> notify::Error>,
}

impl Recording {
	/// Lose the watch on `path` as inotify does when the link there is removed.
	fn drop_watch(&mut self, path: &Path) {
		assert!(self.watching.remove(path), "{path:?} was not watched");
	}
}

impl Watcher for Recording {
	fn new<F: EventHandler>(_: F, _: notify::Config) -> notify::Result<Self> {
		Ok(Self {
			watching: BTreeSet::new(),
			watched: Vec::new(),
			unwatched: Vec::new(),
			refused: None,
			unwatch_fails: None,
		})
	}
	fn watch(&mut self, path: &Path, mode: RecursiveMode) -> notify::Result<()> {
		assert_eq!(mode, RecursiveMode::Recursive);
		if let Some((refused, error)) = &self.refused
			&& refused == path
		{
			return Err(error());
		}
		self.watching.insert(path.to_path_buf());
		self.watched.push(path.to_path_buf());
		Ok(())
	}
	fn unwatch(&mut self, path: &Path) -> notify::Result<()> {
		if let Some(error) = self.unwatch_fails {
			return Err(error());
		}
		if !self.watching.remove(path) {
			return Err(notify::Error::watch_not_found());
		}
		self.unwatched.push(path.to_path_buf());
		Ok(())
	}
	fn watched_paths(&self) -> notify::Result<Vec<WatchedPath>> {
		Ok(self
			.watching
			.iter()
			.map(|path| WatchedPath::new(path.clone(), RecursiveMode::Recursive))
			.collect())
	}
	fn kind() -> WatcherKind {
		WatcherKind::NullWatcher
	}
}

fn recording(watching: &mut LocalWatch<Recording>) -> &mut Recording {
	watching.watcher.as_mut().expect("a watcher that started")
}

/// A tree under a fresh directory with the given directories in it, and that directory's
/// canonical path, as the watch is given its root.
fn tree_with(dirs: &[&str]) -> (tempfile::TempDir, PathBuf) {
	let dir = tempfile::tempdir().unwrap();
	let root = dunce::canonicalize(dir.path()).unwrap();
	for rel in dirs {
		std::fs::create_dir_all(root.join(rel)).unwrap();
	}
	(dir, root)
}

fn outside(rels: &[&str]) -> BTreeSet<String> {
	rels.iter().map(|rel| (*rel).to_string()).collect()
}

/// Whether the pair's doorbell was rung since it was last heard.
fn rung(changes: &PairChanges) -> bool {
	changes.doorbell().notified().now_or_never().is_some()
}

/// A recording watch on `root`, past its first pass.
fn start_recording(
	root: &Path,
) -> (
	Arc<PairChanges>,
	LocalWatch<Recording>,
	tokio::sync::watch::Sender<WatchStatus>,
	tokio::sync::watch::Receiver<WatchStatus>,
) {
	let changes = Arc::new(PairChanges::new());
	changes.note_tree_size(100);
	let (watching, status, health) =
		start_watching::<Recording>(&changes, root, root, Arc::new(Notify::new()));
	changes.take();
	(changes, watching, status, health)
}

/// The watcher follows no link inside the tree (see [`start_local_watcher`]), so each directory
/// outside the root that the last pass walked gets a watch of its own, at the path of the link that
/// won it. A directory gets its watch once, and loses it when the passes no longer walk it. A
/// directory that just got one is re-read by the next pass: what changed in it after the pass that
/// found it walked it, and before the watch began, no event reported.
#[test]
fn the_watch_follows_each_directory_outside_the_root_the_passes_walk() {
	let (_dir, root) = tree_with(&["a", "b/c"]);
	let (changes, mut watching, status, health) = start_recording(&root);
	assert_eq!(recording(&mut watching).watched, vec![root.clone()]);
	assert!(!rung(&changes));

	watching.watch_outside(1, &outside(&["a", "b/c"]), &status);
	assert_eq!(
		recording(&mut watching).watched,
		vec![root.clone(), root.join("a"), root.join("b").join("c")]
	);
	assert_eq!(changes.take().take_local(), outside(&["a", "b/c"]));
	assert!(rung(&changes));

	watching.watch_outside(1, &outside(&["b/c"]), &status);
	watching.watch_outside(1, &outside(&["b/c"]), &status);
	let watcher = recording(&mut watching);
	assert_eq!(watcher.watched.len(), 3, "each directory is watched once");
	assert_eq!(watcher.unwatched, vec![root.join("a")]);
	assert_eq!(changes.take().take_local(), BTreeSet::new());
	assert!(!rung(&changes));
	assert_eq!(health.borrow().local_events_degraded, None);
}

/// An outside directory the OS has no watch left for — on Linux out of inotify watches, on macOS
/// out of the stream roots `notify` allows a process — is left to the safety net: the watch keeps
/// covering the root, nothing is re-read, and no pass is started for it. The ones after it are not
/// tried, since they would be refused the same way. None is asked for again after the next pass:
/// on Linux each attempt would spend the user's watches down to none again.
#[test]
fn an_outside_directory_the_os_has_no_watch_left_for_is_left_to_the_safety_net() {
	let (_dir, root) = tree_with(&["a", "b"]);
	let (changes, mut watching, status, health) = start_recording(&root);
	recording(&mut watching).refused = Some((root.join("a"), watch_limit));

	watching.watch_outside(1, &outside(&["a", "b"]), &status);
	assert_eq!(recording(&mut watching).watched, vec![root.clone()]);
	assert_eq!(health.borrow().local_events_degraded, None);
	assert_eq!(changes.take().take_local(), BTreeSet::new());
	assert!(!rung(&changes));

	recording(&mut watching).refused = None;
	watching.watch_outside(1, &outside(&["a", "b"]), &status);
	assert_eq!(recording(&mut watching).watched, vec![root.clone()]);
	assert_eq!(changes.take().take_local(), BTreeSet::new());
	assert!(!rung(&changes));
}

/// A refused outside directory is asked for again once the watch takes a watch off a directory the
/// passes no longer walk, which may have left room for it.
#[test]
fn a_refused_outside_directory_is_asked_for_again_once_a_watch_comes_off() {
	let (_dir, root) = tree_with(&["a", "b"]);
	let (changes, mut watching, status, health) = start_recording(&root);
	watching.watch_outside(1, &outside(&["b"]), &status);
	changes.take();
	assert!(rung(&changes));
	recording(&mut watching).refused = Some((root.join("a"), watch_limit));
	watching.watch_outside(1, &outside(&["a", "b"]), &status);
	recording(&mut watching).refused = None;

	watching.watch_outside(1, &outside(&["a"]), &status);
	let watcher = recording(&mut watching);
	assert_eq!(
		watcher.watched,
		vec![root.clone(), root.join("b"), root.join("a")]
	);
	assert_eq!(watcher.unwatched, vec![root.join("b")]);
	assert_eq!(changes.take().take_local(), outside(&["a"]));
	assert!(rung(&changes));
	assert_eq!(health.borrow().local_events_degraded, None);
}

/// An outside directory the watcher cannot cover for any other reason leaves what it misses
/// unknown, so the watch is degraded as for a root the watcher cannot cover, and the next pass
/// reads the local side whole. The directory is not asked for again after that pass: failing the
/// same way would only start another, after every pass, on a pair nothing changes in.
#[test]
fn an_outside_directory_the_watcher_cannot_cover_degrades_the_watch() {
	let (_dir, root) = tree_with(&["a"]);
	let (changes, mut watching, status, health) = start_recording(&root);
	recording(&mut watching).refused = Some((root.join("a"), || notify::Error::generic("refused")));

	watching.watch_outside(1, &outside(&["a"]), &status);
	assert_eq!(
		health.borrow().local_events_degraded.as_deref(),
		Some(notify::Error::generic("refused").to_string().as_str())
	);
	assert_eq!(
		changes.take().full_pass_reason(10),
		Some(FullPassReason::LocalEventsDegraded)
	);
	assert!(rung(&changes));

	watching.watch_outside(1, &outside(&["a"]), &status);
	assert_eq!(recording(&mut watching).watched, vec![root.clone()]);
	assert!(!rung(&changes));
}

/// A link removed between the pass that walked it and its watch, or one whose target was, is no
/// directory the watcher failed to cover. Nothing watched the target, so nothing may report its
/// removal: the next pass re-reads the link, and drops it, or walks and watches a directory made
/// there since.
#[test]
fn an_outside_directory_gone_before_its_watch_is_re_read_by_the_next_pass() {
	let (_dir, root) = tree_with(&[]);
	let (changes, mut watching, status, health) = start_recording(&root);

	watching.watch_outside(1, &outside(&["a"]), &status);
	assert_eq!(health.borrow().local_events_degraded, None);
	assert_eq!(recording(&mut watching).watched, vec![root.clone()]);
	assert_eq!(changes.take().take_local(), outside(&["a"]));
	assert!(rung(&changes));

	std::fs::create_dir(root.join("a")).unwrap();
	watching.watch_outside(1, &outside(&["a"]), &status);
	assert_eq!(
		recording(&mut watching).watched,
		vec![root.clone(), root.join("a")]
	);
	assert_eq!(changes.take().take_local(), outside(&["a"]));
}

/// A watch the backend gave up on, as inotify does when the link it went through is removed even
/// if it is put straight back, is begun again after the next pass, and the directory re-read.
#[test]
fn an_outside_watch_the_watcher_dropped_is_begun_again() {
	let (_dir, root) = tree_with(&["a"]);
	let (changes, mut watching, status, health) = start_recording(&root);
	watching.watch_outside(1, &outside(&["a"]), &status);
	changes.take();
	assert!(rung(&changes));

	recording(&mut watching).drop_watch(&root.join("a"));
	watching.watch_outside(1, &outside(&["a"]), &status);
	let watcher = recording(&mut watching);
	assert_eq!(
		watcher.watched,
		vec![root.clone(), root.join("a"), root.join("a")]
	);
	assert_eq!(watcher.unwatched, Vec::<PathBuf>::new());
	assert_eq!(changes.take().take_local(), outside(&["a"]));
	assert!(rung(&changes));
	assert_eq!(health.borrow().local_events_degraded, None);
}

/// A directory replaced at a watched path — a link retargeted, or its target removed and made
/// again — is not the one the watch began on, which FSEvents and Windows keep watching and inotify
/// lost: the watch is taken off and begun again, and the directory re-read.
#[test]
fn an_outside_directory_replaced_at_its_path_is_watched_again() {
	let (_dir, root) = tree_with(&["a", "next"]);
	let (changes, mut watching, status, health) = start_recording(&root);
	watching.watch_outside(1, &outside(&["a"]), &status);
	changes.take();
	assert!(rung(&changes));

	std::fs::rename(root.join("a"), root.join("old")).unwrap();
	std::fs::rename(root.join("next"), root.join("a")).unwrap();
	watching.watch_outside(1, &outside(&["a"]), &status);
	let watcher = recording(&mut watching);
	assert_eq!(
		watcher.watched,
		vec![root.clone(), root.join("a"), root.join("a")]
	);
	assert_eq!(watcher.unwatched, vec![root.join("a")]);
	assert_eq!(changes.take().take_local(), outside(&["a"]));
	assert!(rung(&changes));
	assert_eq!(health.borrow().local_events_degraded, None);
}

/// Taking a watch off can fail in a way that says nothing about the directory: on macOS it
/// rebuilds the stream that watches the root too. The watch is degraded then.
#[test]
fn an_outside_watch_that_cannot_be_taken_off_degrades_the_watch() {
	let (_dir, root) = tree_with(&["a"]);
	let (changes, mut watching, status, health) = start_recording(&root);
	watching.watch_outside(1, &outside(&["a"]), &status);
	changes.take();
	assert!(rung(&changes));

	recording(&mut watching).unwatch_fails = Some(|| notify::Error::generic("no stream"));
	watching.watch_outside(1, &BTreeSet::new(), &status);
	assert_eq!(
		health.borrow().local_events_degraded.as_deref(),
		Some(notify::Error::generic("no stream").to_string().as_str())
	);
	assert_eq!(
		changes.take().full_pass_reason(10),
		Some(FullPassReason::LocalEventsDegraded)
	);
}

/// A real watch, past its first pass, with what it records into, the doorbell it rings and both
/// ends of its status.
#[cfg(unix)]
struct RealWatch {
	changes: Arc<PairChanges>,
	watching: LocalWatch<RecommendedWatcher>,
	dirty: Arc<Notify>,
	status: tokio::sync::watch::Sender<WatchStatus>,
	health: tokio::sync::watch::Receiver<WatchStatus>,
}

/// Start a real watch on `root`.
#[cfg(unix)]
fn start_real(root: &Path) -> RealWatch {
	let changes = Arc::new(PairChanges::new());
	changes.note_tree_size(100);
	let dirty = Arc::new(Notify::new());
	let (watching, status, health) =
		start_watching::<RecommendedWatcher>(&changes, root, root, Arc::clone(&dirty));
	changes.take();
	RealWatch {
		changes,
		watching,
		dirty,
		status,
		health,
	}
}

/// A tree with `root/out`, a link to the directory `elsewhere` beside the root, and the given
/// directories beside them; the tree's top, and the root.
#[cfg(unix)]
fn linked_out(beside: &[&str]) -> (tempfile::TempDir, PathBuf, PathBuf) {
	let dirs: Vec<&str> = ["root", "elsewhere"]
		.iter()
		.chain(beside)
		.copied()
		.collect();
	let (dir, top) = tree_with(&dirs);
	let root = top.join("root");
	std::os::unix::fs::symlink(top.join("elsewhere"), root.join("out")).unwrap();
	(dir, top, root)
}

/// Every path the watch records until it records `until`, or a panic after 20 s without it.
#[cfg(unix)]
async fn recorded_until(changes: &PairChanges, dirty: &Notify, until: &str) -> BTreeSet<String> {
	let mut seen = BTreeSet::new();
	let found = tokio::time::timeout(Duration::from_secs(20), async {
		loop {
			seen.extend(changes.take().take_local());
			if seen.contains(until) {
				return;
			}
			dirty.notified().await;
		}
	})
	.await;
	assert!(found.is_ok(), "no event for {until}; recorded {seen:?}");
	seen
}

/// A link inside the root to a directory above it is a loop to the scan, and the watcher does not
/// go through it either: on Linux, inotify following it would put a watch on every directory of
/// the filesystem below that ancestor (a Wine prefix's `dosdevices/z:` leads to `/`), until the
/// user's watch limit ran out. A change beside the root, under that ancestor, reaches no path of
/// the pair. The sentinel written after it, inside the root, comes through the same queue.
#[cfg(unix)]
#[tokio::test]
async fn the_watcher_does_not_follow_a_link_to_an_ancestor_of_the_root() {
	let (_dir, top) = tree_with(&["a/root", "other"]);
	let root = top.join("a").join("root");
	std::os::unix::fs::symlink(&top, root.join("up")).unwrap();
	let RealWatch {
		changes,
		watching: _watching,
		dirty,
		status: _status,
		health,
	} = start_real(&root);

	std::fs::write(top.join("other").join("beside.txt"), b"a").unwrap();
	std::fs::write(root.join("sentinel.txt"), b"a").unwrap();
	let seen = recorded_until(&changes, &dirty, "sentinel.txt").await;
	assert!(
		seen.iter().all(|path| !path.starts_with("up/")),
		"the watch went through the link: {seen:?}"
	);
	assert_eq!(health.borrow().local_events_degraded, None);
}

/// A change inside a directory outside the root, made at the directory's own path, is reported at
/// the path of the link the passes walk it under, where the scan keys it.
#[cfg(unix)]
#[tokio::test]
async fn a_change_outside_the_root_is_reported_under_the_link_that_walks_it() {
	let (_dir, top, root) = linked_out(&[]);
	let RealWatch {
		changes,
		mut watching,
		dirty,
		status,
		health,
	} = start_real(&root);

	watching.watch_outside(1, &outside(&["out"]), &status);
	// FSEvents may still report the tree being set up, as a change on the root, beside it.
	assert!(changes.take().take_local().contains("out"));
	std::fs::write(top.join("elsewhere").join("new.txt"), b"a").unwrap();
	recorded_until(&changes, &dirty, "out/new.txt").await;
	assert_eq!(health.borrow().local_events_degraded, None);
}

/// A link removed and put straight back to the same directory, as a checkout or `ln -sfn` does,
/// keeps that directory watched: on Linux, inotify drops the watch with the removed link, and the
/// pass that its removal starts is followed by a new watch.
#[cfg(unix)]
#[tokio::test]
async fn a_link_put_back_keeps_its_directory_watched() {
	let (_dir, top, root) = linked_out(&[]);
	let RealWatch {
		changes,
		mut watching,
		dirty,
		status,
		health,
	} = start_real(&root);
	watching.watch_outside(1, &outside(&["out"]), &status);
	changes.take();

	std::fs::remove_file(root.join("out")).unwrap();
	std::os::unix::fs::symlink(top.join("elsewhere"), root.join("out")).unwrap();
	recorded_until(&changes, &dirty, "out").await;
	watching.watch_outside(1, &outside(&["out"]), &status);
	changes.take();
	std::fs::write(top.join("elsewhere").join("new.txt"), b"a").unwrap();
	recorded_until(&changes, &dirty, "out/new.txt").await;
	assert_eq!(health.borrow().local_events_degraded, None);
}

/// A link retargeted to another directory outside the root is watched at its new target from the
/// pass after: a change there is reported under the link, and one in the old target no longer is.
/// The sentinel written in the new target after the old one's change comes through the same queue.
#[cfg(unix)]
#[tokio::test]
async fn a_retargeted_link_is_watched_at_its_new_directory() {
	let (_dir, top, root) = linked_out(&["other"]);
	let RealWatch {
		changes,
		mut watching,
		dirty,
		status,
		health,
	} = start_real(&root);
	watching.watch_outside(1, &outside(&["out"]), &status);
	changes.take();

	std::fs::remove_file(root.join("out")).unwrap();
	std::os::unix::fs::symlink(top.join("other"), root.join("out")).unwrap();
	recorded_until(&changes, &dirty, "out").await;
	watching.watch_outside(1, &outside(&["out"]), &status);
	// FSEvents may still report the tree being set up, as a change on the root, beside it.
	assert!(changes.take().take_local().contains("out"));
	std::fs::write(top.join("elsewhere").join("old.txt"), b"a").unwrap();
	std::fs::write(top.join("other").join("new.txt"), b"a").unwrap();
	let seen = recorded_until(&changes, &dirty, "out/new.txt").await;
	assert!(
		!seen.contains("out/old.txt"),
		"the old target is still watched: {seen:?}"
	);
	assert_eq!(health.borrow().local_events_degraded, None);
}
