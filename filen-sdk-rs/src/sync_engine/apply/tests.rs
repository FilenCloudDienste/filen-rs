#[cfg(windows)]
use std::os::windows::fs::OpenOptionsExt;
use std::{borrow::Cow, sync::Mutex, time::Duration};

use filen_types::crypto::Blake3Hash;
use tokio::{net::TcpListener, runtime::Runtime};
use uuid::Uuid;
#[cfg(windows)]
use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};

use super::{
	test_support::{
		failure, failure_lines, refuse_every_request, refused_error, session_refused, status_error,
		store_stop, watch_line,
	},
	*,
};
#[cfg(windows)]
use crate::io::client_impl::TmpFileGuard;
use crate::{
	ErrorKind, alloc_meter,
	auth::{
		http::{ClientConfig, ServerAnswers, test_support::seen_in_time},
		test_support::offline_client,
		unauth,
	},
	cache::{CacheState, hydrate_by_uuids},
	connect::ConnectedTargets,
	fs::{bulk::create_dirs::CreateDirsError, file::cache::CacheableFile},
	network::TransferNetState,
	sync::lock::test_support::{held_lock, undriven_runtime},
	sync_engine::{
		ConflictReason, SyncMode,
		baseline::BaselineStore,
		bin::test_support::{bucket, day},
		changes::tests::{cacheable_dir, cacheable_file},
		ignore::IgnoreRules,
		pause::PassControl,
		plan,
		scan::{PairRoot, QUARANTINE_DIR, RuleFiles, ScanRoot, scan_local},
		side::NodesAt,
		stage::{PAGE_ROWS, PlanWriter, Stage},
	},
};

fn upload(rel_path: &str) -> SyncAction {
	SyncAction::UploadFile {
		rel_path: rel_path.to_string(),
	}
}

fn download(rel_path: &str) -> SyncAction {
	SyncAction::DownloadFile {
		rel_path: rel_path.to_string(),
		remote_uuid: Uuid::new_v4(),
	}
}

fn trash(rel_path: &str, kind: NodeKind) -> SyncAction {
	SyncAction::TrashRemote {
		rel_path: rel_path.to_string(),
		kind,
		remote_uuid: Uuid::new_v4(),
	}
}

/// Each entry carries what its action reads, read as the pass started, and nothing else: a
/// download its remote node and its row; an upload its local node, the remote node it versions
/// and the directory it lands in; a remote file move its local node, the row it moves from and
/// the directory it lands in; a local deletion nothing at all.
#[test]
fn each_entry_carries_what_its_action_reads() {
	let docs = Uuid::from_u128(1);
	let pulled = RemoteNode {
		remote_uuid: Uuid::from_u128(2),
		..remote_node("docs/a.txt", None)
	};
	let versioned = RemoteNode {
		remote_uuid: Uuid::from_u128(3),
		..remote_node("docs/new.txt", None)
	};
	let remote = Side::Whole(HashMap::from([
		(
			"docs".to_string(),
			RemoteNode {
				kind: NodeKind::Dir,
				remote_uuid: docs,
				..remote_node("docs", None)
			},
		),
		("docs/a.txt".to_string(), pulled.clone()),
		("docs/new.txt".to_string(), versioned.clone()),
	]));
	let local_at = |path: &str| Box::new(local_node(path, 10, None));
	let local = Side::Whole(HashMap::from(
		["docs/new.txt", "docs/renamed.txt", "gone.txt"]
			.map(|path| (path.to_string(), *local_at(path))),
	));
	let (row_a, row_old) = (
		baseline_file("docs/a.txt", None),
		baseline_file("old.txt", None),
	);
	let baseline = Baseline::from_rows([
		row_a.clone(),
		row_old.clone(),
		baseline_file("gone.txt", None),
	]);
	let actions = vec![
		SyncAction::DownloadFile {
			rel_path: "docs/a.txt".to_string(),
			remote_uuid: pulled.remote_uuid,
		},
		upload("docs/new.txt"),
		SyncAction::MoveRemote {
			from_path: "old.txt".to_string(),
			to_path: "docs/renamed.txt".to_string(),
			kind: NodeKind::File,
			remote_uuid: Uuid::from_u128(4),
		},
		SyncAction::DeleteLocal {
			rel_path: "gone.txt".to_string(),
			kind: NodeKind::File,
		},
	];
	let (_dir, stage) = Stage::in_temp_dir();
	let plan = PlannedEntry::stage_actions(&actions, baseline, local, remote, stage).unwrap();
	let mut entries = Vec::new();
	plan.pager()
		.sweep(None, |entry| entries.push(entry))
		.unwrap();
	let read: Vec<(&str, &PassStart)> = entries
		.iter()
		.map(|PlannedEntry { action, start }| (action.rel_path(), start))
		.collect();
	// In the order the apply runs them: the move, the two transfers (the download first), and
	// the deletion last.
	assert_eq!(
		read,
		[
			(
				"docs/renamed.txt",
				&PassStart::MoveRemoteFile {
					local: Some(local_at("docs/renamed.txt")),
					base_from: Some(Box::new(row_old)),
					parent_uuid: Some(docs),
				}
			),
			(
				"docs/a.txt",
				&PassStart::Download {
					remote: Some(Box::new(pulled)),
					base: Some(Box::new(row_a)),
				}
			),
			(
				"docs/new.txt",
				&PassStart::Upload {
					local: Some(local_at("docs/new.txt")),
					remote: Some(Box::new(versioned)),
					base: None,
					parent_uuid: Some(docs),
				}
			),
			("gone.txt", &PassStart::Nothing),
		]
	);
}

/// A hold runs its course on time alone, at a minute and a half.
#[test]
fn a_hold_is_spent_after_its_time() {
	let budget = LockBudget::default();
	assert_eq!(budget.hold, Duration::from_secs(90));
	let since = Instant::now();
	assert!(!hold_spent(&budget, since, since));
	assert!(!hold_spent(
		&budget,
		since,
		since + budget.hold - Duration::from_millis(1)
	));
	assert!(hold_spent(&budget, since, since + budget.hold));
}

/// A hold of zero, the seam a test uses to make a pass let the lock go after each remote write, is
/// spent the moment it is taken.
#[test]
fn a_zero_hold_is_spent_at_once() {
	let budget = LockBudget {
		hold: Duration::ZERO,
		..LockBudget::default()
	};
	let since = Instant::now();
	assert!(hold_spent(&budget, since, since));
}

/// Without a held lock only a remote write has to wait for one; nothing that is merely local or a
/// download does, released or not.
#[test]
fn only_a_remote_write_waits_for_the_lock() {
	let now = Instant::now();
	let budget = LockBudget::default();
	let hold = UndrivenHold::new();
	let released = Lease::Released {
		at: now,
		release: hold.lock.release_watch(),
	};
	for lease in [Lease::Unheld, released] {
		assert!(lease.admits(&budget, &download("a"), true, now));
		assert!(!lease.admits(&budget, &trash("b", NodeKind::File), false, now));
		assert!(!lease.admits(&budget, &upload("c"), true, now));
		assert!(lease.admits(
			&budget,
			&SyncAction::CreateLocalDir {
				rel_path: "d".to_string()
			},
			true,
			now
		));
	}
}

/// The release of a pass's lease, as a test plays it: `state` at first.
fn release_at(state: LeaseRelease) -> (watch::Sender<LeaseRelease>, watch::Receiver<LeaseRelease>) {
	watch::channel(state)
}

/// A release that the server answers only after the pass let the lock go: the pass stays away
/// for the whole rest after that answer, so it never asks while its old lease still stands.
#[tokio::test(start_paused = true)]
async fn a_pass_rests_from_its_slow_release_s_answer_not_from_letting_go() {
	let let_go = Instant::now();
	let (release, mut watched) = release_at(LeaseRelease::Sent);
	let rest = LockBudget::default().rest;
	let ((), ()) = tokio::join!(rested(let_go, &mut watched, rest), async {
		tokio::time::sleep(Duration::from_secs(3)).await;
		release.send_replace(LeaseRelease::Settled { at: Instant::now() });
	});
	assert_eq!(let_go.elapsed(), Duration::from_secs(3 + 5));
}

/// A release answered before the pass comes to ask again leaves only what is left of the rest
/// after that answer.
#[tokio::test(start_paused = true)]
async fn a_pass_rests_only_what_is_left_after_an_answered_release() {
	let let_go = Instant::now();
	let (_release, mut watched) = release_at(LeaseRelease::Settled {
		at: let_go + Duration::from_secs(1),
	});
	tokio::time::sleep(Duration::from_secs(4)).await;
	rested(let_go, &mut watched, LockBudget::default().rest).await;
	assert_eq!(let_go.elapsed(), Duration::from_secs(1 + 5));
}

/// While another holder in the process keeps the lease, no release goes out and the pass may
/// share that lease again once the rest has passed since it let go.
#[tokio::test(start_paused = true)]
async fn a_pass_whose_lease_another_holder_keeps_rests_from_letting_go() {
	let let_go = Instant::now();
	let (_release, mut watched) = release_at(LeaseRelease::Held);
	rested(let_go, &mut watched, LockBudget::default().rest).await;
	assert_eq!(let_go.elapsed(), Duration::from_secs(5));
}

/// The other holder letting go during the rest sends the release, and the rest then runs from
/// that release's answer.
#[tokio::test(start_paused = true)]
async fn a_lease_another_holder_lets_go_during_the_rest_is_rested_from_its_answer() {
	let let_go = Instant::now();
	let (release, mut watched) = release_at(LeaseRelease::Held);
	let ((), ()) = tokio::join!(
		rested(let_go, &mut watched, LockBudget::default().rest),
		async {
			tokio::time::sleep(Duration::from_secs(2)).await;
			release.send_replace(LeaseRelease::Sent);
			tokio::time::sleep(Duration::from_secs(4)).await;
			release.send_replace(LeaseRelease::Settled { at: Instant::now() });
		}
	);
	assert_eq!(let_go.elapsed(), Duration::from_secs(2 + 4 + 5));
}

/// A real lease the pass lets go: its release, offline here, is given up on long after the pass
/// let go, and the pass rests from then.
#[tokio::test(start_paused = true)]
async fn a_pass_rests_from_when_its_real_release_settles() {
	let lock = Arc::new(crate::sync::lock::test_support::test_lock(
		tokio::runtime::Handle::try_current().ok(),
	));
	let mut watched = lock.release_watch();
	let let_go = Instant::now();
	drop(lock);
	rested(let_go, &mut watched, LockBudget::default().rest).await;
	let LeaseRelease::Settled { at } = *watched.borrow() else {
		panic!("the rest ends only after the release settled");
	};
	assert!(at > let_go + LockBudget::default().rest);
	assert_eq!(Instant::now(), at + Duration::from_secs(5));
}

/// A hold the pass let go because every upload in flight waits is released for real, and counted,
/// so that those uploads check their target before they register.
#[tokio::test(start_paused = true)]
async fn a_hold_is_let_go_while_every_upload_waits() {
	let borrowed = Borrowed::new();
	let ctx = borrowed.ctx(Uuid::from_u128(1), None);
	let waits = PassWaits::new();
	let mut lease = Lease::Held {
		lock: Arc::new(crate::sync::lock::test_support::test_lock(
			tokio::runtime::Handle::try_current().ok(),
		)),
		since: Instant::now(),
	};
	lease.release_while_waiting(&ctx, &waits);
	assert!(matches!(lease, Lease::Released { .. }));
	assert_eq!(waits.released.load(Ordering::Acquire), 1);
	// nothing held, nothing let go
	lease.release_while_waiting(&ctx, &waits);
	assert_eq!(waits.released.load(Ordering::Acquire), 1);
}

/// A hold let go because it is spent is counted as well: whoever takes the lock meanwhile, as long
/// as a pause keeps the pass from taking it back, can write where the uploads after it land.
#[tokio::test(start_paused = true)]
async fn a_spent_hold_is_counted_when_it_is_let_go() {
	let borrowed = Borrowed::new();
	let ctx = borrowed.ctx(ROOT, None);
	let waits = PassWaits::new();
	let mut lease = Lease::Unheld;
	lease.retaken(a_lock());
	for (held_for, let_go) in [(Duration::from_secs(89), 0), (Duration::from_secs(1), 1)] {
		tokio::time::advance(held_for).await;
		lease.release_if_spent(&ctx, &waits, true, Instant::now());
		assert_eq!(waits.released.load(Ordering::Acquire), let_go);
	}
	assert!(matches!(lease, Lease::Released { .. }));
}

/// What a pass whose plan is `entries` left of its drive lock when it was suspended as its first
/// action failed, and what it reported once `then` was the pair's state. It runs two transfers at a
/// time, on a client whose servers cannot be reached and that finds the drive lock held already
/// when it first takes it, and the one `retaken` makes when it takes it again after it let it go.
async fn lock_let_go_by_a_suspended_pass(
	borrowed: &mut Borrowed,
	entries: &[PlannedEntry],
	retaken: Option<fn() -> Arc<ResourceLock>>,
	then: PassControl,
) -> (bool, SyncReport) {
	let control = watch::Sender::new(PassControl::Run);
	borrowed.gate = PassGate::new(control.clone());
	// the pass can ask for the lock itself, once the test's lapsed: that must not leave the machine
	borrowed.client = unauth::test_support::offline_client();
	borrowed.client.set_concurrency(2);
	let lock = a_lock();
	let held = Arc::downgrade(&lock);
	*borrowed.client.drive_lock.write().await = Some(held.clone());
	// the test's own hold, which the pass's replaces: the pass took it before its action failed
	let mut lock = Some(lock);
	let (_dir, stage) = Stage::in_temp_dir();
	let mut writer = PlanWriter::new(stage).unwrap();
	for entry in entries {
		writer.push(entry).unwrap();
	}
	let mut report = SyncReport::default();
	let mut on_event = |event: SyncEvent| {
		if matches!(event, SyncEvent::ActionFailed(_)) && lock.take().is_some() {
			control.send_replace(PassControl::Suspended { escalate_at: None });
		}
	};
	let mut pass = Box::pin(apply(
		borrowed.ctx(ROOT, None),
		writer.finish().unwrap(),
		&mut report,
		&mut on_event,
	));
	tokio::select! {
		_ = &mut pass => panic!("a suspended pass ended"),
		// past what a release the server never answers is waited for
		() = tokio::time::sleep(Duration::from_mins(2)) => {}
	}
	let let_go = held.upgrade().is_none();
	let retaken = retaken.map(|lock| lock());
	if let_go && let Some(retaken) = &retaken {
		*borrowed.client.drive_lock.write().await = Some(Arc::downgrade(retaken));
	}
	control.send_replace(then);
	// another caller reads the client's lock until the transfers in flight have ended, so that a
	// lock taken anew is taken after them
	let mut read = Some(borrowed.client.drive_lock.read().await);
	let mut looks = 0;
	let never_ended = seen_in_time(|| {
		looks += 1;
		if looks == 1_000 {
			read = None;
		}
		None::<()>
	});
	tokio::select! {
		_ = pass => {}
		_ = never_ended => panic!("the pass went on and never ended"),
	}
	(let_go, report)
}

/// An upload of a file that is not there, which fails once it opens it.
fn upload_of_nothing(rel_path: &str) -> PlannedEntry {
	PlannedEntry {
		action: upload(rel_path),
		start: PassStart::Upload {
			local: None,
			remote: None,
			base: None,
			parent_uuid: Some(ROOT),
		},
	}
}

/// A pass suspended with uploads left to start lets the drive lock go once those running have
/// finished, and takes it again for the rest when it is resumed.
#[tokio::test(start_paused = true)]
async fn a_suspended_pass_lets_the_lock_go_while_its_uploads_are_parked() {
	let mut borrowed = Borrowed::new();
	let uploads = ["a", "b", "c", "d", "e"].map(upload_of_nothing);
	let (let_go, report) =
		lock_let_go_by_a_suspended_pass(&mut borrowed, &uploads, Some(a_lock), PassControl::Run)
			.await;
	assert!(let_go, "the parked uploads kept the drive lock");
	assert_eq!(report.failures.len(), 5, "{:?}", report.failures);
	assert_eq!(report.interrupted, 0);
}

/// A resumed pass whose last transfer in flight ends while it still takes the lock again, for the
/// upload after it, waits for that lock and ends, and gives the client's lock back.
#[tokio::test(start_paused = true)]
async fn a_resumed_pass_whose_transfers_end_before_it_has_the_lock_again_ends() {
	let mut borrowed = Borrowed::new();
	let uploads = ["a", "b", "c", "d", "e"].map(upload_of_nothing);
	let (let_go, report) =
		lock_let_go_by_a_suspended_pass(&mut borrowed, &uploads, None, PassControl::Run).await;
	assert!(let_go, "the parked uploads kept the drive lock");
	// no server gives it the lock: it owes the uploads it had not handed out by the pause, one or
	// two of them
	let (lock_failure, uploads) = report.failures.split_last().expect("the lock's failure");
	assert_eq!(lock_failure.step, SyncFailureStep::DriveLock);
	assert!((1..=2).contains(&report.interrupted), "{report:?}");
	assert_eq!(uploads.len() + report.interrupted, 5, "{report:?}");
	assert!(borrowed.client.drive_lock.try_write().is_ok());
}

/// The uploads under a directory the pass moved depend on that move: a pass suspended among them
/// keeps the lock.
#[tokio::test(start_paused = true)]
async fn a_suspended_pass_keeps_the_lock_where_a_release_would_split_its_actions() {
	let mut borrowed = Borrowed::new();
	std::fs::create_dir(borrowed.local.path().join("old")).unwrap();
	let mut plan = vec![PlannedEntry::bare(SyncAction::MoveLocal {
		from_path: "old".to_string(),
		to_path: "new".to_string(),
		kind: NodeKind::Dir,
	})];
	plan.extend(["new/a", "new/b", "new/c", "new/d", "new/e"].map(upload_of_nothing));
	let (let_go, report) =
		lock_let_go_by_a_suspended_pass(&mut borrowed, &plan, None, PassControl::Cancelled).await;
	assert!(
		!let_go,
		"the lock went between a move and what depends on it"
	);
	assert_eq!(report.failures.len() + report.interrupted, 5, "{report:?}");
}

/// A create that fails before anything is sent, once the pass took the lock for it.
fn refused_create() -> PlannedEntry {
	create_at("nowhere/x", None)
}

/// A pass suspended with no remote write in flight, only downloads, lets the lock it took for an
/// earlier action go; cancelled then, it ends and owes everything it did not start.
#[tokio::test(start_paused = true)]
async fn a_pass_suspended_with_no_remote_write_in_flight_lets_the_lock_go() {
	let mut borrowed = Borrowed::new();
	let plan = [
		refused_create(),
		PlannedEntry::bare(download("a")),
		PlannedEntry::bare(download("b")),
		upload_of_nothing("c"),
		upload_of_nothing("d"),
	];
	let (let_go, report) =
		lock_let_go_by_a_suspended_pass(&mut borrowed, &plan, None, PassControl::Cancelled).await;
	assert!(let_go, "the parked downloads kept the drive lock");
	assert_eq!(report.failures.len(), 1, "{:?}", report.failures);
	assert_eq!(report.interrupted, 4);
}

/// So does one suspended among the actions it runs one at a time.
#[tokio::test(start_paused = true)]
async fn a_pass_suspended_between_serial_actions_lets_the_lock_go() {
	let mut borrowed = Borrowed::new();
	let gone = borrowed.local.path().join("gone.txt");
	std::fs::write(&gone, b"x").unwrap();
	let plan = [
		refused_create(),
		PlannedEntry::bare(delete_local("gone.txt", NodeKind::File)),
	];
	let (let_go, report) =
		lock_let_go_by_a_suspended_pass(&mut borrowed, &plan, Some(a_lock), PassControl::Run).await;
	assert!(let_go, "the parked deletion kept the drive lock");
	assert_eq!(report.locally_deleted, 1);
	assert!(!gone.exists());
}

/// What the upload of `entry` to `target` ended in, on a pass that was suspended before it started
/// and let the lock go `releases` times until it was resumed.
async fn parked_upload(
	borrowed: &mut Borrowed,
	entry: &PlannedEntry,
	target: TransferTarget,
	releases: u64,
) -> Result<Transfer, crate::Error> {
	let control = watch::Sender::new(PassControl::Suspended { escalate_at: None });
	borrowed.gate = PassGate::new(control.clone());
	let ctx = borrowed.ctx(ROOT, None);
	let waits = PassWaits::new();
	let (progress, _events) = tokio::sync::mpsc::unbounded_channel();
	let lock = a_lock();
	*borrowed.client.drive_lock.write().await = Some(Arc::downgrade(&lock));
	let started_under = Some(Arc::downgrade(&lock));
	let mut quarantined = None;
	let mut transfer = Box::pin(apply_transfer(
		&ctx,
		entry,
		target,
		&progress,
		(&waits, started_under),
		&mut quarantined,
	));
	assert!(futures::poll!(transfer.as_mut()).is_pending());
	assert_eq!(
		*waits.writes.borrow(),
		1,
		"a parked upload counts as waiting"
	);
	waits.released.store(releases, Ordering::Release);
	control.send_replace(PassControl::Run);
	let transfer = transfer.await;
	assert_eq!(*waits.writes.borrow(), 0);
	transfer
}

/// An upload parked while the pass let the lock go asks for its target before it registers, though
/// another holder in the process kept that very lock; one whose lock was kept registers at once.
#[tokio::test(start_paused = true)]
async fn an_upload_parked_while_the_lock_was_let_go_checks_its_target_first() {
	for releases in [0, 1] {
		let mut borrowed = Borrowed::with_client(unauth::test_support::offline_client());
		std::fs::write(borrowed.local.path().join("empty.txt"), b"").unwrap();
		let target = TransferTarget {
			file: None,
			parent: Some(ROOT),
		};
		let entry = upload_of_nothing("empty.txt");
		let Err(error) = parked_upload(&mut borrowed, &entry, target, releases).await else {
			panic!("the offline client registered an upload");
		};
		assert_eq!(
			error.to_string().contains("v3/dir/exists"),
			releases == 1,
			"{error}"
		);
	}
}

/// The check finds the target by its name, which answers for no file the upload has to respell
/// first, nor for one under a name the validator refuses: once the lock was let go, both are left
/// to the next pass, with nothing sent.
#[tokio::test(start_paused = true)]
async fn a_parked_upload_whose_target_no_name_finds_is_left_to_the_next_pass() {
	let respelled = "caf\u{e9}.txt";
	for (name, spelled) in [(respelled, Some("cafe\u{301}.txt")), (" leading", None)] {
		for releases in [0, 1] {
			let mut borrowed = Borrowed::with_client(unauth::test_support::offline_client());
			std::fs::write(borrowed.local.path().join(name), b"").unwrap();
			let entry = PlannedEntry {
				action: upload(name),
				start: PassStart::Upload {
					local: None,
					remote: Some(Box::new(remote_node(name, None))),
					base: None,
					parent_uuid: Some(ROOT),
				},
			};
			let target = TransferTarget {
				file: spelled
					.map(|spelled| cacheable_file(Uuid::from_u128(5), ROOT, spelled).into()),
				parent: Some(ROOT),
			};
			let ended = parked_upload(&mut borrowed, &entry, target, releases).await;
			assert_eq!(
				matches!(ended, Ok(Transfer::Interrupted)),
				releases == 1,
				"{name:?}: {ended:?}"
			);
		}
	}
}

/// An upload the pass handed out after it let the lock go is not checked before it registers: that
/// it went into a file that was already there is in the server's answer. One of a new file has
/// nothing to look up, and a pass that kept the lock looks up only what it replaced.
#[test]
fn only_an_upload_that_can_have_buried_a_version_is_looked_up() {
	let uploaded = |stable: u128| {
		RemoteFile::from(CacheableFile {
			stable_uuid: StableUuid::new_for_test(Uuid::from_u128(stable)),
			..cacheable_file(Uuid::from_u128(5), ROOT, "a.txt")
		})
	};
	let (new, landed_on_another) = (uploaded(5), uploaded(4));
	for let_go in [false, true] {
		assert!(!may_have_buried(&new, None, let_go));
		assert_eq!(may_have_buried(&landed_on_another, None, let_go), let_go);
		assert!(may_have_buried(
			&landed_on_another,
			Some(Uuid::from_u128(4)),
			let_go
		));
	}
}

/// The register lock of an upload of `ctx` to `name` that replaces `replaces`, started when the
/// pass had let the lock go `since` times.
fn register_lock<'p, 'a>(
	ctx: &'p ApplyContext<'a>,
	waits: &'p PassWaits,
	since: u64,
	replaces: Option<Uuid>,
) -> PassRegisterLock<'p, 'a> {
	PassRegisterLock {
		ctx,
		waits,
		since,
		started_under: None,
		parent: Uuid::from_u128(1),
		name: "f.txt".to_owned(),
		rel_path: "f.txt",
		replaces,
		found: std::sync::Mutex::new(None),
	}
}

/// A lock for a register-lock test.
fn a_lock() -> Arc<ResourceLock> {
	Arc::new(crate::sync::lock::test_support::test_lock(
		tokio::runtime::Handle::try_current().ok(),
	))
}

/// An upload under the lock it started under, never let go, registers without asking the server
/// about its target (the offline client would fail any request).
#[tokio::test]
async fn an_upload_under_a_lock_kept_throughout_checks_nothing() {
	let borrowed = Borrowed::new();
	let ctx = borrowed.ctx(Uuid::from_u128(1), None);
	let waits = PassWaits::new();
	let lock = a_lock();
	let mut register = register_lock(&ctx, &waits, 0, None);
	register.started_under = Some(Arc::downgrade(&lock));
	assert!(
		(&register)
			.check_target(Uuid::from_u128(9), &lock)
			.await
			.is_ok()
	);
	assert!(register.found().is_none());
}

/// One whose lock is another than the one it started under (its lease lapsed and was taken
/// again) asks for its target first, though the pass let nothing go: a failure to read it is no
/// conflict.
#[tokio::test]
async fn an_upload_under_a_lock_taken_again_checks_its_target_first() {
	let borrowed = Borrowed::new();
	let ctx = borrowed.ctx(Uuid::from_u128(1), None);
	let waits = PassWaits::new();
	let (started, retaken) = (a_lock(), a_lock());
	let mut register = register_lock(&ctx, &waits, 0, None);
	register.started_under = Some(Arc::downgrade(&started));
	assert!(
		(&register)
			.check_target(Uuid::from_u128(9), &retaken)
			.await
			.is_err()
	);
	assert!(register.found().is_none());
}

/// One whose pass let the lock go meanwhile asks for its target first, each time it takes the lock.
#[tokio::test]
async fn an_upload_after_the_lock_was_let_go_checks_its_target_first() {
	let borrowed = Borrowed::new();
	let ctx = borrowed.ctx(Uuid::from_u128(1), None);
	let waits = PassWaits::new();
	let lock = a_lock();
	let mut register = register_lock(&ctx, &waits, 0, None);
	register.started_under = Some(Arc::downgrade(&lock));
	waits.released.store(1, Ordering::Release);
	for _ in 0..2 {
		assert!(
			(&register)
				.check_target(Uuid::from_u128(9), &lock)
				.await
				.is_err()
		);
	}
	assert!(register.found().is_none());
}

/// A one-way pass's local side is the authority: its upload registers whatever the remote holds.
#[tokio::test]
async fn a_one_way_upload_registers_whatever_the_remote_holds() {
	let borrowed = Borrowed::new();
	let mut ctx = borrowed.ctx(Uuid::from_u128(1), None);
	ctx.mode = SyncMode::LocalToRemote;
	let waits = PassWaits::new();
	waits.released.store(1, Ordering::Release);
	let register = register_lock(&ctx, &waits, 0, Some(Uuid::from_u128(5)));
	assert!(
		(&register)
			.check_target(Uuid::from_u128(9), &a_lock())
			.await
			.is_ok()
	);
}

/// What an upload may register over once the lock went from under it: the file read, none where
/// none was, or itself, registered by an earlier send whose answer was lost. Anything else is a
/// conflict.
#[test]
fn an_upload_registers_only_over_what_the_pass_read_or_itself() {
	let (read, own, other) = (Uuid::from_u128(5), Uuid::from_u128(9), Uuid::from_u128(7));
	assert!(still_the_target(Some(read), Some(read), own));
	assert!(still_the_target(None, None, own));
	assert!(still_the_target(Some(own), Some(read), own));
	assert!(still_the_target(Some(own), None, own));
	assert!(!still_the_target(Some(other), Some(read), own));
	assert!(!still_the_target(None, Some(read), own));
	assert!(!still_the_target(Some(other), None, own));
}

/// A pass over a pair that synced `docs/report.txt`, a file since renamed by case alone and edited:
/// the pass reads `docs/Report.txt` as new, and its upload lands on the synced version, `SYNCED`.
fn renamed_by_case_and_edited() -> Borrowed {
	let borrowed = borrowed_with_pair();
	let row = BaselineEntry {
		remote_uuid: Some(SYNCED),
		..baseline_file("docs/report.txt", None)
	};
	locked(&borrowed.store).upsert_entry(1, &row).unwrap();
	borrowed
}

const SYNCED: Uuid = Uuid::from_u128(5);

/// Where the pass read no file, an upload whose target turns out to hold one goes over the version
/// the pair synced there under another case, which the pass knew. Another version, that version at
/// another path, and one a conflict holds are no such file.
#[tokio::test]
async fn an_upload_of_a_file_renamed_by_case_goes_over_the_version_it_had() {
	let (own, theirs) = (Uuid::from_u128(9), Uuid::from_u128(7));
	let borrowed = renamed_by_case_and_edited();
	let ctx = borrowed.ctx(ROOT, None);
	let waits = PassWaits::new();
	let mut register = register_lock(&ctx, &waits, 0, None);
	for (rel_path, found, goes_over) in [
		("docs/Report.txt", SYNCED, true),
		("docs/Report.txt", theirs, false),
		("docs/other.txt", SYNCED, false),
	] {
		register.rel_path = rel_path;
		assert_eq!(
			register.may_go_over(Some(found), own).await.unwrap(),
			goes_over,
			"{rel_path} over {found}"
		);
	}

	register.rel_path = "docs/Report.txt";
	let held = BaselineEntry {
		remote_uuid: Some(SYNCED),
		state: BaselineState::Conflicted,
		..baseline_file("docs/report.txt", None)
	};
	locked(&borrowed.store).upsert_entry(1, &held).unwrap();
	assert!(!register.may_go_over(Some(SYNCED), own).await.unwrap());
}

/// The version under the upload of such a file is no concurrent edit, nor is the history under it.
/// Neither is a version this engine minted. One another client put on top of either is.
#[tokio::test]
async fn an_upload_of_a_file_renamed_by_case_buries_nobodys_edit() {
	let (ours, theirs, older) = (Uuid::from_u128(9), Uuid::from_u128(7), Uuid::from_u128(3));
	let at = |uuid, seconds| (uuid, DateTime::from_timestamp(seconds, 0).unwrap());
	let borrowed = renamed_by_case_and_edited();
	let ctx = borrowed.ctx(ROOT, None);
	let history = [at(ours, 60), at(SYNCED, 30), at(older, 10)];
	let interleaved = [at(ours, 60), at(theirs, 45), at(SYNCED, 30), at(older, 10)];
	let buried = async |rel_path, chain| stranger_under_new_file(&ctx, rel_path, chain, ours).await;
	assert_eq!(buried("docs/Report.txt", &history[..]).await, None);
	assert_eq!(
		buried("docs/Report.txt", &interleaved[..]).await,
		Some(theirs)
	);
	assert_eq!(buried("docs/other.txt", &history[..]).await, Some(SYNCED));

	borrowed.observed.watch_push(SYNCED, None, None);
	assert_eq!(buried("docs/other.txt", &history[..]).await, None);
	assert_eq!(
		buried("docs/other.txt", &interleaved[..]).await,
		Some(theirs)
	);
}

/// A transfer's network states reach the apply loop as events of its path and direction, in
/// order.
#[test]
fn network_states_reach_the_loop_as_events_of_the_transfer() {
	let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
	let callback = network_callback(&sender, "dir/f.bin", TransferDirection::Download);
	callback(TransferNetState::WaitingForNetwork);
	callback(TransferNetState::Resumed);
	drop(callback);
	for state in [
		TransferNetState::WaitingForNetwork,
		TransferNetState::Resumed,
	] {
		let SyncEvent::NetworkState {
			rel_path,
			direction,
			state: heard,
		} = receiver.try_recv().unwrap()
		else {
			panic!("a network state is heard");
		};
		assert_eq!(
			(rel_path.as_str(), direction, heard),
			("dir/f.bin", TransferDirection::Download, state)
		);
	}
	assert!(receiver.try_recv().is_err());
}

/// [`note_failure`] of `error` as the pass takes it when no server was shown answering while its
/// action ran (see [`Reach::halt`]): with the condition [`pass_halt`] finds in it.
fn note_failure_unshown(
	report: &mut SyncReport,
	rel_path: &str,
	error: crate::Error,
) -> Option<HaltReason> {
	let action = SyncAction::UploadFile {
		rel_path: rel_path.to_string(),
	};
	let error = Arc::new(error);
	let verdict = Verdict::local(&error);
	let cause = report.cause_of(&action, &error, verdict);
	let failure = SyncFailure::of_action(&action, cause.shown, &error);
	note_failure(report, &action, failure, verdict, cause.recorded)
}

fn over_quota() -> crate::Error {
	filen_types::error::ResponseError::ApiError {
		message: None,
		code: Some("max_storage_reached".to_string()),
	}
	.into()
}

fn io_kind(kind: std::io::ErrorKind) -> std::io::Error {
	std::io::Error::from(kind)
}

/// The SDK reports byte deltas; the engine turns them into a running total for the path, with
/// the transfer's direction and the planned size alongside.
#[test]
fn progress_callback_reports_a_running_total() {
	let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
	let callback = progress_callback(&sender, "dir/f.bin", TransferDirection::Upload, 12);
	callback(5);
	callback(7);
	drop(callback);
	let progress = |bytes| SyncEvent::Progress {
		rel_path: "dir/f.bin".to_string(),
		direction: TransferDirection::Upload,
		bytes,
		total: 12,
	};
	assert_eq!(
		format!("{:?}", receiver.try_recv().unwrap()),
		format!("{:?}", progress(5))
	);
	assert_eq!(
		format!("{:?}", receiver.try_recv().unwrap()),
		format!("{:?}", progress(12))
	);
	assert!(receiver.try_recv().is_err());
}

/// A full disk or a full account is found wherever the SDK put it: straight from a local write
/// (`?` on an io result, or the engine's own `io_err`), from a server response, and inside the
/// `io::Error` the upload writer wraps a server refusal in. Anything else stays a per-path
/// failure.
#[test]
fn storage_full_is_found_anywhere_in_the_error_chain() {
	use std::io::ErrorKind as Io;

	let local = Some(HaltReason::LocalStorageFull);
	assert_eq!(
		pass_halt(&crate::Error::from(io_kind(Io::StorageFull))),
		local
	);
	assert_eq!(pass_halt(&io_err(io_kind(Io::StorageFull))), local);
	assert_eq!(pass_halt(&io_err(io_kind(Io::QuotaExceeded))), local);
	assert_eq!(
		pass_halt(&crate::Error::from(std::io::Error::other(io_err(io_kind(
			Io::StorageFull
		))))),
		local
	);

	let remote = Some(HaltReason::RemoteStorageFull);
	assert_eq!(pass_halt(&over_quota()), remote);
	assert_eq!(pass_halt(&over_quota().with_context("uploading")), remote);
	assert_eq!(
		pass_halt(&crate::Error::from(std::io::Error::other(over_quota()))),
		remote,
		"the upload writer hands a failed chunk on inside an io::Error"
	);
	assert_eq!(
		pass_halt(&crate::Error::custom_with_source(
			crate::ErrorKind::Server,
			filen_types::error::ResponseError::ApiError {
				message: None,
				code: Some("max_storage_reached".to_string()),
			},
			None::<String>,
		)),
		remote,
		"the server's code decides, whatever kind it was wrapped under"
	);

	assert_eq!(
		pass_halt(&crate::Error::from(io_kind(Io::PermissionDenied))),
		None
	);
	assert_eq!(
		pass_halt(&crate::Error::from(std::io::Error::other("disk on fire"))),
		None
	);
	assert_eq!(
		pass_halt(
			&filen_types::error::ResponseError::ApiError {
				message: None,
				code: Some("file_not_found".to_string()),
			}
			.into()
		),
		None
	);
	assert_eq!(pass_halt(&internal("boom")), None);
}

/// A storage-full failure halts the pass once, which `halted` says rather than a line of its own,
/// and counts against no path; an ordinary failure next to it still counts against its own.
#[test]
fn a_storage_full_failure_halts_the_pass_instead_of_counting_against_its_path() {
	let mut report = SyncReport::default();
	note_failure_unshown(
		&mut report,
		"locked.txt",
		crate::Error::from(io_kind(std::io::ErrorKind::PermissionDenied)),
	);
	note_failure_unshown(
		&mut report,
		"big.bin",
		io_err(io_kind(std::io::ErrorKind::StorageFull)),
	);
	note_failure_unshown(
		&mut report,
		"again.bin",
		io_err(io_kind(std::io::ErrorKind::StorageFull)),
	);
	note_failure_unshown(&mut report, "other.bin", over_quota());

	assert_eq!(report.halted, Some(HaltReason::LocalStorageFull));
	assert_eq!(
		report
			.failed_paths
			.iter()
			.map(|failed| failed.rel_path.as_str())
			.collect::<Vec<_>>(),
		["locked.txt"],
		"only the failure that is the path's own counts towards a streak"
	);
	assert_eq!(
		report
			.failures
			.iter()
			.map(|failure| failure.rel_path.as_str())
			.collect::<Vec<_>>(),
		["locked.txt", "big.bin", "again.bin", "other.bin"],
		"one line per failed action, none for the halt"
	);
	assert_eq!(report.interrupted, 0);
}

/// A move the server refuses because another device has since uploaded a newer version of the
/// file is not reported as a failure, but its path is still owed to the next pass; any other
/// refusal of the same move is reported.
#[test]
fn a_move_of_a_file_replaced_since_the_pass_read_it_is_left_to_the_next_pass() {
	let action = SyncAction::MoveRemote {
		from_path: "e.txt".to_string(),
		to_path: "sub/e.txt".to_string(),
		kind: NodeKind::File,
		remote_uuid: Uuid::from_u128(1),
	};
	let refused = |code: &str| -> crate::Error {
		filen_types::error::ResponseError::ApiError {
			message: None,
			code: Some(code.to_string()),
		}
		.into()
	};
	let full = FullSides::default();
	let mut events = Vec::new();

	let mut report = SyncReport::default();
	note_action_failed(
		&action,
		&Arc::new(refused("file_is_versioned")),
		Verdict::Own,
		&full,
		&mut report,
		&mut |event| events.push(event),
	);
	assert!(report.failures.is_empty(), "{:?}", report.failures);
	assert!(events.is_empty());
	assert_eq!(
		report
			.failed_paths
			.iter()
			.map(|failed| failed.rel_path.as_str())
			.collect::<Vec<_>>(),
		["sub/e.txt"]
	);
	assert_eq!(report.halted, None);

	let mut report = SyncReport::default();
	note_action_failed(
		&action,
		&Arc::new(refused("file_not_found")),
		Verdict::Own,
		&full,
		&mut report,
		&mut |event| events.push(event),
	);
	assert_eq!(report.failures.len(), 1, "{:?}", report.failures);
	assert_eq!(report.failed_paths.len(), 1);
	assert_eq!(events.len(), 1);
}

/// A download whose content did not match its hash is the file's failure: it is reported, as an
/// event, a line and the path's own unsyncable entry in path order, and recorded apart for the
/// engine to skip the version by — never against the path's failure streak, and never halting the
/// pass.
#[test]
fn a_download_that_does_not_match_its_hash_is_recorded_apart() {
	let bad = Uuid::from_u128(2);
	let error = Arc::new(crate::Error::from(crate::error::ContentHashMismatchError {
		uuid: bad,
		expected: Blake3Hash::from([0x11; 32]),
		actual: blake3::hash(b"").into(),
	}));
	let line = error.to_string();
	let reported = |rel_path: &str| UnsyncablePath {
		rel_path: rel_path.to_string(),
		reason: UnsyncableReason::InvalidName {
			detail: "no".to_string(),
		},
	};
	let mut report = SyncReport {
		unsyncable: vec![reported("a.txt"), reported("c.txt")],
		..SyncReport::default()
	};
	let mut events = Vec::new();
	note_action_failed(
		&SyncAction::DownloadFile {
			rel_path: "b.txt".to_string(),
			remote_uuid: bad,
		},
		&error,
		Verdict::Own,
		&FullSides::default(),
		&mut report,
		&mut |event| events.push(event),
	);
	assert_eq!(failure_lines(&report), vec![format!("b.txt: {line}")]);
	assert_eq!(report.failures[0].step, SyncFailureStep::Download);
	assert!(Arc::ptr_eq(&report.failures[0].error, &error));
	// The event is the report's entry, its error shared rather than rendered again.
	assert!(matches!(
		events.as_slice(),
		[SyncEvent::ActionFailed(failure)] if failure.rel_path == "b.txt"
			&& failure.step == SyncFailureStep::Download
			&& failure.cause == report.failures[0].cause
			&& Arc::ptr_eq(&failure.error, &error)
	));
	let [mismatched] = report.mismatched.as_slice() else {
		panic!("{:?}", report.mismatched);
	};
	assert_eq!(mismatched.rel_path, "b.txt");
	assert_eq!(
		mismatched.version,
		MismatchedVersion {
			remote_uuid: bad,
			declared_hash: Blake3Hash::from([0x11; 32]),
		}
	);
	assert!(Arc::ptr_eq(&mismatched.error, &error));
	assert_eq!(
		report.unsyncable,
		vec![
			reported("a.txt"),
			UnsyncablePath {
				rel_path: "b.txt".to_string(),
				reason: UnsyncableReason::RemoteContentHashMismatch { last_error: line },
			},
			reported("c.txt"),
		]
	);
	assert!(report.failed_paths.is_empty(), "{:?}", report.failed_paths);
	assert!(report.transient_failures.is_empty());
	assert_eq!(report.halted, None);
	assert!(report.store_failed.is_none());
}

/// A full side holds back only the transfers that write to it: a full account stops uploads and
/// lets downloads (and every non-transfer action) through, a full disk the reverse.
#[test]
fn a_full_side_holds_only_the_transfers_that_write_to_it() {
	let upload = SyncAction::UploadFile {
		rel_path: "up.bin".to_string(),
	};
	let download = SyncAction::DownloadFile {
		rel_path: "down.bin".to_string(),
		remote_uuid: Uuid::new_v4(),
	};
	let trash = SyncAction::TrashRemote {
		rel_path: "gone.bin".to_string(),
		kind: NodeKind::File,
		remote_uuid: Uuid::new_v4(),
	};
	let actions = [&upload, &download, &trash];
	let held = |full: &FullSides| actions.map(|action| full.holds(action));

	let full = FullSides::default();
	assert_eq!(held(&full), [false, false, false]);
	full.note(HaltReason::RemoteStorageFull);
	assert_eq!(held(&full), [true, false, false]);
	let full = FullSides::default();
	full.note(HaltReason::LocalStorageFull);
	assert_eq!(held(&full), [false, true, false]);
	full.note(HaltReason::RemoteStorageFull);
	assert_eq!(held(&full), [true, true, false]);
}

/// The store's own answer to a write another connection will not let go of: the error a record
/// write really fails with, mapped exactly as an action's path maps it.
fn contended_write_error() -> crate::Error {
	let path = std::env::temp_dir().join(format!("filen_apply_contended_{}.db", Uuid::new_v4()));
	let holder = BaselineStore::open(&path).unwrap();
	let (pair, _) = holder
		.create_pair("/root", Uuid::new_v4(), super::super::SyncMode::TwoWay)
		.unwrap();
	let writer = BaselineStore::open(&path).unwrap();
	writer.busy_timeout_for_test(Duration::from_millis(50));
	let entry = dir_entry("held", Some(Uuid::new_v4()), None);
	let error = {
		let _held = holder.hold_write_lock(pair, &entry).unwrap();
		writer
			.upsert_entry(pair, &entry)
			.map_err(db_err)
			.expect_err("a write contended past the busy timeout must fail rather than wait")
	};
	drop(writer);
	drop(holder);
	for suffix in ["", "-wal", "-shm"] {
		std::fs::remove_file(format!("{}{suffix}", path.display())).ok();
	}
	error
}

fn conflict(rel_path: &str) -> PlannedConflict {
	PlannedConflict {
		rel_path: rel_path.to_string(),
		local: Some(PlannedNodeKind::File),
		remote: Some(PlannedNodeKind::File),
		reason: ConflictReason::Diverged,
	}
}

/// The row that holds a version an upload of ours buried is the only reference to that version
/// anywhere — no view can re-derive it. So when it cannot be written the conflict must still
/// reach the report, and the lost row must still make the pass a failed one.
#[test]
fn a_buried_version_whose_row_could_not_be_written_is_still_reported() {
	let mut report = SyncReport::default();
	note_overwrote(
		&mut report,
		&upload("a.txt"),
		conflict("a.txt"),
		Some(contended_write_error()),
	);
	assert_eq!(report.uploaded, 1, "the upload landed and still counts");
	assert_eq!(
		report
			.conflicts
			.iter()
			.map(|conflict| conflict.rel_path.as_str())
			.collect::<Vec<_>>(),
		["a.txt"],
		"the buried version must be surfaced even though its row was lost: {:?}",
		report.failures
	);
	assert_eq!(
		store_stop(&report),
		Some((STORE_FAILURE, ErrorKind::Internal)),
		"and the lost row must still fail the pass: {:?}",
		report.failures
	);
	assert!(
		report
			.failures
			.iter()
			.any(|failure| failure.rel_path == "a.txt"),
		"naming the path whose row was lost: {:?}",
		report.failures
	);

	let mut recorded = SyncReport::default();
	note_overwrote(&mut recorded, &upload("b.txt"), conflict("b.txt"), None);
	assert_eq!(recorded.conflicts.len(), 1);
	assert!(
		recorded.store_failed.is_none() && recorded.failures.is_empty(),
		"a row that landed is no failure: {:?}",
		recorded.failures
	);
}

/// Once a record of work already done could not be written, the pass admits nothing more: every
/// action it still holds would carry out its act and then wait out another busy timeout to lose
/// its own record. What it does not get to is owed to the next pass instead.
#[test]
fn a_lost_record_stops_the_pass_admitting_more_work() {
	let mut report = SyncReport::default();
	assert!(admits_more(&report), "a healthy pass admits its actions");
	note_failure_unshown(
		&mut report,
		"docs/a.txt",
		internal("the server refused this one"),
	);
	assert!(
		admits_more(&report),
		"an action that failed on its own leaves the pass running: {:?}",
		report.failures
	);
	note_failure_unshown(&mut report, "docs/b.txt", contended_write_error());
	assert!(
		!admits_more(&report),
		"a record that did not land stops the pass: {:?}",
		report.failures
	);
	note_interrupted(&mut report, 7, &mut |_| {});
	assert_eq!(
		report.interrupted, 7,
		"what it did not get to is owed to the next pass"
	);
}

/// A plan the pass could not read stops it as a lost record does, but for a reason of its own;
/// a lost record in the same pass, before or after, is what it reports.
#[test]
fn an_unread_plan_stops_the_pass_for_a_reason_a_lost_record_outranks() {
	let unread = || internal("reading a page of the pass's staged plan");
	let mut report = SyncReport::default();
	note_unread_plan(&mut report, unread());
	assert_eq!(
		store_stop(&report),
		Some((UNREAD_PLAN, ErrorKind::Internal))
	);
	assert!(!admits_more(&report));
	note_failure_unshown(&mut report, "docs/a.txt", contended_write_error());
	assert_eq!(
		store_stop(&report),
		Some((STORE_FAILURE, ErrorKind::Internal))
	);
	note_unread_plan(&mut report, unread());
	assert_eq!(
		store_stop(&report),
		Some((STORE_FAILURE, ErrorKind::Internal))
	);
}

/// The baseline write of an applied action records something that has already happened, so when
/// it cannot land the pass is a failed one: the store's answer reaches the report under the path,
/// and `store_failed` is what tells a watch loop to back off instead of reading the pass as
/// healthy. Both halves here are the production path — the store's own contended answer, mapped
/// by `db_err` and recorded by `note_failure`.
#[test]
fn a_baseline_row_that_could_not_be_written_makes_the_pass_a_failed_one() {
	let path = std::env::temp_dir().join(format!("filen_apply_busy_{}.db", Uuid::new_v4()));
	let holder = BaselineStore::open(&path).unwrap();
	let (pair, _) = holder
		.create_pair("/root", Uuid::new_v4(), super::super::SyncMode::TwoWay)
		.unwrap();
	let writer = BaselineStore::open(&path).unwrap();
	writer.busy_timeout_for_test(Duration::from_millis(50));
	let entry = dir_entry("docs", Some(Uuid::new_v4()), None);

	let mut report = SyncReport::default();
	{
		let _held = holder.hold_write_lock(pair, &entry).unwrap();
		let error = writer
			.upsert_entry(pair, &entry)
			.map_err(db_err)
			.expect_err("the contended row write must fail rather than wait");
		assert!(record_not_written(&error), "{error}");
		note_failure_unshown(&mut report, "docs", error);
	}
	assert_eq!(
		store_stop(&report),
		Some((STORE_FAILURE, ErrorKind::Internal)),
		"a lost record must mark the pass failed: {:?}",
		report.failures
	);
	assert!(
		report
			.failures
			.iter()
			.any(|failure| failure.rel_path == "docs"),
		"the report must name the path whose record was lost: {:?}",
		report.failures
	);
	assert_eq!(
		report.failed_paths.len(),
		1,
		"and the path's own streak still counts it"
	);

	drop(writer);
	drop(holder);
	for suffix in ["", "-wal", "-shm"] {
		std::fs::remove_file(format!("{}{suffix}", path.display())).ok();
	}
}

fn temp_dir() -> PathBuf {
	let dir = std::env::temp_dir().join(format!("filen_confine_test_{}", Uuid::new_v4()));
	std::fs::create_dir_all(&dir).unwrap();
	dir
}

/// `actions` staged as they stand, with nothing read for any of them, for the apply to page
/// through; the sync root is `u128::MAX`.
fn paged(actions: impl IntoIterator<Item = SyncAction>) -> (tempfile::TempDir, PagedPlan) {
	let (dir, stage) = Stage::in_temp_dir();
	let mut writer = PlanWriter::new(stage).unwrap();
	for action in actions {
		writer.push(&PlannedEntry::bare(action)).unwrap();
	}
	let plan = PagedPlan::new(writer.finish().unwrap(), Uuid::from_u128(u128::MAX));
	(dir, plan)
}

fn delete_local(rel_path: &str, kind: NodeKind) -> SyncAction {
	SyncAction::DeleteLocal {
		rel_path: rel_path.to_string(),
		kind,
	}
}

/// The shape a case-only directory rename planned per path takes on the remote: the create at
/// the new spelling is answered by the dedup with the EXISTING directory's uuid, and the trash
/// at the old spelling then names that same uuid. The trash must be refused.
#[test]
fn a_trash_of_a_directory_this_pass_created_is_refused() {
	let existing = Uuid::from_u128(1);
	let create = SyncAction::CreateRemoteDir {
		rel_path: "docs".to_string(),
	};
	let (_dir, mut plan) = paged([create.clone(), trash("Docs", NodeKind::Dir)]);
	plan.record_created("docs", existing).unwrap();
	plan.pager.note_written(&create).unwrap();
	assert!(
		plan.pager.shields_remote("Other", existing),
		"the directory the dedup answered with, under any name"
	);
	assert!(
		plan.pager.shields_remote("Docs", Uuid::from_u128(2)),
		"same name under another spelling"
	);
	assert!(
		!plan.pager.shields_remote("Other", Uuid::from_u128(2)),
		"an unrelated trash is not held"
	);
}

/// A trash or quarantine of a directory that now holds something this pass wrote — a child
/// moved or downloaded into it under another spelling — would take that write down with it, and
/// a trash of the item a move moved would take down the item itself.
#[test]
fn a_delete_above_a_write_of_this_pass_is_refused() {
	let moved = Uuid::from_u128(1);
	let writes = [
		SyncAction::MoveRemote {
			from_path: "Docs/a.txt".to_string(),
			to_path: "docs/a.txt".to_string(),
			kind: NodeKind::File,
			remote_uuid: moved,
		},
		SyncAction::DownloadFile {
			rel_path: "docs/b.txt".to_string(),
			remote_uuid: Uuid::from_u128(2),
		},
	];
	let (_dir, plan) = paged(
		writes
			.iter()
			.cloned()
			.chain([delete_local("Docs", NodeKind::Dir)]),
	);
	for write in &writes {
		plan.pager.note_written(write).unwrap();
	}
	assert!(plan.pager.shields_remote("Docs", Uuid::from_u128(3)));
	assert!(
		plan.pager.shields_remote("elsewhere.txt", moved),
		"the moved item"
	);
	assert!(plan.pager.shields_local("Docs"));
	assert!(
		!plan.pager.shields_local("Docs/c.txt"),
		"a sibling of the write is not held"
	);
	assert!(
		!plan.pager.shields_local("doc"),
		"a name sharing only a prefix is not held"
	);
	assert!(
		!plan.pager.shields_remote("docs/b.txt", Uuid::from_u128(3)),
		"a local write does not hold a remote trash"
	);
}

#[test]
fn a_key_sorting_between_a_dir_and_its_children_does_not_hide_them() {
	// `docs-x` sorts after `docs` but before `docs/`, so a range read has to start at the
	// child prefix rather than at the key itself.
	let shields_docs = |written: &[&str]| {
		let downloads: Vec<SyncAction> = written.iter().map(|path| download(path)).collect();
		let (_dir, plan) = paged(
			downloads
				.iter()
				.cloned()
				.chain([delete_local("Docs", NodeKind::Dir)]),
		);
		for download in &downloads {
			plan.pager.note_written(download).unwrap();
		}
		plan.pager.shields_local("Docs")
	};
	assert!(shields_docs(&["docs-x", "docs/a.txt"]));
	assert!(!shields_docs(&["docs-x"]));
}

/// A write the stage cannot record is left unshielded, so the pass admits nothing more after
/// it. The write itself landed: its path keeps no failure streak for it.
#[test]
fn a_write_the_stage_cannot_record_fails_the_pass_but_not_its_path() {
	let (_dir, plan) = paged([upload("up.txt"), trash("Up.txt", NodeKind::File)]);
	plan.pager.break_stage();
	let borrowed = Borrowed::new();
	let mut report = SyncReport::default();
	note_written(
		&borrowed.ctx(Uuid::from_u128(1), None),
		&plan,
		&upload("up.txt"),
		&mut report,
	);
	assert_eq!(
		store_stop(&report),
		Some((STORE_FAILURE, ErrorKind::Internal))
	);
	assert!(!admits_more(&report));
	assert_eq!(report.failures.len(), 1, "{:?}", report.failures);
	assert!(
		report.failures[0].rel_path == "up.txt"
			&& report.failures[0].step == SyncFailureStep::RecordWritten
			&& report.failures[0].to_string().starts_with("up.txt: ")
			&& report.failures[0]
				.to_string()
				.contains("recording what this pass wrote in its stage"),
		"{}",
		report.failures[0]
	);
	assert!(report.failed_paths.is_empty());
}

/// A pass that deletes nothing has nothing a write of its own needs shielding from: a first push
/// of 10,000 files keeps none of them, in memory or in its stage.
#[test]
fn a_plan_that_deletes_nothing_keeps_nothing_of_its_writes() {
	let uploads: Vec<SyncAction> = (0..10_000)
		.map(|n| upload(&format!("d{:02}/f{n:05}.txt", n % 100)))
		.collect();
	let (_dir, plan) = paged(uploads.iter().cloned());
	let ((), peak) = alloc_meter::peak_bytes(|| {
		for action in &uploads {
			plan.pager.note_written(action).unwrap();
		}
	});
	assert_eq!(peak, 0, "10_000 uploads landed and nothing is deleted");
	assert!(
		!plan.pager.shields_remote("d00", Uuid::from_u128(1)),
		"the stage recorded the uploads"
	);
}

/// A plan of `entry` alone, a directory deletion, staged with the deletions it carries.
fn carrying(entry: &PlannedEntry, carried: &[String]) -> (tempfile::TempDir, PagedPlan) {
	let (dir, stage) = Stage::in_temp_dir();
	let mut writer = PlanWriter::new(stage).unwrap();
	writer.push(entry).unwrap();
	writer.carry(&entry.action, carried).unwrap();
	let plan = PagedPlan::new(writer.finish().unwrap(), Uuid::from_u128(u128::MAX));
	(dir, plan)
}

/// A store holding one pair, with a row at each of `paths`.
fn store_with<'p>(paths: impl IntoIterator<Item = &'p str>) -> (BaselineStore, PairId) {
	let store = BaselineStore::open_in_memory().unwrap();
	let (pair, _) = store
		.create_pair("/local", Uuid::from_u128(1), super::super::SyncMode::TwoWay)
		.unwrap();
	upsert_files(&store, pair, paths);
	(store, pair)
}

/// Write a file row at each of `paths` into `pair`.
fn upsert_files<'p>(store: &BaselineStore, pair: PairId, paths: impl IntoIterator<Item = &'p str>) {
	let rows: Vec<BaselineEntry> = paths
		.into_iter()
		.map(|path| baseline_file(path, None))
		.collect();
	let upserts: Vec<BaselineChange<'_>> = rows.iter().map(BaselineChange::Upsert).collect();
	store.apply_changes(pair, &upserts).unwrap();
}

fn rows_of(store: &BaselineStore, pair: PairId) -> Vec<String> {
	store
		.entries(pair)
		.unwrap()
		.into_iter()
		.map(|entry| entry.rel_path)
		.collect()
}

/// A directory deletion's commit drops its own row and the rows of exactly the deletions it
/// carried, read out of the stage: a row under the directory that no deletion of the plan names
/// stays. A local deletion's commit and a remote trash's alike, the trash's journal row with it.
#[test]
fn a_directory_deletion_drops_exactly_the_rows_it_carried() {
	let carried = ["docs/a.txt".to_string(), "docs/sub/b.txt".to_string()];
	let paths = [
		"docs",
		"docs/a.txt",
		"docs/kept.txt",
		"docs/sub/b.txt",
		"other.txt",
	];

	let deleted = delete_local("docs", NodeKind::Dir);
	let (store, pair) = store_with(paths);
	let (_dir, plan) = carrying(&PlannedEntry::bare(deleted.clone()), &carried);
	let rows = plan.pager.carried(&deleted).unwrap();
	store
		.apply_changes_carrying(pair, &[BaselineChange::Delete("docs")], |drop| {
			rows.each(drop)
		})
		.unwrap();
	assert_eq!(rows_of(&store, pair), ["docs/kept.txt", "other.txt"]);

	let trashed = trash("docs", NodeKind::Dir);
	let (store, pair) = store_with(paths);
	let (_dir, plan) = carrying(&PlannedEntry::bare(trashed.clone()), &carried);
	let rows = plan.pager.carried(&trashed).unwrap();
	let journal = PendingRow {
		pair,
		uuid: Uuid::from_u128(2),
		kind: PendingKind::Trashed {
			path: "docs".to_string(),
		},
		recorded_at: 1,
	};
	store
		.record_pending_carrying(&journal, &[BaselineChange::Delete("docs")], &[], |drop| {
			rows.each(drop)
		})
		.unwrap();
	assert_eq!(rows_of(&store, pair), ["docs/kept.txt", "other.txt"]);
	assert_eq!(store.load_pending(1, 1_000).unwrap(), [journal]);
}

/// A directory deletion that carries 20,000 others streams their rows from the stage into its
/// commit: what it holds at once is a path, not the subtree's paths.
#[test]
fn a_directory_deletion_streams_the_rows_it_carried() {
	const CARRIED: u32 = 20_000;
	let carried: Vec<String> = (0..CARRIED)
		.map(|n| format!("docs/d{:02}/f{n:05}.txt", n % 100))
		.collect();
	let (store, pair) = store_with(
		["docs"]
			.into_iter()
			.chain(carried.iter().map(String::as_str)),
	);
	let deleted = delete_local("docs", NodeKind::Dir);
	let (_dir, plan) = carrying(&PlannedEntry::bare(deleted.clone()), &carried);
	let rows = plan.pager.carried(&deleted).unwrap();
	let ((), peak) = alloc_meter::peak_bytes(|| {
		store
			.apply_changes_carrying(pair, &[BaselineChange::Delete("docs")], |drop| {
				rows.each(drop)
			})
			.unwrap();
	});
	assert_eq!(rows_of(&store, pair), Vec::<String>::new());
	assert!(
		peak < 64 * 1024,
		"dropping the carried rows held {peak} bytes at once"
	);
}

/// A move nested inside another commits the rows of its own step only: after the outer move the
/// inner directory's rows sit where the disk has them until the inner move runs, nothing stays
/// behind under the outer source, and an inner move that never runs leaves the store agreeing
/// with the disk.
#[test]
fn nested_dir_moves_commit_each_step_from_the_store() {
	let store = BaselineStore::open_in_memory().unwrap();
	let (pair, _) = store
		.create_pair("/local", Uuid::new_v4(), super::super::SyncMode::TwoWay)
		.unwrap();
	for path in ["D", "D/in", "D/in/x"] {
		store
			.upsert_entry(pair, &dir_entry(path, Some(Uuid::new_v4()), None))
			.unwrap();
	}
	let paths = |store: &BaselineStore| -> Vec<String> {
		store
			.entries(pair)
			.unwrap()
			.into_iter()
			.map(|entry| entry.rel_path)
			.collect()
	};
	let step = |from, to| {
		store
			.apply_changes(pair, &[BaselineChange::MoveSubtree { from, to }])
			.unwrap();
	};

	step("D", "E");
	assert_eq!(
		paths(&store),
		["E", "E/in", "E/in/x"],
		"the outer move committed more than its own step"
	);
	step("E/in", "E/in2");
	assert_eq!(paths(&store), ["E", "E/in2", "E/in2/x"]);
}

#[test]
fn confine_allows_paths_under_the_root() {
	let root = temp_dir();
	let target = confined_local_target(&root, PairRoot::Directory, "sub/file.txt")
		.expect("in-root path allowed");
	assert!(target.starts_with(&root));
	std::fs::remove_dir_all(&root).ok();
}

/// A download into a directory another program named in NFD lands inside that directory, as the
/// confined target says, rather than in an NFC twin of it.
#[test]
fn confine_targets_the_directory_as_the_file_system_spells_it() {
	let root = temp_dir();
	std::fs::create_dir(root.join("cafe\u{301}")).unwrap();
	let target = confined_local_target(&root, PairRoot::Directory, "caf\u{e9}/new.txt")
		.expect("in-root path allowed");
	std::fs::write(&target, b"x").unwrap();
	assert_eq!(
		std::fs::read_dir(&root).unwrap().count(),
		1,
		"no second directory beside the NFD one"
	);
	std::fs::remove_dir_all(&root).ok();
}

/// A keep-both resolution keeps a local copy another program spelled in neither Unicode form (one
/// accent composed, one not) aside rather than taking it for gone: the copy is found as the scan
/// found it, and lands under the key's spelling of its `.old` name, inside the directory as the
/// file system spells it.
#[test]
fn keeping_both_moves_a_copy_spelled_in_neither_form_aside() {
	let root = temp_dir();
	let dir = root.join("cafe\u{301}");
	std::fs::create_dir(&dir).unwrap();
	std::fs::write(dir.join("r\u{e9}sume\u{301}.txt"), b"mine").unwrap();

	let kept = rename_aside(&root, PairRoot::Directory, "caf\u{e9}/r\u{e9}sum\u{e9}.txt")
		.expect("kept aside");

	assert_eq!(kept.as_deref(), Some("caf\u{e9}/r\u{e9}sum\u{e9}.old.txt"));
	let names: Vec<String> = std::fs::read_dir(&dir)
		.unwrap()
		.map(|entry| entry.unwrap().file_name().into_string().unwrap())
		.collect();
	assert_eq!(names.len(), 1, "moved, not copied: {names:?}");
	assert_eq!(
		std::fs::read(dir.join("r\u{e9}sum\u{e9}.old.txt")).unwrap(),
		b"mine"
	);
	assert_eq!(
		std::fs::read_dir(&root).unwrap().count(),
		1,
		"no NFC twin of the directory"
	);
	std::fs::remove_dir_all(&root).ok();
}

/// A name with no room left for `.old` is refused before anything moves: the losing copy stays
/// where it is, and the conflict stays held, rather than the copy being renamed to a name this
/// device cannot hold.
#[test]
fn keeping_both_refuses_an_aside_name_this_device_cannot_hold() {
	let root = temp_dir();
	let name = format!("{}.txt", "a".repeat(250));
	std::fs::write(root.join(&name), b"mine").unwrap();

	let error = rename_aside(&root, PairRoot::Directory, &name).expect_err("no room for .old");

	assert_eq!(error.kind(), crate::ErrorKind::InvalidName, "{error}");
	assert_eq!(std::fs::read(root.join(&name)).unwrap(), b"mine");
	assert_eq!(std::fs::read_dir(&root).unwrap().count(), 1);
	std::fs::remove_dir_all(&root).ok();
}

/// An edit's upload reads a respelling only where the name has another Unicode form and the path
/// holds a remote FILE to version.
#[test]
fn only_a_respellable_files_upload_reads_the_remote_spelling() {
	let file = remote_node("caf\u{e9}.txt", None);
	assert_eq!(
		respelling_candidate("d/caf\u{e9}.txt", Some(&file)),
		Some(file.remote_uuid)
	);
	assert_eq!(respelling_candidate("d/cafe.txt", Some(&file)), None);
	// Not ASCII, but with one spelling only: nothing to read.
	assert_eq!(
		respelling_candidate("d/\u{6771}\u{4eac}.txt", Some(&file)),
		None
	);
	assert_eq!(respelling_candidate("d/caf\u{e9}.txt", None), None);
	let dir = RemoteNode {
		kind: NodeKind::Dir,
		..file
	};
	assert_eq!(respelling_candidate("caf\u{e9}.txt", Some(&dir)), None);
}

/// The remote file is renamed before an upload only where the server's name hash tells its
/// spelling apart from the key: another Unicode form, not another case, and not another name.
#[test]
fn a_respelling_is_needed_only_for_another_unicode_form() {
	assert!(hashes_apart("cafe\u{301}.txt", "caf\u{e9}.txt"));
	assert!(hashes_apart("CAFE\u{301}.txt", "CAF\u{c9}.txt"));
	assert!(!hashes_apart("caf\u{e9}.txt", "caf\u{e9}.txt"));
	assert!(!hashes_apart("Caf\u{e9}.txt", "caf\u{e9}.txt"));
	assert!(!hashes_apart("cafe\u{301}.txt", "other.txt"));
}

#[test]
fn confine_rejects_lexical_traversal() {
	let root = temp_dir();
	for rel_path in ["../escape.txt", "a/../../b"] {
		assert_eq!(
			confined_local_target(&root, PairRoot::Directory, rel_path)
				.unwrap_err()
				.downcast_ref(),
			Some(&Refusal::UnsafePath(rel_path.to_string()))
		);
	}
	std::fs::remove_dir_all(&root).ok();
}

#[cfg(unix)]
#[test]
fn confine_rejects_writing_through_a_symlink_escaping_the_root() {
	let root = temp_dir();
	let outside = temp_dir(); // a sibling dir, NOT under root
	// `root/link` -> `outside`. Writing `root/link/x` would land in `outside` without confinement.
	std::os::unix::fs::symlink(&outside, root.join("link")).unwrap();

	let error = confined_local_target(&root, PairRoot::Directory, "link/x.txt").unwrap_err();
	assert_eq!(
		error.downcast_ref(),
		Some(&Refusal::OutsideRoot("link/x.txt".to_string()))
	);
	assert_eq!(
		error.to_string(),
		r#"Error of kind Internal: context: refusing to write outside the sync root via "link/x.txt""#
	);

	std::fs::remove_dir_all(&root).ok();
	std::fs::remove_dir_all(&outside).ok();
}

#[cfg(unix)]
#[test]
fn confine_allows_a_symlink_that_stays_within_the_root() {
	let root = temp_dir();
	std::fs::create_dir_all(root.join("real")).unwrap();
	std::os::unix::fs::symlink(root.join("real"), root.join("link")).unwrap();
	// `root/link` -> `root/real` (inside) — writing through it stays confined.
	assert!(confined_local_target(&root, PairRoot::Directory, "link/x.txt").is_ok());
	std::fs::remove_dir_all(&root).ok();
}

/// No write lands in filen-sync's trash folder, by its own name or through a path that resolves
/// into it.
#[test]
fn confine_rejects_writing_into_filen_syncs_trash_folder() {
	let root = temp_dir();
	assert!(confined_local_target(&root, PairRoot::Directory, ".filen.trash.local/x.txt").is_err());
	std::fs::create_dir_all(root.join("sub/.filen.trash.local")).unwrap();
	assert!(
		confined_local_target(&root, PairRoot::Directory, "sub/.filen.trash.local/x.txt").is_err()
	);
	assert!(
		confined_local_target(&root, PairRoot::Directory, "sub/.filen.trash.local.txt").is_ok()
	);
	std::fs::remove_dir_all(&root).ok();
}

/// A case variant of the folder's name is the user's own path where the filesystem tells the two
/// apart, and resolves into the reserved folder where it does not — and that write is refused.
#[test]
fn confine_rejects_a_case_variant_only_where_it_resolves_into_filen_syncs_trash() {
	let root = temp_dir();
	std::fs::create_dir_all(root.join(".filen.trash.local")).unwrap();
	let case_insensitive = root.join(".FILEN.TRASH.LOCAL").exists();
	let result = confined_local_target(&root, PairRoot::Directory, ".Filen.Trash.Local/y.txt");
	assert_eq!(
		result.is_err(),
		case_insensitive,
		"case-insensitive filesystem: {case_insensitive}, got {result:?}"
	);
	std::fs::remove_dir_all(&root).ok();
}

#[cfg(unix)]
#[test]
fn confine_rejects_writing_through_a_link_into_filen_syncs_trash_folder() {
	let root = temp_dir();
	std::fs::create_dir_all(root.join(".filen.trash.local")).unwrap();
	std::os::unix::fs::symlink(root.join(".filen.trash.local"), root.join("link")).unwrap();
	assert!(confined_local_target(&root, PairRoot::Directory, "link/x.txt").is_err());
	std::fs::remove_dir_all(&root).ok();
}

/// No write of a drive-rooted pair lands in the account's data directory, by its own name in any
/// case or through a link that resolves into it; a pair rooted at a directory writes there, and
/// `.filen` deeper down is the user's either way.
#[test]
fn confine_rejects_writing_into_the_account_data_directory_of_a_drive_rooted_pair() {
	let root = temp_dir();
	for rel_path in [".filen/x.txt", ".filen", ".FILEN/x.txt", ".Filen/a/b.txt"] {
		assert!(
			confined_local_target(&root, PairRoot::Drive, rel_path).is_err(),
			"{rel_path}"
		);
		assert!(
			confined_local_target(&root, PairRoot::Directory, rel_path).is_ok(),
			"{rel_path}"
		);
	}
	for rel_path in ["docs/.filen/x.txt", ".filen.txt"] {
		assert!(
			confined_local_target(&root, PairRoot::Drive, rel_path).is_ok(),
			"{rel_path}"
		);
	}
	std::fs::remove_dir_all(&root).ok();
}

#[cfg(unix)]
#[test]
fn confine_rejects_writing_through_a_link_into_the_account_data_directory() {
	let root = temp_dir();
	std::fs::create_dir_all(root.join(".filen")).unwrap();
	std::os::unix::fs::symlink(root.join(".filen"), root.join("link")).unwrap();
	assert!(confined_local_target(&root, PairRoot::Drive, "link/x.txt").is_err());
	assert!(confined_local_target(&root, PairRoot::Directory, "link/x.txt").is_ok());
	std::fs::remove_dir_all(&root).ok();
}

fn local_node(rel: &str, mtime: i64, hash: Option<Blake3Hash>) -> LocalNode {
	LocalNode {
		rel_path: rel.to_string(),
		kind: NodeKind::File,
		size: 3,
		mtime_millis: mtime,
		mtime_nanos: 0,
		content_hash: hash,
	}
}

fn remote_node(rel: &str, hash: Option<Blake3Hash>) -> RemoteNode {
	let uuid = Uuid::new_v4();
	RemoteNode {
		rel_path: rel.to_string(),
		kind: NodeKind::File,
		remote_uuid: uuid,
		stable_uuid: Some(StableUuid::new_for_test(uuid)),
		content_hash: hash,
		size: 3,
		modified_millis: 900,
	}
}

fn baseline_file(rel: &str, hash: Option<Blake3Hash>) -> BaselineEntry {
	BaselineEntry {
		rel_path: rel.to_string(),
		kind: NodeKind::File,
		remote_uuid: Some(Uuid::new_v4()),
		content_hash: hash,
		size: Some(3),
		local_mtime: Some(10),
		remote_modified: Some(10),
		state: BaselineState::Synced,
		local_kind: None,
		remote_kind: None,
		remote_hash: None,
		remote_size: None,
		remote_stable_uuid: None,
		agreed_hash: None,
	}
}

/// A file on disk plus a baseline row that vouches for exactly it — its content hash included,
/// which is what a pull-over decision compares once the stat alone says "unchanged".
fn synced_file(root: &Path, bytes: &[u8]) -> (PathBuf, BaselineEntry) {
	let path = root.join("a.txt");
	std::fs::write(&path, bytes).unwrap();
	let mut base = baseline_file("a.txt", Some(blake3::hash(bytes).into()));
	base.size = Some(bytes.len() as u64);
	base.local_mtime = local_mtime_of(&path);
	(path, base)
}

#[test]
fn a_pull_over_an_unmodified_local_file_does_not_quarantine() {
	let root = temp_dir();
	let (path, base) = synced_file(&root, b"abc");
	assert!(!local_holds_unsynced_content(&path, Some(&base)));
	std::fs::remove_dir_all(&root).ok();
}

#[test]
fn a_pull_over_a_file_edited_after_the_scan_quarantines_first() {
	// The scan snapshot still says this file matches its baseline; the file on disk no longer
	// does. A pass waits on the drive lock between the scan and the download, so the decision
	// has to be read from disk.
	let root = temp_dir();
	let (path, base) = synced_file(&root, b"abc");
	std::fs::write(&path, b"edited after the scan").unwrap();
	assert!(
		local_holds_unsynced_content(&path, Some(&base)),
		"a file that no longer matches its baseline row must be stashed"
	);
	assert!(
		local_holds_unsynced_content(&path, None),
		"a file the baseline never recorded must be stashed"
	);
	std::fs::remove_dir_all(&root).ok();
}

#[test]
fn a_pull_over_a_local_dir_quarantines_first() {
	let root = temp_dir();
	let path = root.join("a.txt");
	std::fs::create_dir(&path).unwrap();
	let base = baseline_file("a.txt", Some(Blake3Hash::from([1; 32])));
	assert!(
		local_holds_unsynced_content(&path, Some(&base)),
		"a directory where a file is being pulled must be stashed, not written over"
	);
	std::fs::remove_dir_all(&root).ok();
}

#[test]
fn a_pull_with_nothing_local_does_not_quarantine() {
	let root = temp_dir();
	assert!(!local_holds_unsynced_content(
		&root.join("missing.txt"),
		None
	));
	std::fs::remove_dir_all(&root).ok();
}

#[test]
fn adopt_records_the_scan_time_mtime_not_a_fresh_stat() {
	// The scan hashed the file at mtime 4242. Pairing that hash with any LATER mtime would
	// make a same-size edit made after the scan invisible to the fast-path forever.
	let hash = Blake3Hash::from([7; 32]);
	let local = local_node("a.txt", 4242, Some(hash));
	let remote = remote_node("a.txt", Some(hash));
	let AdoptOutcome::Record(entry) = adopt_outcome("a.txt", Some(&local), Some(&remote), true)
	else {
		panic!("both sides present must record a row");
	};
	assert_eq!(entry.local_mtime, Some(4242), "scan-time mtime recorded");
	assert_eq!(entry.content_hash, Some(hash));
	assert_eq!(entry.remote_uuid, Some(remote.remote_uuid));
	assert_eq!(entry.remote_modified, Some(900));
	// Adopting a converged path is the observation that BOTH sides hold this content, so it is
	// also what records the agreed content the concurrent-edit rule reads.
	assert_eq!(entry.agreed_hash, entry.content_hash);
	assert!(entry.agreed_hash.is_some());
}

/// A directory has no content, so nothing for the two sides to agree on.
#[test]
fn adopting_a_directory_records_no_agreed_content() {
	let local = local_node("d", 1, None);
	let mut remote = remote_node("d", None);
	remote.kind = NodeKind::Dir;
	match adopt_outcome("d", Some(&local), Some(&remote), true) {
		AdoptOutcome::Record(entry) => assert_eq!(entry.agreed_hash, None),
		other => panic!("expected a recorded row, got {other:?}"),
	}
}

#[test]
fn adopt_of_a_convergent_delete_drops_the_row() {
	assert_eq!(
		adopt_outcome("gone.txt", None, None, true),
		AdoptOutcome::DropRow
	);
}

#[test]
fn adopt_keeps_the_row_when_the_absence_evidence_is_untrusted() {
	// Incomplete scan / un-converged or empty remote view: both sides only LOOK gone. Dropping
	// the row here makes the next healthy pass see the surviving side as Created and resurrect
	// the item instead of propagating the deletion.
	assert_eq!(
		adopt_outcome("gone.txt", None, None, false),
		AdoptOutcome::Keep
	);
}

/// A local move whose destination is occupied by a file the baseline cannot vouch for must
/// stash that file first: `rename` would overwrite it and lose it for good.
#[tokio::test]
async fn a_local_move_onto_an_unsynced_file_stashes_it_first() {
	let root = temp_dir();
	std::fs::write(root.join("dest.txt"), b"never synced").unwrap();

	let _stashed = stash_local_target(&root, "dest.txt", None, day())
		.await
		.unwrap();

	assert!(
		!root.join("dest.txt").exists(),
		"the destination is cleared for the rename"
	);
	assert_eq!(
		std::fs::read(bucket(&root, day()).join("dest.txt")).unwrap(),
		b"never synced",
		"and the file the baseline could not vouch for is recoverable"
	);

	std::fs::remove_dir_all(&root).ok();
}

/// Clear a move's destination exactly as the `MoveLocal` arm does, and collect what the pass
/// says once the rename after it has landed.
async fn cleared_move_target(
	root: &Path,
	to_path: &str,
	base: Option<&BaselineEntry>,
) -> (SyncReport, Vec<SyncEvent>) {
	let mut report = SyncReport::default();
	let mut events = Vec::new();
	let stashed = stash_move_target(root, to_path, base, day())
		.await
		.expect("clearing a move's destination");
	note_quarantined(
		&mut report,
		&mut |event| events.push(event),
		stashed.map(|bin| (to_path.to_string(), bin)),
	);
	(report, events)
}

/// A local move whose source is gone by the time it runs cannot happen, so it moves nothing aside:
/// the unsynced file at its destination stays where it is, and the pass announces no quarantine for
/// a move that never took place.
#[tokio::test]
async fn a_failed_local_move_puts_the_destination_occupant_back() {
	let borrowed = Borrowed::new();
	let root = Uuid::from_u128(1);
	locked(&borrowed.store)
		.create_pair("/local", root, SyncMode::TwoWay)
		.unwrap();
	// The scan saw a.txt and a free b.txt; by the time the move runs, a.txt is gone and somebody's
	// file sits at b.txt.
	std::fs::write(borrowed.local.path().join("b.txt"), b"never synced").unwrap();
	let (_dir, stage) = Stage::in_temp_dir();
	let mut writer = PlanWriter::new(stage).unwrap();
	writer
		.push(&PlannedEntry::bare(SyncAction::MoveLocal {
			from_path: "a.txt".to_string(),
			to_path: "b.txt".to_string(),
			kind: NodeKind::File,
		}))
		.unwrap();
	let mut report = SyncReport::default();
	let mut events = Vec::new();

	apply(
		borrowed.ctx(root, None),
		writer.finish().unwrap(),
		&mut report,
		&mut |event| events.push(event),
	)
	.await;

	assert_eq!(report.moved_local, 0);
	assert_eq!(
		report
			.failed_paths
			.iter()
			.map(|failed| failed.rel_path.as_str())
			.collect::<Vec<_>>(),
		["b.txt"]
	);
	assert_eq!(
		std::fs::read(borrowed.local.path().join("b.txt")).unwrap(),
		b"never synced",
		"the destination's occupant is where it was"
	);
	assert!(
		!bucket(borrowed.local.path(), day()).join("b.txt").exists(),
		"nothing of it is left in the bin"
	);
	assert!(report.quarantined.is_empty(), "{:?}", report.quarantined);
	assert!(
		!events
			.iter()
			.any(|event| matches!(event, SyncEvent::Quarantined { .. })),
		"{events:?}"
	);
}

/// A case-only rename resolves both ends of the move to one file on a case-insensitive
/// filesystem: stashing "the destination" would carry the source away and leave the rename
/// with nothing to rename.
#[tokio::test]
async fn a_case_only_rename_is_not_treated_as_an_occupied_destination() {
	let root = temp_dir();
	std::fs::write(root.join("report.txt"), b"the source").unwrap();

	let (report, events) = cleared_move_target(&root, "REPORT.TXT", None).await;
	assert!(
		report.quarantined.is_empty() && events.is_empty(),
		"nothing of its own sits at the destination, so nothing is moved and nothing is said: {report:?} {events:?}"
	);

	assert_eq!(
		std::fs::read(root.join("report.txt")).unwrap(),
		b"the source",
		"the file the rename is about to move is left where it is"
	);
	assert!(
		!root.join(QUARANTINE_DIR).exists(),
		"nothing is quarantined"
	);
	std::fs::remove_dir_all(&root).ok();
}

/// Where the filesystem DOES keep the two spellings apart, the destination is somebody else's
/// file and the rename would destroy it: case-folding the two paths would have waved it
/// through as a self-move.
#[tokio::test]
async fn a_destination_that_only_looks_like_the_source_is_still_stashed() {
	let root = temp_dir();
	std::fs::write(root.join("REPORT.TXT"), b"never synced").unwrap();

	let (report, events) = cleared_move_target(&root, "REPORT.TXT", None).await;
	assert_eq!(
		report.quarantined,
		vec!["REPORT.TXT".to_string()],
		"somebody else's file was moved aside, and the pass has to say so"
	);
	assert_eq!(
		format!("{:?}", events),
		format!(
			"{:?}",
			vec![SyncEvent::Quarantined {
				rel_path: "REPORT.TXT".to_string(),
				bin_path: bucket(&root, day()).join("REPORT.TXT"),
			}]
		)
	);

	assert_eq!(
		std::fs::read(bucket(&root, day()).join("REPORT.TXT")).unwrap(),
		b"never synced"
	);
	std::fs::remove_dir_all(&root).ok();
}

/// The other side of it: a destination holding exactly what the baseline records is just an
/// unmodified copy, and moving over it stashes nothing.
#[tokio::test]
async fn a_local_move_onto_a_synced_copy_stashes_nothing() {
	let root = temp_dir();
	let (path, base) = synced_file(&root, b"abc");

	let stashed = stash_local_target(&root, "a.txt", Some(&base), day())
		.await
		.unwrap();
	assert_eq!(stashed, None, "nothing was stashed, so nothing to put back");

	assert!(path.exists(), "an unmodified copy is left where it is");
	assert!(
		!root.join(QUARANTINE_DIR).exists(),
		"nothing is quarantined"
	);

	std::fs::remove_dir_all(&root).ok();
}

/// The edit no stat can see: same length, with the mtime put back (`touch -r`, an `rsync -a`
/// restore, an editor that restores the timestamp). The scan's fast-path reads such a file as
/// unchanged for ever, so no plan ever names that path and nothing else re-reads its bytes —
/// this decision has to hash them, or the next remote change is pulled straight over the edit.
#[tokio::test]
async fn a_pull_over_a_size_and_mtime_preserving_edit_quarantines_first() {
	let root = temp_dir();
	let (path, base) = synced_file(&root, b"abc");
	let mtime = std::fs::metadata(&path).unwrap().modified().unwrap();

	std::fs::write(&path, b"XYZ").unwrap();
	std::fs::File::options()
		.write(true)
		.open(&path)
		.unwrap()
		.set_times(std::fs::FileTimes::new().set_modified(mtime))
		.unwrap();
	assert_eq!(
		(base.size, base.local_mtime),
		(Some(3), local_mtime_of(&path)),
		"the stat has to be indistinguishable from the synced copy, or this proves nothing"
	);

	assert!(
		local_holds_unsynced_content(&path, Some(&base)),
		"only the bytes tell this edit from the copy the row vouches for"
	);
	let stashed = stash_local_target(&root, "a.txt", Some(&base), day())
		.await
		.unwrap()
		.expect("an edit no stat can see must still be stashed");
	assert_eq!(
		std::fs::read(&stashed).unwrap(),
		b"XYZ",
		"the edit stays recoverable instead of going under the download"
	);
	assert!(
		!path.exists(),
		"the edit is moved out of the download's way"
	);

	std::fs::remove_dir_all(&root).ok();
}

/// A row recording no content hash vouches for nothing: the stat it does record is exactly what
/// a size- and mtime-preserving edit preserves, so there is no evidence the copy on disk is the
/// one that was synced. It is quarantined rather than written over.
#[tokio::test]
async fn a_row_without_a_recorded_hash_is_not_vouched_for() {
	let root = temp_dir();
	let (path, mut base) = synced_file(&root, b"abc");
	base.content_hash = None;

	assert!(local_holds_unsynced_content(&path, Some(&base)));
	let stashed = stash_local_target(&root, "a.txt", Some(&base), day())
		.await
		.unwrap()
		.expect("a copy no row vouches for must be kept");
	assert_eq!(std::fs::read(&stashed).unwrap(), b"abc");
	assert!(!path.exists(), "it moved out of the download's way");

	std::fs::remove_dir_all(&root).ok();
}

/// A `KeepLocal` resolution clears the row's local half on purpose and leaves it that way until
/// the re-push. A move must carry that emptiness across: filling it in from the DESTINATION's
/// remote state would record bytes nobody ever compared, and where the kept copy happens to be
/// the same length as the remote's the scanner's `(size, mtime)` fast path would vouch for them
/// forever — the push the row is waiting for never happens, and the next foreign edit overwrites
/// the kept copy without even a quarantine.
#[test]
fn moving_a_row_with_no_local_content_records_none_at_the_new_path() {
	let kept = BaselineEntry {
		content_hash: None,
		size: None,
		local_mtime: None,
		..baseline_file("a.txt", None)
	};
	let remote = remote_node("b.txt", Some(Blake3Hash::from([9; 32])));

	let row = moved_file_row("b.txt", Some(&kept), Some(&remote), Some(4242));
	assert_eq!(
		row.content_hash, None,
		"the destination's remote hash is not a stand-in for local content nobody recorded"
	);
	assert_eq!(
		row.local_mtime, None,
		"nor is there an mtime to fast-path on"
	);
	assert_ne!(
		row.size,
		Some(remote.size),
		"nor may the remote's size stand in for it"
	);
	// The remote anchor still follows the moved row: that half of it IS on record.
	assert_eq!(row.remote_uuid, kept.remote_uuid);

	// The negative: an ordinary move carries the local half it does have across untouched.
	let synced = baseline_file("a.txt", Some(Blake3Hash::from([1; 32])));
	let row = moved_file_row("b.txt", Some(&synced), Some(&remote), Some(4242));
	assert_eq!(row.content_hash, synced.content_hash);
	assert_eq!(row.size, synced.size);
	assert_eq!(row.local_mtime, Some(4242), "the renamed file's own mtime");
}

/// A download the pause dropped (or one that failed) never writes at its target, so the copy
/// stashed out of its way goes BACK: left in the bin, the path is empty, and the next pass
/// reads a baseline row with nothing on disk as a local deletion — a conflict over a deletion
/// nobody made, for a file whose only copy is in the quarantine bin.
#[tokio::test]
async fn a_write_that_never_landed_puts_its_stashed_target_back() {
	let root = temp_dir();
	std::fs::write(root.join("a.txt"), b"a local edit").unwrap();

	let stashed = stash_local_target(&root, "a.txt", None, day())
		.await
		.unwrap();
	assert!(
		stashed.is_some(),
		"a copy the baseline cannot vouch for must be stashed before the download"
	);
	assert!(!root.join("a.txt").exists());

	restore_stashed(stashed, &root.join("a.txt"));

	assert_eq!(
		std::fs::read(root.join("a.txt")).unwrap(),
		b"a local edit",
		"the interrupted download left the path empty"
	);
	assert!(
		!bucket(&root, day()).join("a.txt").exists(),
		"and nothing is left duplicated in the bin"
	);
	std::fs::remove_dir_all(&root).ok();
}

/// Unless something is back at the path: that is somebody's newer write, and the stashed copy
/// stays recoverable in the bin rather than being put on top of it.
#[tokio::test]
async fn a_restore_never_overwrites_what_took_the_path() {
	let root = temp_dir();
	std::fs::write(root.join("a.txt"), b"a local edit").unwrap();
	let stashed = stash_local_target(&root, "a.txt", None, day())
		.await
		.unwrap();
	std::fs::write(root.join("a.txt"), b"written since").unwrap();

	restore_stashed(stashed, &root.join("a.txt"));

	assert_eq!(std::fs::read(root.join("a.txt")).unwrap(), b"written since");
	assert_eq!(
		std::fs::read(bucket(&root, day()).join("a.txt")).unwrap(),
		b"a local edit",
		"the stashed copy must stay recoverable"
	);
	std::fs::remove_dir_all(&root).ok();
}

/// A copy in the bin nobody is told about is a file that vanished from the tree. Pinned on the
/// edit only a hash can see, which is the case where nothing else the pass says names that
/// path: the report lists it AND the caller hears it as it happens.
#[tokio::test]
async fn a_pull_over_an_invisible_edit_announces_the_copy_it_moved_aside() {
	let root = temp_dir();
	let (path, base) = synced_file(&root, b"abc");
	let mtime = std::fs::metadata(&path).unwrap().modified().unwrap();
	// Same length, mtime put back: indistinguishable from the synced copy by stat alone.
	std::fs::write(&path, b"XYZ").unwrap();
	std::fs::File::options()
		.write(true)
		.open(&path)
		.unwrap()
		.set_times(std::fs::FileTimes::new().set_modified(mtime))
		.unwrap();

	let bin = stash_local_target(&root, "a.txt", Some(&base), day())
		.await
		.unwrap()
		.expect("an edit no stat can see must still be stashed");

	let mut report = SyncReport::default();
	let mut events = Vec::new();
	note_quarantined(
		&mut report,
		&mut |event| events.push(event),
		Some(("a.txt".to_string(), bin.clone())),
	);

	assert_eq!(
		format!("{:?}", events),
		format!(
			"{:?}",
			vec![SyncEvent::Quarantined {
				rel_path: "a.txt".to_string(),
				bin_path: bin.clone(),
			}]
		),
		"the caller has to HEAR about the copy, not only find it in the final report"
	);
	assert_eq!(
		report.quarantined,
		vec!["a.txt".to_string()],
		"and the report still lists it"
	);
	assert_eq!(
		std::fs::read(&bin).unwrap(),
		b"XYZ",
		"the announced path must be where the edit actually went"
	);

	std::fs::remove_dir_all(&root).ok();
}

/// The other write that moves a copy aside — a move onto a destination something took since
/// the scan — has quarantined silently for longer, and clearing the destination is what says
/// so: the occupant is announced by the same call that moves it, with the path it went to.
#[tokio::test]
async fn a_move_onto_an_occupied_destination_announces_it_too() {
	let root = temp_dir();
	std::fs::write(root.join("dest.txt"), b"never synced").unwrap();

	let (report, events) = cleared_move_target(&root, "dest.txt", None).await;

	let bin = bucket(&root, day()).join("dest.txt");
	assert_eq!(
		format!("{:?}", events),
		format!(
			"{:?}",
			vec![SyncEvent::Quarantined {
				rel_path: "dest.txt".to_string(),
				bin_path: bin.clone(),
			}]
		),
		"the rename cleared the destination without a word"
	);
	assert_eq!(report.quarantined, vec!["dest.txt".to_string()]);
	assert!(
		!root.join("dest.txt").exists(),
		"the destination is cleared for the rename"
	);
	assert_eq!(
		std::fs::read(&bin).unwrap(),
		b"never synced",
		"the occupant is recoverable at the announced path"
	);

	std::fs::remove_dir_all(&root).ok();
}

/// A page wants the file each download, file trash and file move names, and the directory the
/// view listed at the path of each directory trash and move; nothing for what only lands in a
/// directory, nor for a directory action the view listed no directory for.
#[test]
fn a_page_wants_the_objects_its_actions_act_on() {
	let uuid = Uuid::from_u128;
	let at_dir = |remote_uuid| {
		Some(Box::new(RemoteNode {
			kind: NodeKind::Dir,
			remote_uuid,
			..remote_node("d", None)
		}))
	};
	let entry = |action, start| PlannedEntry { action, start };
	let page = [
		PlannedEntry::bare(SyncAction::DownloadFile {
			rel_path: "a".to_string(),
			remote_uuid: uuid(1),
		}),
		PlannedEntry::bare(SyncAction::TrashRemote {
			rel_path: "b".to_string(),
			kind: NodeKind::File,
			remote_uuid: uuid(2),
		}),
		PlannedEntry::bare(SyncAction::MoveRemote {
			from_path: "c0".to_string(),
			to_path: "c".to_string(),
			kind: NodeKind::File,
			remote_uuid: uuid(3),
		}),
		entry(
			SyncAction::TrashRemote {
				rel_path: "d".to_string(),
				kind: NodeKind::Dir,
				remote_uuid: uuid(14),
			},
			PassStart::Remote {
				remote: at_dir(uuid(4)),
			},
		),
		entry(
			SyncAction::MoveRemote {
				from_path: "e0".to_string(),
				to_path: "e".to_string(),
				kind: NodeKind::Dir,
				remote_uuid: uuid(5),
			},
			PassStart::MoveRemoteDir {
				remote: at_dir(uuid(5)),
				parent_uuid: None,
			},
		),
		PlannedEntry::bare(SyncAction::TrashRemote {
			rel_path: "f".to_string(),
			kind: NodeKind::Dir,
			remote_uuid: uuid(6),
		}),
		entry(
			upload("g"),
			PassStart::Upload {
				local: None,
				remote: at_dir(uuid(7)),
				base: None,
				parent_uuid: None,
			},
		),
		entry(
			SyncAction::CreateRemoteDir {
				rel_path: "h".to_string(),
			},
			PassStart::CreateRemoteDir {
				local: None,
				remote: at_dir(uuid(8)),
				parent_uuid: None,
			},
		),
	];
	// A trash sends only its uuid: neither the file nor the directory one wants its object.
	assert_eq!(
		Wanted::of(page.iter()),
		Wanted {
			files: HashSet::from([uuid(1), uuid(3)]),
			dirs: HashSet::from([uuid(5)]),
		}
	);
}

/// What lands in a directory lands in the sync root at the top, in the directory this pass
/// created at its parent once that create has run, and otherwise in the one the view listed
/// there; with none of the three it has nowhere to go.
#[test]
fn an_item_lands_in_the_root_a_directory_this_pass_created_or_the_views() {
	let (root, made, listed) = (Uuid::from_u128(1), Uuid::from_u128(2), Uuid::from_u128(3));
	let (_dir, stage) = Stage::in_temp_dir();
	let mut writer = PlanWriter::new(stage).unwrap();
	for action in [
		SyncAction::CreateRemoteDir {
			rel_path: "made".to_string(),
		},
		SyncAction::CreateRemoteDir {
			rel_path: "pending".to_string(),
		},
		upload("uploaded"),
	] {
		writer.push(&PlannedEntry::bare(action)).unwrap();
	}
	let mut plan = PagedPlan::new(writer.finish().unwrap(), root);
	plan.record_created("made", made).unwrap();
	// Only a directory create records what it made.
	plan.record_created("uploaded", Uuid::from_u128(4)).unwrap();
	let (viewed, unlisted) = (Some(listed), None);
	let landing = [
		plan.parent_of("top.txt", viewed).unwrap(),
		plan.parent_of("made/x.txt", viewed).unwrap(),
		plan.parent_of("made/x.txt", unlisted).unwrap(),
		plan.parent_of("pending/x.txt", viewed).unwrap(),
		plan.parent_of("pending/x.txt", unlisted).unwrap(),
		plan.parent_of("uploaded/x.txt", unlisted).unwrap(),
		plan.parent_of("made/deeper/x.txt", unlisted).unwrap(),
	];
	assert_eq!(
		landing,
		[
			Some(root),
			Some(made),
			Some(made),
			Some(listed),
			None,
			None,
			None
		]
	);
	let target = plan
		.transfer_target(&PlannedEntry::bare(upload("made/x.txt")))
		.unwrap();
	assert_eq!((target.file, target.parent), (None, Some(made)));
}

/// Hydrating a 20,000-download pull page by page holds the objects of a page at a time, not the
/// pull's: every download finds its file in the page it is in. The plan is the apply's own
/// [`PagedPlan`], turned and read through the methods the apply uses; only the cache read is
/// made here, directly, where the apply makes it on a blocking thread the meter cannot see. The
/// cache holds every file, so the server is never asked.
#[test]
fn hydrating_a_page_at_a_time_holds_a_page_of_the_objects() {
	const DOWNLOADS: u32 = 20_000;
	let cache_dir = tempfile::tempdir().unwrap();
	let cache = cache_dir.path().join("cache.db");
	let root = Uuid::from_u128(u128::MAX);
	let file_uuid = |n: u32| Uuid::from_u128(u128::from(n) + 1);
	let name = |n: u32| format!("f{n:05}.txt");
	let mut state = CacheState::new_on_path(&cache, root);
	state
		.upsert_files((0..DOWNLOADS).map(|n| cacheable_file(file_uuid(n), root, &name(n))))
		.unwrap();
	let (_dir, stage) = Stage::in_temp_dir();
	let mut writer = PlanWriter::new(stage).unwrap();
	for n in 0..DOWNLOADS {
		let remote = RemoteNode {
			remote_uuid: file_uuid(n),
			..remote_node(&name(n), None)
		};
		writer
			.push(&PlannedEntry {
				action: SyncAction::DownloadFile {
					rel_path: name(n),
					remote_uuid: file_uuid(n),
				},
				start: PassStart::Download {
					remote: Some(Box::new(remote)),
					base: None,
				},
			})
			.unwrap();
	}
	let staged = writer.finish().unwrap();
	let (found, peak) = alloc_meter::peak_bytes(|| {
		let mut plan = PagedPlan::new(staged, root);
		let mut found = 0u32;
		loop {
			if let Some(wanted) = plan.turn().unwrap() {
				let uuids: Vec<Uuid> = wanted.files.iter().chain(&wanted.dirs).copied().collect();
				plan.objects
					.extend(hydrate_by_uuids(&cache, &uuids).unwrap());
			}
			let Some(staged) = plan.pager.next_in(Run::Transfers).unwrap() else {
				break;
			};
			let SyncAction::DownloadFile { remote_uuid, .. } = staged.entry.action else {
				panic!("only downloads were staged");
			};
			found += u32::from(plan.file(remote_uuid).is_some());
		}
		found
	});
	assert_eq!(found, DOWNLOADS);
	assert!(
		peak < 2 * 1024 * 1024,
		"hydrating held {peak} bytes at once"
	);
}

/// What an [`ApplyContext`] borrows, for steps of the apply run with no account behind them: an
/// offline client, an empty baseline, an empty local root and a gate nothing pauses.
struct Borrowed {
	client: Client,
	local: tempfile::TempDir,
	store: SharedStore,
	pending: PendingWrites,
	observed: Observations,
	gate: PassGate,
	/// The paths whose success ends a streak: none.
	streaked: HashSet<&'static str>,
}

impl Borrowed {
	fn new() -> Self {
		Self::with_client(offline_client())
	}

	/// [`new`](Self::new), with `client` behind the pass.
	fn with_client(client: Client) -> Self {
		Self {
			client,
			local: tempfile::tempdir().unwrap(),
			store: Arc::new(Mutex::new(BaselineStore::open_in_memory().unwrap())),
			pending: PendingWrites::default(),
			observed: Observations::default(),
			gate: PassGate::default(),
			streaked: HashSet::new(),
		}
	}

	/// A pass over the sync root `root` that took `cache_db` as its cache.
	fn ctx(&self, root: Uuid, cache_db: Option<PathBuf>) -> ApplyContext<'_> {
		ApplyContext {
			client: &self.client,
			local_root: self.local.path(),
			pair: 1,
			mode: SyncMode::TwoWay,
			store: &self.store,
			root_remote: DirType::Dir(Cow::Owned(RemoteDirectory::from(cacheable_dir(
				root, root, "root",
			)))),
			cache_db,
			absence_trusted: true,
			pending: &self.pending,
			observed: &self.observed,
			gate: &self.gate,
			lock_budget: LockBudget::default(),
			bin_day: day(),
			streaked: &self.streaked,
			free_space: None,
		}
	}
}

/// An edit of a file whose name the SDK's validator refuses, which the remote holds under that very
/// name, uploads a new version under it: here it gets past the name to the network, which the
/// offline client fails. The same name where the remote holds no file is a new name, still
/// refused before anything is sent.
///
/// Each name is one this host's file system holds: Windows can hold neither `a:b` (a colon names
/// an alternate data stream) nor a trailing dot (stripped from the path), but does hold a leading
/// space, which the validator refuses too.
#[tokio::test]
async fn an_edit_uploads_under_a_rejected_name_only_the_remote_holds() {
	let borrowed = Borrowed::with_client(unauth::test_support::offline_client());
	let root = Uuid::from_u128(1);
	let ctx = borrowed.ctx(root, None);
	let names: &[&str] = if cfg!(windows) {
		&[" leading"]
	} else {
		&["a:b", "trailing.", " leading"]
	};
	for &name in names {
		std::fs::write(borrowed.local.path().join(name), b"new").unwrap();
		let upload = |remote: Option<RemoteNode>| PlannedEntry {
			action: upload(name),
			start: PassStart::Upload {
				local: Some(Box::new(local_node(name, 1_000, None))),
				remote: remote.map(Box::new),
				base: None,
				parent_uuid: Some(root),
			},
		};
		let transfer = async |entry: PlannedEntry| {
			let (progress, _events) = tokio::sync::mpsc::unbounded_channel();
			apply_transfer(
				&ctx,
				&entry,
				TransferTarget {
					file: None,
					parent: Some(root),
				},
				&progress,
				(&PassWaits::new(), None),
				&mut None,
			)
			.await
		};

		let Err(edit) = transfer(upload(Some(remote_node(name, None)))).await else {
			panic!("the offline client uploaded {name:?}");
		};
		assert_ne!(edit.kind(), ErrorKind::InvalidName, "{name:?}: {edit}");

		let Err(new) = transfer(upload(None)).await else {
			panic!("the offline client uploaded {name:?}");
		};
		assert_eq!(new.kind(), ErrorKind::InvalidName, "{name:?}: {new}");
	}
}

/// A page turn reads the cache DB the pass took at its start, and never waits on the client's
/// cache slot: a flush holds that until the cache worker exits, which can wait on the request
/// permits of the transfers in flight, and only the loop turning the page polls those.
#[tokio::test]
async fn a_page_turn_reads_the_cache_while_the_client_holds_its_cache_slot() {
	let cache_dir = tempfile::tempdir().unwrap();
	let cache = cache_dir.path().join("cache.db");
	let (root, file) = (Uuid::from_u128(1), Uuid::from_u128(2));
	let mut state = CacheState::new_on_path(&cache, root);
	state
		.upsert_files(std::iter::once(cacheable_file(file, root, "a.txt")))
		.unwrap();
	let (_dir, stage) = Stage::in_temp_dir();
	let mut writer = PlanWriter::new(stage).unwrap();
	writer
		.push(&PlannedEntry::bare(SyncAction::DownloadFile {
			rel_path: "a.txt".to_string(),
			remote_uuid: file,
		}))
		.unwrap();
	let mut plan = PagedPlan::new(writer.finish().unwrap(), root);
	let borrowed = Borrowed::new();
	let ctx = borrowed.ctx(root, Some(cache));
	// Held through the turn, as a flush waiting out the cache worker holds it.
	let _slot = borrowed.client.cache_slot.lock().await;
	let staged = tokio::time::timeout(Duration::from_secs(30), plan.next_in(&ctx, Run::Transfers))
		.await
		.expect("the page turn waited on the client's cache slot")
		.expect("reading the plan's one page")
		.expect("the download is the plan's one transfer");
	assert_eq!(staged.entry.action.rel_path(), "a.txt");
	assert!(
		plan.file(file).is_some(),
		"the page did not hydrate the file its download fetches"
	);
}

/// The plan of one download of `a.txt`, the file `file`, with `cache` listing it empty and declaring
/// the hash `declared` of other bytes, so the download fails before any request is made. The
/// directory holds its stage.
fn download_not_matching_its_hash(
	cache: &Path,
	root: Uuid,
	file: Uuid,
	declared: Blake3Hash,
) -> (tempfile::TempDir, StagedPlan) {
	let mut state = CacheState::new_on_path(cache, root);
	state
		.upsert_files(std::iter::once(CacheableFile {
			size: 0,
			chunks: 0,
			chunks_size: 0,
			hash: Some(declared),
			..cacheable_file(file, root, "a.txt")
		}))
		.unwrap();
	let (dir, stage) = Stage::in_temp_dir();
	let mut writer = PlanWriter::new(stage).unwrap();
	writer
		.push(&PlannedEntry::bare(SyncAction::DownloadFile {
			rel_path: "a.txt".to_string(),
			remote_uuid: file,
		}))
		.unwrap();
	(dir, writer.finish().unwrap())
}

/// A download that fails on its hash cannot make the path read as a local edit, which two-way would
/// upload over the remote file: whether the copy stayed put or was moved aside and put back, the
/// next scan finds the content its row records. A file only touched is one the download moves
/// aside, since its stat no longer matches the row.
#[tokio::test]
async fn the_copy_a_download_not_matching_its_hash_leaves_is_no_local_edit() {
	for touched in [false, true] {
		let cache_dir = tempfile::tempdir().unwrap();
		let cache = cache_dir.path().join("cache.db");
		let (root, file) = (Uuid::from_u128(1), Uuid::from_u128(2));
		let (_dir, plan) =
			download_not_matching_its_hash(&cache, root, file, Blake3Hash::from([0x11; 32]));
		let borrowed = Borrowed::new();
		let path = borrowed.local.path().join("a.txt");
		let content = b"the synced copy";
		std::fs::write(&path, content).unwrap();
		let pair = locked(&borrowed.store)
			.create_pair("/root", root, SyncMode::TwoWay)
			.unwrap()
			.0;
		assert_eq!(pair, 1);
		let row = file_entry(FileRow {
			rel_path: "a.txt",
			remote_uuid: Some(Uuid::from_u128(3)),
			remote_stable_uuid: None,
			content_hash: Some(blake3::hash(content).into()),
			size: u64::try_from(content.len()).unwrap(),
			local_mtime: local_mtime_of(&path),
			remote_modified: Some(0),
			agreed_hash: Some(blake3::hash(content).into()),
		});
		locked(&borrowed.store).upsert_entry(pair, &row).unwrap();
		if touched {
			let later = std::time::SystemTime::now() + Duration::from_secs(3_600);
			std::fs::File::options()
				.write(true)
				.open(&path)
				.unwrap()
				.set_modified(later)
				.unwrap();
		}
		let stat = local_mtime_of(&path);
		assert_eq!(local_holds_unsynced_content(&path, Some(&row)), touched);

		let mut report = SyncReport::default();
		apply(
			borrowed.ctx(root, Some(cache)),
			plan,
			&mut report,
			&mut |_| {},
		)
		.await;

		assert_eq!(report.mismatched.len(), 1, "touched {touched}: {report:?}");
		assert_eq!(std::fs::read(&path).unwrap(), content);
		assert_eq!(local_mtime_of(&path), stat, "touched {touched}");
		let baseline = locked(&borrowed.store).baseline(pair).unwrap();
		let (scan, _) = scan_local(
			ScanRoot {
				path: borrowed.local.path(),
				pair_root: PairRoot::Directory,
			},
			&baseline,
			IgnoreRules::default(),
			RuleFiles::Read,
		);
		let nodes = scan.nodes.of(&baseline);
		let local = nodes.at("a.txt").unwrap();
		assert_eq!(local.content_hash, row.content_hash, "touched {touched}");
		assert!(
			!plan::holds_local_edit(Some(&local), Some(&row)),
			"touched {touched}"
		);
		// An edit, by the same read, is one.
		let edited = LocalNode {
			content_hash: Some(blake3::hash(b"edited").into()),
			..local.into_owned()
		};
		assert!(plan::holds_local_edit(Some(&edited), Some(&row)));
	}
}

/// A download whose content does not match its hash puts back the local copy it moved aside to
/// make room, so the path holds what it held before the pass, and nothing of it is left in the
/// bin. An empty remote file declaring the hash of other bytes fails before any request is made.
#[tokio::test]
async fn a_download_that_does_not_match_its_hash_leaves_the_local_copy_in_place() {
	let cache_dir = tempfile::tempdir().unwrap();
	let cache = cache_dir.path().join("cache.db");
	let (root, file) = (Uuid::from_u128(1), Uuid::from_u128(2));
	let declared = Blake3Hash::from([0x11; 32]);
	let (_dir, plan) = download_not_matching_its_hash(&cache, root, file, declared);
	let borrowed = Borrowed::new();
	// No row vouches for it, so the download moves it aside first.
	std::fs::write(borrowed.local.path().join("a.txt"), b"never synced").unwrap();
	let mut report = SyncReport::default();
	let mut events = Vec::new();

	apply(
		borrowed.ctx(root, Some(cache)),
		plan,
		&mut report,
		&mut |event| events.push(event),
	)
	.await;

	let mismatch = Arc::new(crate::Error::from(crate::error::ContentHashMismatchError {
		uuid: file,
		expected: declared,
		actual: blake3::hash(b"").into(),
	}));
	let line = mismatch.to_string();
	assert_eq!(
		std::fs::read(borrowed.local.path().join("a.txt")).unwrap(),
		b"never synced"
	);
	assert!(
		!bucket(borrowed.local.path(), day()).join("a.txt").exists(),
		"nothing of it stays in the bin"
	);
	assert!(report.quarantined.is_empty(), "{:?}", report.quarantined);
	assert_eq!(report.downloaded, 0);
	let [mismatched] = report.mismatched.as_slice() else {
		panic!("{:?}", report.mismatched);
	};
	assert_eq!(mismatched.rel_path, "a.txt");
	assert_eq!(
		mismatched.version,
		MismatchedVersion {
			remote_uuid: file,
			declared_hash: declared,
		}
	);
	assert_eq!(mismatched.error.to_string(), mismatch.to_string());
	assert_eq!(
		report.unsyncable,
		vec![UnsyncablePath {
			rel_path: "a.txt".to_string(),
			reason: UnsyncableReason::RemoteContentHashMismatch {
				last_error: line.clone(),
			},
		}]
	);
	assert!(report.failed_paths.is_empty(), "{:?}", report.failed_paths);
	assert_eq!(report.halted, None);
	assert!(
		events.iter().any(|event| matches!(
			event,
			SyncEvent::ActionFailed(failure)
				if failure.rel_path == "a.txt" && failure.error.to_string() == line
		)),
		"{events:?}"
	);
	assert!(
		locked(&borrowed.store).entry(1, "a.txt").unwrap().is_none(),
		"no row records the path as synced"
	);
}

/// Where an upload lands, when the pass's stage cannot be read, fails that upload — as a record
/// the pass could not keep, so it starts nothing more — rather than panicking in the loop that
/// holds the other transfers in flight.
#[test]
fn a_landing_the_stage_cannot_read_fails_the_upload_and_the_pass() {
	let root = Uuid::from_u128(1);
	let (_dir, stage) = Stage::in_temp_dir();
	let mut writer = PlanWriter::new(stage).unwrap();
	writer
		.push(&PlannedEntry::bare(SyncAction::CreateRemoteDir {
			rel_path: "made".to_string(),
		}))
		.unwrap();
	let plan = PagedPlan::new(writer.finish().unwrap(), root);
	plan.pager.break_stage();
	let entry = PlannedEntry::bare(upload("made/x.txt"));
	let Err(error) = plan.transfer_target(&entry) else {
		panic!("an upload with nowhere to land found somewhere to");
	};
	let error = Arc::new(error);
	let mut report = SyncReport::default();
	let mut events = Vec::new();
	note_action_failed(
		&entry.action,
		&error,
		Verdict::local(&error),
		&FullSides::default(),
		&mut report,
		&mut |event| events.push(event),
	);
	assert!(matches!(
		events.as_slice(),
		[SyncEvent::ActionFailed(failure)] if failure.rel_path == "made/x.txt"
	));
	assert_eq!(report.failed_paths.len(), 1);
	assert_eq!(report.failed_paths[0].rel_path, "made/x.txt");
	assert_eq!(report.halted, None);
	assert_eq!(
		store_stop(&report),
		Some((STORE_FAILURE, ErrorKind::Internal))
	);
	assert!(!admits_more(&report));
}

/// A page of the plan the stage cannot read fails the pass, rather than panicking in the loop
/// that holds the transfers in flight as it turns to that page: each transfer already started
/// finishes and records what it did, and the action on the unread page is owed to the next
/// pass.
///
/// A page of downloads and one more, so the loop turns to the second page once, with the default
/// concurrency's worth of the first page's downloads still in flight. Each download finds its
/// file in the cache and fails before it reaches the network, on a path no write may take.
#[tokio::test]
async fn a_page_the_stage_cannot_read_fails_the_pass_once_the_transfers_in_flight_finish() {
	let downloads = PAGE_ROWS + 1;
	let cache_dir = tempfile::tempdir().unwrap();
	let cache = cache_dir.path().join("cache.db");
	let root = Uuid::from_u128(u128::MAX);
	let file_uuid = |n: usize| Uuid::from_u128(u128::try_from(n).unwrap() + 1);
	let rel_path = |n: usize| format!("up/../f{n}");
	let mut state = CacheState::new_on_path(&cache, root);
	state
		.upsert_files((0..downloads).map(|n| cacheable_file(file_uuid(n), root, &format!("f{n}"))))
		.unwrap();
	let (_dir, stage) = Stage::in_temp_dir();
	let mut writer = PlanWriter::new(stage).unwrap();
	for n in 0..downloads {
		writer
			.push(&PlannedEntry::bare(SyncAction::DownloadFile {
				rel_path: rel_path(n),
				remote_uuid: file_uuid(n),
			}))
			.unwrap();
	}
	let plan = writer.finish().unwrap();
	plan.spoil_from(PAGE_ROWS);
	let borrowed = Borrowed::new();
	let mut report = SyncReport::default();
	let mut events = Vec::new();
	apply(
		borrowed.ctx(root, Some(cache)),
		plan,
		&mut report,
		&mut |event| events.push(event),
	)
	.await;
	let mut failed: Vec<&str> = report
		.failed_paths
		.iter()
		.map(|failed| failed.rel_path.as_str())
		.collect();
	failed.sort_unstable();
	let mut started: Vec<String> = (0..PAGE_ROWS).map(rel_path).collect();
	started.sort_unstable();
	assert_eq!(failed, started);
	assert_eq!(
		events
			.iter()
			.filter(|event| matches!(event, SyncEvent::ActionFailed { .. }))
			.count(),
		PAGE_ROWS
	);
	assert_eq!(report.downloaded, 0);
	assert_eq!(report.interrupted, 1);
	assert!(matches!(
		events.last(),
		Some(SyncEvent::Interrupted { actions: 1 })
	));
	assert_eq!(
		store_stop(&report),
		Some((UNREAD_PLAN, ErrorKind::Internal))
	);
	assert!(
		report
			.failures
			.iter()
			.any(|failure| failure.step == SyncFailureStep::ReadPlan
				&& failure
					.to_string()
					.contains("reading a page of the pass's staged plan")),
		"{:?}",
		report.failures.last()
	);
}

/// A pass that could not take the drive lock fails with the lock's own answer, whatever the
/// per-path failures it carries alongside say.
#[test]
fn a_pass_that_could_not_take_the_drive_lock_fails_with_the_locks_answer() {
	let mut report = SyncReport {
		failures: vec![failure(
			"failed to acquire the drive lock.txt",
			SyncFailureStep::Upload,
			ErrorKind::IO,
			"upload failed",
		)],
		..SyncReport::default()
	};
	let cause = Arc::new(crate::Error::custom(
		ErrorKind::RetryFailed,
		"held by another device",
	));
	note_lock_failure(&mut report, 2, &cause, &mut |_| {});
	let line = "failed to acquire the drive lock: Error of kind RetryFailed: context: held by \
	            another device";
	let failed = report.pass_failure().expect("the lock failed the pass");
	assert_eq!(
		(failed.rel_path.as_str(), failed.step),
		("", SyncFailureStep::DriveLock)
	);
	assert_eq!(failed.error.kind(), ErrorKind::RetryFailed);
	assert!(Arc::ptr_eq(&failed.error, &cause));
	assert_eq!(failed.to_string(), line);
	assert_eq!(
		watch_line(&report),
		Some((line.to_string(), ErrorKind::RetryFailed))
	);
	assert_eq!(
		failure_lines(&report).last().map(String::as_str),
		Some(line)
	);
}

/// A pass that found a side full fails at the action that found it, with an error of the kind the
/// condition names, which reads as what it held back and holds the action's own error.
#[test]
fn a_halted_pass_fails_with_what_it_held_back() {
	let mut report = SyncReport::default();
	note_failure_unshown(
		&mut report,
		"docs/a.txt",
		io_err(io_kind(std::io::ErrorKind::StorageFull)),
	);
	let failed = report.pass_failure().expect("the halt failed the pass");
	assert_eq!(
		(failed.rel_path.as_str(), failed.step),
		("docs/a.txt", SyncFailureStep::Upload)
	);
	assert_eq!(failed.cause, SyncProblemCause::DeviceFull);
	assert_eq!(
		failed.error.kind(),
		HaltReason::LocalStorageFull.error_kind()
	);
	assert_eq!(
		failed.to_string(),
		"the local disk is full: no further downloads were started this pass"
	);
	assert_eq!(
		failed.error.inner_message().as_deref(),
		Some("the local disk is full: no further downloads were started this pass")
	);
	assert_eq!(
		failed
			.error
			.downcast_ref::<std::io::Error>()
			.map(std::io::Error::kind),
		Some(std::io::ErrorKind::StorageFull),
		"the action's own error is in it"
	);
	assert_eq!(
		watch_line(&report),
		Some((
			"the local disk is full: no further downloads were started this pass".to_string(),
			ErrorKind::IO
		))
	);
	assert_eq!(
		report.failures.len(),
		1,
		"the halt itself is no failure of its own"
	);
}

/// A pass held back for want of room before any of its actions failed fails all the same.
#[test]
fn a_pass_halted_before_any_action_failed_fails_at_the_download_it_held() {
	let mut report = SyncReport::default();
	let reason = HaltReason::LocalStorageFull;
	note_halted(
		&mut report,
		reason,
		SyncProblemCause::DeviceFull,
		|| {
			halted_on(
				reason,
				"big.bin",
				SyncFailureStep::Download,
				SyncProblemCause::DeviceFull,
				None,
			)
		},
		|| PairDetail::Halt(reason),
	);
	assert!(report.failures.is_empty());
	let failed = report.pass_failure().expect("the halt failed the pass");
	assert_eq!(
		(failed.rel_path.as_str(), failed.step),
		("big.bin", SyncFailureStep::Download)
	);
	assert_eq!(failed.error.kind(), ErrorKind::IO);
	assert_eq!(
		failed.to_string(),
		"the local disk is full: no further downloads were started this pass"
	);
}

/// A pass that lost a record of work done fails with the store's failure, and a watch publishes
/// the store's line.
#[test]
fn a_pass_whose_record_did_not_land_fails_with_the_store_line() {
	let report = SyncReport {
		store_failed: Some(StoreFailure::record_not_written(&failure(
			"a.txt",
			SyncFailureStep::Upload,
			ErrorKind::IO,
			"disk I/O error",
		))),
		..SyncReport::default()
	};
	let failed = report
		.pass_failure()
		.expect("the lost record failed the pass");
	assert_eq!(failed.rel_path, "a.txt");
	assert_eq!(failed.error.kind(), ErrorKind::IO);
	assert_eq!(
		failed.to_string(),
		"a record of work already done could not be written"
	);
	assert_eq!(
		watch_line(&report),
		Some((
			"a record of work already done could not be written".to_string(),
			ErrorKind::IO
		))
	);
}

/// A lock failure outranks a full side, and a full side outranks a lost record.
#[test]
fn a_lock_failure_outranks_a_halt_and_a_halt_outranks_a_store_failure() {
	let cause = Arc::new(crate::Error::custom(
		ErrorKind::RetryFailed,
		"held by another device",
	));
	let mut report = SyncReport::default();
	note_lock_failure(&mut report, 0, &cause, &mut |_| {});
	note_failure_unshown(&mut report, "up.bin", over_quota());
	report.store_failed = Some(StoreFailure::unread_plan(&failure(
		"",
		SyncFailureStep::ReadPlan,
		ErrorKind::IO,
		"disk I/O error",
	)));
	let stopped_by = |report: &SyncReport| {
		report
			.pass_failure()
			.map(|failure| (failure.step, failure.error.kind()))
	};
	assert_eq!(
		stopped_by(&report),
		Some((SyncFailureStep::DriveLock, ErrorKind::RetryFailed))
	);
	assert_eq!(
		watch_line(&report),
		Some((
			format!("failed to acquire the drive lock: {cause}"),
			ErrorKind::RetryFailed
		))
	);
	report.lock_failed = None;
	assert_eq!(
		stopped_by(&report),
		Some((SyncFailureStep::Upload, ErrorKind::MaxStorageReached))
	);
	assert_eq!(
		watch_line(&report),
		Some((
			"the account's storage is full: no further uploads were started this pass".to_string(),
			ErrorKind::MaxStorageReached
		))
	);
	(report.halted, report.halted_by) = (None, None);
	assert_eq!(
		stopped_by(&report),
		Some((SyncFailureStep::ReadPlan, ErrorKind::IO))
	);
}

/// Per-path failures alone do not fail a pass.
#[test]
fn a_pass_with_only_per_path_failures_has_no_pass_error() {
	let report = SyncReport {
		failures: vec![failure(
			"docs/a.txt",
			SyncFailureStep::Upload,
			ErrorKind::IO,
			"upload failed",
		)],
		..SyncReport::default()
	};
	assert!(report.pass_failure().is_none());
	assert_eq!(watch_line(&report), None);
}

/// A hold of the drive lock for tests that never reach a server: built in a runtime only the
/// test drives, so when the lock drops, its release is queued there and never sent.
struct UndrivenHold {
	// Dropped first, while the runtime it queues its release on still exists.
	lock: Arc<ResourceLock>,
	runtime: Runtime,
}

impl UndrivenHold {
	fn new() -> Self {
		let runtime = undriven_runtime();
		let lock = held_lock(&runtime);
		Self { lock, runtime }
	}
}

const ROOT: Uuid = Uuid::from_u128(1000);

/// A remote directory create at `rel_path`, where the view listed `parent_uuid` at its parent.
fn create_at(rel_path: &str, parent_uuid: Option<Uuid>) -> PlannedEntry {
	PlannedEntry {
		action: SyncAction::CreateRemoteDir {
			rel_path: rel_path.to_string(),
		},
		start: PassStart::CreateRemoteDir {
			local: None,
			remote: None,
			parent_uuid,
		},
	}
}

/// `entries` staged as they stand, over the sync root [`ROOT`].
fn staged_entries(entries: &[PlannedEntry]) -> (tempfile::TempDir, PagedPlan) {
	let (dir, stage) = Stage::in_temp_dir();
	let mut writer = PlanWriter::new(stage).unwrap();
	for entry in entries {
		writer.push(entry).unwrap();
	}
	(dir, PagedPlan::new(writer.finish().unwrap(), ROOT))
}

/// What a chunk of creates left behind.
struct Landed {
	composed: Vec<NewDirParent>,
	report: SyncReport,
	events: Vec<SyncEvent>,
	settled: usize,
	/// What the chunk holds back of what comes after it.
	failed: FailedDirMoves,
}

/// How a chunk of creates is run (see [`run_chunk_with`]).
#[derive(Default)]
struct ChunkRun<'t> {
	/// The listed directories whose links and shares are kept empty, beside [`ROOT`].
	listed: &'t [Uuid],
	/// The answers to land, if the chunk is sent.
	answers: Option<Vec<Result<CreatedDir, crate::Error>>>,
	/// The lookups made already.
	looked_up: HashMap<Uuid, Result<(), Arc<Failed>>>,
	/// The server an answer came in from while the chunk looked up its parents, before its
	/// request was sent.
	answered_while_composing: Option<&'t str>,
	/// The server an answer came in from while the chunk's request was out.
	answered_by: Option<&'t str>,
}

/// Compose `chunk` over `plan` and, given `answers`, land it, with the links and shares of
/// [`ROOT`] and of each of `listed` kept empty for `hold`, so no lookup leaves the process.
fn run_chunk(
	borrowed: &Borrowed,
	hold: &UndrivenHold,
	listed: &[Uuid],
	chunk: &[PlannedEntry],
	plan: &mut PagedPlan,
	answers: Option<Vec<Result<CreatedDir, crate::Error>>>,
) -> Landed {
	let looked_up = HashMap::new();
	run_chunk_looked_up(borrowed, hold, listed, chunk, plan, answers, looked_up)
}

/// [`run_chunk`], with the lookups of `looked_up` made already.
fn run_chunk_looked_up(
	borrowed: &Borrowed,
	hold: &UndrivenHold,
	listed: &[Uuid],
	chunk: &[PlannedEntry],
	plan: &mut PagedPlan,
	answers: Option<Vec<Result<CreatedDir, crate::Error>>>,
	looked_up: HashMap<Uuid, Result<(), Arc<Failed>>>,
) -> Landed {
	let run = ChunkRun {
		listed,
		answers,
		looked_up,
		..ChunkRun::default()
	};
	run_chunk_with(borrowed, hold, chunk, plan, run)
}

/// Compose `chunk` over `plan` and land it as `run` says.
fn run_chunk_with(
	borrowed: &Borrowed,
	hold: &UndrivenHold,
	chunk: &[PlannedEntry],
	plan: &mut PagedPlan,
	run: ChunkRun<'_>,
) -> Landed {
	let ChunkRun {
		listed,
		answers,
		mut looked_up,
		answered_while_composing,
		answered_by,
	} = run;
	let answers_of = || borrowed.client.unauthed().state().answers();
	for dir in std::iter::once(&ROOT).chain(listed) {
		borrowed
			.client
			.keep_held_targets(&hold.lock, *dir, ConnectedTargets::default());
	}
	let ctx = borrowed.ctx(ROOT, None);
	let full = FullSides::default();
	let reach = Reach::new(&borrowed.client);
	let chunk_ctx = ChunkContext {
		ctx: &ctx,
		hold: &hold.lock,
		full: &full,
		reach: &reach,
		since: reach.mark(),
	};
	let mut report = SyncReport::default();
	let mut events = Vec::new();
	let mut observer = |event| events.push(event);
	let mut failed = FailedDirMoves::default();
	let (composed, settled) = hold.runtime.block_on(async {
		let (composed, mut settled) = compose_creates(
			&chunk_ctx,
			chunk,
			plan,
			&mut failed,
			&mut looked_up,
			&mut report,
			&mut observer,
		)
		.await;
		if let Some(answer) = answered_while_composing {
			answers_of().note_answer_from(answer);
		}
		if let Some(answers) = answers {
			let count = answers.len();
			let request = async {
				if let Some(answer) = answered_by {
					answers_of().note_answer_from(answer);
				}
				Ok(answers)
			};
			let answers = sent_and_classified(&reach, count, request).await;
			settled += land_creates(
				&chunk_ctx,
				&composed,
				answers,
				plan,
				&mut failed,
				&mut report,
				&mut observer,
			)
			.await;
		}
		(
			composed.iter().map(|create| create.dir.parent).collect(),
			settled,
		)
	});
	Landed {
		failed,
		composed,
		report,
		events,
		settled,
	}
}

fn created_dir(uuid: Uuid, merged: bool) -> Result<CreatedDir, crate::Error> {
	Ok(CreatedDir {
		uuid,
		merged,
		timestamp: DateTime::UNIX_EPOCH,
	})
}

fn failures(events: &[SyncEvent]) -> usize {
	events
		.iter()
		.filter(|event| matches!(event, SyncEvent::ActionFailed { .. }))
		.count()
}

/// A borrowed context whose store holds the pair [`Borrowed::ctx`] names.
fn borrowed_with_pair() -> Borrowed {
	let borrowed = Borrowed::new();
	let (pair, _) = locked(&borrowed.store)
		.create_pair("/local", ROOT, SyncMode::TwoWay)
		.unwrap();
	assert_eq!(pair, borrowed.ctx(ROOT, None).pair);
	borrowed
}

#[test]
fn a_run_of_creates_names_each_parent_by_its_place_in_the_chunk() {
	let chunk = [
		create_at("a", None),
		create_at("a/b", None),
		create_at("a/b/c", None),
		create_at("d", None),
	];
	let (_dir, mut plan) = staged_entries(&chunk);
	let (borrowed, hold) = (Borrowed::new(), UndrivenHold::new());
	let landed = run_chunk(&borrowed, &hold, &[], &chunk, &mut plan, None);
	assert_eq!(
		landed.composed,
		[
			NewDirParent::Existing(ROOT),
			NewDirParent::Earlier(0),
			NewDirParent::Earlier(1),
			NewDirParent::Existing(ROOT),
		]
	);
	assert_eq!(landed.settled, 0);
}

#[test]
fn a_create_under_a_directory_an_earlier_chunk_created_names_its_answered_uuid() {
	let answered = Uuid::from_u128(1);
	let (_dir, mut plan) = staged_entries(&[create_at("a", None), create_at("a/b", None)]);
	plan.record_created("a", answered).unwrap();
	let (borrowed, hold) = (Borrowed::new(), UndrivenHold::new());
	let chunk = [create_at("a/b", None)];
	let landed = run_chunk(&borrowed, &hold, &[answered], &chunk, &mut plan, None);
	assert_eq!(landed.composed, [NewDirParent::Existing(answered)]);
}

#[test]
fn a_create_under_a_listed_directory_names_the_listed_uuid() {
	let listed = Uuid::from_u128(1);
	let chunk = [create_at("a/b", Some(listed))];
	let (_dir, mut plan) = staged_entries(&chunk);
	let (borrowed, hold) = (Borrowed::new(), UndrivenHold::new());
	let landed = run_chunk(&borrowed, &hold, &[listed], &chunk, &mut plan, None);
	assert_eq!(landed.composed, [NewDirParent::Existing(listed)]);
}

#[test]
fn a_create_with_no_parent_fails_alone_and_takes_its_children() {
	let chunk = [
		create_at("s", None),
		create_at("x/y", None),
		create_at("x/y/z", None),
	];
	let (_dir, mut plan) = staged_entries(&chunk);
	let (borrowed, hold) = (Borrowed::new(), UndrivenHold::new());
	let landed = run_chunk(&borrowed, &hold, &[], &chunk, &mut plan, None);
	assert_eq!(landed.composed, [NewDirParent::Existing(ROOT)]);
	assert_eq!(landed.settled, 2);
	let failed = failed_paths(&landed.report);
	let error = internal("remote parent dir not yet created").to_string();
	assert_eq!(failed, [("x/y", error.clone()), ("x/y/z", error.clone())]);
	assert_eq!(failures(&landed.events), 2);
}

#[test]
fn a_failed_lookup_fails_every_create_under_its_directory_before_anything_is_sent() {
	let listed = Uuid::from_u128(1);
	let chunk = [
		create_at("p/a", Some(listed)),
		create_at("p/a/b", None),
		create_at("p/c", Some(listed)),
		create_at("d", None),
	];
	let (_dir, mut plan) = staged_entries(&chunk);
	let (borrowed, hold) = (Borrowed::new(), UndrivenHold::new());
	let looked_up = HashMap::from([(
		listed,
		Err(Arc::new(Failed::local(internal("lookup refused")))),
	)]);
	let landed = run_chunk_looked_up(&borrowed, &hold, &[], &chunk, &mut plan, None, looked_up);
	assert_eq!(landed.composed, [NewDirParent::Existing(ROOT)]);
	assert_eq!(landed.settled, 3);
	let failed = failed_paths(&landed.report);
	let error = internal("lookup refused").to_string();
	assert_eq!(
		failed,
		[
			("p/a", error.clone()),
			("p/a/b", error.clone()),
			("p/c", error.clone())
		]
	);
	assert_eq!(failures(&landed.events), 3);
}

#[test]
fn a_create_after_one_whose_lookup_failed_names_its_parent_by_its_new_place() {
	let listed = Uuid::from_u128(1);
	let chunk = [
		create_at("p/a", Some(listed)),
		create_at("d", None),
		create_at("d/e", None),
	];
	let (_dir, mut plan) = staged_entries(&chunk);
	let (borrowed, hold) = (Borrowed::new(), UndrivenHold::new());
	let looked_up = HashMap::from([(
		listed,
		Err(Arc::new(Failed::local(internal("lookup refused")))),
	)]);
	let landed = run_chunk_looked_up(&borrowed, &hold, &[], &chunk, &mut plan, None, looked_up);
	assert_eq!(
		landed.composed,
		[NewDirParent::Existing(ROOT), NewDirParent::Earlier(0)]
	);
	assert_eq!(landed.settled, 1);
}

/// The paths of the chunks the apply's loop takes out of `run`: the first of each on its own, and
/// after one that `same` holds for, the rest of its run, at most `max` more.
fn chunks(
	hold: &UndrivenHold,
	ctx: &ApplyContext<'_>,
	plan: &mut PagedPlan,
	run: Run,
	max: usize,
	same: fn(&SyncAction) -> bool,
) -> Vec<Vec<String>> {
	hold.runtime.block_on(async {
		let mut chunks = Vec::new();
		while let Some(first) = plan.next_in(ctx, run).await.unwrap() {
			let more = if same(&first.entry.action) {
				plan.take_run(ctx, run, max, same).await.unwrap()
			} else {
				Vec::new()
			};
			chunks.push(
				std::iter::once(first)
					.chain(more)
					.map(|staged| staged.entry.action.rel_path().to_string())
					.collect(),
			);
		}
		chunks
	})
}

#[test]
fn a_run_stops_at_another_kind_and_at_its_limit() {
	let borrowed = Borrowed::new();
	let ctx = borrowed.ctx(ROOT, None);
	let hold = UndrivenHold::new();
	let runs = |plan: &mut PagedPlan, max: usize| {
		chunks(&hold, &ctx, plan, Run::Before, max, is_remote_dir_create)
	};

	let (_dir, mut plan) = staged_entries(&[
		create_at("a", None),
		create_at("b", None),
		PlannedEntry::bare(SyncAction::CreateLocalDir {
			rel_path: "c".to_string(),
		}),
		create_at("d", None),
	]);
	assert_eq!(
		runs(&mut plan, SYNC_BULK_CHUNK - 1),
		[vec!["a", "b"], vec!["c"], vec!["d"]]
	);

	let many: Vec<PlannedEntry> = (0..120)
		.map(|n| create_at(&format!("d{n:03}"), None))
		.collect();
	let (_dir, mut plan) = staged_entries(&many);
	let lengths: Vec<usize> = runs(&mut plan, SYNC_BULK_CHUNK - 1)
		.iter()
		.map(Vec::len)
		.collect();
	assert_eq!(lengths, [50, 50, 20]);
}

#[test]
fn an_answered_uuid_is_what_the_baseline_the_journal_and_the_stage_record() {
	let (merged, replaced) = (Uuid::from_u128(1), Uuid::from_u128(2));
	let mut create = create_at("a", None);
	create.start = PassStart::CreateRemoteDir {
		local: None,
		remote: Some(Box::new(RemoteNode {
			remote_uuid: replaced,
			..remote_node("a", None)
		})),
		parent_uuid: None,
	};
	let chunk = [create];
	let (_dir, mut plan) = staged_entries(&chunk);
	let (borrowed, hold) = (borrowed_with_pair(), UndrivenHold::new());
	let landed = run_chunk(
		&borrowed,
		&hold,
		&[],
		&chunk,
		&mut plan,
		Some(vec![created_dir(merged, true)]),
	);
	assert_eq!(landed.settled, 1);
	assert_eq!(landed.report.remote_dirs_created, 1);
	let store = locked(&borrowed.store);
	let rows: Vec<(String, Option<Uuid>)> = store
		.entries(1)
		.unwrap()
		.into_iter()
		.map(|row| (row.rel_path, row.remote_uuid))
		.collect();
	assert_eq!(rows, [("a".to_string(), Some(merged))]);
	let journal: Vec<(Uuid, PendingKind)> = store
		.load_pending(0, 0)
		.unwrap()
		.into_iter()
		.map(|row| (row.uuid, row.kind))
		.collect();
	assert_eq!(
		journal,
		[(
			merged,
			PendingKind::Created {
				path: "a".to_string(),
				replaced: Some(replaced),
			}
		)]
	);
	assert_eq!(plan.pager.created_at("a").unwrap(), Some(merged));
}

#[test]
fn a_failed_create_records_nothing() {
	let chunk = [create_at("a", None), create_at("a/b", None)];
	let (_dir, mut plan) = staged_entries(&chunk);
	let (borrowed, hold) = (borrowed_with_pair(), UndrivenHold::new());
	let landed = run_chunk(
		&borrowed,
		&hold,
		&[],
		&chunk,
		&mut plan,
		Some(vec![
			Err(internal("refused")),
			Err(CreateDirsError::ParentNotCreated { item: 1, parent: 0 }.into()),
		]),
	);
	assert_eq!(landed.settled, 2);
	assert!(locked(&borrowed.store).entries(1).unwrap().is_empty());
	let failed: Vec<&str> = landed
		.report
		.failed_paths
		.iter()
		.map(|failed| failed.rel_path.as_str())
		.collect();
	assert_eq!(failed, ["a", "a/b"]);
	assert_eq!(failures(&landed.events), 2);
	assert_eq!(landed.report.remote_dirs_created, 0);
	assert_eq!(plan.pager.created_at("a").unwrap(), None);
}

/// A create in another case of filen-sync's trash folder's name that the server merged into an
/// existing directory was merged into the reserved folder, which no view shows: neither it nor the
/// create under it is recorded, and both are reported failed.
#[test]
fn a_create_merged_into_filen_syncs_trash_folder_records_nothing() {
	let chunk = [
		create_at(".Filen.Trash.Local", None),
		create_at(".Filen.Trash.Local/sub", None),
	];
	let (_dir, mut plan) = staged_entries(&chunk);
	let (borrowed, hold) = (borrowed_with_pair(), UndrivenHold::new());
	let landed = run_chunk(
		&borrowed,
		&hold,
		&[],
		&chunk,
		&mut plan,
		Some(vec![
			created_dir(Uuid::from_u128(1), true),
			created_dir(Uuid::from_u128(2), false),
		]),
	);
	assert_eq!(landed.settled, 2);
	assert!(locked(&borrowed.store).entries(1).unwrap().is_empty());
	let failed: Vec<&str> = landed
		.report
		.failed_paths
		.iter()
		.map(|failed| failed.rel_path.as_str())
		.collect();
	assert_eq!(failed, [".Filen.Trash.Local", ".Filen.Trash.Local/sub"]);
	assert_eq!(landed.report.remote_dirs_created, 0);
	assert_eq!(plan.pager.created_at(".Filen.Trash.Local").unwrap(), None);
}

/// The same create, answered with a directory of its own, is the user's directory like any other.
#[test]
fn a_fresh_create_named_like_filen_syncs_trash_in_another_case_is_recorded() {
	let chunk = [create_at(".Filen.Trash.Local", None)];
	let (_dir, mut plan) = staged_entries(&chunk);
	let (borrowed, hold) = (borrowed_with_pair(), UndrivenHold::new());
	let made = Uuid::from_u128(1);
	let landed = run_chunk(
		&borrowed,
		&hold,
		&[],
		&chunk,
		&mut plan,
		Some(vec![created_dir(made, false)]),
	);
	assert_eq!(landed.settled, 1);
	assert!(landed.report.failed_paths.is_empty());
	assert_eq!(landed.report.remote_dirs_created, 1);
	assert_eq!(
		plan.pager.created_at(".Filen.Trash.Local").unwrap(),
		Some(made)
	);
}

#[test]
fn a_whole_request_failure_fails_each_item_once() {
	let chunk = [
		create_at("a", None),
		create_at("a/b", None),
		create_at("c", None),
	];
	let (_dir, mut plan) = staged_entries(&chunk);
	let (borrowed, hold) = (borrowed_with_pair(), UndrivenHold::new());
	let landed = run_chunk(
		&borrowed,
		&hold,
		&[],
		&chunk,
		&mut plan,
		Some(all_failed(internal("lock refused"), chunk.len())),
	);
	assert_eq!(landed.settled, 3);
	let failed = failed_paths(&landed.report);
	let error = internal("lock refused").to_string();
	assert_eq!(
		failed,
		[
			("a", error.clone()),
			("a/b", error.clone()),
			("c", error.clone())
		]
	);
	assert_eq!(failures(&landed.events), 3);
	assert!(locked(&borrowed.store).entries(1).unwrap().is_empty());
}

#[test]
fn a_fresh_directory_inherits_its_parents_targets() {
	let (fresh, nested) = (Uuid::from_u128(1), Uuid::from_u128(2));
	let chunk = [create_at("a", None), create_at("a/b", None)];
	let (_dir, mut plan) = staged_entries(&chunk);
	let (borrowed, hold) = (borrowed_with_pair(), UndrivenHold::new());
	let landed = run_chunk(
		&borrowed,
		&hold,
		&[],
		&chunk,
		&mut plan,
		Some(vec![created_dir(fresh, false), created_dir(nested, false)]),
	);
	assert_eq!(landed.report.remote_dirs_created, 2);
	assert!(
		borrowed
			.client
			.kept_held_targets(&hold.lock, fresh)
			.is_some()
	);
	// Only what `fresh` inherited answers the lookup of its own directory.
	assert!(
		borrowed
			.client
			.kept_held_targets(&hold.lock, nested)
			.is_some()
	);
}

/// A merged directory is added to the links and shares of its parent it is missing from, which
/// changes those of its subtree: what the hold kept is forgotten, and the merged directory
/// inherits nothing.
#[test]
fn a_merged_directory_inherits_nothing_and_forgets_what_the_hold_kept() {
	let merged = Uuid::from_u128(3);
	let chunk = [create_at("c", None)];
	let (_dir, mut plan) = staged_entries(&chunk);
	let (borrowed, hold) = (borrowed_with_pair(), UndrivenHold::new());
	let landed = run_chunk(
		&borrowed,
		&hold,
		&[],
		&chunk,
		&mut plan,
		Some(vec![created_dir(merged, true)]),
	);
	assert_eq!(landed.report.remote_dirs_created, 1);
	assert!(
		borrowed
			.client
			.kept_held_targets(&hold.lock, merged)
			.is_none()
	);
	assert!(
		borrowed
			.client
			.kept_held_targets(&hold.lock, ROOT)
			.is_none()
	);
}

#[test]
fn a_directory_its_parents_targets_did_not_all_take_inherits_none_of_them() {
	let (listed, fresh) = (Uuid::from_u128(1), Uuid::from_u128(2));
	let chunk = [create_at("p/a", Some(listed))];
	let (_dir, mut plan) = staged_entries(&chunk);
	let (borrowed, hold) = (borrowed_with_pair(), UndrivenHold::new());
	// A 512-bit key is too small for the share's OAEP padding, so sharing the new directory with
	// this user fails before any request is made.
	borrowed
		.client
		.keep_held_targets(&hold.lock, listed, ConnectedTargets::with_test_users(1));
	let landed = run_chunk(
		&borrowed,
		&hold,
		&[],
		&chunk,
		&mut plan,
		Some(vec![created_dir(fresh, false)]),
	);
	assert_eq!(landed.report.remote_dirs_created, 1);
	assert!(
		borrowed
			.client
			.kept_held_targets(&hold.lock, fresh)
			.is_none()
	);
}

#[test]
fn a_record_that_cannot_be_written_stops_the_chunk_but_not_its_propagation() {
	let (first, second) = (Uuid::from_u128(1), Uuid::from_u128(2));
	let chunk = [create_at("a", None), create_at("b", None)];
	let (_dir, mut plan) = staged_entries(&chunk);
	// No pair in the store, so no row of it can be written.
	let (borrowed, hold) = (Borrowed::new(), UndrivenHold::new());
	let landed = run_chunk(
		&borrowed,
		&hold,
		&[],
		&chunk,
		&mut plan,
		Some(vec![created_dir(first, false), created_dir(second, false)]),
	);
	assert_eq!(landed.settled, 1);
	assert_eq!(
		store_stop(&landed.report),
		Some((STORE_FAILURE, ErrorKind::Internal))
	);
	assert_eq!(landed.report.remote_dirs_created, 0);
	assert!(
		borrowed
			.client
			.kept_held_targets(&hold.lock, second)
			.is_some()
	);
}

/// A remote trash at `rel_path` of the item `remote_uuid`, where the view listed the directory
/// `listed`, if any.
fn trash_at(
	rel_path: &str,
	kind: NodeKind,
	remote_uuid: Uuid,
	listed: Option<Uuid>,
) -> PlannedEntry {
	let action = SyncAction::TrashRemote {
		rel_path: rel_path.to_string(),
		kind,
		remote_uuid,
	};
	let Some(listed) = listed else {
		return PlannedEntry::bare(action);
	};
	PlannedEntry {
		action,
		start: PassStart::Remote {
			remote: Some(Box::new(RemoteNode {
				kind: NodeKind::Dir,
				remote_uuid: listed,
				..remote_node(rel_path, None)
			})),
		},
	}
}

/// What composing a chunk of trashes, and landing it, left behind.
struct Trashed {
	/// Each item sent, as its kind and uuid.
	sent: Vec<(&'static str, Uuid)>,
	report: SyncReport,
	events: Vec<SyncEvent>,
	settled: usize,
}

/// Compose `chunk` over `plan` and, given `answers`, land it.
async fn run_trashes(
	borrowed: &Borrowed,
	chunk: &[PlannedEntry],
	plan: &PagedPlan,
	answers: Option<Vec<Result<(), crate::Error>>>,
) -> Trashed {
	run_trashes_answered(borrowed, chunk, plan, answers, None).await
}

/// [`run_trashes`], with an answer from the server `answered_by` coming in while the request is
/// out.
async fn run_trashes_answered(
	borrowed: &Borrowed,
	chunk: &[PlannedEntry],
	plan: &PagedPlan,
	answers: Option<Vec<Result<(), crate::Error>>>,
	answered_by: Option<&str>,
) -> Trashed {
	let ctx = borrowed.ctx(ROOT, None);
	let full = FullSides::default();
	let mut report = SyncReport::default();
	let mut events = Vec::new();
	let mut observer = |event| events.push(event);
	let (composed, mut settled) = compose_trashes(
		chunk,
		plan,
		&FailedDirMoves::default(),
		&full,
		&mut report,
		&mut observer,
	);
	let sent = composed
		.iter()
		.map(|trash| match &trash.item {
			FileOrDir::File(request) => ("file", request.uuid),
			FileOrDir::Dir(request) => ("dir", request.uuid),
		})
		.collect();
	if let Some(answers) = answers {
		let reach = Reach::new(&borrowed.client);
		let count = answers.len();
		let request = async {
			if let Some(answer) = answered_by {
				borrowed
					.client
					.unauthed()
					.state()
					.answers()
					.note_answer_from(answer);
			}
			Ok(answers)
		};
		let answers = sent_and_classified(&reach, count, request).await;
		settled += land_trashes(
			&ctx,
			composed,
			answers,
			plan,
			&full,
			&mut report,
			&mut observer,
		)
		.await;
	}
	Trashed {
		sent,
		report,
		events,
		settled,
	}
}

/// The paths the report failed, with their errors.
fn failed_paths(report: &SyncReport) -> Vec<(&str, String)> {
	report
		.failed_paths
		.iter()
		.map(|failed| (failed.rel_path.as_str(), failed.error.to_string()))
		.collect()
}

#[tokio::test]
async fn a_run_of_trashes_sends_each_item_by_uuid_in_plan_order() {
	let (file, dir, listed) = (Uuid::from_u128(1), Uuid::from_u128(2), Uuid::from_u128(3));
	let chunk = [
		trash_at("f", NodeKind::File, file, None),
		trash_at("d", NodeKind::Dir, dir, Some(listed)),
	];
	let (_dir, plan) = staged_entries(&chunk);
	let trashed = run_trashes(&Borrowed::new(), &chunk, &plan, None).await;
	assert_eq!(trashed.sent, [("file", file), ("dir", listed)]);
	assert_eq!(trashed.settled, 0);
	assert_eq!(failures(&trashed.events), 0);
}

#[tokio::test]
async fn a_shielded_trash_fails_alone_and_the_rest_still_goes() {
	let (created, other) = (Uuid::from_u128(1), Uuid::from_u128(2));
	let create = SyncAction::CreateRemoteDir {
		rel_path: "docs".to_string(),
	};
	let trashes = || {
		[
			trash_at("Docs", NodeKind::Dir, created, Some(created)),
			trash_at("x.txt", NodeKind::File, other, None),
		]
	};
	let chunk = trashes();
	let (_dir, mut plan) = staged_entries(
		&std::iter::once(PlannedEntry::bare(create.clone()))
			.chain(trashes())
			.collect::<Vec<_>>(),
	);
	plan.record_created("docs", created).unwrap();
	plan.pager.note_written(&create).unwrap();
	let trashed = run_trashes(&Borrowed::new(), &chunk, &plan, None).await;
	assert_eq!(trashed.sent, [("file", other)]);
	assert_eq!(trashed.settled, 1);
	let refusal = internal(
		"refusing to trash \"Docs\": this pass already wrote that item, or under that name",
	)
	.to_string();
	assert_eq!(failed_paths(&trashed.report), [("Docs", refusal.clone())]);
	assert_eq!(failures(&trashed.events), 1);
}

#[tokio::test]
async fn a_directory_trash_without_its_listed_directory_fails_alone() {
	let chunk = [
		trash_at("d", NodeKind::Dir, Uuid::from_u128(1), None),
		trash_at("f", NodeKind::File, Uuid::from_u128(2), None),
	];
	let (_dir, plan) = staged_entries(&chunk);
	let trashed = run_trashes(&Borrowed::new(), &chunk, &plan, None).await;
	assert_eq!(trashed.sent, [("file", Uuid::from_u128(2))]);
	assert_eq!(trashed.settled, 1);
	let error = internal("trash target dir missing from the snapshot").to_string();
	assert_eq!(failed_paths(&trashed.report), [("d", error.clone())]);
}

#[test]
fn a_run_of_trashes_stops_at_another_kind_and_at_its_limit() {
	let borrowed = Borrowed::new();
	let ctx = borrowed.ctx(ROOT, None);
	let hold = UndrivenHold::new();
	let runs =
		|plan: &mut PagedPlan, max: usize| chunks(&hold, &ctx, plan, Run::After, max, is_trash);

	// Deletions run children first, so the plan holds these in this order.
	let (_dir, mut plan) = staged_entries(&[
		PlannedEntry::bare(trash("c", NodeKind::File)),
		PlannedEntry::bare(delete_local("b", NodeKind::File)),
		PlannedEntry::bare(trash("a", NodeKind::File)),
	]);
	assert_eq!(
		runs(&mut plan, SYNC_BULK_CHUNK - 1),
		[vec!["c"], vec!["b"], vec!["a"]]
	);

	let many: Vec<PlannedEntry> = (0..120)
		.map(|n| PlannedEntry::bare(trash(&format!("f{n:03}"), NodeKind::File)))
		.collect();
	let (_dir, mut plan) = staged_entries(&many);
	let lengths: Vec<usize> = runs(&mut plan, SYNC_BULK_CHUNK - 1)
		.iter()
		.map(Vec::len)
		.collect();
	assert_eq!(lengths, [50, 50, 20]);
}

/// The pair's baseline rows, and its journal, as (uuid, kind).
fn rows_and_journal(borrowed: &Borrowed) -> (Vec<String>, Vec<(Uuid, PendingKind)>) {
	let store = locked(&borrowed.store);
	let journal = store
		.load_pending(0, 0)
		.unwrap()
		.into_iter()
		.map(|row| (row.uuid, row.kind))
		.collect();
	(rows_of(&store, 1), journal)
}

/// A borrowed context whose store holds the pair, with a row at each of `paths`.
fn borrowed_with_rows(paths: &[&str]) -> Borrowed {
	let borrowed = borrowed_with_pair();
	upsert_files(&locked(&borrowed.store), 1, paths.iter().copied());
	borrowed
}

#[tokio::test]
async fn a_landed_trash_drops_its_row_and_the_rows_it_carried() {
	let docs = Uuid::from_u128(1);
	let borrowed = borrowed_with_rows(&["docs", "docs/a.txt", "docs/sub/b.txt", "other.txt"]);
	let entry = trash_at("docs", NodeKind::Dir, docs, Some(docs));
	let (_dir, plan) = carrying(
		&entry,
		&["docs/a.txt".to_string(), "docs/sub/b.txt".to_string()],
	);
	let trashed = run_trashes(&borrowed, &[entry], &plan, Some(vec![Ok(())])).await;
	assert_eq!(trashed.settled, 1);
	assert_eq!(trashed.report.remotely_trashed, 1);
	assert_eq!(failures(&trashed.events), 0);
	let (rows, journal) = rows_and_journal(&borrowed);
	assert_eq!(rows, ["other.txt"]);
	assert_eq!(
		journal,
		[(
			docs,
			PendingKind::Trashed {
				path: "docs".to_string()
			}
		)]
	);
}

#[tokio::test]
async fn a_record_that_cannot_be_written_stops_the_chunk_of_trashes() {
	let chunk = [
		trash_at("a.txt", NodeKind::File, Uuid::from_u128(1), None),
		trash_at("b.txt", NodeKind::File, Uuid::from_u128(2), None),
	];
	let (_dir, plan) = staged_entries(&chunk);
	// No pair in the store, so no row of it can be written.
	let trashed = run_trashes(&Borrowed::new(), &chunk, &plan, Some(vec![Ok(()), Ok(())])).await;
	assert_eq!(trashed.settled, 1);
	assert_eq!(
		store_stop(&trashed.report),
		Some((STORE_FAILURE, ErrorKind::Internal))
	);
	assert_eq!(trashed.report.remotely_trashed, 0);
	assert_eq!(failures(&trashed.events), 1);
	let failed: Vec<&str> = failed_paths(&trashed.report)
		.into_iter()
		.map(|(path, _)| path)
		.collect();
	assert_eq!(failed, ["a.txt"]);
}

#[tokio::test]
async fn a_failed_trash_keeps_its_row() {
	let borrowed = borrowed_with_rows(&["a.txt"]);
	let chunk = [trash_at("a.txt", NodeKind::File, Uuid::from_u128(1), None)];
	let (_dir, plan) = staged_entries(&chunk);
	let trashed = run_trashes(
		&borrowed,
		&chunk,
		&plan,
		Some(vec![Err(internal("refused"))]),
	)
	.await;
	assert_eq!(trashed.settled, 1);
	assert_eq!(trashed.report.remotely_trashed, 0);
	let error = internal("refused").to_string();
	assert_eq!(failed_paths(&trashed.report), [("a.txt", error.clone())]);
	assert_eq!(failures(&trashed.events), 1);
	assert_eq!(
		rows_and_journal(&borrowed),
		(vec!["a.txt".to_string()], vec![])
	);
}

/// A trash the server answers `file_is_versioned` keeps its row and is owed to the next pass, as
/// a single move answered so is, and is not reported as a failure.
#[tokio::test]
async fn a_trash_of_a_file_replaced_since_the_pass_read_it_is_left_to_the_next_pass() {
	let borrowed = borrowed_with_rows(&["a.txt"]);
	let chunk = [trash_at("a.txt", NodeKind::File, Uuid::from_u128(1), None)];
	let (_dir, plan) = staged_entries(&chunk);
	let versioned = || -> crate::Error {
		filen_types::error::ResponseError::ApiError {
			message: None,
			code: Some("file_is_versioned".to_string()),
		}
		.into()
	};
	let trashed = run_trashes(&borrowed, &chunk, &plan, Some(vec![Err(versioned())])).await;
	assert_eq!(trashed.settled, 1);
	assert_eq!(trashed.report.remotely_trashed, 0);
	assert!(
		trashed.report.failures.is_empty(),
		"{:?}",
		trashed.report.failures
	);
	let error = versioned().to_string();
	assert_eq!(failed_paths(&trashed.report), [("a.txt", error.clone())]);
	assert_eq!(failures(&trashed.events), 0);
	assert_eq!(
		rows_and_journal(&borrowed),
		(vec!["a.txt".to_string()], vec![])
	);
}

#[tokio::test]
async fn a_whole_trash_request_failure_fails_each_item_once() {
	let borrowed = borrowed_with_rows(&["a.txt", "b.txt"]);
	let chunk = [
		trash_at("a.txt", NodeKind::File, Uuid::from_u128(1), None),
		trash_at("b.txt", NodeKind::File, Uuid::from_u128(2), None),
	];
	let (_dir, plan) = staged_entries(&chunk);
	let trashed = run_trashes(
		&borrowed,
		&chunk,
		&plan,
		Some(all_failed(internal("lock refused"), chunk.len())),
	)
	.await;
	assert_eq!(trashed.settled, 2);
	assert_eq!(trashed.report.remotely_trashed, 0);
	let error = internal("lock refused").to_string();
	assert_eq!(
		failed_paths(&trashed.report),
		[("a.txt", error.clone()), ("b.txt", error.clone())]
	);
	assert_eq!(failures(&trashed.events), 2);
	assert_eq!(
		rows_and_journal(&borrowed),
		(vec!["a.txt".to_string(), "b.txt".to_string()], vec![])
	);
}

/// A remote out of reach, overloaded or rate limiting, and a session the server refuses, are found
/// wherever the SDK put them: straight from the HTTP client, inside the `io::Error` the upload
/// writer wraps a failed chunk in, and inside the error a bulk request shares between its items.
#[tokio::test]
async fn a_remote_outage_is_found_anywhere_in_the_error_chain() {
	let unavailable = Some(HaltReason::RemoteUnavailable);
	assert_eq!(
		pass_halt(&crate::Error::from(refused_error().await)),
		unavailable
	);
	for status in [500, 502, 503, 504, 408, 429] {
		assert_eq!(
			pass_halt(&crate::Error::from(status_error(status).await)),
			unavailable,
			"HTTP {status}"
		);
	}
	assert_eq!(
		pass_halt(&crate::Error::from(std::io::Error::other(
			crate::Error::from(status_error(503).await).with_context("uploading a chunk")
		))),
		unavailable,
		"the upload writer hands a failed chunk on inside an io::Error"
	);
	for shared in all_failed::<()>(crate::Error::from(status_error(503).await), 2) {
		assert_eq!(pass_halt(&shared.unwrap_err()), unavailable, "a bulk item");
	}

	let unauthenticated = Some(HaltReason::Unauthenticated);
	assert_eq!(pass_halt(&session_refused()), unauthenticated);
	assert_eq!(
		pass_halt(&crate::Error::from(
			std::io::Error::other(session_refused())
		)),
		unauthenticated
	);
	assert_eq!(
		pass_halt(&crate::Error::custom(
			ErrorKind::Unauthenticated,
			"session expired"
		)),
		unauthenticated
	);
	assert_eq!(
		pass_halt(&crate::Error::from(status_error(401).await)),
		unauthenticated
	);
}

/// What is the path's own stays the path's: any other 4xx, a server refusal by code, a local IO
/// error of any kind (the disk's as often as the network's), and an error that only says it came
/// from the HTTP client without carrying the client's own error. A full side found under an
/// outage still wins.
#[tokio::test]
async fn a_failure_that_is_the_paths_own_is_no_remote_outage() {
	for status in [400, 403, 404, 409, 410] {
		assert_eq!(
			pass_halt(&crate::Error::from(status_error(status).await)),
			None,
			"HTTP {status}"
		);
	}
	for kind in [
		std::io::ErrorKind::ConnectionReset,
		std::io::ErrorKind::TimedOut,
		std::io::ErrorKind::PermissionDenied,
	] {
		assert_eq!(pass_halt(&io_err(io_kind(kind))), None, "{kind:?}");
	}
	assert_eq!(
		pass_halt(&crate::Error::custom(ErrorKind::Reqwest, "a lost source")),
		None
	);
	assert_eq!(
		pass_halt(&crate::Error::custom_with_source(
			ErrorKind::Unauthenticated,
			std::io::Error::other(over_quota()),
			None::<String>,
		)),
		Some(HaltReason::RemoteStorageFull)
	);
}

/// A remote outage halts the pass once, which `halted` says rather than a line of its own, and
/// fails it with a kind a host can show; the failure goes to the spaced-out count rather than the path's streak, while an
/// ordinary failure next to it still counts against its own.
#[tokio::test]
async fn a_remote_outage_halts_the_pass_instead_of_counting_against_its_path() {
	let mut report = SyncReport::default();
	note_failure_unshown(
		&mut report,
		"locked.txt",
		crate::Error::from(io_kind(std::io::ErrorKind::PermissionDenied)),
	);
	note_failure_unshown(
		&mut report,
		"a.bin",
		crate::Error::from(status_error(503).await),
	);
	note_failure_unshown(
		&mut report,
		"b.bin",
		crate::Error::from(refused_error().await),
	);

	assert_eq!(report.halted, Some(HaltReason::RemoteUnavailable));
	assert_eq!(paths_of(&report.failed_paths), ["locked.txt"]);
	assert_eq!(paths_of(&report.transient_failures), ["a.bin", "b.bin"]);
	let line = "the remote could not be reached or is unavailable: no further remote actions were \
	            started this pass";
	assert_eq!(
		report
			.failures
			.iter()
			.map(|failure| failure.rel_path.as_str())
			.collect::<Vec<_>>(),
		["locked.txt", "a.bin", "b.bin"],
		"one failure per failed action, none for the halt"
	);
	assert_eq!(
		report
			.pass_failure()
			.map(|failure| (failure.rel_path.as_str(), failure.error.kind())),
		Some(("a.bin", ErrorKind::Reqwest)),
		"the failure that halted the pass, of the kind the halt names"
	);
	assert_eq!(
		watch_line(&report),
		Some((line.to_string(), ErrorKind::Reqwest))
	);

	let mut report = SyncReport::default();
	note_failure_unshown(&mut report, "c.bin", session_refused());
	assert_eq!(report.halted, Some(HaltReason::Unauthenticated));
	assert!(report.failed_paths.is_empty());
	assert_eq!(paths_of(&report.transient_failures), ["c.bin"]);
	assert_eq!(
		report
			.pass_failure()
			.map(|failure| (failure.rel_path.as_str(), failure.error.kind())),
		Some(("c.bin", ErrorKind::Unauthenticated))
	);
	assert_eq!(
		watch_line(&report),
		Some((
			"the server no longer accepts this session: no further remote actions were started \
			 this pass"
				.to_string(),
			ErrorKind::Unauthenticated
		))
	);
}

/// A remote out of reach holds back every action that touches the remote and none that does
/// not.
#[test]
fn a_remote_outage_holds_every_remote_action_and_no_local_one() {
	let remote = [
		upload("up.bin"),
		download("down.bin"),
		trash("gone.bin", NodeKind::File),
		SyncAction::CreateRemoteDir {
			rel_path: "made".to_string(),
		},
		SyncAction::MoveRemote {
			from_path: "a".to_string(),
			to_path: "b".to_string(),
			kind: NodeKind::Dir,
			remote_uuid: Uuid::from_u128(1),
		},
	];
	let local = [
		SyncAction::CreateLocalDir {
			rel_path: "here".to_string(),
		},
		delete_local("old.txt", NodeKind::File),
		SyncAction::MoveLocal {
			from_path: "c".to_string(),
			to_path: "d".to_string(),
			kind: NodeKind::Dir,
		},
	];
	for reason in [HaltReason::RemoteUnavailable, HaltReason::Unauthenticated] {
		let full = FullSides::default();
		full.note(reason);
		assert_eq!(
			remote.each_ref().map(|action| full.holds(action)),
			[true; 5]
		);
		assert_eq!(
			local.each_ref().map(|action| full.holds(action)),
			[false; 3]
		);
	}
}

/// A remote directory move the outage held back holds everything under its destination with it,
/// silently: the plan names that subtree by a path the remote does not carry yet, and nothing
/// under it failed.
#[test]
fn a_held_directory_move_holds_its_subtree_without_failing_it() {
	let full = FullSides::default();
	full.note(HaltReason::RemoteUnavailable);
	let mut failed = FailedDirMoves::default();
	let moved = SyncAction::MoveRemote {
		from_path: "a".to_string(),
		to_path: "b".to_string(),
		kind: NodeKind::Dir,
		remote_uuid: Uuid::from_u128(1),
	};
	assert!(holds_serial(&full, &mut failed, &moved));
	assert_eq!(failed.held, ["b"]);

	let mut report = SyncReport::default();
	let mut events = Vec::new();
	assert!(failed.skips(
		&delete_local("b/x.txt", NodeKind::File),
		&mut report,
		&mut |event| events.push(event)
	));
	assert!(!failed.skips(
		&delete_local("c/x.txt", NodeKind::File),
		&mut report,
		&mut |event| events.push(event)
	));
	assert!(events.is_empty());
	assert!(report.failures.is_empty(), "{:?}", report.failures);
	assert!(report.failed_paths.is_empty());
	assert!(report.transient_failures.is_empty());
}

/// A pass whose transfers find the remote out of reach starts no transfer after the first ones
/// fail: only those already in flight — the client's concurrency's worth — fail, none counts
/// against its path's streak, the rest are held for the next pass, and the local deletion after
/// them still runs. The pass fails, so a watch backs off.
#[tokio::test(start_paused = true)]
async fn a_remote_outage_starts_no_more_remote_actions_and_lets_local_ones_run() {
	let cache_dir = tempfile::tempdir().unwrap();
	let cache = cache_dir.path().join("cache.db");
	let root = Uuid::from_u128(u128::MAX);
	let borrowed = Borrowed::with_client(unauth::test_support::offline_client());
	let concurrency = borrowed.client.unauthed().state().max_concurrency();
	let downloads = concurrency * 3;
	let file_uuid = |n: usize| Uuid::from_u128(u128::try_from(n).unwrap() + 1);
	let mut state = CacheState::new_on_path(&cache, root);
	state
		.upsert_files((0..downloads).map(|n| cacheable_file(file_uuid(n), root, &format!("f{n}"))))
		.unwrap();
	std::fs::write(borrowed.local.path().join("old.txt"), b"old").unwrap();
	let (_dir, stage) = Stage::in_temp_dir();
	let mut writer = PlanWriter::new(stage).unwrap();
	for n in 0..downloads {
		writer
			.push(&PlannedEntry::bare(SyncAction::DownloadFile {
				rel_path: format!("f{n}"),
				remote_uuid: file_uuid(n),
			}))
			.unwrap();
	}
	writer
		.push(&PlannedEntry::bare(delete_local("old.txt", NodeKind::File)))
		.unwrap();
	let mut report = SyncReport::default();
	let mut events = Vec::new();
	apply(
		borrowed.ctx(root, Some(cache)),
		writer.finish().unwrap(),
		&mut report,
		&mut |event| events.push(event),
	)
	.await;

	assert_eq!(report.halted, Some(HaltReason::RemoteUnavailable));
	assert_eq!(report.transient_failures.len(), concurrency);
	assert!(report.failed_paths.is_empty(), "{:?}", report.failed_paths);
	assert_eq!(
		events
			.iter()
			.filter(|event| matches!(event, SyncEvent::ActionFailed { .. }))
			.count(),
		concurrency
	);
	assert_eq!(report.downloaded, 0);
	assert_eq!(report.interrupted, 0);
	assert_eq!(report.locally_deleted, 1);
	assert!(!borrowed.local.path().join("old.txt").exists());
	assert_eq!(
		report.pass_failure().map(|failure| failure.error.kind()),
		Some(ErrorKind::Reqwest)
	);
}

/// A download of the file `n` at `rel_path`: of a file with no bytes, which lands without a
/// request, when `rel_path` starts with `empty`, and else of one only the server has.
fn download_of(n: u128, rel_path: &str) -> SyncAction {
	SyncAction::DownloadFile {
		rel_path: rel_path.to_string(),
		remote_uuid: Uuid::from_u128(n),
	}
}

/// What one [`apply`] of `actions` left behind, on a client running at most `concurrency`
/// transfers at a time whose servers turn away every request it sends (see
/// [`refuse_every_request`]), noting an answer to another request first when `answered`. The cache
/// lists the file of every download (see [`download_of`]); each event goes to `on_event` with the
/// client's answers as it is delivered.
async fn refused_pass(
	concurrency: usize,
	answered: bool,
	actions: &[SyncAction],
	mut on_event: impl FnMut(&SyncEvent, &ServerAnswers) + Send,
) -> (SyncReport, Vec<SyncEvent>) {
	let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
	let client = unauth::test_support::client_via_proxy(
		ClientConfig::default().with_concurrency(concurrency),
		listener.local_addr().unwrap(),
	);
	let answers = Arc::clone(client.unauthed().state().answers());
	let (proxy, _) = refuse_every_request(listener, answered.then(|| Arc::clone(&answers)));
	let borrowed = Borrowed::with_client(client);
	let root = Uuid::from_u128(u128::MAX);
	locked(&borrowed.store)
		.create_pair("/local", root, SyncMode::TwoWay)
		.unwrap();
	let cache_dir = tempfile::tempdir().unwrap();
	let cache = cache_dir.path().join("cache.db");
	let mut state = CacheState::new_on_path(&cache, root);
	state
		.upsert_files(actions.iter().filter_map(|action| {
			let SyncAction::DownloadFile {
				rel_path,
				remote_uuid,
			} = action
			else {
				return None;
			};
			let mut file = cacheable_file(*remote_uuid, root, rel_path);
			if rel_path.starts_with("empty") {
				file.size = 0;
				file.chunks = 0;
				file.chunks_size = 0;
			}
			Some(file)
		}))
		.unwrap();
	let (_dir, stage) = Stage::in_temp_dir();
	let mut writer = PlanWriter::new(stage).unwrap();
	for action in actions {
		writer.push(&PlannedEntry::bare(action.clone())).unwrap();
	}
	let mut report = SyncReport::default();
	let mut events = Vec::new();
	apply(
		borrowed.ctx(root, Some(cache)),
		writer.finish().unwrap(),
		&mut report,
		&mut |event| {
			on_event(&event, &answers);
			events.push(event);
		},
	)
	.await;
	proxy.abort();
	(report, events)
}

fn paths_of(failures: &[FailedPath]) -> Vec<&str> {
	failures
		.iter()
		.map(|failed| failed.rel_path.as_str())
		.collect()
}

/// A transfer the server turns away while it answers the client's other requests is a failure
/// of its own path, counted in full, and halts nothing: the transfer after it still runs.
#[tokio::test(start_paused = true)]
async fn a_transfer_turned_away_while_its_server_answers_fails_its_path_and_not_the_pass() {
	let (report, events) = refused_pass(
		1,
		true,
		&[download_of(1, "a-poison.bin"), download_of(2, "empty.bin")],
		|_, _| {},
	)
	.await;

	assert_eq!(report.halted, None, "{:?}", report.failures);
	assert_eq!(paths_of(&report.failed_paths), ["a-poison.bin"]);
	assert!(
		report.transient_failures.is_empty(),
		"{:?}",
		report.transient_failures
	);
	assert_eq!(report.downloaded, 1);
	assert_eq!(failures(&events), 1);
	assert!(report.pass_failure().is_none());
}

/// A download of a file with no bytes lands without asking the server anything, so it shows
/// nothing about the server: the outage after it still halts the pass, and the failure it caught
/// counts only spaced out.
#[tokio::test(start_paused = true)]
async fn an_empty_download_landing_in_an_outage_shows_no_server_answering() {
	let (report, _) = refused_pass(
		1,
		false,
		&[
			download_of(1, "empty.bin"),
			download_of(2, "x.bin"),
			download_of(3, "y.bin"),
		],
		|_, _| {},
	)
	.await;

	assert_eq!(report.downloaded, 1);
	assert_eq!(report.halted, Some(HaltReason::RemoteUnavailable));
	assert_eq!(paths_of(&report.transient_failures), ["x.bin"]);
	assert!(report.failed_paths.is_empty(), "{:?}", report.failed_paths);
}

/// A failure the pass took for an outage stays one when the server answers after it, and when a
/// transfer in flight lands after it: what the pass knew as the failure came in decides it, and
/// nothing after that charges it to its path.
#[tokio::test(start_paused = true)]
async fn an_answer_after_the_pass_halted_charges_none_of_its_failures_to_their_paths() {
	let (report, _) = refused_pass(
		2,
		false,
		&[download_of(1, "a.bin"), download_of(2, "empty.bin")],
		|event, answers| {
			if matches!(event, SyncEvent::ActionFailed { .. }) {
				answers.note_answer_from("egest.filen.io");
			}
		},
	)
	.await;

	assert_eq!(report.halted, Some(HaltReason::RemoteUnavailable));
	assert_eq!(paths_of(&report.transient_failures), ["a.bin"]);
	assert!(report.failed_paths.is_empty(), "{:?}", report.failed_paths);
	assert_eq!(report.downloaded, 1);
}

/// Whether `failed` holds `action` back silently, without failing it.
fn holds_silently(failed: &FailedDirMoves, action: &SyncAction) -> bool {
	let mut report = SyncReport::default();
	let mut events = Vec::new();
	failed.skips(action, &mut report, &mut |event| events.push(event))
		&& report.failures.is_empty()
		&& events.is_empty()
}

/// A remote directory create that fails in an outage halts the pass, counts only spaced out, and
/// holds what is under it — the rest of its chunk, and the uploads after it — without failing any
/// of it: those are owed to the outage, not to their paths.
#[test]
fn a_create_that_fails_in_an_outage_holds_its_subtree_without_charging_it() {
	let chunk = [
		create_at("a", None),
		create_at("a/b", None),
		create_at("c", None),
	];
	let (_dir, mut plan) = staged_entries(&chunk);
	let (borrowed, hold) = (borrowed_with_pair(), UndrivenHold::new());
	let error = crate::Error::from(hold.runtime.block_on(status_error(503)));
	let landed = run_chunk(
		&borrowed,
		&hold,
		&[],
		&chunk,
		&mut plan,
		Some(all_failed(error, chunk.len())),
	);

	assert_eq!(landed.settled, 3);
	assert_eq!(landed.report.halted, Some(HaltReason::RemoteUnavailable));
	assert_eq!(paths_of(&landed.report.transient_failures), ["a", "c"]);
	assert!(
		landed.report.failed_paths.is_empty(),
		"{:?}",
		landed.report.failed_paths
	);
	assert_eq!(failures(&landed.events), 2);
	assert_eq!(landed.failed.held, ["a", "c"]);
	assert!(holds_silently(&landed.failed, &upload("a/b/f.txt")));
	assert!(!holds_silently(&landed.failed, &upload("d/f.txt")));
}

/// A request of creates the server turns away as a whole while it answers the client's other
/// requests is one failure, and no item's own: it halts nothing, each create it carried counts only
/// spaced out, and what is under them is held, not charged.
#[test]
fn a_create_request_turned_away_while_its_server_answers_counts_its_items_spaced_out() {
	let chunk = [
		create_at("a", None),
		create_at("a/b", None),
		create_at("c", None),
	];
	let (_dir, mut plan) = staged_entries(&chunk);
	let (borrowed, hold) = (borrowed_with_pair(), UndrivenHold::new());
	let error = crate::Error::from(hold.runtime.block_on(status_error(503)));
	let landed = run_chunk_with(
		&borrowed,
		&hold,
		&chunk,
		&mut plan,
		ChunkRun {
			answers: Some(all_failed(error, chunk.len())),
			answered_by: Some("127.0.0.1"),
			..ChunkRun::default()
		},
	);

	assert_eq!(landed.settled, 3);
	assert_eq!(landed.report.halted, None, "{:?}", landed.report.failures);
	assert_eq!(paths_of(&landed.report.transient_failures), ["a", "c"]);
	assert!(
		landed.report.failed_paths.is_empty(),
		"{:?}",
		landed.report.failed_paths
	);
	assert_eq!(failures(&landed.events), 2);
	assert_eq!(landed.failed.held, ["a", "c"]);
	assert!(holds_silently(&landed.failed, &upload("a/b/f.txt")));
}

/// A create its request carried alone, turned away while the server answers the client's other
/// requests, is its path's own failure: counted in full, halting nothing, and holding what is
/// under it.
#[test]
fn a_create_its_request_carried_alone_turned_away_while_its_server_answers_is_its_own() {
	let chunk = [create_at("a", None)];
	let (_dir, mut plan) = staged_entries(&chunk);
	let (borrowed, hold) = (borrowed_with_pair(), UndrivenHold::new());
	let error = crate::Error::from(hold.runtime.block_on(status_error(503)));
	let landed = run_chunk_with(
		&borrowed,
		&hold,
		&chunk,
		&mut plan,
		ChunkRun {
			answers: Some(all_failed(error, chunk.len())),
			answered_by: Some("127.0.0.1"),
			..ChunkRun::default()
		},
	);

	assert_eq!(landed.report.halted, None, "{:?}", landed.report.failures);
	assert_eq!(paths_of(&landed.report.failed_paths), ["a"]);
	assert!(landed.report.transient_failures.is_empty());
	assert_eq!(landed.failed.held, ["a"]);
}

/// An answer that came in while the chunk looked up its parents' links and shares shows nothing
/// about the request that creates, sent after them: that request failing with no answer during it
/// halts the pass.
#[test]
fn an_answer_while_the_chunk_looked_up_its_parents_shows_nothing_about_its_request() {
	let chunk = [create_at("a", None), create_at("c", None)];
	let (_dir, mut plan) = staged_entries(&chunk);
	let (borrowed, hold) = (borrowed_with_pair(), UndrivenHold::new());
	let error = crate::Error::from(hold.runtime.block_on(status_error(503)));
	let landed = run_chunk_with(
		&borrowed,
		&hold,
		&chunk,
		&mut plan,
		ChunkRun {
			answers: Some(all_failed(error, chunk.len())),
			answered_while_composing: Some("127.0.0.1"),
			..ChunkRun::default()
		},
	);

	assert_eq!(landed.report.halted, Some(HaltReason::RemoteUnavailable));
	assert_eq!(paths_of(&landed.report.transient_failures), ["a", "c"]);
	assert!(landed.report.failed_paths.is_empty());
}

/// A trash request the server turns away as a whole while it answers the client's other requests
/// is one failure: classified once, it halts nothing and counts each item it carried only spaced
/// out, however many it carried.
#[tokio::test]
async fn a_trash_request_turned_away_while_its_server_answers_counts_its_items_spaced_out() {
	let borrowed = borrowed_with_rows(&["a.txt", "b.txt", "c.txt"]);
	let chunk = [
		trash_at("a.txt", NodeKind::File, Uuid::from_u128(1), None),
		trash_at("b.txt", NodeKind::File, Uuid::from_u128(2), None),
		trash_at("c.txt", NodeKind::File, Uuid::from_u128(3), None),
	];
	let (_dir, plan) = staged_entries(&chunk);
	let error = crate::Error::from(status_error(503).await);
	let trashed = run_trashes_answered(
		&borrowed,
		&chunk,
		&plan,
		Some(all_failed(error, chunk.len())),
		Some("127.0.0.1"),
	)
	.await;

	assert_eq!(trashed.report.halted, None, "{:?}", trashed.report.failures);
	assert_eq!(
		paths_of(&trashed.report.transient_failures),
		["a.txt", "b.txt", "c.txt"]
	);
	assert!(trashed.report.failed_paths.is_empty());
	assert_eq!(failures(&trashed.events), 3);
}

/// Each item of a trash request that the server answered item by item is classified on its own:
/// one item's refusal is its path's, whatever the others got.
#[tokio::test]
async fn an_item_refused_inside_an_answered_request_is_its_own() {
	let borrowed = borrowed_with_rows(&["a.txt", "b.txt"]);
	let chunk = [
		trash_at("a.txt", NodeKind::File, Uuid::from_u128(1), None),
		trash_at("b.txt", NodeKind::File, Uuid::from_u128(2), None),
	];
	let (_dir, plan) = staged_entries(&chunk);
	let refused = crate::Error::from(status_error(503).await);
	let trashed = run_trashes_answered(
		&borrowed,
		&chunk,
		&plan,
		Some(vec![Err(refused), Ok(())]),
		Some("127.0.0.1"),
	)
	.await;

	assert_eq!(trashed.report.halted, None);
	assert_eq!(paths_of(&trashed.report.failed_paths), ["a.txt"]);
	assert!(trashed.report.transient_failures.is_empty());
	assert_eq!(trashed.report.remotely_trashed, 1);
}

/// What landed is recorded for the engine to end streaks by, but only where a success ends one:
/// the list stays as long as the paths with a streak, not as the pass.
#[test]
fn a_landing_is_recorded_only_where_it_ends_a_streak() {
	let (_dir, plan) = paged([upload("streaked.txt"), upload("clean.txt")]);
	let mut borrowed = Borrowed::new();
	borrowed.streaked.insert("streaked.txt");
	let ctx = borrowed.ctx(Uuid::from_u128(1), None);
	let mut report = SyncReport::default();
	note_written(&ctx, &plan, &upload("streaked.txt"), &mut report);
	note_written(&ctx, &plan, &upload("clean.txt"), &mut report);
	assert_eq!(report.landed, ["streaked.txt"]);
}

/// A halt is the pass's, not the server's: a transfer taken for its server's outage holds back
/// the remote actions after it on every server, here a trash bound for the gateway, which
/// answers. The trash is held, not failed and not counted, and the next pass plans it again.
#[tokio::test(start_paused = true)]
async fn a_transfer_taken_for_its_servers_outage_holds_the_other_servers_work_too() {
	let (report, events) = refused_pass(
		1,
		false,
		&[download_of(1, "x.bin"), trash("old.bin", NodeKind::File)],
		|event, answers| {
			if matches!(event, SyncEvent::ActionFailed { .. }) {
				answers.note_answer_from("gateway.filen.io");
			}
		},
	)
	.await;

	assert_eq!(report.halted, Some(HaltReason::RemoteUnavailable));
	assert_eq!(paths_of(&report.transient_failures), ["x.bin"]);
	assert!(report.failed_paths.is_empty(), "{:?}", report.failed_paths);
	assert_eq!(failures(&events), 1);
	assert_eq!(report.remotely_trashed, 0);
	assert_eq!(report.interrupted, 0);
}

/// A remote out of reach found while asking the server for a file the cache lacks halts the pass,
/// as it does anywhere else, and counts against no path.
#[tokio::test(start_paused = true)]
async fn a_remote_outage_met_asking_for_an_uncached_file_halts_the_pass() {
	let root = Uuid::from_u128(u128::MAX);
	let borrowed = Borrowed::with_client(unauth::test_support::offline_client());
	let (_dir, stage) = Stage::in_temp_dir();
	let mut writer = PlanWriter::new(stage).unwrap();
	writer
		.push(&PlannedEntry::bare(download_of(1, "a.bin")))
		.unwrap();
	let mut report = SyncReport::default();
	let mut events = Vec::new();
	apply(
		// No cache, so the download asks the server for its file.
		borrowed.ctx(root, None),
		writer.finish().unwrap(),
		&mut report,
		&mut |event| events.push(event),
	)
	.await;

	assert_eq!(report.halted, Some(HaltReason::RemoteUnavailable));
	assert_eq!(paths_of(&report.transient_failures), ["a.bin"]);
	assert!(report.failed_paths.is_empty(), "{:?}", report.failed_paths);
	assert_eq!(failures(&events), 1);
	assert!(
		report
			.failures
			.iter()
			.any(|failure| failure.rel_path == "a.bin"
				&& failure
					.to_string()
					.contains("download target missing from the snapshot")),
		"{:?}",
		report.failures
	);
}

/// What [`apply_serial`] of the remote move of `kind` from `a` to `b` left behind, of an item the
/// cache lacks, on a client whose servers cannot be reached.
async fn unreached_move(kind: NodeKind) -> (SyncReport, FailedDirMoves, FullSides) {
	let borrowed = Borrowed::with_client(unauth::test_support::offline_client());
	let ctx = borrowed.ctx(Uuid::from_u128(u128::MAX), None);
	let moved = RemoteNode {
		kind,
		..remote_node("b", None)
	};
	let action = SyncAction::MoveRemote {
		from_path: "a".to_string(),
		to_path: "b".to_string(),
		kind,
		remote_uuid: moved.remote_uuid,
	};
	let start = match kind {
		NodeKind::File => PassStart::bare(&action),
		NodeKind::Dir => PassStart::MoveRemoteDir {
			remote: Some(Box::new(moved)),
			parent_uuid: None,
		},
	};
	let (_dir, mut plan) = paged([]);
	let mut failed = FailedDirMoves::default();
	let full = FullSides::default();
	let mut report = SyncReport::default();
	apply_serial(
		&ctx,
		&PlannedEntry { action, start },
		&mut plan,
		&mut failed,
		Findings {
			full: &full,
			reach: &Reach::new(&borrowed.client),
		},
		&mut report,
		&mut |_| {},
	)
	.await;
	(report, failed, full)
}

/// A remote move that cannot ask the server for the item it moves fails as a remote out of reach
/// does: it halts the pass, holds the remote actions after it and counts only spaced out.
#[tokio::test(start_paused = true)]
async fn a_remote_outage_met_asking_for_an_uncached_move_source_halts_the_pass() {
	for kind in [NodeKind::File, NodeKind::Dir] {
		let (report, _, full) = unreached_move(kind).await;
		assert_eq!(report.halted, Some(HaltReason::RemoteUnavailable));
		assert_eq!(paths_of(&report.transient_failures), ["b"]);
		assert!(report.failed_paths.is_empty(), "{:?}", report.failed_paths);
		assert!(full.holds(&upload("later.txt")), "{kind:?}");
	}
}

/// What is under a directory whose move met that outage is held, not failed.
#[tokio::test(start_paused = true)]
async fn an_uncached_directory_move_that_meets_an_outage_holds_its_subtree() {
	let (_, failed, _) = unreached_move(NodeKind::Dir).await;
	assert!(holds_silently(&failed, &upload("b/x.txt")));
}

/// What one [`apply`] of a download per `(name, size)` in `files`, then a local deletion of
/// `old.txt`, left behind on a client whose servers cannot be reached, measuring the local volume
/// with `free_space`. Returns the report, the events and whether the pass found the local disk full.
async fn pass_with_room(
	free_space: Option<FreeSpace>,
	files: &[(&str, u64)],
) -> (SyncReport, Vec<SyncEvent>, bool) {
	let cache_dir = tempfile::tempdir().unwrap();
	let cache = cache_dir.path().join("cache.db");
	let root = Uuid::from_u128(u128::MAX);
	let borrowed = Borrowed::with_client(unauth::test_support::offline_client());
	let file_uuid = |n: usize| Uuid::from_u128(u128::try_from(n).unwrap() + 1);
	let mut state = CacheState::new_on_path(&cache, root);
	state
		.upsert_files(files.iter().enumerate().map(|(n, (name, size))| {
			let mut file = cacheable_file(file_uuid(n), root, name);
			file.size = *size;
			file.chunks_size = *size;
			file
		}))
		.unwrap();
	std::fs::write(borrowed.local.path().join("old.txt"), b"old").unwrap();
	let (_dir, stage) = Stage::in_temp_dir();
	let mut writer = PlanWriter::new(stage).unwrap();
	for (n, (name, _)) in files.iter().enumerate() {
		writer
			.push(&PlannedEntry::bare(SyncAction::DownloadFile {
				rel_path: (*name).to_string(),
				remote_uuid: file_uuid(n),
			}))
			.unwrap();
	}
	writer
		.push(&PlannedEntry::bare(delete_local("old.txt", NodeKind::File)))
		.unwrap();
	let mut report = SyncReport::default();
	let mut events = Vec::new();
	let local_full = apply(
		ApplyContext {
			free_space,
			..borrowed.ctx(root, Some(cache))
		},
		writer.finish().unwrap(),
		&mut report,
		&mut |event| events.push(event),
	)
	.await;
	assert_eq!(
		report.locally_deleted, 1,
		"the local deletion runs either way"
	);
	assert!(!borrowed.local.path().join("old.txt").exists());
	(report, events, local_full)
}

/// A retry after a full local disk that measures too little room starts no download: each is held
/// as the disk's own refusal would hold it — no failure, no streak — and the pass stays halted on a
/// full local disk, so a watch backs off again. The local deletion after them still runs.
#[tokio::test(start_paused = true)]
async fn a_retry_with_too_little_room_starts_no_download_and_stays_halted() {
	let (report, events, local_full) =
		pass_with_room(Some(|_| Ok(6)), &[("a.bin", 7), ("b.bin", 7)]).await;

	assert!(local_full);
	assert_eq!(report.halted, Some(HaltReason::LocalStorageFull));
	assert!(
		report.failures.is_empty(),
		"nothing was sent, so nothing failed: {:?}",
		report.failures
	);
	assert!(report.failed_paths.is_empty(), "{:?}", report.failed_paths);
	assert!(report.transient_failures.is_empty());
	assert_eq!(failures(&events), 0);
	assert_eq!(report.downloaded, 0);
	assert_eq!(report.interrupted, 0);
	assert_eq!(
		report.pass_failure().map(|failure| failure.error.kind()),
		Some(ErrorKind::IO)
	);
}

/// The downloads of a pass run concurrently, so they draw from one measurement together: of two
/// that each fit but not both, the first starts and the second is held.
#[tokio::test(start_paused = true)]
async fn concurrent_downloads_draw_from_one_measurement_together() {
	let (report, _, local_full) =
		pass_with_room(Some(|_| Ok(10)), &[("a.bin", 7), ("b.bin", 7)]).await;

	assert!(local_full);
	assert_eq!(report.halted, Some(HaltReason::LocalStorageFull));
	assert_eq!(
		paths_of(&report.transient_failures),
		["a.bin"],
		"only the download that fit was started, and the offline client failed it"
	);
}

/// Once the volume has room again, the retry starts its downloads: here they get as far as the
/// network, which the offline client fails, and nothing says the disk is full.
#[tokio::test(start_paused = true)]
async fn a_retry_with_room_starts_its_downloads() {
	let (report, _, local_full) =
		pass_with_room(Some(|_| Ok(14)), &[("a.bin", 7), ("b.bin", 7)]).await;

	assert!(!local_full);
	assert_eq!(report.halted, Some(HaltReason::RemoteUnavailable));
	let mut started = paths_of(&report.transient_failures);
	started.sort_unstable();
	assert_eq!(started, ["a.bin", "b.bin"]);
}

/// A measurement that fails leaves the retry starting its downloads, as it did before there was
/// one.
#[tokio::test(start_paused = true)]
async fn a_failed_measurement_starts_the_downloads() {
	let (report, _, local_full) = pass_with_room(
		Some(|_| Err(std::io::ErrorKind::PermissionDenied.into())),
		&[("a.bin", 7)],
	)
	.await;

	assert!(!local_full);
	assert_eq!(report.halted, Some(HaltReason::RemoteUnavailable));
	assert_eq!(paths_of(&report.transient_failures), ["a.bin"]);
}

/// A first attempt measures nothing: every download starts, however little room there is, and it
/// is the filesystem that says when the disk is full.
#[tokio::test(start_paused = true)]
async fn a_first_attempt_measures_nothing() {
	let (report, _, local_full) = pass_with_room(None, &[("a.bin", 7)]).await;

	assert!(!local_full);
	assert_eq!(report.halted, Some(HaltReason::RemoteUnavailable));
	assert_eq!(paths_of(&report.transient_failures), ["a.bin"]);
}

/// The volume holding a real directory has a size to read.
#[test]
fn the_free_space_of_a_real_volume_is_read() {
	let dir = tempfile::tempdir().unwrap();
	free_space(dir.path()).unwrap();
	assert!(free_space(&dir.path().join("missing")).is_err());
}

/// Every action an outage caught is the one problem of the pair, though its errors and events name
/// each; the same error is each item's own where the server was shown answering.
#[tokio::test]
async fn an_outage_is_one_problem_whatever_it_caught_and_an_answered_failure_is_each_items() {
	for (verdict, cause) in [
		(
			Verdict::Halts(HaltReason::RemoteUnavailable),
			SyncProblemCause::ServerUnreachable,
		),
		(Verdict::Own, SyncProblemCause::ServerError),
		(Verdict::Spaced, SyncProblemCause::ServerError),
	] {
		let mut report = SyncReport::default();
		let mut causes = Vec::new();
		for path in ["a", "b", "c"] {
			note_action_failed(
				&upload(path),
				&Arc::new(refused_error().await.into()),
				verdict,
				&FullSides::default(),
				&mut report,
				&mut |event| {
					if let SyncEvent::ActionFailed(failure) = event {
						causes.push(failure.cause);
					}
				},
			);
		}
		assert_eq!(causes, [cause; 3]);
		let failed: Vec<_> = report
			.failed_paths
			.iter()
			.chain(&report.transient_failures)
			.collect();
		assert_eq!(failed.len(), 3);
		assert!(failed.iter().all(|failed| failed.cause == cause));
		let of_paths = failed
			.iter()
			.filter(|failed| failed.problem.is_some())
			.count();
		let of_pair: Vec<_> = report.pair_wide.iter().map(|wide| wide.cause).collect();
		if verdict == Verdict::Halts(HaltReason::RemoteUnavailable) {
			assert_eq!((of_paths, of_pair), (0, vec![cause]));
		} else {
			assert_eq!((of_paths, of_pair), (3, vec![]));
		}
	}
}

/// A failure that counts only spaced out may not have counted.
#[test]
fn a_spaced_failure_is_no_more_attempts_than_its_path_has_on_record() {
	for (on_record, own, spaced) in [(0, 1, 1), (1, 2, 1), (2, 3, 2)] {
		for (verdict, attempts) in [(Verdict::Own, own), (Verdict::Spaced, spaced)] {
			let streak = PathFailure {
				attempts: on_record,
				last_error: "no".to_string(),
				last_failure_at: 0,
				cause: SyncProblemCause::ServerError,
				mismatched: None,
			};
			let mut report = SyncReport {
				streaks: [("a".to_string(), (&streak).into())].into(),
				..SyncReport::default()
			};
			let error = Arc::new(crate::Error::custom(crate::ErrorKind::Internal, "no"));
			let action = upload("a");
			let cause = report.cause_of(&action, &error, verdict);
			let failure = SyncFailure::of_action(&action, cause.shown, &error);
			note_failure(&mut report, &action, failure, verdict, cause.recorded);
			let problems: Vec<_> = report
				.failed_paths
				.iter()
				.chain(&report.transient_failures)
				.map(|failed| failed.problem)
				.collect();
			let expected = ActionProblem::new(&action, cause.shown).after(attempts - 1);
			assert_eq!(problems, [Some(expected)], "{verdict:?} after {on_record}");
		}
	}
}

/// A database that fails under one action fails under the next, and is the pair's problem.
#[test]
fn a_record_that_could_not_be_written_is_a_problem_of_the_pair() {
	for (code, cause) in [
		(rusqlite::ffi::SQLITE_BUSY, SyncProblemCause::Internal),
		(rusqlite::ffi::SQLITE_FULL, SyncProblemCause::DeviceFull),
	] {
		let mut report = SyncReport::default();
		for path in ["a", "b"] {
			let error = db_err(rusqlite::Error::SqliteFailure(
				rusqlite::ffi::Error::new(code),
				None,
			));
			note_failure_unshown(&mut report, path, error);
		}
		assert_eq!(report.failures.len(), 2);
		let of_pair: Vec<_> = report.pair_wide.iter().map(|wide| wide.cause).collect();
		assert_eq!(of_pair, [cause]);
		assert!(
			report
				.failed_paths
				.iter()
				.all(|failed| failed.problem.is_none())
		);
	}
}

/// What a newer version of the file made moot is no problem, and neither is the drive lock's failure
/// any path's.
#[test]
fn a_superseded_action_is_no_problem_and_a_lock_not_taken_is_the_pairs() {
	let mut report = SyncReport::default();
	let superseded = Arc::new(crate::Error::from(
		filen_types::error::ResponseError::ApiError {
			message: None,
			code: Some("file_is_versioned".to_string()),
		},
	));
	note_action_failed(
		&upload("a"),
		&superseded,
		Verdict::Own,
		&FullSides::default(),
		&mut report,
		&mut |_| {},
	);
	assert_eq!(report.failed_paths.len(), 1);
	assert_eq!(report.failed_paths[0].problem, None);
	assert!(report.pair_wide.is_empty());
	assert!(report.failures.is_empty(), "{:?}", report.failures);

	note_lock_failure(
		&mut report,
		1,
		&Arc::new(crate::Error::custom(
			ErrorKind::RetryFailed,
			"held elsewhere",
		)),
		&mut |_| {},
	);
	let [
		PairWide {
			cause: SyncProblemCause::DriveBusy,
			detail: PairDetail::Failure(detail),
		},
	] = report.pair_wide.as_slice()
	else {
		panic!("{:?}", report.pair_wide);
	};
	assert_eq!(detail.to_string(), report.failures[0].to_string());
	assert!(Arc::ptr_eq(&detail.error, &report.failures[0].error));
}

/// A file that changed under its transfer keeps changing once it did three times running, which the
/// streak remembers: any other failure on the way is none of them.
#[test]
fn a_file_that_changed_three_times_running_keeps_changing() {
	let changed = || {
		Arc::new(crate::Error::custom(
			ErrorKind::FileChangedDuringSync,
			"changed",
		))
	};
	let other = || Arc::new(crate::Error::custom(ErrorKind::Internal, "other"));
	for (errors, shown) in [
		(
			vec![changed(), changed(), changed(), changed()],
			[false, false, true, true],
		),
		(
			vec![other(), other(), changed(), changed()],
			[false, false, false, false],
		),
		(
			vec![changed(), other(), changed(), changed()],
			[false, false, false, false],
		),
	] {
		let mut streak: Option<PathFailure> = None;
		for (error, keeps_changing) in errors.iter().zip(shown) {
			let mut report = SyncReport {
				streaks: streak
					.iter()
					.map(|streak| ("a".to_string(), streak.into()))
					.collect(),
				..SyncReport::default()
			};
			let mut seen = None;
			note_action_failed(
				&upload("a"),
				error,
				Verdict::Own,
				&FullSides::default(),
				&mut report,
				&mut |event| {
					if let SyncEvent::ActionFailed(failure) = event {
						seen = Some(failure.cause);
					}
				},
			);
			let cause = if keeps_changing {
				SyncProblemCause::FileChanging
			} else {
				SyncProblemCause::Unknown
			};
			assert_eq!(seen, Some(cause), "{errors:?}");
			let [failed] = report.failed_paths.as_slice() else {
				panic!("{:?}", report.failed_paths);
			};
			let failures = streak.as_ref().map_or(0, |streak| streak.attempts);
			assert_eq!(
				failed.problem,
				Some(ActionProblem::new(&upload("a"), cause).after(failures))
			);
			streak = Some(PathFailure {
				attempts: streak.map_or(0, |streak| streak.attempts) + 1,
				last_error: failed.error.to_string(),
				last_failure_at: 0,
				cause: failed.cause,
				mismatched: None,
			});
		}
	}
}

/// [`Borrowed`], on a client whose every request fails without leaving the machine.
#[cfg(windows)]
fn borrowed_offline() -> Borrowed {
	Borrowed::with_client(unauth::test_support::offline_client())
}

/// What a pass over `borrowed`'s tree that carries out `action` alone reports.
#[cfg(windows)]
async fn applied_alone(borrowed: &Borrowed, action: SyncAction) -> SyncReport {
	let (_dir, stage) = Stage::in_temp_dir();
	let mut writer = PlanWriter::new(stage).unwrap();
	writer.push(&PlannedEntry::bare(action)).unwrap();
	let mut report = SyncReport::default();
	apply(
		borrowed.ctx(Uuid::from_u128(1), None),
		writer.finish().unwrap(),
		&mut report,
		&mut |_| {},
	)
	.await;
	report
}

/// The one path `report` failed, with its cause and the OS error code in its error's chain.
#[cfg(windows)]
fn failed_alone(report: &SyncReport) -> (&str, SyncProblemCause, Option<i32>) {
	let [failed] = report.failed_paths.as_slice() else {
		panic!("{:?}", report.failed_paths);
	};
	(
		failed.rel_path.as_str(),
		failed.cause,
		os_code(&failed.error),
	)
}

/// The OS error code of the IO error in `error`'s chain.
#[cfg(windows)]
fn os_code(error: &crate::Error) -> Option<i32> {
	links(error).find_map(|link| link.downcast_ref::<std::io::Error>()?.raw_os_error())
}

/// Run `icacls` on `path` with `args`, as a user changing its permissions would.
#[cfg(windows)]
fn icacls(path: &Path, args: &[&str]) {
	let status = std::process::Command::new("icacls")
		.arg(path)
		.args(args)
		.stdout(std::process::Stdio::null())
		.status()
		.unwrap();
	assert!(status.success(), "icacls {} {args:?}", path.display());
}

/// Denies Everyone `right` on a path while it lives, so a failing test still leaves a temp
/// directory it can delete.
#[cfg(windows)]
struct Denied<'a>(&'a Path);

#[cfg(windows)]
impl<'a> Denied<'a> {
	fn new(path: &'a Path, right: &str) -> Self {
		icacls(path, &["/deny", &format!("*S-1-1-0:({right})")]);
		Self(path)
	}
}

#[cfg(windows)]
impl Drop for Denied<'_> {
	fn drop(&mut self) {
		// Not `icacls`, whose assertion would abort a test already panicking.
		let removed = std::process::Command::new("icacls")
			.arg(self.0)
			.args(["/remove:d", "*S-1-1-0"])
			.stdout(std::process::Stdio::null())
			.status();
		if !removed.as_ref().is_ok_and(|status| status.success()) {
			eprintln!("the deny rule on {} is left: {removed:?}", self.0.display());
		}
	}
}

/// An upload opens its file before it sends anything: one another program holds open without
/// sharing it fails there (`ERROR_SHARING_VIOLATION`), as in use.
#[cfg(windows)]
#[tokio::test]
async fn an_upload_of_a_file_another_program_holds_is_held_up_by_it() {
	let borrowed = borrowed_offline();
	let root = Uuid::from_u128(1);
	let ctx = borrowed.ctx(root, None);
	let path = borrowed.local.path().join("held.txt");
	std::fs::write(&path, b"new").unwrap();
	let held = std::fs::OpenOptions::new()
		.read(true)
		.share_mode(0)
		.open(&path)
		.unwrap();
	let entry = PlannedEntry {
		action: upload("held.txt"),
		start: PassStart::Upload {
			local: Some(Box::new(local_node("held.txt", 1_000, None))),
			remote: None,
			base: None,
			parent_uuid: Some(root),
		},
	};
	let (progress, _events) = tokio::sync::mpsc::unbounded_channel();

	let Err(error) = apply_transfer(
		&ctx,
		&entry,
		TransferTarget {
			file: None,
			parent: Some(root),
		},
		&progress,
		(&PassWaits::new(), None),
		&mut None,
	)
	.await
	else {
		panic!("the offline client uploaded a file another program holds");
	};
	drop(held);

	assert_eq!(os_code(&error), Some(32), "{error}");
	assert_eq!(
		problem::of_action(&error, &entry.action, None),
		SyncProblemCause::FileInUse
	);
}

/// A program that holds a file open without letting others delete it (as an editor does) keeps
/// it from being moved into the bin: in use, not refused.
#[cfg(windows)]
#[tokio::test]
async fn a_local_deletion_of_a_file_another_program_holds_waits_for_it() {
	let borrowed = borrowed_offline();
	let path = borrowed.local.path().join("held.txt");
	std::fs::write(&path, b"x").unwrap();
	let held = std::fs::OpenOptions::new()
		.read(true)
		.share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
		.open(&path)
		.unwrap();

	let report = applied_alone(&borrowed, delete_local("held.txt", NodeKind::File)).await;
	drop(held);

	assert_eq!(
		failed_alone(&report),
		("held.txt", SyncProblemCause::FileInUse, Some(32))
	);
	assert!(path.exists());
}

/// A local move of a file another program holds open without letting others delete it fails the
/// same way.
#[cfg(windows)]
#[tokio::test]
async fn a_local_move_of_a_file_another_program_holds_waits_for_it() {
	let borrowed = borrowed_offline();
	let path = borrowed.local.path().join("a.txt");
	std::fs::write(&path, b"x").unwrap();
	let held = std::fs::OpenOptions::new()
		.read(true)
		.share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
		.open(&path)
		.unwrap();

	let report = applied_alone(
		&borrowed,
		SyncAction::MoveLocal {
			from_path: "a.txt".to_string(),
			to_path: "b.txt".to_string(),
			kind: NodeKind::File,
		},
	)
	.await;
	drop(held);

	let (_, cause, code) = failed_alone(&report);
	assert_eq!((cause, code), (SyncProblemCause::FileInUse, Some(32)));
	assert!(path.exists());
}

/// Windows refuses to move a directory while a file in it is open, however freely the file is
/// shared, and says so as a denial (`ERROR_ACCESS_DENIED`): refused, which names that code
/// whether it comes from permissions or, as here, from a file in use.
#[cfg(windows)]
#[tokio::test]
async fn a_local_deletion_of_a_directory_with_a_file_open_inside_is_refused() {
	let borrowed = borrowed_offline();
	let dir = borrowed.local.path().join("d");
	std::fs::create_dir(&dir).unwrap();
	std::fs::write(dir.join("a.txt"), b"x").unwrap();
	let open = std::fs::File::open(dir.join("a.txt")).unwrap();

	let report = applied_alone(&borrowed, delete_local("d", NodeKind::Dir)).await;
	drop(open);

	assert_eq!(
		failed_alone(&report),
		("d", SyncProblemCause::WriteRefused, Some(5))
	);
	assert!(dir.join("a.txt").exists());
}

/// A file whose permissions forbid deleting it, in a directory whose permissions forbid deleting
/// what is in it, cannot be moved into the bin.
#[cfg(windows)]
#[tokio::test]
async fn a_local_deletion_the_permissions_forbid_is_refused() {
	let borrowed = borrowed_offline();
	let dir = borrowed.local.path().join("d");
	std::fs::create_dir(&dir).unwrap();
	let path = dir.join("a.txt");
	std::fs::write(&path, b"x").unwrap();
	// Everyone, the owner included.
	let dir_denied = Denied::new(&dir, "DC");
	let file_denied = Denied::new(&path, "DE");

	let report = applied_alone(&borrowed, delete_local("d/a.txt", NodeKind::File)).await;
	drop((file_denied, dir_denied));

	assert_eq!(
		failed_alone(&report),
		("d/a.txt", SyncProblemCause::WriteRefused, Some(5))
	);
	assert!(path.exists());
}

/// The read-only attribute does not keep a file out of the bin: a deletion moves it, which the
/// attribute allows.
#[cfg(windows)]
#[tokio::test]
async fn a_read_only_file_is_still_moved_into_the_bin() {
	let borrowed = borrowed_offline();
	let path = borrowed.local.path().join("a.txt");
	std::fs::write(&path, b"x").unwrap();
	let mut read_only = std::fs::metadata(&path).unwrap().permissions();
	read_only.set_readonly(true);
	std::fs::set_permissions(&path, read_only).unwrap();

	let report = applied_alone(&borrowed, delete_local("a.txt", NodeKind::File)).await;

	assert!(report.failed_paths.is_empty(), "{:?}", report.failed_paths);
	assert_eq!(report.locally_deleted, 1);
	assert!(bucket(borrowed.local.path(), day()).join("a.txt").exists());
}

/// What a download that landed does last, renaming its temp file onto `target`, as it fails. Only
/// a copy the pair's baseline vouches for is replaced this way: the engine first moves any other
/// into the bin, which a held file refuses as a deletion does (`ERROR_SHARING_VIOLATION`).
#[cfg(windows)]
async fn download_landing_on(target: &Path) -> crate::Error {
	let (guard, file) = TmpFileGuard::create_beside(target, "landing.filendl")
		.await
		.unwrap();
	drop(file);
	let landed = guard.commit(target).await;
	crate::Error::from(landed.expect_err("the download replaced its target"))
}

/// A download replaces the copy at its path only once it has landed, by a rename: a read-only copy
/// refuses that (`ERROR_ACCESS_DENIED`).
#[cfg(windows)]
#[tokio::test]
async fn a_download_onto_a_read_only_file_is_refused() {
	let dir = tempfile::tempdir().unwrap();
	let target = dir.path().join("a.txt");
	std::fs::write(&target, b"old").unwrap();
	let mut read_only = std::fs::metadata(&target).unwrap().permissions();
	read_only.set_readonly(true);
	std::fs::set_permissions(&target, read_only).unwrap();

	let error = download_landing_on(&target).await;

	assert_eq!(os_code(&error), Some(5), "{error}");
	assert_eq!(
		problem::of_action(&error, &download("a.txt"), None),
		SyncProblemCause::WriteRefused
	);
	assert_eq!(std::fs::read(&target).unwrap(), b"old");
}

/// A copy another program holds open without letting others delete it cannot be replaced either,
/// and Windows says so as a denial (`ERROR_ACCESS_DENIED`) where a move or deletion of the same
/// file is a sharing violation: refused. A copy the baseline cannot vouch for is moved into the bin
/// first instead (see [`download_landing_on`]).
#[cfg(windows)]
#[tokio::test]
async fn a_download_onto_a_file_another_program_holds_is_refused() {
	let dir = tempfile::tempdir().unwrap();
	let target = dir.path().join("a.txt");
	std::fs::write(&target, b"old").unwrap();
	let held = std::fs::OpenOptions::new()
		.read(true)
		.share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
		.open(&target)
		.unwrap();

	let error = download_landing_on(&target).await;
	drop(held);

	assert_eq!(os_code(&error), Some(5), "{error}");
	assert_eq!(
		problem::of_action(&error, &download("a.txt"), None),
		SyncProblemCause::WriteRefused
	);
	assert_eq!(std::fs::read(&target).unwrap(), b"old");
}

/// A failure is recorded once, with its error: its entry in the report, its path's record, what it
/// stopped the pass at and the problem of the pair it is all hold the one error the action failed
/// with.
#[test]
fn the_records_of_one_failure_share_its_error() {
	let error = Arc::new(db_err(rusqlite::Error::SqliteFailure(
		rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_FULL),
		None,
	)));
	let mut report = SyncReport::default();
	note_action_failed(
		&upload("a"),
		&error,
		Verdict::Own,
		&FullSides::default(),
		&mut report,
		&mut |_| {},
	);
	let [reported] = report.failures.as_slice() else {
		panic!("{:?}", report.failures);
	};
	assert!(Arc::ptr_eq(&reported.error, &error));
	assert_eq!(
		(reported.rel_path.as_str(), reported.step, reported.cause),
		("a", SyncFailureStep::Upload, SyncProblemCause::DeviceFull)
	);
	let [failed] = report.failed_paths.as_slice() else {
		panic!("{:?}", report.failed_paths);
	};
	assert!(Arc::ptr_eq(&failed.error, &error));
	let Some(StoreFailure::RecordNotWritten(stopped)) = &report.store_failed else {
		panic!("{:?}", report.store_failed);
	};
	let Some(FailureLine::RecordNotWritten { error: held, .. }) =
		stopped.error.downcast_ref::<FailureLine>()
	else {
		panic!("{stopped:?}");
	};
	assert!(Arc::ptr_eq(held, &error));
	let [
		PairWide {
			cause: SyncProblemCause::DeviceFull,
			detail: PairDetail::Error(detail),
		},
	] = report.pair_wide.as_slice()
	else {
		panic!("{:?}", report.pair_wide);
	};
	assert!(Arc::ptr_eq(detail, &error));
}
