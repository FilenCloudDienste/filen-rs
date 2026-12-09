//! Sync control & lifecycle tests for the two-way sync engine.
//!
//! These cover the operational control plane — adding pairs, running many independent pairs,
//! overlapping/nested roots, baseline persistence across an engine re-open, detecting changes
//! made while the engine was down, and watch-mode lifecycle — rather than the per-file diff logic.
//!
//! The PUBLIC engine surface is intentionally small: `open`, `prepare_pair` / `confirm_pair`
//! (idempotent for the same `(local, remote, mode)`, refused for overlapping roots), `remove_pair`,
//! `reconfigure_pair`, `sync_once`, `sync_once_observed`, `watch`, `watch_observed`, `watch_with`,
//! and `pause_pair` / `resume_pair` / `is_paused`. There is no public root reconfigure, clean-stop,
//! or baseline-corruption seam. Every plan item that depends on one of those — and every fault-
//! injection item (mid-pass stop, crash, corrupted baseline) — is written as an `#[ignore]` stub
//! that records its plan, because faking it would assert nothing real.
use std::borrow::Cow;
use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use filen_macros::shared_test_runtime;
use filen_sdk_rs::ErrorKind;
use filen_sdk_rs::auth::http::ClientConfig;
use filen_sdk_rs::auth::unauth::UnauthClient;
use filen_sdk_rs::cache::open_sqlite;
use filen_sdk_rs::consts::{CHUNK_SIZE, CHUNK_SIZE_U64};
use filen_sdk_rs::crypto::shared::MetaCrypter;
use filen_sdk_rs::fs::categories::{DirType, Normal};
use filen_sdk_rs::fs::file::traits::HasFileInfo;
use filen_sdk_rs::fs::{HasName, HasParent, HasUUID};
use filen_sdk_rs::io::client_impl::IoSharedClientExt;
use filen_sdk_rs::sync_engine::{
	Backlog, CONFIRM_TENURE, IgnoreLevel, IgnoredPath, PairParams, PairPreparation, PauseMode,
	PauseOptions, SyncEngine, SyncEvent, SyncMode, SyncProblemCause, TransferDirection,
	WatchConfig, WatchState,
};
use filen_types::crypto::EncryptedString;
use filen_types::fs::ParentUuid;
use uuid::Uuid;

use crate::harness::*;
use crate::helpers::*;

// ---------------------------------------------------------------------------
// Local helpers (public-API only)
// ---------------------------------------------------------------------------

/// Open a fresh remote subfolder + derived cache + a fresh local dir, with the empty remote already
/// converged into the cache. Returns the resources, cache, remote uuid, and local path so a test
/// can drive its OWN engine(s) (e.g. to re-open on a stable db path, or run multiple pairs).
async fn raw_setup(
	tag: &str,
) -> (
	test_utils::TestResources,
	TestCache,
	Uuid,
	std::path::PathBuf,
) {
	let resources = test_utils::RESOURCES.get_resources().await;
	let base = Arc::clone(&resources.client);
	raw_setup_on(resources, &base, tag).await
}

/// [`raw_setup`] on `resources` that already exist, with the cache's client derived from `base`
/// instead of the resources' own client, for a test that needs a client config of its own.
async fn raw_setup_on(
	resources: test_utils::TestResources,
	base: &Arc<filen_sdk_rs::auth::Client>,
	tag: &str,
) -> (
	test_utils::TestResources,
	TestCache,
	Uuid,
	std::path::PathBuf,
) {
	let remote: Uuid = resources.dir.uuid();
	let cache = TestCache::new(base, remote).await;
	settle_cache(&cache, remote, CACHE_CONVERGE_TIMEOUT).await;
	let local = fresh_local_dir(tag);
	(resources, cache, remote, local)
}

/// List (dirs, files) directly under the resources' remote root (ground truth via the client).
async fn list_remote(
	resources: &test_utils::TestResources,
) -> (
	Vec<filen_sdk_rs::fs::dir::RemoteDirectory>,
	Vec<filen_sdk_rs::fs::file::RemoteFile>,
) {
	list_dir(&resources.client, &resources.dir).await
}

/// Upload `data` as `name` directly under `parent` and wait until `cache` observes it, so a pass
/// run afterwards reconciles against a remote view that already contains it.
async fn seed_remote_file(cache: &TestCache, parent: Uuid, name: &str, data: &[u8]) -> Uuid {
	let file = upload_to(&cache.client, parent, name, data).await;
	assert!(
		poll_for_item(cache.db_path(), file.uuid(), CACHE_CONVERGE_TIMEOUT).await,
		"cache never observed the seeded remote file {name}"
	);
	file.uuid()
}

fn has_file(files: &[filen_sdk_rs::fs::file::RemoteFile], name: &str) -> bool {
	files.iter().any(|f| f.name() == Some(name))
}

/// A watch observer that just records every event, plus the count of completed passes — enough to
/// assert that a paused loop is idling rather than working.
type EventLog = Arc<Mutex<Vec<SyncEvent>>>;

fn recording_observer(log: EventLog) -> Box<dyn FnMut(SyncEvent) + Send + 'static> {
	Box::new(move |event| log.lock().unwrap().push(event))
}

fn passes(log: &EventLog) -> usize {
	log.lock()
		.unwrap()
		.iter()
		.filter(|e| matches!(e, SyncEvent::PassCompleted { .. }))
		.count()
}

/// How many uploads a pass has reported so far — the tick of the action loop, which is what a
/// suspended pass must stop producing.
fn uploads(log: &EventLog) -> usize {
	log.lock()
		.unwrap()
		.iter()
		.filter(|e| matches!(e, SyncEvent::Uploading { .. }))
		.count()
}

/// Wait until the pass has reported its first upload, so a pause issued next lands with the action
/// loop provably INSIDE its transfers — not still scanning, listing or queueing on the drive lock,
/// where a pause reaches nothing that is running. With far more files than the client's transfer
/// concurrency, one completed upload means a full set of them is in flight behind it.
async fn wait_for_first_upload(log: &EventLog) {
	let deadline = std::time::Instant::now() + Duration::from_secs(180);
	while uploads(log) == 0 {
		assert!(
			std::time::Instant::now() < deadline,
			"the pass never got as far as uploading"
		);
		tokio::time::sleep(Duration::from_millis(50)).await;
	}
}

/// How many uploads have reported bytes but not finished yet: transfers known to be running. An
/// upload of a non-empty file reports its bytes once they land and its `Uploading` once it is done,
/// so this counts each one from its first `Progress` to its `Uploading`, or to its `ActionFailed`:
/// a failed upload is over too, and the pass's report names it.
fn unfinished_uploads(log: &EventLog) -> usize {
	let log = log.lock().unwrap();
	let mut running = HashSet::new();
	for event in log.iter() {
		match event {
			SyncEvent::Progress {
				rel_path,
				direction: TransferDirection::Upload,
				..
			} => {
				running.insert(rel_path);
			}
			SyncEvent::Uploading { rel_path } => {
				running.remove(rel_path);
			}
			SyncEvent::ActionFailed(failure) => {
				running.remove(&failure.rel_path);
			}
			_ => {}
		}
	}
	running.len()
}

/// Wait for the transfers a suspension let run on to finish, and return how many uploads the pass
/// has reported by then. How long they take is the server's business: it answers their
/// `upload/done` calls one at a time, so a full window of them lands over several seconds. Drained
/// is no upload that reported bytes still unfinished, and the count then unchanged for `quiet`,
/// which only has to cover a transfer that had started but not yet moved its bytes.
async fn wait_for_drain(log: &EventLog, quiet: Duration) -> usize {
	let deadline = std::time::Instant::now() + Duration::from_secs(60);
	let mut count = uploads(log);
	let mut since = std::time::Instant::now();
	loop {
		tokio::time::sleep(Duration::from_millis(250)).await;
		let now = uploads(log);
		if now != count || unfinished_uploads(log) > 0 {
			count = now;
			since = std::time::Instant::now();
		} else if since.elapsed() >= quiet {
			return count;
		}
		assert!(
			std::time::Instant::now() < deadline,
			"the transfers running when the pass was suspended never finished: {count} uploads"
		);
	}
}

// ===========================================================================
// CONTROL-04 — add a second pair while another is mid-operation; both converge
// independently (one-shot variant: two disjoint pairs on one engine).
// ===========================================================================

#[shared_test_runtime]
async fn control_04_add_second_pair_disjoint_both_converge() {
	// P1: localA -> remoteA (push). P2: localB <- remoteB (pull). Disjoint roots, one engine.
	let resources = test_utils::RESOURCES.get_resources().await;
	let root: Uuid = resources.dir.uuid();
	let cache = TestCache::new(&resources.client, root).await;
	settle_cache(&cache, root, CACHE_CONVERGE_TIMEOUT).await;

	// A subfolder per pair, inside the same converged cache subtree. They must be SIBLINGS: a pair
	// rooted at the shared root would contain the other's folder, which a registration refuses (and
	// which would have P1 mirror the absence of P2's items).
	let root_dt = DirType::<Normal>::Dir(std::borrow::Cow::Borrowed(&resources.dir));
	let sub_a = cache
		.client
		.create_dir(&root_dt, "p1_remote")
		.await
		.unwrap();
	let sub_b = cache
		.client
		.create_dir(&root_dt, "p2_remote")
		.await
		.unwrap();
	let remote_a: Uuid = sub_a.uuid();
	let remote_b: Uuid = sub_b.uuid();
	// Seed a pending remote file for P2.
	let b_builder = cache
		.client
		.make_file_builder("pulled.txt", sub_b.uuid())
		.unwrap();
	let b_file = cache
		.client
		.upload_file(b_builder, b"from remote b")
		.await
		.unwrap();
	assert!(
		poll_for_item(cache.db_path(), b_file.uuid(), CACHE_CONVERGE_TIMEOUT).await,
		"cache never observed P2's remote file"
	);

	let local_a = fresh_local_dir("c04a");
	let local_b = fresh_local_dir("c04b");
	write_file(&local_a, "pushed.txt", b"from local a");

	let engine = SyncEngine::open(cache.client.clone(), temp_cache_path())
		.await
		.unwrap();
	let pair1 = prepare_and_confirm(&engine, local_a.clone(), remote_a, SyncMode::LocalToRemote)
		.await
		.unwrap();
	let pair2 = prepare_and_confirm(&engine, local_b.clone(), remote_b, SyncMode::RemoteToLocal)
		.await
		.unwrap();
	assert_ne!(pair1, pair2, "disjoint pairs must get distinct ids");

	let (r1, r2) = tokio::join!(engine.sync_once(pair1), engine.sync_once(pair2));
	let r1 = r1.unwrap();
	let r2 = r2.unwrap();
	assert!(r1.failures.is_empty(), "P1 errors: {r1:?}");
	assert!(r2.failures.is_empty(), "P2 errors: {r2:?}");

	// P1 uploaded its own file and NOT P2's; P2 downloaded its own and NOT P1's.
	assert_eq!(
		r1.uploaded, 1,
		"P1 should upload exactly its own file: {r1:?}"
	);
	assert_eq!(r1.downloaded, 0, "P1 (push) downloads nothing: {r1:?}");
	assert_eq!(
		r2.downloaded, 1,
		"P2 should download exactly its own file: {r2:?}"
	);
	assert_eq!(r2.uploaded, 0, "P2 (pull) uploads nothing: {r2:?}");

	// P2's file landed locally byte-exact; neither pair's content leaked into the other's root.
	assert!(
		read_eq(&local_b, "pulled.txt", b"from remote b"),
		"P2 pull missing/wrong"
	);
	assert!(
		!local_b.join("pushed.txt").exists(),
		"P1's file leaked into P2's root"
	);
	assert!(
		!local_a.join("pulled.txt").exists(),
		"P2's file leaked into P1's root"
	);

	std::fs::remove_dir_all(&local_a).ok();
	std::fs::remove_dir_all(&local_b).ok();
}

// ===========================================================================
// The device-wide user ignore patterns apply from the next pass, and clearing them lets what they
// hid sync.
// ===========================================================================

#[shared_test_runtime]
async fn control_user_ignore_applies_from_the_next_pass() {
	let (resources, cache, remote, local) = raw_setup("c_user_ignore").await;
	write_file(&local, "a.psd", b"layers");
	write_file(&local, "b.txt", b"text");

	let engine = SyncEngine::open(cache.client.clone(), temp_cache_path())
		.await
		.unwrap();
	let pair = prepare_and_confirm(&engine, local.clone(), remote, SyncMode::LocalToRemote)
		.await
		.unwrap();
	// Upper case on purpose: the patterns match case-insensitively.
	engine.set_user_ignore("*.PSD").await.unwrap();

	let first = engine.sync_once(pair).await.unwrap();
	assert!(first.failures.is_empty(), "first pass errors: {first:?}");
	assert_eq!(first.uploaded, 1, "only b.txt may upload: {first:?}");
	assert_eq!(
		first.ignored,
		vec![IgnoredPath {
			rel_path: "a.psd".to_owned(),
			level: IgnoreLevel::User,
			// The line as it was written, not the folded text that matched.
			pattern: "*.PSD".to_owned(),
			tracked: false,
		}]
	);
	let (_, files) = list_remote(&resources).await;
	assert!(has_file(&files, "b.txt"), "b.txt never uploaded");
	assert!(
		!has_file(&files, "a.psd"),
		"a user-ignored file was uploaded"
	);

	engine.set_user_ignore("").await.unwrap();
	let second = engine.sync_once(pair).await.unwrap();
	assert!(second.failures.is_empty(), "second pass errors: {second:?}");
	assert_eq!(
		second.uploaded, 1,
		"clearing the patterns must upload a.psd, and only it: {second:?}"
	);
	assert!(second.ignored.is_empty(), "{second:?}");
	let (_, files) = list_remote(&resources).await;
	assert!(has_file(&files, "a.psd"), "a.psd never uploaded");

	std::fs::remove_dir_all(&local).ok();
}

// ===========================================================================
// CONTROL-07 — multiple independent disjoint pairs in one invocation, no
// cross-contamination.
// ===========================================================================

#[shared_test_runtime]
async fn control_07_three_disjoint_pairs_no_cross_contamination() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let root: Uuid = resources.dir.uuid();
	let cache = TestCache::new(&resources.client, root).await;
	settle_cache(&cache, root, CACHE_CONVERGE_TIMEOUT).await;

	let root_dt = DirType::<Normal>::Dir(std::borrow::Cow::Borrowed(&resources.dir));
	let r1 = cache.client.create_dir(&root_dt, "p1").await.unwrap();
	let r2 = cache.client.create_dir(&root_dt, "p2").await.unwrap();
	let r3 = cache.client.create_dir(&root_dt, "p3").await.unwrap();

	// P2 gets a pending remote create (it's the pull pair).
	let p2b = cache.client.make_file_builder("r2.txt", r2.uuid()).unwrap();
	let p2f = cache.client.upload_file(p2b, b"p2 remote").await.unwrap();
	cache.cache_sees(p2f.uuid()).await;

	let local1 = fresh_local_dir("c07p1"); // local create
	let local2 = fresh_local_dir("c07p2"); // remote create -> pull
	let local3 = fresh_local_dir("c07p3"); // two-way, nothing staged
	write_file(&local1, "l1.txt", b"p1 local");

	let engine = SyncEngine::open(cache.client.clone(), temp_cache_path())
		.await
		.unwrap();
	let pair1 = prepare_and_confirm(&engine, local1.clone(), r1.uuid(), SyncMode::LocalToRemote)
		.await
		.unwrap();
	let pair2 = prepare_and_confirm(&engine, local2.clone(), r2.uuid(), SyncMode::RemoteToLocal)
		.await
		.unwrap();
	let pair3 = prepare_and_confirm(&engine, local3.clone(), r3.uuid(), SyncMode::TwoWay)
		.await
		.unwrap();

	let rep1 = engine.sync_once(pair1).await.unwrap();
	let rep2 = engine.sync_once(pair2).await.unwrap();
	let rep3 = engine.sync_once(pair3).await.unwrap();
	for (label, r) in [("P1", &rep1), ("P2", &rep2), ("P3", &rep3)] {
		assert!(r.failures.is_empty(), "{label} errors: {r:?}");
	}

	assert_eq!(rep1.uploaded, 1, "P1: one upload only: {rep1:?}");
	assert_eq!(rep2.downloaded, 1, "P2: one download only: {rep2:?}");
	// P3 had nothing staged before baseline; its first pass just establishes an empty baseline.
	assert_eq!(rep3.uploaded, 0, "P3 first pass uploads nothing: {rep3:?}");
	assert_eq!(
		rep3.downloaded, 0,
		"P3 first pass downloads nothing: {rep3:?}"
	);

	// Each change applied only within its own roots.
	assert!(read_eq(&local2, "r2.txt", b"p2 remote"), "P2 pull missing");
	assert!(!local1.join("r2.txt").exists());
	assert!(!local3.join("r2.txt").exists());
	assert!(!local2.join("l1.txt").exists());

	// Verify P1's file landed under its OWN remote root (r1), not r2/r3.
	let (p1_dirs, p1_files) = list_dir(&cache.client, &r1).await;
	assert!(p1_dirs.is_empty());
	assert!(has_file(&p1_files, "l1.txt"), "P1's file not under r1");

	std::fs::remove_dir_all(&local1).ok();
	std::fs::remove_dir_all(&local2).ok();
	std::fs::remove_dir_all(&local3).ok();
}

// ===========================================================================
// CONTROL-10 — identical (L, R) for two registrations is idempotent (the
// documented contract: "idempotent for the same (local_root, remote_root)").
// ===========================================================================

#[shared_test_runtime]
async fn control_10_identical_pair_add_is_idempotent() {
	let (resources, cache, remote, local) = raw_setup("c10").await;
	write_file(&local, "only.txt", b"once");

	let engine = SyncEngine::open(cache.client.clone(), temp_cache_path())
		.await
		.unwrap();
	let p1 = prepare_and_confirm(&engine, local.clone(), remote, SyncMode::LocalToRemote)
		.await
		.unwrap();
	// Re-add the IDENTICAL (local, remote): must de-duplicate to the SAME logical pair id.
	let p2 = prepare_and_confirm(&engine, local.clone(), remote, SyncMode::LocalToRemote)
		.await
		.unwrap();
	assert_eq!(
		p1, p2,
		"identical (local, remote) must yield the same pair id"
	);

	// Running each id must not double-apply: only one upload total.
	let r1 = engine.sync_once(p1).await.unwrap();
	assert_eq!(r1.uploaded, 1, "first pass: one upload: {r1:?}");
	let r2 = engine.sync_once(p2).await.unwrap();
	assert_eq!(
		r2.uploaded, 0,
		"the dup id shares the baseline; no re-upload: {r2:?}"
	);

	let (_d, files) = list_remote(&resources).await;
	assert_eq!(
		files.len(),
		1,
		"exactly one remote file, not double-applied"
	);

	std::fs::remove_dir_all(&local).ok();
}

// ===========================================================================
// CONTROL-11 — baseline persists across an engine re-open: no redundant
// re-transfer. (Re-open the SyncEngine on the SAME db path + re-add the SAME
// roots; per the documented idempotency this rehydrates the persisted pair and
// its baseline.)
// ===========================================================================

#[shared_test_runtime]
async fn control_11_baseline_persists_across_reopen() {
	let (_resources, cache, remote, local) = raw_setup("c11").await;
	for i in 0..6 {
		write_file(
			&local,
			&format!("f{i}.txt"),
			format!("content {i}").as_bytes(),
		);
	}
	write_file(&local, "nested/deep.txt", b"deep");

	let db = temp_cache_path();

	// --- session 1: converge a baseline ---
	{
		let engine = SyncEngine::open(cache.client.clone(), db.clone())
			.await
			.unwrap();
		let pair = prepare_and_confirm(&engine, local.clone(), remote, SyncMode::TwoWay)
			.await
			.unwrap();
		let r = engine.sync_once(pair).await.unwrap();
		assert!(r.failures.is_empty(), "{r:?}");
		assert_eq!(r.uploaded, 7, "first pass uploads all files: {r:?}");
	} // engine dropped — "process shutdown"

	let before = walk_tree(&local);

	// --- session 2: re-open on the SAME db, re-add the SAME roots ---
	let engine2 = SyncEngine::open(cache.client.clone(), db.clone())
		.await
		.unwrap();
	let pair2 = prepare_and_confirm(&engine2, local.clone(), remote, SyncMode::TwoWay)
		.await
		.unwrap();
	let r2 = engine2.sync_once(pair2).await.unwrap();
	assert!(r2.failures.is_empty(), "{r2:?}");
	assert_eq!(
		r2.uploaded, 0,
		"persisted baseline must avoid re-upload: {r2:?}"
	);
	assert_eq!(r2.downloaded, 0, "no re-download either: {r2:?}");
	assert_eq!(r2.remotely_trashed, 0, "no spurious trash: {r2:?}");
	assert_eq!(r2.locally_deleted, 0, "no spurious delete: {r2:?}");

	// Local tree byte-identical to before the restart.
	assert_eq!(before, walk_tree(&local), "files changed across restart");

	std::fs::remove_dir_all(&local).ok();
}

// ===========================================================================
// CONTROL-12 — changes made WHILE the engine is offline are detected after a
// re-open and applied (no spurious deletions).
// ===========================================================================

#[shared_test_runtime]
async fn control_12_offline_changes_detected_after_reopen() {
	let (resources, cache, remote, local) = raw_setup("c12").await;
	write_file(&local, "shared.txt", b"v1");
	write_file(&local, "stable.txt", b"stable");

	let db = temp_cache_path();

	// --- session 1: baseline both files up to the remote ---
	{
		let engine = SyncEngine::open(cache.client.clone(), db.clone())
			.await
			.unwrap();
		let pair = prepare_and_confirm(&engine, local.clone(), remote, SyncMode::TwoWay)
			.await
			.unwrap();
		let r = engine.sync_once(pair).await.unwrap();
		assert_eq!(r.uploaded, 2, "{r:?}");
	}

	// --- offline mutations ---
	// Local: add off_local.txt, modify shared.txt.
	write_file(&local, "off_local.txt", b"new local");
	write_file(&local, "shared.txt", b"v2-modified-locally");
	// Remote: add off_remote.txt directly via the client.
	let rb = cache
		.client
		.make_file_builder("off_remote.txt", resources.dir.uuid())
		.unwrap();
	let rf = cache.client.upload_file(rb, b"new remote").await.unwrap();
	assert!(
		poll_for_item(cache.db_path(), rf.uuid(), CACHE_CONVERGE_TIMEOUT).await,
		"cache never observed the offline remote add"
	);

	// --- session 2: re-open, converge in a bounded loop ---
	let engine2 = SyncEngine::open(cache.client.clone(), db.clone())
		.await
		.unwrap();
	let pair2 = prepare_and_confirm(&engine2, local.clone(), remote, SyncMode::TwoWay)
		.await
		.unwrap();

	let mut converged = false;
	for _ in 0..6 {
		let r = engine2.sync_once(pair2).await.unwrap();
		assert!(r.failures.is_empty(), "post-restart pass errored: {r:?}");
		// No spurious destructive action on any pass.
		assert_eq!(
			r.remotely_trashed, 0,
			"spurious remote trash after restart: {r:?}"
		);
		assert_eq!(
			r.locally_deleted, 0,
			"spurious local delete after restart: {r:?}"
		);
		if read_eq(&local, "off_remote.txt", b"new remote") {
			converged = true;
			break;
		}
		tokio::time::sleep(Duration::from_millis(1200)).await;
	}
	assert!(converged, "off_remote.txt never downloaded after restart");

	// Local off_local.txt + shared.txt's local edit propagated to remote.
	let (_d, files) = list_remote(&resources).await;
	assert!(
		has_file(&files, "off_local.txt"),
		"off_local.txt not uploaded"
	);
	assert!(has_file(&files, "shared.txt"));
	let shared = files
		.iter()
		.find(|f| f.name() == Some("shared.txt"))
		.unwrap();
	assert_eq!(
		shared.size,
		b"v2-modified-locally".len() as u64,
		"shared.txt local modification did not propagate"
	);
	// Stable file untouched on both sides.
	assert!(read_eq(&local, "stable.txt", b"stable"));
	assert!(has_file(&files, "stable.txt"));

	std::fs::remove_dir_all(&local).ok();
}

// ===========================================================================
// CONTROL-20 — watch mode: the engine's own writes do not cause an infinite
// re-sync loop. Observe the SyncEvent stream and assert action-events quiesce.
// ===========================================================================

#[shared_test_runtime]
async fn control_20_watch_self_writes_do_not_loop() {
	let (resources, cache, remote, local) = raw_setup("c20").await;

	let engine = Arc::new(
		SyncEngine::open(cache.client.clone(), temp_cache_path())
			.await
			.unwrap(),
	);
	let pair = prepare_and_confirm(&engine, local.clone(), remote, SyncMode::TwoWay)
		.await
		.unwrap();

	// Count uploads observed across the whole watch lifetime.
	let uploads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
	let uploads_obs = uploads.clone();
	let observer: filen_sdk_rs::sync_engine::SyncObserver = Box::new(move |ev: SyncEvent| {
		if matches!(ev, SyncEvent::Uploading { .. }) {
			uploads_obs.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
		}
	});
	let handle = engine.clone().watch_observed(pair, observer).await.unwrap();

	// Create the file AFTER watch started.
	write_file(&local, "loop.txt", b"once");

	// Wait until it lands on the remote.
	let mut landed = false;
	let deadline = std::time::Instant::now() + CACHE_CONVERGE_TIMEOUT;
	while std::time::Instant::now() < deadline {
		let (_d, files) = list_remote(&resources).await;
		if has_file(&files, "loop.txt") {
			landed = true;
			break;
		}
		tokio::time::sleep(Duration::from_millis(300)).await;
	}
	assert!(landed, "watch never pushed loop.txt");

	// Let several debounce + safety-net cycles elapse with NO user changes, then snapshot the
	// upload count and confirm it stops growing (no self-write feedback loop).
	tokio::time::sleep(Duration::from_secs(8)).await;
	let count_mid = uploads.load(std::sync::atomic::Ordering::SeqCst);
	tokio::time::sleep(Duration::from_secs(8)).await;
	let count_end = uploads.load(std::sync::atomic::Ordering::SeqCst);

	assert_eq!(
		count_mid, count_end,
		"upload events kept growing with no user changes ({count_mid} -> {count_end}) — self-write loop"
	);
	// And the file was uploaded a small, bounded number of times (one + a tolerated re-trigger).
	assert!(
		count_end <= 2,
		"loop.txt uploaded {count_end} times; expected at most a couple"
	);

	// Remote still has exactly one loop.txt.
	let (_d, files) = list_remote(&resources).await;
	assert_eq!(
		files
			.iter()
			.filter(|f| f.name() == Some("loop.txt"))
			.count(),
		1
	);

	drop(handle);
	std::fs::remove_dir_all(&local).ok();
}

// ===========================================================================
// CONTROL-22 — adding a pair with a non-existent local root fails cleanly and
// does not affect a healthy pair. (Black-box: accept either an add-time error
// or a per-pass error; the only hard requirement is no destructive side effect
// and that the healthy pair keeps converging.)
// ===========================================================================

#[shared_test_runtime]
async fn control_22_bad_root_isolated_from_healthy_pair() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let remote_p1: Uuid = resources.dir.uuid();
	let cache = TestCache::new(&resources.client, remote_p1).await;
	settle_cache(&cache, remote_p1, CACHE_CONVERGE_TIMEOUT).await;

	// Healthy P1.
	let local_p1 = fresh_local_dir("c22ok");
	write_file(&local_p1, "ok.txt", b"healthy");

	let engine = SyncEngine::open(cache.client.clone(), temp_cache_path())
		.await
		.unwrap();
	let pair1 = prepare_and_confirm(
		&engine,
		local_p1.clone(),
		remote_p1,
		SyncMode::LocalToRemote,
	)
	.await
	.unwrap();

	// P2: a local root that does NOT exist on disk.
	let missing = std::env::temp_dir().join(format!("c22_missing_{}", Uuid::new_v4()));
	assert!(
		!missing.exists(),
		"precondition: missing root must not exist"
	);
	let add_p2 =
		prepare_and_confirm(&engine, missing.clone(), remote_p1, SyncMode::LocalToRemote).await;
	assert!(
		add_p2.is_err(),
		"a registration must reject a local root that does not exist"
	);

	// Whether the add itself errors or defers the failure to the pass, the bad pair must never
	// damage anything. Run P1 to completion regardless.
	if let Ok(pair2) = add_p2 {
		match engine.sync_once(pair2).await {
			Err(_) => { /* hard failure on the missing root is acceptable */ }
			Ok(report) => {
				// A bad/empty local root must NOT have trashed the remote (would be the catastrophic
				// "everything was deleted" mirror); the guard / first-sync safety must hold it.
				assert_eq!(
					report.remotely_trashed, 0,
					"missing-root pass must not trash remote files: {report:?}"
				);
			}
		}
	}

	// P1 still converges and uploads its file.
	let r1 = engine.sync_once(pair1).await.unwrap();
	assert!(r1.failures.is_empty(), "healthy P1 errored: {r1:?}");
	assert_eq!(r1.uploaded, 1, "healthy P1 must still upload: {r1:?}");
	let (_d, files) = list_remote(&resources).await;
	assert!(has_file(&files, "ok.txt"), "healthy pair's file missing");

	std::fs::remove_dir_all(&local_p1).ok();
	std::fs::remove_dir_all(&missing).ok();
}

// ===========================================================================
// (review-add) — adding a pair while watch is actively running picks it up
// live without disturbing the running pair.
// ===========================================================================

#[shared_test_runtime]
async fn control_add_during_watch_live_pickup() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let root: Uuid = resources.dir.uuid();
	let cache = TestCache::new(&resources.client, root).await;
	settle_cache(&cache, root, CACHE_CONVERGE_TIMEOUT).await;

	let root_dt = DirType::<Normal>::Dir(std::borrow::Cow::Borrowed(&resources.dir));
	let r1 = cache.client.create_dir(&root_dt, "watch_p1").await.unwrap();
	let r2 = cache.client.create_dir(&root_dt, "watch_p2").await.unwrap();

	let local1 = fresh_local_dir("cwd1");
	let local2 = fresh_local_dir("cwd2");

	let engine = Arc::new(
		SyncEngine::open(cache.client.clone(), temp_cache_path())
			.await
			.unwrap(),
	);
	let pair1 = prepare_and_confirm(&engine, local1.clone(), r1.uuid(), SyncMode::LocalToRemote)
		.await
		.unwrap();
	let h1 = engine.clone().watch(pair1).await.unwrap();

	// While P1's watcher is live, add P2 and start watching it too.
	let pair2 = prepare_and_confirm(&engine, local2.clone(), r2.uuid(), SyncMode::LocalToRemote)
		.await
		.unwrap();
	let h2 = engine.clone().watch(pair2).await.unwrap();

	// Stage a fresh change in EACH around the same time.
	write_file(&local1, "p1.txt", b"p1 live");
	write_file(&local2, "p2.txt", b"p2 live");

	// Both must converge to their OWN remote roots without a restart.
	let mut p1_ok = false;
	let mut p2_ok = false;
	let deadline = std::time::Instant::now() + CACHE_CONVERGE_TIMEOUT;
	while std::time::Instant::now() < deadline && !(p1_ok && p2_ok) {
		let (_d1, f1) = list_dir(&cache.client, &r1).await;
		let (_d2, f2) = list_dir(&cache.client, &r2).await;
		p1_ok = has_file(&f1, "p1.txt");
		p2_ok = has_file(&f2, "p2.txt");
		if !(p1_ok && p2_ok) {
			tokio::time::sleep(Duration::from_millis(300)).await;
		}
	}
	assert!(
		p1_ok,
		"P1's change did not sync while P2 was added under watch"
	);
	assert!(p2_ok, "P2 (added live under watch) did not converge");

	// No cross-contamination: P1's file is not under r2, and vice versa.
	let (_d1, f1) = list_dir(&cache.client, &r1).await;
	assert!(
		!has_file(&f1, "p2.txt"),
		"P2's file leaked under P1's remote root"
	);

	drop(h1);
	drop(h2);
	std::fs::remove_dir_all(&local1).ok();
	std::fs::remove_dir_all(&local2).ok();
}

// ===========================================================================
// Blocked tests — require control-plane verbs or fault-injection that the
// PUBLIC engine API does not expose. Recorded as #[ignore] stubs (plan kept)
// rather than faked, per the suite rules.
//
// Missing public surface (verified against the API reference + black-box use):
//   * reconfigure ROOT                   -> CONTROL-17, -24 (the MODE half is CONTROL-16, implemented)
//   * pair registry auto-load            -> auto-load, idempotent-verbs, CONTROL-25
//   * clean stop / abrupt-kill harness   -> CONTROL-14, -15
//   * baseline corruption/inspection     -> CONTROL-13, partially-corrupted-config
//   * control-transition event stream    -> control-transition-events
// ===========================================================================

/// CONTROL-01 — a paused pair does no work, and resuming it loses nothing: the change staged while
/// it was paused is applied by the first pass afterwards.
#[shared_test_runtime]
async fn control_01_pause_halts_resume_continues() {
	let (resources, cache, remote, local) = raw_setup("c01").await;
	let engine = SyncEngine::open(cache.client.clone(), temp_cache_path())
		.await
		.unwrap();
	let pair = prepare_and_confirm(&engine, local.clone(), remote, SyncMode::TwoWay)
		.await
		.unwrap();
	// A baseline first, so what follows is about the pause and not about first-sync semantics.
	write_file(&local, "base.txt", b"baseline");
	let r = engine.sync_once(pair).await.unwrap();
	assert_eq!(r.uploaded, 1, "{r:?}");
	assert!(!r.paused, "a running pair must not report paused: {r:?}");
	assert!(
		!engine.is_paused(pair).await,
		"a fresh pair must not be paused"
	);

	engine.pause_pair(pair).await.unwrap();
	assert!(engine.is_paused(pair).await, "pause_pair did not take");

	write_file(&local, "a.txt", b"made while paused");
	let held = engine.sync_once(pair).await.unwrap();
	assert!(held.paused, "a paused pass must say so: {held:?}");
	assert_eq!(
		(
			held.uploaded,
			held.downloaded,
			held.remotely_trashed,
			held.locally_deleted
		),
		(0, 0, 0, 0),
		"a paused pass must touch nothing: {held:?}"
	);
	assert!(held.failures.is_empty(), "{held:?}");
	let (_d, files) = list_remote(&resources).await;
	assert!(!has_file(&files, "a.txt"), "a paused pair uploaded anyway");

	// The verbs are idempotent, and an id nobody registered is refused rather than silently taken.
	engine.pause_pair(pair).await.unwrap();
	assert!(
		engine.pause_pair(pair + 9_999).await.is_err(),
		"an unknown pair must not be pausable"
	);
	// On a PAUSED pair, giving its actions up is exactly the verb's job, and it leaves the pair
	// paused.
	engine.cancel_paused_actions(pair).await.unwrap();
	assert!(
		engine.is_paused(pair).await,
		"cancelling the paused actions un-paused the pair"
	);

	engine.resume_pair(pair).await.unwrap();
	assert!(!engine.is_paused(pair).await, "resume_pair did not take");
	// On a RUNNING pair it is refused instead of quietly doing nothing: an `Ok` there reads as "the
	// transfers are being given up" while the pass carries on uploading.
	let refused = engine
		.cancel_paused_actions(pair)
		.await
		.expect_err("a running pair has no paused actions to cancel");
	assert!(
		refused.to_string().contains("is not paused"),
		"the refusal must say what state the pair is in: {refused}"
	);
	assert!(
		engine.cancel_paused_actions(pair + 9_999).await.is_err(),
		"an unknown pair must not be cancellable"
	);
	let resumed = engine.sync_once(pair).await.unwrap();
	assert!(!resumed.paused, "{resumed:?}");
	assert!(resumed.failures.is_empty(), "{resumed:?}");
	assert_eq!(
		resumed.uploaded, 1,
		"the first pass after resume must apply the staged change: {resumed:?}"
	);
	let (_d, files) = list_remote(&resources).await;
	let a = files
		.iter()
		.find(|f| f.name() == Some("a.txt"))
		.expect("a.txt missing after resume");
	assert_eq!(
		a.size,
		b"made while paused".len() as u64,
		"a.txt size mismatch"
	);
	assert!(
		has_file(&files, "base.txt"),
		"the baselined file was disturbed by the pause"
	);
	// Resuming twice is a no-op too.
	engine.resume_pair(pair).await.unwrap();

	std::fs::remove_dir_all(&local).ok();
}

/// CONTROL-02 — a pause outlives the periodic safety-net pass: the watch loop keeps ticking and
/// keeps doing nothing, for as long as the pair is paused, and picks the backlog up on resume.
#[shared_test_runtime]
async fn control_02_pause_durable_across_safety_net() {
	const NET: Duration = Duration::from_secs(3);

	let (_resources, cache, remote, local) = raw_setup("c02").await;
	let engine = Arc::new(
		SyncEngine::open(cache.client.clone(), temp_cache_path())
			.await
			.unwrap(),
	);
	let pair = prepare_and_confirm(&engine, local.clone(), remote, SyncMode::RemoteToLocal)
		.await
		.unwrap();

	let log: EventLog = Arc::new(Mutex::new(Vec::new()));
	let handle = engine
		.clone()
		.watch_with(
			pair,
			WatchConfig {
				debounce: Duration::from_secs(1),
				safety_net: NET,
			},
			recording_observer(log.clone()),
		)
		.await
		.unwrap();

	// Let the loop prove it is alive (its initial pass), then pause it and let anything already in
	// flight when the pause landed finish, so the count below is a stable floor.
	assert!(
		poll_until(CACHE_CONVERGE_TIMEOUT, || passes(&log) >= 1).await,
		"the watch never ran its initial pass"
	);
	engine.pause_pair(pair).await.unwrap();
	tokio::time::sleep(NET).await;
	let before = passes(&log);
	let status = handle.status();

	// Two remote adds, then several safety-net intervals with the pair paused.
	seed_remote_file(&cache, remote, "r1.txt", b"one").await;
	seed_remote_file(&cache, remote, "r2.txt", b"two").await;
	tokio::time::sleep(NET * 4).await;

	assert_eq!(
		passes(&log),
		before,
		"a paused pair ran a safety-net pass anyway"
	);
	assert!(
		engine.is_paused(pair).await,
		"the pause did not survive the safety net"
	);
	assert_eq!(
		status.borrow().state,
		WatchState::Paused,
		"a loop idling on a paused pair must say so"
	);
	assert!(
		!local.join("r1.txt").exists() && !local.join("r2.txt").exists(),
		"a paused pair downloaded the remote adds"
	);

	// Resuming picks both up with no manual pass and no re-listing of anything.
	engine.resume_pair(pair).await.unwrap();
	assert!(
		poll_until(CACHE_CONVERGE_TIMEOUT, || read_eq(&local, "r1.txt", b"one")
			&& read_eq(&local, "r2.txt", b"two"))
		.await,
		"the backlog did not sync after resume (passes={})",
		passes(&log)
	);
	// Published when the pass that did it RETURNS, a moment after its files land.
	assert!(
		poll_until(CACHE_CONVERGE_TIMEOUT, || status.borrow().state
			== WatchState::Running)
		.await,
		"the resumed loop never reported itself running again"
	);

	handle.stop().await;
	assert_eq!(
		status.borrow().state,
		WatchState::Stopped,
		"a watch the caller stopped must not read as anything else"
	);
	std::fs::remove_dir_all(&local).ok();
}

/// CONTROL-03 — pause/resume is a scheduling change, not a baseline invalidation: a pair paused and
/// resumed with nothing changed re-transfers nothing.
#[shared_test_runtime]
async fn control_03_resume_no_redundant_retransfer() {
	const N: usize = 10;

	let (resources, cache, remote, local) = raw_setup("c03").await;
	for i in 0..N {
		write_file(
			&local,
			&format!("f{i}.txt"),
			format!("content {i}").as_bytes(),
		);
	}
	let engine = SyncEngine::open(cache.client.clone(), temp_cache_path())
		.await
		.unwrap();
	let pair = prepare_and_confirm(&engine, local.clone(), remote, SyncMode::TwoWay)
		.await
		.unwrap();
	let r = engine.sync_once(pair).await.unwrap();
	assert_eq!(r.uploaded, N, "{r:?}");
	let before = walk_tree(&local);

	engine.pause_pair(pair).await.unwrap();
	engine.resume_pair(pair).await.unwrap();

	let after = engine.sync_once(pair).await.unwrap();
	assert!(after.failures.is_empty(), "{after:?}");
	assert!(!after.paused, "{after:?}");
	assert_eq!(
		(
			after.uploaded,
			after.downloaded,
			after.remotely_trashed,
			after.locally_deleted,
			after.moved_remote,
			after.moved_local,
		),
		(0, 0, 0, 0, 0, 0),
		"pause/resume invalidated the baseline: {after:?}"
	);
	assert!(after.conflicts.is_empty(), "{after:?}");
	assert_eq!(
		before,
		walk_tree(&local),
		"the local tree changed across pause/resume"
	);

	// All ten still present and byte-exact on both sides.
	let (_d, files) = list_remote(&resources).await;
	assert_eq!(files.len(), N, "remote file count changed");
	for i in 0..N {
		let name = format!("f{i}.txt");
		let f = files
			.iter()
			.find(|f| f.name() == Some(name.as_str()))
			.unwrap_or_else(|| panic!("{name} missing on the remote"));
		assert_eq!(
			f.size,
			format!("content {i}").len() as u64,
			"{name} size mismatch"
		);
		assert!(read_eq(&local, &name, format!("content {i}").as_bytes()));
	}

	std::fs::remove_dir_all(&local).ok();
}

/// CONTROL-05 — a removed pair stops syncing and leaves BOTH sides exactly as they were: removal
/// is a registry operation, never a destructive one.
#[shared_test_runtime]
async fn control_05_remove_pair_leaves_both_sides_intact() {
	let (resources, cache, remote, local) = raw_setup("c05").await;
	for i in 0..5 {
		write_file(&local, &format!("f{i}.txt"), format!("v{i}").as_bytes());
	}
	let engine = SyncEngine::open(cache.client.clone(), temp_cache_path())
		.await
		.unwrap();
	let pair = prepare_and_confirm(&engine, local.clone(), remote, SyncMode::TwoWay)
		.await
		.unwrap();
	let r1 = engine.sync_once(pair).await.unwrap();
	assert_eq!(r1.uploaded, 5, "{r1:?}");
	let (_d0, before) = list_remote(&resources).await;
	assert_eq!(before.len(), 5, "precondition: 5 remote files");
	let local_before = walk_tree(&local);

	// Remove the pair — and prove it is gone from the registry.
	engine.remove_pair(pair).await.unwrap();
	assert!(
		engine
			.list_pairs()
			.await
			.unwrap()
			.iter()
			.all(|p| p.id != pair),
		"the removed pair is still registered"
	);

	// Stage a change on each side that a LIVE pair would propagate.
	std::fs::remove_file(local.join("f0.txt")).unwrap();
	write_file(&local, "f1.txt", b"locally edited after removal");
	seed_remote_file(&cache, remote, "added_after_removal.txt", b"remote add").await;

	// The removed pair cannot be synced at all, and an observed pass says so as it fails.
	let mut events = Vec::new();
	let refused = engine
		.sync_once_observed(pair, &mut |event| events.push(event))
		.await;
	if let Err(error) = &refused {
		assert!(
			matches!(
				events.as_slice(),
				[SyncEvent::PassFailed {
					error: heard,
					cause: SyncProblemCause::Unknown,
				}] if heard.to_string() == error.to_string() && heard.kind() == error.kind()
			),
			"a pass that fails outright must report it: {events:?}"
		);
	}
	assert!(refused.is_err(), "a removed pair must not sync");

	// Remote: the local delete was NOT mirrored, the local edit was NOT pushed.
	let (_d1, after) = list_remote(&resources).await;
	assert!(
		has_file(&after, "f0.txt"),
		"removing a pair trashed a remote file"
	);
	let f1 = after
		.iter()
		.find(|f| f.name() == Some("f1.txt"))
		.expect("f1.txt lost");
	assert_eq!(f1.size, 2, "the post-removal local edit was pushed anyway");

	// Local: the remote add was NOT pulled and nothing was quarantined.
	assert!(
		!local.join("added_after_removal.txt").exists(),
		"the post-removal remote add was pulled anyway"
	);
	assert!(
		!local.join(".filen-sync-trash").exists(),
		"removing a pair quarantined something"
	);
	// The only local difference is the change the test itself made.
	let mut expected = local_before;
	expected.remove("f0.txt");
	expected.insert(
		"f1.txt".to_string(),
		(false, 28, b"locally edited after removal".to_vec()),
	);
	assert_eq!(walk_tree(&local), expected, "the local tree was touched");

	std::fs::remove_dir_all(&local).ok();
}

/// CONTROL-06 — remove-then-re-add on the same roots starts from an EMPTY baseline, i.e. with
/// first-sync semantics: the populated destination is not wiped, identical files reconcile with
/// zero transfer, and a genuinely divergent file is surfaced as a conflict instead of one side
/// silently winning.
#[shared_test_runtime]
async fn control_06_remove_then_readd_first_sync_semantics() {
	let (resources, cache, remote, local) = raw_setup("c06").await;
	write_file(&local, "same1.txt", b"identical one");
	write_file(&local, "same2.txt", b"identical two");
	write_file(&local, "diverge.txt", b"BASE");
	let engine = SyncEngine::open(cache.client.clone(), temp_cache_path())
		.await
		.unwrap();
	let pair = prepare_and_confirm(&engine, local.clone(), remote, SyncMode::TwoWay)
		.await
		.unwrap();
	assert_eq!(engine.sync_once(pair).await.unwrap().uploaded, 3);

	engine.remove_pair(pair).await.unwrap();

	// Diverge one path on BOTH sides while no pair owns them.
	write_file(&local, "diverge.txt", b"LOCAL-SIDE");
	seed_remote_file(&cache, remote, "diverge.txt", b"REMOTE-SIDE").await;

	// Re-add the SAME roots: a new pair with no baseline at all.
	let readded = prepare_and_confirm(&engine, local.clone(), remote, SyncMode::TwoWay)
		.await
		.unwrap();
	let r = engine.sync_once(readded).await.unwrap();
	assert!(r.failures.is_empty(), "{r:?}");

	// Nothing destroyed on either side...
	assert_eq!(r.remotely_trashed, 0, "first sync trashed remote: {r:?}");
	assert_eq!(r.locally_deleted, 0, "first sync deleted local: {r:?}");
	// ...identical files cost no transfer...
	assert_eq!(r.uploaded, 0, "identical files re-uploaded: {r:?}");
	assert_eq!(r.downloaded, 0, "identical files re-downloaded: {r:?}");
	// ...and the genuine divergence is surfaced, not silently resolved.
	assert!(
		r.conflict_paths().any(|c| c == "diverge.txt"),
		"divergence must surface on a first sync: {r:?}"
	);

	// Both versions still exist.
	assert!(
		read_eq(&local, "diverge.txt", b"LOCAL-SIDE"),
		"local side lost"
	);
	assert!(read_eq(&local, "same1.txt", b"identical one"));
	let (_d, files) = list_remote(&resources).await;
	assert!(has_file(&files, "same1.txt") && has_file(&files, "same2.txt"));
	let remote_diverge = files
		.iter()
		.find(|f| f.name() == Some("diverge.txt"))
		.expect("remote side lost");
	assert_eq!(remote_diverge.size, b"REMOTE-SIDE".len() as u64);

	std::fs::remove_dir_all(&local).ok();
}

#[ignore = "blocked: no public baseline corruption/inspection seam — needs a fault-injection harness"]
#[shared_test_runtime]
async fn control_13_corrupted_baseline_degrades_to_first_sync() {
	// plan: pair to baseline; shut down; corrupt/truncate the persisted baseline; restart with both
	// sides populated+matching; assert no wipe, first-sync reconcile, warning logged, fresh baseline.
}

#[ignore = "blocked: no clean-stop control — needs deterministic mid-pass stop infrastructure"]
#[shared_test_runtime]
async fn control_14_clean_stop_mid_pass_coherent() {
	// plan: pair with 20 uploads + 5 deletes queued; begin pass; request clean stop after a few
	// applied; assert applied files byte-exact, untouched files intact, baseline only advanced for
	// completed actions; subsequent full pass converges with no data loss.
}

#[ignore = "blocked: no crash/kill harness — needs deterministic abrupt-kill mid-transfer infrastructure"]
#[shared_test_runtime]
async fn control_15_abrupt_kill_mid_pass_recoverable() {
	// plan: begin pass with in-flight uploads + a pending delete; hard-kill mid-transfer; restart;
	// pass => no truncated files presented as complete, interrupted action fully redone or skipped,
	// byte-exact convergence, no orphaned partials in quarantine.
}

/// CONTROL-16 — reconfiguring a pair's MODE applies from the next pass and costs nothing: the
/// baseline is kept (no re-transfer, no full re-sync), and a change made AFTER the switch is
/// handled by the new mode.
#[shared_test_runtime]
async fn control_16_reconfigure_mode_prospective() {
	let sc = single_client(SyncMode::LocalBackup).await;
	for name in ["keep1.txt", "keep2.txt", "gone.txt"] {
		write_file(&sc.local, name, content_for(name).as_slice());
	}
	let r1 = sc.sync().await;
	assert_eq!(r1.uploaded, 3, "{r1:?}");

	sc.engine
		.reconfigure_pair(sc.pair, SyncMode::TwoWay, Backlog::Propagate)
		.await
		.unwrap();

	// The switch alone is a no-op: nothing is re-transferred and the baseline still holds.
	let r2 = sc.sync().await;
	assert!(r2.failures.is_empty(), "{r2:?}");
	assert_eq!(r2.uploaded, 0, "no re-upload from the mode change: {r2:?}");
	assert_eq!(r2.downloaded, 0, "no re-download either: {r2:?}");
	assert_eq!(r2.remotely_trashed, 0, "{r2:?}");
	assert_eq!(r2.conflicts.len(), 0, "{r2:?}");

	// A deletion made AFTER the switch is mirrored per the new mode (local-backup would not have).
	std::fs::remove_file(sc.local.join("gone.txt")).unwrap();
	let r3 = sc.sync().await;
	assert!(r3.failures.is_empty(), "{r3:?}");
	assert_eq!(
		r3.remotely_trashed, 1,
		"the new mode propagates the deletion: {r3:?}"
	);
	assert_eq!(r3.uploaded, 0, "the untouched files stay put: {r3:?}");

	let (_dirs, files) = list_remote(&sc.resources).await;
	let mut names: Vec<&str> = files.iter().filter_map(|f| f.name()).collect();
	names.sort_unstable();
	assert_eq!(names, vec!["keep1.txt", "keep2.txt"], "{names:?}");

	sc.cleanup();
}

#[ignore = "blocked: reconfigure_pair changes only a pair's mode, not its root — changing a pair's ROOT must stop the old root and safely reconcile the new"]
#[shared_test_runtime]
async fn control_17_reconfigure_root_safe() {
	// plan: pair (L_old, R) to baseline; reconfigure local root to L_new (populated); pass =>
	// L_old contents intact (not deleted from remote), L_new reconciled w/ first-sync-against-
	// populated safety, no mass-delete, coherent new baseline.
}

/// CONTROL-18 — a pause reaches into the pass already running. Suspended, its action loop starts
/// nothing new; escalated by its `cancel_after`, it drops what is in flight, says how many actions
/// it did not carry out, and leaves the two sides coherent: everything the report counted is on the
/// remote, everything it did not is owed to the next pass, and that pass finishes the job without
/// re-doing what the first one recorded.
///
/// The pass is driven with more files than the client's transfer concurrency, so there is always a
/// queue behind the transfers in flight for the pause to land in front of. One of them is big
/// enough to still be uploading when the window elapses — sorted first, so it is in the very first
/// batch of transfers — so the escalation drops a live network op rather than only unwinding the
/// actions parked behind it.
#[shared_test_runtime]
async fn control_18_pause_mid_pass_coherent() {
	const SMALL: usize = 60;
	/// Every planned action: the small files plus the big one.
	const N: usize = SMALL + 1;

	let (resources, cache, remote, local) = raw_setup("c18").await;
	for i in 0..SMALL {
		write_file(
			&local,
			&format!("f{i:02}.txt"),
			format!("content {i}").as_bytes(),
		);
	}
	let big = vec![0x5a_u8; 16 * 1024 * 1024];
	write_file(&local, "big.bin", &big);
	let engine = Arc::new(
		SyncEngine::open(cache.client.clone(), temp_cache_path())
			.await
			.unwrap(),
	);
	let pair = prepare_and_confirm(&engine, local.clone(), remote, SyncMode::LocalToRemote)
		.await
		.unwrap();

	let log: EventLog = Arc::new(Mutex::new(Vec::new()));
	let running = tokio::spawn({
		let engine = Arc::clone(&engine);
		let log = log.clone();
		async move {
			let mut observer = recording_observer(log);
			engine
				.sync_once_observed(pair, &mut observer)
				.await
				.unwrap()
		}
	});
	// Land the pause on a pass that is provably TRANSFERRING, so the escalation has transfers in
	// flight to drop — a pause that arrives while the pass is still scanning or queueing on the
	// drive lock would prove only that the action loop never started.
	wait_for_first_upload(&log).await;
	engine
		.pause_pair_with(
			pair,
			PauseOptions {
				mode: PauseMode::Suspend,
				cancel_after: Some(Duration::from_secs(2)),
			},
		)
		.await
		.unwrap();

	let first = tokio::time::timeout(Duration::from_secs(300), running)
		.await
		.expect("the suspended pass never escalated into a cancel")
		.unwrap();
	assert!(first.failures.is_empty(), "{first:?}");
	assert!(
		first.uploaded > 0,
		"the pause was supposed to land on a pass mid-transfer: {first:?}"
	);
	assert!(
		first.interrupted > 0,
		"the pause never reached the pass in flight: {first:?}"
	);
	assert_eq!(
		first.uploaded + first.interrupted,
		N,
		"every planned action must be either done or counted as interrupted: {first:?}"
	);
	assert!(
		engine.is_paused(pair).await,
		"the pair must still be paused after its suspension escalated"
	);

	// Every upload the report counted is really on the remote, and nothing beyond the plan is. The
	// remote can hold a FEW more than the report claims: an upload dropped after the server
	// committed its `upload/done`, with the response still in flight, made a file that nothing
	// recorded. That is why it counts as interrupted — the next pass owes it.
	let (_dirs, files) = list_remote(&resources).await;
	assert!(
		(first.uploaded..=N).contains(&files.len()),
		"the remote holds {} file(s), outside what the interrupted pass could have created: {first:?}",
		files.len()
	);

	// And the next pass finishes the job without re-doing anything already recorded.
	engine.resume_pair(pair).await.unwrap();
	let second = engine.sync_once(pair).await.unwrap();
	assert!(second.failures.is_empty(), "{second:?}");
	assert_eq!(second.interrupted, 0, "{second:?}");
	assert!(
		second.uploaded <= N - first.uploaded,
		"the pass after the interruption re-did work the first one had already recorded: {second:?}"
	);
	let (_dirs, files) = list_remote(&resources).await;
	assert_eq!(
		files.len(),
		N,
		"the two passes together must leave every file on the remote exactly once"
	);
	// Converged: nothing of the interruption is left for a third pass to clean up.
	let third = engine.sync_once(pair).await.unwrap();
	assert_eq!(
		(third.uploaded, third.downloaded, third.interrupted),
		(0, 0, 0),
		"the interruption left work behind: {third:?}"
	);

	std::fs::remove_dir_all(&local).ok();
}

/// CONTROL-18b — a SUSPENDED pass is parked, not abandoned: while the pair is paused it starts no
/// further action, and the resume carries THAT SAME pass to the end — every file uploaded exactly
/// once, nothing re-transferred and nothing left behind.
#[shared_test_runtime]
async fn control_18b_suspend_parks_and_resume_finishes_the_pass() {
	const N: usize = 60;
	// The client's transfer concurrency (`with_concurrency`), which is also the pass's window of
	// concurrent transfers: at most this many are running when the suspension lands.
	const TRANSFER_WINDOW: usize = 16;
	const QUIET: Duration = Duration::from_secs(2);

	let resources = test_utils::RESOURCES.get_resources().await;
	// The pass's client runs on a config that names its transfer window, which the bound below uses.
	let base = Arc::new(
		UnauthClient::from_config(ClientConfig::default().with_concurrency(TRANSFER_WINDOW))
			.unwrap()
			.from_stringified(resources.client.to_stringified())
			.unwrap(),
	);
	let (resources, cache, remote, local) = raw_setup_on(resources, &base, "c18b").await;
	for i in 0..N {
		write_file(
			&local,
			&format!("f{i:02}.txt"),
			format!("content {i}").as_bytes(),
		);
	}
	let engine = Arc::new(
		SyncEngine::open(cache.client.clone(), temp_cache_path())
			.await
			.unwrap(),
	);
	let pair = prepare_and_confirm(&engine, local.clone(), remote, SyncMode::LocalToRemote)
		.await
		.unwrap();

	let log: EventLog = Arc::new(Mutex::new(Vec::new()));
	let running = tokio::spawn({
		let engine = Arc::clone(&engine);
		let log = log.clone();
		async move {
			let mut observer = recording_observer(log);
			engine
				.sync_once_observed(pair, &mut observer)
				.await
				.unwrap()
		}
	});
	// Suspend a pass that is provably transferring, so what parks is the action loop itself.
	wait_for_first_upload(&log).await;
	// A far-off escalation window: this test is about the parking, and the resume below is what
	// ends it — but a bounded window means a failing run releases the drive lock by itself.
	engine
		.pause_pair_with(
			pair,
			PauseOptions {
				mode: PauseMode::Suspend,
				cancel_after: Some(Duration::from_secs(120)),
			},
		)
		.await
		.unwrap();

	// Parked: the transfers already running finish, and nothing else starts. The pause is in force
	// once the call returns, so what finishes after it is at most a window's worth: checked once
	// those have drained, and again a while later. The count need not stand still after the drain:
	// a transfer that got past the gate just before the pause and stalled before moving its bytes
	// can still land then, inside the window.
	let paused_at = uploads(&log);
	let parked_at = wait_for_drain(&log, QUIET).await;
	assert!(
		parked_at <= paused_at + TRANSFER_WINDOW,
		"a suspended pass kept starting actions: {parked_at} uploads, {paused_at} of them before the pause"
	);
	tokio::time::sleep(QUIET).await;
	let settled = uploads(&log);
	assert!(
		settled <= paused_at + TRANSFER_WINDOW,
		"a suspended pass started actions after its transfers had drained: {settled} uploads, {parked_at} at the drain, {paused_at} before the pause"
	);
	assert!(
		(1..N).contains(&parked_at),
		"the pause reached a pass that was not transferring, or one already finished: {parked_at}"
	);
	assert!(
		!running.is_finished(),
		"a suspended pass must stay alive, not return"
	);

	engine.resume_pair(pair).await.unwrap();
	let report = tokio::time::timeout(Duration::from_secs(300), running)
		.await
		.expect("the resumed pass never finished")
		.unwrap();
	assert!(report.failures.is_empty(), "{report:?}");
	assert_eq!(
		report.interrupted, 0,
		"a suspension that was resumed interrupts nothing: {report:?}"
	);
	assert_eq!(
		report.uploaded, N,
		"the resumed pass must finish the job it parked in the middle of: {report:?}"
	);

	let (_dirs, files) = list_remote(&resources).await;
	assert_eq!(
		files.len(),
		N,
		"the remote is missing files, or holds extras"
	);
	// And with the pass finished properly there is nothing left over for the next one.
	let after = engine.sync_once(pair).await.unwrap();
	assert_eq!(
		(after.uploaded, after.downloaded, after.interrupted),
		(0, 0, 0),
		"the resumed pass left work behind: {after:?}"
	);

	std::fs::remove_dir_all(&local).ok();
}

/// The size of the file the upload journal tests interrupt: 64 chunks. Its journal is first saved
/// after 16 acknowledged chunks (or 5 s), and the pause has to land while the rest is still being
/// sent.
const JOURNALED_LEN: usize = 64 * CHUNK_SIZE;

/// `len` bytes that differ for every `seed`, the same for the same one.
fn noise(len: usize, seed: u8) -> Vec<u8> {
	let mut bytes = vec![0; len];
	blake3::Hasher::new()
		.update(&[seed])
		.finalize_xof()
		.fill(&mut bytes);
	bytes
}

/// How many upload journals the engine's DB at `db` holds.
fn upload_journals(db: &std::path::Path) -> i64 {
	open_sqlite(db)
		.unwrap()
		.query_row("SELECT COUNT(*) FROM upload_journal", [], |row| row.get(0))
		.unwrap()
}

/// The file uuid the one upload journal in the engine's DB at `db` uploads under, read the way
/// the SDK reads it: decrypted with the account's metadata keys.
async fn journaled_upload_uuid(client: &filen_sdk_rs::auth::Client, db: &std::path::Path) -> Uuid {
	let sealed: String = open_sqlite(db)
		.unwrap()
		.query_row("SELECT sealed FROM upload_journal", [], |row| row.get(0))
		.unwrap();
	let record = client
		.crypter()
		.decrypt_meta(&EncryptedString(Cow::Owned(sealed)))
		.await
		.unwrap();
	let record: serde_json::Value = serde_json::from_str(&record).unwrap();
	record["uuid"].as_str().unwrap().parse().unwrap()
}

/// Wait until the engine's DB at `db` holds an upload journal.
async fn wait_for_upload_journal(db: &std::path::Path) {
	let deadline = std::time::Instant::now() + Duration::from_secs(180);
	while upload_journals(db) == 0 {
		assert!(
			std::time::Instant::now() < deadline,
			"the upload never saved a journal"
		);
		tokio::time::sleep(Duration::from_millis(20)).await;
	}
}

/// Run a pass of a new engine on `db` that uploads `local`'s single file `name`, and cancel it once
/// the upload saved its journal, so the journal outlives the engine. Returns the pair and the file
/// uuid the journal uploads under.
async fn interrupt_journaled_upload(
	cache: &TestCache,
	db: &std::path::Path,
	local: &std::path::Path,
	remote: Uuid,
) -> (i64, Uuid) {
	let engine = Arc::new(
		SyncEngine::open(cache.client.clone(), db.to_path_buf())
			.await
			.unwrap(),
	);
	let pair = prepare_and_confirm(
		&engine,
		local.to_path_buf(),
		remote,
		SyncMode::LocalToRemote,
	)
	.await
	.unwrap();
	let running = tokio::spawn({
		let engine = Arc::clone(&engine);
		async move { engine.sync_once(pair).await.unwrap() }
	});
	wait_for_upload_journal(db).await;
	engine
		.pause_pair_with(
			pair,
			PauseOptions {
				mode: PauseMode::Cancel,
				cancel_after: None,
			},
		)
		.await
		.unwrap();
	let first = tokio::time::timeout(Duration::from_secs(300), running)
		.await
		.expect("the cancelled pass never returned")
		.unwrap();
	assert!(first.failures.is_empty(), "{first:?}");
	assert_eq!(
		(first.uploaded, first.interrupted),
		(0, 1),
		"the pause was supposed to cut the upload short: {first:?}"
	);
	assert_eq!(
		upload_journals(db),
		1,
		"a cut upload must leave its journal behind"
	);
	(pair, journaled_upload_uuid(&cache.client, db).await)
}

/// The first `Progress` an observed pass reported for an upload of `rel_path`, in bytes.
fn first_upload_progress(log: &EventLog, rel_path: &str) -> Option<u64> {
	log.lock().unwrap().iter().find_map(|event| match event {
		SyncEvent::Progress {
			rel_path: at,
			direction: TransferDirection::Upload,
			bytes,
			..
		} if at == rel_path => Some(*bytes),
		_ => None,
	})
}

/// The uuid and content of the one remote file named `name` directly under the resources' root.
async fn only_remote_file(resources: &test_utils::TestResources, name: &str) -> (Uuid, Vec<u8>) {
	let (_dirs, files) = list_remote(resources).await;
	let named: Vec<_> = files.iter().filter(|f| f.name() == Some(name)).collect();
	assert_eq!(
		named.len(),
		1,
		"the remote must hold exactly one {name}: {files:?}"
	);
	(
		named[0].uuid(),
		resources.client.download_file(named[0]).await.unwrap(),
	)
}

/// CONTROL — an upload a pause cut short is continued, not started over, by the next pass of a
/// NEW engine on the same DB: the pass reports the bytes the first one sent before it sends any,
/// the remote ends up with the local file's exact bytes, once, and the journal is gone.
#[shared_test_runtime]
async fn control_an_upload_cut_by_a_pause_resumes_after_an_engine_restart() {
	let (resources, cache, remote, local) = raw_setup("c_upload_resume").await;
	let data = noise(JOURNALED_LEN, 1);
	write_file(&local, "big.bin", &data);
	let db = temp_cache_path();
	let (pair, journaled) = interrupt_journaled_upload(&cache, &db, &local, remote).await;

	let engine = SyncEngine::open(cache.client.clone(), db.clone())
		.await
		.unwrap();
	let reopened = prepare_and_confirm(&engine, local.clone(), remote, SyncMode::LocalToRemote)
		.await
		.unwrap();
	assert_eq!(reopened, pair, "the same roots must find the same pair");
	engine.resume_pair(pair).await.unwrap();
	let log: EventLog = Arc::new(Mutex::new(Vec::new()));
	let mut observer = recording_observer(Arc::clone(&log));
	let report = engine
		.sync_once_observed(pair, &mut observer)
		.await
		.unwrap();

	assert!(report.failures.is_empty(), "{report:?}");
	assert_eq!(report.uploaded, 1, "{report:?}");
	let resumed = first_upload_progress(&log, "big.bin").expect("the upload reported no progress");
	assert!(
		resumed >= CHUNK_SIZE_U64,
		"the upload was started over instead of continued: its first progress was {resumed} bytes"
	);
	let (uuid, content) = only_remote_file(&resources, "big.bin").await;
	assert_eq!(
		uuid, journaled,
		"the upload was not finished under the journal's uuid"
	);
	assert!(
		content == data,
		"the remote file's bytes are not the local file's"
	);
	assert_eq!(
		upload_journals(&db),
		0,
		"a finished upload keeps no journal"
	);

	std::fs::remove_dir_all(&local).ok();
}

/// CONTROL — a journal whose local file changed after the upload was cut short is not continued:
/// the next pass uploads the new bytes from the start, and drops the journal.
#[shared_test_runtime]
async fn control_a_journal_whose_file_changed_is_dropped_and_the_file_uploaded_fresh() {
	let (resources, cache, remote, local) = raw_setup("c_upload_changed").await;
	write_file(&local, "big.bin", &noise(JOURNALED_LEN, 2));
	let db = temp_cache_path();
	let (pair, journaled) = interrupt_journaled_upload(&cache, &db, &local, remote).await;

	// Other bytes of the same size, under a later mtime.
	let path = local.join("big.bin");
	let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
	let changed = noise(JOURNALED_LEN, 3);
	write_file(&local, "big.bin", &changed);
	std::fs::File::options()
		.write(true)
		.open(&path)
		.unwrap()
		.set_modified(modified + Duration::from_secs(10))
		.unwrap();

	let engine = SyncEngine::open(cache.client.clone(), db.clone())
		.await
		.unwrap();
	prepare_and_confirm(&engine, local.clone(), remote, SyncMode::LocalToRemote)
		.await
		.unwrap();
	engine.resume_pair(pair).await.unwrap();
	let report = engine.sync_once(pair).await.unwrap();

	assert!(report.failures.is_empty(), "{report:?}");
	assert_eq!(report.uploaded, 1, "{report:?}");
	let (uuid, content) = only_remote_file(&resources, "big.bin").await;
	assert_ne!(
		uuid, journaled,
		"the changed file was uploaded under the stale journal's uuid"
	);
	assert!(
		content == changed,
		"the remote file does not hold the changed bytes"
	);
	assert_eq!(upload_journals(&db), 0, "the stale journal was kept");

	std::fs::remove_dir_all(&local).ok();
}

/// CONTROL-19 — removing ONE of several pairs affects only that pair: the others keep converging,
/// the removed pair's roots are untouched on both sides, and its baseline rows are gone.
#[shared_test_runtime]
async fn control_19_remove_one_among_several() {
	let (resources, cache, _root, local_1) = raw_setup("c19a").await;
	// Three disjoint remote roots inside the same converged cache subtree. Each pair gets its OWN
	// subfolder: a pair rooted at the shared root would see its siblings' folders as remote-only
	// items and mirror their absence.
	let mut remotes = Vec::new();
	for name in ["c19_p1", "c19_p2", "c19_p3"] {
		let dir = cache
			.client
			.create_dir(
				&DirType::<Normal>::Dir(std::borrow::Cow::Borrowed(&resources.dir)),
				name,
			)
			.await
			.unwrap();
		remotes.push(dir);
	}
	let (remote_1, remote_2, remote_3) = (remotes[0].uuid(), remotes[1].uuid(), remotes[2].uuid());
	let local_2 = fresh_local_dir("c19b");
	let local_3 = fresh_local_dir("c19c");

	write_file(&local_1, "p1.txt", b"one");
	write_file(&local_2, "p2.txt", b"two");
	write_file(&local_3, "p3.txt", b"three");

	let engine = SyncEngine::open(cache.client.clone(), temp_cache_path())
		.await
		.unwrap();
	let pair_1 = prepare_and_confirm(&engine, local_1.clone(), remote_1, SyncMode::LocalToRemote)
		.await
		.unwrap();
	let pair_2 = prepare_and_confirm(&engine, local_2.clone(), remote_2, SyncMode::LocalToRemote)
		.await
		.unwrap();
	let pair_3 = prepare_and_confirm(&engine, local_3.clone(), remote_3, SyncMode::LocalToRemote)
		.await
		.unwrap();
	for pair in [pair_1, pair_2, pair_3] {
		assert_eq!(engine.sync_once(pair).await.unwrap().uploaded, 1);
	}
	assert_eq!(engine.list_pairs().await.unwrap().len(), 3);

	// Remove ONLY P2.
	engine.remove_pair(pair_2).await.unwrap();
	let remaining: Vec<i64> = engine
		.list_pairs()
		.await
		.unwrap()
		.into_iter()
		.map(|p| p.id)
		.collect();
	assert_eq!(
		remaining,
		vec![pair_1, pair_3],
		"wrong registry after removal"
	);

	// Stage a change in every root, including the removed pair's.
	write_file(&local_1, "p1_new.txt", b"one more");
	write_file(&local_2, "p2_new.txt", b"must not sync");
	write_file(&local_3, "p3_new.txt", b"three more");

	assert_eq!(engine.sync_once(pair_1).await.unwrap().uploaded, 1);
	assert_eq!(engine.sync_once(pair_3).await.unwrap().uploaded, 1);
	assert!(
		engine.sync_once(pair_2).await.is_err(),
		"the removed pair must not sync"
	);

	// P1/P3 advanced; P2's roots are untouched on both sides.
	let (_d1, files_1) = list_dir(&cache.client, &remotes[0]).await;
	assert!(has_file(&files_1, "p1_new.txt"), "P1 did not advance");
	let (_d3, files_3) = list_dir(&cache.client, &remotes[2]).await;
	assert!(has_file(&files_3, "p3_new.txt"), "P3 did not advance");
	let (_d2, files_2) = list_dir(&cache.client, &remotes[1]).await;
	assert!(
		has_file(&files_2, "p2.txt"),
		"P2's already-synced file was removed"
	);
	assert!(
		!has_file(&files_2, "p2_new.txt"),
		"the removed pair uploaded anyway"
	);
	assert!(
		read_eq(&local_2, "p2.txt", b"two"),
		"P2's local root was touched"
	);
	assert!(!local_2.join(".filen-sync-trash").exists());

	// Re-adding P2 starts over from an empty baseline (its rows were cascaded away): the file
	// created while it was removed is a fresh create, uploaded on the next pass.
	let readded = prepare_and_confirm(&engine, local_2.clone(), remote_2, SyncMode::LocalToRemote)
		.await
		.unwrap();
	let r = engine.sync_once(readded).await.unwrap();
	assert!(r.failures.is_empty(), "{r:?}");
	assert_eq!(r.uploaded, 1, "only the new file needs pushing: {r:?}");

	for dir in [&local_1, &local_2, &local_3] {
		std::fs::remove_dir_all(dir).ok();
	}
}

/// CONTROL — removing a pair while a pass of it is mid-transfer: the removal takes that pass down
/// with it instead of letting it upload on. The transfers in flight are dropped, `remove_pair`
/// returns once they have (not once the plan is finished), the remote is left holding whole files
/// only, and nothing of the pair survives — a re-add starts from an empty baseline and converges.
#[shared_test_runtime]
async fn control_add_remove_pair_mid_pass() {
	const SMALL: usize = 60;
	/// Every planned action: the small files plus the big one.
	const N: usize = SMALL + 1;
	/// What the removal has to give up on: big enough that a pass cut short here cannot have
	/// finished it, so an interrupted plan is the only way this test can pass.
	const BIG: usize = 16 * 1024 * 1024;

	let (resources, cache, remote, local) = raw_setup("crm").await;
	for i in 0..SMALL {
		write_file(
			&local,
			&format!("f{i:02}.txt"),
			format!("content {i}").as_bytes(),
		);
	}
	write_file(&local, "big.bin", &vec![0x5a_u8; BIG]);
	let engine = Arc::new(
		SyncEngine::open(cache.client.clone(), temp_cache_path())
			.await
			.unwrap(),
	);
	let pair = prepare_and_confirm(&engine, local.clone(), remote, SyncMode::LocalToRemote)
		.await
		.unwrap();

	let log: EventLog = Arc::new(Mutex::new(Vec::new()));
	let running = tokio::spawn({
		let engine = Arc::clone(&engine);
		let log = log.clone();
		async move {
			let mut observer = recording_observer(log);
			engine
				.sync_once_observed(pair, &mut observer)
				.await
				.unwrap()
		}
	});
	// Land the removal on a pass that is provably TRANSFERRING, so what it has to stop is a set of
	// uploads in flight — not a pass still scanning or queueing on the drive lock.
	wait_for_first_upload(&log).await;

	let started = std::time::Instant::now();
	engine.remove_pair(pair).await.unwrap();
	let removal = started.elapsed();
	assert!(
		removal < Duration::from_secs(60),
		"remove_pair took {removal:?}: it waited for the pass instead of cancelling it"
	);
	// It waited for the pass it cancelled, though — that is the point of the wait: no action of a
	// removed pair may still be running once the rows it writes into are gone.
	let report = tokio::time::timeout(Duration::from_secs(30), running)
		.await
		.expect("the pass outlived the removal that cancelled it")
		.unwrap();
	assert!(
		report.interrupted > 0,
		"the removal never reached the pass in flight: {report:?}"
	);
	assert_eq!(
		report.uploaded + report.interrupted,
		N,
		"every planned action must be either done or counted as interrupted: {report:?}"
	);

	// Whole files only. The remote can hold a FEW more than the report claims: an upload dropped
	// after the server committed its `upload/done`, with the response still in flight, made a file
	// that nothing recorded — but even that one is a COMPLETE file, never a half of one.
	let (dirs, files) = list_remote(&resources).await;
	assert!(
		dirs.is_empty(),
		"the pass created folders it was not asked to"
	);
	assert!(
		(report.uploaded..=N).contains(&files.len()),
		"the remote holds {} file(s), outside what the interrupted pass could have created: {report:?}",
		files.len()
	);
	for file in &files {
		let name = file.name().expect("a remote file with no name");
		let expected = std::fs::metadata(local.join(name)).unwrap().len();
		assert_eq!(
			file.size(),
			expected,
			"the remote holds a partial {name} — a dropped upload left half a file behind"
		);
	}

	// The pair itself is gone, registry and baseline both.
	assert!(
		engine.list_pairs().await.unwrap().is_empty(),
		"the removed pair is still registered"
	);
	assert!(
		engine.sync_once(pair).await.is_err(),
		"the removed pair still syncs"
	);

	// Re-adding it starts over from an empty baseline (its rows were cascaded away) and finishes
	// the job: every file on the remote exactly once, and nothing left for the pass after that.
	let readded = prepare_and_confirm(&engine, local.clone(), remote, SyncMode::LocalToRemote)
		.await
		.unwrap();
	// The backlog includes the 16 MiB upload the removal dropped. A single pass may lose a chunk of
	// it to the backend's occasional 300 s stall (a transient transfer error the next pass retries),
	// so converge over a few passes; what must hold is the end state, not a clean first pass.
	let mut converged = false;
	for _ in 0..4 {
		let after = engine.sync_once(readded).await.unwrap();
		assert_eq!(after.interrupted, 0, "{after:?}");
		if after.failures.is_empty() {
			converged = true;
			break;
		}
	}
	assert!(converged, "the re-added pair kept failing its uploads");
	let (_dirs, files) = list_remote(&resources).await;
	assert_eq!(
		files.len(),
		N,
		"the re-added pair left the remote missing files, or holding extras"
	);
	let settled = engine.sync_once(readded).await.unwrap();
	assert_eq!(
		(settled.uploaded, settled.downloaded, settled.interrupted),
		(0, 0, 0),
		"the removal and the re-add left work behind: {settled:?}"
	);

	std::fs::remove_dir_all(&local).ok();
}

/// CONTROL-21 — a backlog accumulated over a long pause converges in a few resumed passes, with
/// every staged change applied exactly once: nothing dropped, nothing double-applied.
#[shared_test_runtime]
async fn control_21_resume_long_pause_backlog_converges() {
	const BASE: usize = 15;
	const NEW_LOCAL: usize = 30;
	const NEW_REMOTE: usize = 10;
	const DELETED: usize = 5;
	const MODIFIED: usize = 5;

	let (resources, cache, remote, local) = raw_setup("c21").await;
	for i in 0..BASE {
		write_file(&local, &format!("b{i:02}.txt"), format!("v{i}").as_bytes());
	}
	let engine = SyncEngine::open(cache.client.clone(), temp_cache_path())
		.await
		.unwrap();
	let pair = prepare_and_confirm(&engine, local.clone(), remote, SyncMode::TwoWay)
		.await
		.unwrap();
	let first = engine.sync_once(pair).await.unwrap();
	assert_eq!(first.uploaded, BASE, "{first:?}");

	engine.pause_pair(pair).await.unwrap();

	// A LONG pause: the pushes of the first pass must have stood as the remote head for longer
	// than the confirmation window before anyone edits them, or the engine has to read the remote
	// edits staged below as concurrent with its own pushes and surface them as conflicts. Wait for
	// the cache to announce every push (that is when its tenure starts), then let the window pass.
	let (_d, pushed) = list_remote(&resources).await;
	assert_eq!(
		pushed.len(),
		BASE,
		"the first pass left files behind: {pushed:?}"
	);
	for file in &pushed {
		assert!(
			poll_for_item(cache.db_path(), file.uuid(), CACHE_CONVERGE_TIMEOUT).await,
			"the cache never announced the push of {}",
			file.uuid()
		);
	}
	tokio::time::sleep(CONFIRM_TENURE + Duration::from_secs(5)).await;

	// Stage the whole backlog while paused: creates on both sides, local deletions, and remote
	// edits of already-baselined files.
	for i in 0..NEW_LOCAL {
		write_file(&local, &format!("n{i:02}.txt"), format!("n{i}").as_bytes());
	}
	for i in 0..NEW_REMOTE {
		seed_remote_file(
			&cache,
			remote,
			&format!("r{i}.txt"),
			format!("r{i}").as_bytes(),
		)
		.await;
	}
	for i in 0..DELETED {
		std::fs::remove_file(local.join(format!("b{i:02}.txt"))).unwrap();
	}
	// A same-name re-upload is how the server versions a file; the cache announces the new uuid.
	for i in DELETED..DELETED + MODIFIED {
		seed_remote_file(
			&cache,
			remote,
			&format!("b{i:02}.txt"),
			format!("edited {i}").as_bytes(),
		)
		.await;
	}

	// Nothing moved while paused.
	let paused_pass = engine.sync_once(pair).await.unwrap();
	assert!(paused_pass.paused, "{paused_pass:?}");
	let (_d, during) = list_remote(&resources).await;
	assert!(
		!has_file(&during, "n00.txt"),
		"a paused pair uploaded its backlog"
	);
	assert!(
		has_file(&during, "b00.txt"),
		"a paused pair propagated a local deletion"
	);

	engine.resume_pair(pair).await.unwrap();

	// Converge, accumulating the counts so a change applied twice is visible as an excess.
	let (mut uploaded, mut downloaded, mut trashed) = (0usize, 0usize, 0usize);
	let mut converged = false;
	for _ in 0..8 {
		let r = engine.sync_once(pair).await.unwrap();
		assert!(r.failures.is_empty(), "{r:?}");
		assert!(r.conflicts.is_empty(), "unexpected conflict: {r:?}");
		assert_eq!(r.held_deletions(), 0, "the guard held the backlog: {r:?}");
		uploaded += r.uploaded;
		downloaded += r.downloaded;
		trashed += r.remotely_trashed;
		if uploaded >= NEW_LOCAL && downloaded >= NEW_REMOTE + MODIFIED && trashed >= DELETED {
			converged = true;
			break;
		}
		tokio::time::sleep(Duration::from_millis(1500)).await;
	}
	assert!(
		converged,
		"the backlog did not converge (up={uploaded}, down={downloaded}, trashed={trashed})"
	);
	assert_eq!(uploaded, NEW_LOCAL, "local creates applied more than once");
	assert_eq!(
		downloaded,
		NEW_REMOTE + MODIFIED,
		"remote creates/edits applied more than once"
	);
	assert_eq!(trashed, DELETED, "local deletes applied more than once");

	// Both sides byte-exact afterwards.
	for i in 0..NEW_LOCAL {
		assert!(read_eq(
			&local,
			&format!("n{i:02}.txt"),
			format!("n{i}").as_bytes()
		));
	}
	for i in 0..NEW_REMOTE {
		assert!(
			read_eq(&local, &format!("r{i}.txt"), format!("r{i}").as_bytes()),
			"r{i}.txt did not land locally"
		);
	}
	for i in DELETED..DELETED + MODIFIED {
		assert!(
			read_eq(
				&local,
				&format!("b{i:02}.txt"),
				format!("edited {i}").as_bytes()
			),
			"the remote edit of b{i:02}.txt did not land locally"
		);
	}
	let (_d, after) = list_remote(&resources).await;
	for i in 0..DELETED {
		assert!(
			!has_file(&after, &format!("b{i:02}.txt")),
			"the local deletion of b{i:02}.txt was not mirrored"
		);
	}
	for i in 0..NEW_LOCAL {
		assert!(
			has_file(&after, &format!("n{i:02}.txt")),
			"n{i:02}.txt did not reach the remote"
		);
	}

	// Settled: another pass has nothing left to do.
	let settled = engine.sync_once(pair).await.unwrap();
	assert_eq!(
		(
			settled.uploaded,
			settled.downloaded,
			settled.remotely_trashed
		),
		(0, 0, 0),
		"the resumed backlog did not settle: {settled:?}"
	);

	std::fs::remove_dir_all(&local).ok();
}

/// CONTROL-23 — the paused flag is persisted with the pair: an engine reopened on the same baseline
/// DB comes back paused, and stays paused until an explicit resume. The resume persists too.
#[shared_test_runtime]
async fn control_23_pause_status_survives_restart() {
	let (resources, cache, remote, local) = raw_setup("c23").await;
	write_file(&local, "before.txt", b"baselined");
	let db = temp_cache_path();

	// --- session 1: baseline, then pause ---
	let pair = {
		let engine = SyncEngine::open(cache.client.clone(), db.clone())
			.await
			.unwrap();
		let pair = prepare_and_confirm(&engine, local.clone(), remote, SyncMode::TwoWay)
			.await
			.unwrap();
		assert_eq!(engine.sync_once(pair).await.unwrap().uploaded, 1);
		engine.pause_pair(pair).await.unwrap();
		pair
	}; // engine dropped — "process shutdown"

	// A change staged while nothing at all is running.
	write_file(&local, "while_down.txt", b"staged");

	// --- session 2: re-open on the SAME db ---
	let engine2 = SyncEngine::open(cache.client.clone(), db.clone())
		.await
		.unwrap();
	assert!(
		engine2.is_paused(pair).await,
		"the pause did not survive the restart"
	);
	let report = engine2.sync_once(pair).await.unwrap();
	assert!(
		report.paused,
		"a reopened paused pair must still refuse to sync: {report:?}"
	);
	let (_d, files) = list_remote(&resources).await;
	assert!(
		!has_file(&files, "while_down.txt"),
		"a reopened paused pair synced anyway"
	);

	engine2.resume_pair(pair).await.unwrap();
	let resumed = engine2.sync_once(pair).await.unwrap();
	assert!(resumed.failures.is_empty(), "{resumed:?}");
	assert_eq!(
		resumed.uploaded, 1,
		"the change staged while down did not sync after resume: {resumed:?}"
	);
	let (_d, files) = list_remote(&resources).await;
	assert!(has_file(&files, "while_down.txt"));
	drop(engine2);

	// --- session 3: the resume is persisted too, so a restart does not re-pause ---
	let engine3 = SyncEngine::open(cache.client.clone(), db).await.unwrap();
	assert!(
		!engine3.is_paused(pair).await,
		"the resume did not survive a restart"
	);

	std::fs::remove_dir_all(&local).ok();
}

/// CONTROL-24 — a mode change made while the pair is paused takes no effect until the resume: the
/// paused pair still refuses to sync, and the first pass after the resume runs under the NEW mode,
/// so a deletion staged while paused is mirrored (local-backup would have kept the remote copy).
#[shared_test_runtime]
async fn control_24_reconfigure_while_paused_deferred() {
	let sc = single_client(SyncMode::LocalBackup).await;
	for name in ["keep.txt", "gone.txt"] {
		write_file(&sc.local, name, content_for(name).as_slice());
	}
	let r1 = sc.sync().await;
	assert_eq!(r1.uploaded, 2, "{r1:?}");

	sc.engine.pause_pair(sc.pair).await.unwrap();
	sc.engine
		.reconfigure_pair(sc.pair, SyncMode::TwoWay, Backlog::Propagate)
		.await
		.unwrap();
	std::fs::remove_file(sc.local.join("gone.txt")).unwrap();

	let record = sc.engine.list_pairs().await.unwrap().remove(0);
	assert_eq!(record.mode, SyncMode::TwoWay, "the new mode is recorded");
	assert!(record.paused, "reconfiguring must not resume the pair");

	let paused = sc.sync().await;
	assert!(paused.paused, "the paused pair synced anyway: {paused:?}");
	assert_eq!(paused.remotely_trashed, 0, "{paused:?}");
	let (_d, files) = list_remote(&sc.resources).await;
	assert!(
		has_file(&files, "gone.txt"),
		"the deletion was mirrored while paused"
	);

	sc.engine.resume_pair(sc.pair).await.unwrap();
	let resumed = sc.sync().await;
	assert!(resumed.failures.is_empty(), "{resumed:?}");
	assert_eq!(
		resumed.remotely_trashed, 1,
		"the new mode must mirror the deletion staged while paused: {resumed:?}"
	);
	assert_eq!(
		resumed.uploaded, 0,
		"nothing is re-transferred: {resumed:?}"
	);
	assert_eq!(resumed.downloaded, 0, "{resumed:?}");
	let (_d, files) = list_remote(&sc.resources).await;
	assert!(
		!has_file(&files, "gone.txt"),
		"gone.txt still on the remote"
	);
	assert!(has_file(&files, "keep.txt"), "keep.txt lost");

	sc.cleanup();
}

#[ignore = "blocked: needs a concurrent control-op serialization harness (the verbs themselves now exist)"]
#[shared_test_runtime]
async fn control_25_concurrent_control_ops_serialized() {
	// plan: P1/P2 active; near-simultaneous remove(P1), pause(P2), add(P3); run all + stage changes
	// in P2/P3 => registry exactly {P1 absent, P2 paused, P3 present}; P2 change NOT synced, P3 IS;
	// P1 roots intact; no deadlock/panic/lost/dup entries.
}

/// CONTROL-ADD — every registered pair reloads on a fresh engine WITHOUT a re-add: `list_pairs`
/// reports each with its roots, mode and paused flag, the active pair syncs a change staged while
/// down on its persisted baseline (no redundant transfer), and the paused one still refuses.
/// CONTROL-23 covers the paused flag alone; this adds the registry and a second, active pair.
#[shared_test_runtime]
async fn control_add_persisted_pairs_autoload_on_fresh_start() {
	let (resources, cache, _root, local_active) = raw_setup("cauto_a").await;
	// Each pair gets its own remote subfolder, as in CONTROL-19.
	let mut remotes = Vec::new();
	for name in ["cauto_active", "cauto_paused"] {
		let dir = cache
			.client
			.create_dir(
				&DirType::<Normal>::Dir(std::borrow::Cow::Borrowed(&resources.dir)),
				name,
			)
			.await
			.unwrap();
		remotes.push(dir);
	}
	let (remote_active, remote_paused) = (remotes[0].uuid(), remotes[1].uuid());
	let local_paused = fresh_local_dir("cauto_p");
	write_file(&local_active, "a.txt", b"active");
	write_file(&local_paused, "p.txt", b"paused");
	let db = temp_cache_path();

	// --- session 1: register and baseline both, pause one ---
	let (active, paused) = {
		let engine = SyncEngine::open(cache.client.clone(), db.clone())
			.await
			.unwrap();
		let active = prepare_and_confirm(
			&engine,
			local_active.clone(),
			remote_active,
			SyncMode::TwoWay,
		)
		.await
		.unwrap();
		let paused = prepare_and_confirm(
			&engine,
			local_paused.clone(),
			remote_paused,
			SyncMode::LocalToRemote,
		)
		.await
		.unwrap();
		assert_eq!(engine.sync_once(active).await.unwrap().uploaded, 1);
		assert_eq!(engine.sync_once(paused).await.unwrap().uploaded, 1);
		engine.pause_pair(paused).await.unwrap();
		(active, paused)
	}; // engine dropped — "process shutdown"

	write_file(&local_active, "a_new.txt", b"staged while down");
	write_file(&local_paused, "p_new.txt", b"must not sync");

	// --- session 2: a fresh engine on the same db, no registration at all ---
	let engine = SyncEngine::open(cache.client.clone(), db).await.unwrap();
	let pairs = engine.list_pairs().await.unwrap();
	assert_eq!(pairs.len(), 2, "both pairs must reload: {pairs:?}");
	let reloaded_active = pairs.iter().find(|p| p.id == active).expect("active pair");
	let reloaded_paused = pairs.iter().find(|p| p.id == paused).expect("paused pair");
	assert_eq!(reloaded_active.remote_root, remote_active);
	assert_eq!(reloaded_active.mode, SyncMode::TwoWay);
	assert!(!reloaded_active.paused);
	assert_eq!(
		std::path::Path::new(&reloaded_active.local_root),
		dunce::canonicalize(&local_active).unwrap(),
		"the active pair's local root"
	);
	assert_eq!(reloaded_paused.remote_root, remote_paused);
	assert_eq!(reloaded_paused.mode, SyncMode::LocalToRemote);
	assert!(
		reloaded_paused.paused,
		"the pause must reload with the pair"
	);
	assert_eq!(
		std::path::Path::new(&reloaded_paused.local_root),
		dunce::canonicalize(&local_paused).unwrap(),
		"the paused pair's local root"
	);

	let r_active = engine.sync_once(active).await.unwrap();
	assert!(r_active.failures.is_empty(), "{r_active:?}");
	assert_eq!(
		(r_active.uploaded, r_active.downloaded),
		(1, 0),
		"only the staged file transfers — the baseline was reused: {r_active:?}"
	);
	let r_paused = engine.sync_once(paused).await.unwrap();
	assert!(
		r_paused.paused,
		"the reloaded paused pair synced: {r_paused:?}"
	);

	let (_d, active_files) = list_dir(&cache.client, &remotes[0]).await;
	assert!(has_file(&active_files, "a_new.txt"), "a_new.txt not pushed");
	let (_d, paused_files) = list_dir(&cache.client, &remotes[1]).await;
	assert!(
		!has_file(&paused_files, "p_new.txt"),
		"the paused pair pushed p_new.txt"
	);

	std::fs::remove_dir_all(&local_active).ok();
	std::fs::remove_dir_all(&local_paused).ok();
}

// The pause/resume half of this is now covered by CONTROL-01 (pause-already-paused,
// resume-already-running, an unknown id refused); what is left is the remove/re-add ordering.
#[ignore = "blocked: needs the remove/re-add half of the invalid-order verb matrix (double-remove, remove-then-sync, ...)"]
#[shared_test_runtime]
async fn control_add_invalid_order_control_verbs_idempotent() {
	// plan: add+converge a pair; remove() twice; pause() an already-paused pair; resume() a never-
	// paused pair; pause()/remove() an unknown id; run all => each redundant op a clean no-op or
	// clear error (no panic/deadlock/corruption), registry exactly correct, others sync normally,
	// no file deleted/transferred as a side effect.
}

#[ignore = "blocked: no public control-transition event stream — only per-pass SyncEvents exist, not added/paused/resumed/reconfigured/removed signals"]
#[shared_test_runtime]
async fn control_add_control_transition_events_emitted() {
	// plan: add, pause, resume, reconfigure, remove a pair while capturing the control event stream;
	// cross-check each op emits exactly one correct state-transition signal, no spurious/dup events,
	// ordering matches issued sequence, per-pass reports attributable to a pair + its control state.
}

#[ignore = "blocked: no public multi-pair config corruption seam — needs per-pair persisted-config fault injection"]
#[shared_test_runtime]
async fn control_add_partially_corrupted_multipair_config_isolated() {
	// plan: persist 3 pairs + converge; shut down; corrupt ONLY P2's persisted state; restart + run
	// all => P1/P3 auto-load + sync w/ reused baselines, P2 degrades safely (first-sync or marked
	// errored, never wipes a side), clear warning names P2, startup does not fail wholesale.
}

/// CONTROL-08 — overlapping LOCAL roots are refused, in every direction, with an error naming the
/// pair that already owns the folder. Two pairs sharing a subtree would each read the other's
/// writes as foreign changes and never converge, so the overlap is rejected at registration rather
/// than arbitrated later.
#[shared_test_runtime]
async fn control_08_nested_local_roots_deterministic() {
	let (resources, cache, _root, local) = raw_setup("c08").await;
	let engine = SyncEngine::open(cache.client.clone(), temp_cache_path())
		.await
		.unwrap();
	std::fs::create_dir_all(local.join("sub")).unwrap();
	let outer = local.parent().unwrap().to_path_buf();

	// Two SIBLING remote folders, so the local roots are the only thing under test.
	let root_dt = DirType::<Normal>::Dir(std::borrow::Cow::Borrowed(&resources.dir));
	let mine = cache.client.create_dir(&root_dt, "c08_mine").await.unwrap();
	let other = cache
		.client
		.create_dir(&root_dt, "c08_other")
		.await
		.unwrap();

	let p1 = prepare_and_confirm(&engine, local.clone(), mine.uuid(), SyncMode::TwoWay)
		.await
		.unwrap();

	for (label, candidate, expected) in [
		(
			"the same folder",
			local.clone(),
			"already syncs the local root",
		),
		(
			"a folder inside it",
			local.join("sub"),
			"is inside sync pair",
		),
		("a folder containing it", outer, "contains sync pair"),
	] {
		let error =
			match prepare_and_confirm(&engine, candidate.clone(), other.uuid(), SyncMode::TwoWay)
				.await
			{
				Ok(id) => panic!("{label} ({candidate:?}) was accepted as pair {id}"),
				Err(error) => error.to_string(),
			};
		assert!(
			error.contains(expected),
			"{label}: the refusal must say how the roots overlap, got {error}"
		);
	}

	// Every refusal left the registry untouched: the original pair, and only it, is registered.
	let pairs = engine.list_pairs().await.unwrap();
	assert_eq!(pairs.len(), 1, "{pairs:?}");
	assert_eq!(pairs[0].id, p1);

	// A disjoint local root against the second remote is still accepted.
	let elsewhere = fresh_local_dir("c08b");
	prepare_and_confirm(&engine, elsewhere.clone(), other.uuid(), SyncMode::TwoWay)
		.await
		.expect("a disjoint pair is accepted");

	std::fs::remove_dir_all(&local).ok();
	std::fs::remove_dir_all(&elsewhere).ok();
}

/// (add) — the overlap refusal must hold when two registrations run CONCURRENTLY, which is how an
/// app registering its pairs at startup issues them. The check reads the registry and then writes
/// to it with an await in between, so without serialization both calls see a registry neither has
/// written to yet and both commit — leaving exactly the overlapping pair of pairs that never
/// converges.
#[shared_test_runtime]
async fn control_add_concurrent_overlapping_registrations_refused() {
	let (resources, cache, _root, local) = raw_setup("c08c").await;
	let engine = SyncEngine::open(cache.client.clone(), temp_cache_path())
		.await
		.unwrap();
	let nested = local.join("sub");
	std::fs::create_dir_all(&nested).unwrap();

	// Two SIBLING remote folders, so the nested LOCAL roots are the only overlap.
	let root_dt = DirType::<Normal>::Dir(std::borrow::Cow::Borrowed(&resources.dir));
	let mine = cache
		.client
		.create_dir(&root_dt, "c08c_mine")
		.await
		.unwrap();
	let other = cache
		.client
		.create_dir(&root_dt, "c08c_other")
		.await
		.unwrap();

	let (outer, inner) = tokio::join!(
		prepare_and_confirm(&engine, local.clone(), mine.uuid(), SyncMode::TwoWay),
		prepare_and_confirm(&engine, nested.clone(), other.uuid(), SyncMode::TwoWay),
	);
	assert!(
		outer.is_ok() != inner.is_ok(),
		"exactly one of two overlapping registrations may win: {outer:?} / {inner:?}"
	);
	let pairs = engine.list_pairs().await.unwrap();
	assert_eq!(
		pairs.len(),
		1,
		"the refused registration must leave nothing behind: {pairs:?}"
	);

	std::fs::remove_dir_all(&local).ok();
}

/// CONTROL-09b — the nesting the CACHE cannot see: a folder created seconds ago by another client
/// has no cached ancestry at all, so registering a pair on it used to be allowed and left two pairs
/// fighting over one subtree. The check asks the server for the chain instead, so the refusal does
/// not depend on the cache having caught up.
#[shared_test_runtime]
async fn control_09b_nested_remote_root_refused_before_the_cache_knows_it() {
	let (resources, cache, _root, local_a) = raw_setup("c09ba").await;
	let local_b = fresh_local_dir("c09bb");
	let engine = SyncEngine::open(cache.client.clone(), temp_cache_path())
		.await
		.unwrap();

	let root_dt = DirType::<Normal>::Dir(std::borrow::Cow::Borrowed(&resources.dir));
	let docs = cache
		.client
		.create_dir(&root_dt, "c09b_docs")
		.await
		.unwrap();
	prepare_and_confirm(&engine, local_a.clone(), docs.uuid(), SyncMode::TwoWay)
		.await
		.unwrap();

	// Created through the OTHER client, and used at once: this engine's cache has never heard of it
	// (and if the socket beats us to it, the answer must be the same one).
	let fresh = resources
		.client
		.create_dir(
			&DirType::<Normal>::Dir(std::borrow::Cow::Owned(docs.clone())),
			"c09b_fresh",
		)
		.await
		.unwrap();
	let error = prepare_and_confirm(&engine, local_b.clone(), fresh.uuid(), SyncMode::TwoWay)
		.await
		.expect_err("a remote root inside another pair's root must be refused, cached or not")
		.to_string();
	assert!(
		error.contains("inside sync pair"),
		"the refusal must name the nesting: {error}"
	);

	// The other direction, equally uncached: a pair on a folder that CONTAINS an existing pair's
	// remote root. `c09b_outer` is brand new, so nothing relates it to `docs` but the server.
	let outer = resources
		.client
		.create_dir(&root_dt, "c09b_outer")
		.await
		.unwrap();
	let inner = resources
		.client
		.create_dir(
			&DirType::<Normal>::Dir(std::borrow::Cow::Owned(outer.clone())),
			"c09b_inner",
		)
		.await
		.unwrap();
	let pair_inner = prepare_and_confirm(&engine, local_b.clone(), inner.uuid(), SyncMode::TwoWay)
		.await
		.expect("a disjoint pair is accepted");
	let local_c = fresh_local_dir("c09bc");
	let error = prepare_and_confirm(&engine, local_c.clone(), outer.uuid(), SyncMode::TwoWay)
		.await
		.expect_err("a remote root containing another pair's root must be refused")
		.to_string();
	assert!(
		error.contains("contains sync pair"),
		"the refusal must name the containment: {error}"
	);

	// Exactly the two accepted pairs are registered; neither refusal left anything behind.
	let pairs = engine.list_pairs().await.unwrap();
	assert_eq!(pairs.len(), 2, "{pairs:?}");
	assert!(pairs.iter().any(|p| p.id == pair_inner), "{pairs:?}");

	std::fs::remove_dir_all(&local_a).ok();
	std::fs::remove_dir_all(&local_b).ok();
	std::fs::remove_dir_all(&local_c).ok();
}

/// CONTROL-09c — a registered pair whose remote root someone else DELETED must not wedge every
/// later registration. A registration walks each registered root's ancestry on the server, so a
/// root that will not resolve would refuse a registration the caller never asked about. The server
/// answers for a deleted folder in one of two ways: as trashed (with `Trash` as its parent) until
/// the backend purges it, then as not found. Either answer leaves the pair relating to nothing,
/// and the new pair goes in. Both states are pinned here: a root deleted for good between its
/// pair's preparation and its confirmation (which does not check the remote root again), once the
/// server no longer finds it, and a trashed root for the one still in the trash.
#[shared_test_runtime]
async fn control_09c_a_deleted_pair_root_does_not_block_a_new_pair() {
	let (resources, cache, _root, local_a) = raw_setup("c09ca").await;
	let local_b = fresh_local_dir("c09cb");
	let local_gone = fresh_local_dir("c09cg");
	// The engine's client has no cache, so every overlap decision below is the server walk's. With
	// one, the cache hears of the nested folder below before its registration and refuses it first,
	// and the walk past the gone roots to the live pair is never exercised.
	let engine = SyncEngine::open(derive_client(&cache.client), temp_cache_path())
		.await
		.unwrap();

	// A pair whose remote root has been purged: prepared while the root exists, confirmed once the
	// server no longer finds it.
	let root_dt = DirType::<Normal>::Dir(std::borrow::Cow::Borrowed(&resources.dir));
	let gone = cache
		.client
		.create_dir(&root_dt, "c09c_gone")
		.await
		.unwrap();
	let gone_uuid = gone.uuid();
	let PairPreparation::Confirmable { token, .. } = engine
		.prepare_pair(
			&PairParams {
				local_root: local_gone.clone(),
				remote_root: gone_uuid,
				mode: SyncMode::TwoWay,
			},
			&mut |_| {},
		)
		.await
		.unwrap()
	else {
		panic!("an existing remote root next to no other pair is refused nothing");
	};
	resources.client.delete_dir_permanently(gone).await.unwrap();
	let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
	loop {
		match resources.client.get_dir(gone_uuid).await {
			Err(error) if error.kind() == ErrorKind::FolderNotFound => break,
			found => assert!(
				tokio::time::Instant::now() < deadline,
				"the server still finds the folder deleted for good: {found:?}"
			),
		}
		tokio::time::sleep(Duration::from_secs(2)).await;
	}
	engine
		.confirm_pair(&token)
		.await
		.expect("the first pair registers without the server being asked about its root again");

	let mut doomed = cache
		.client
		.create_dir(&root_dt, "c09c_doomed")
		.await
		.unwrap();
	let doomed_uuid = doomed.uuid();
	prepare_and_confirm(&engine, local_a.clone(), doomed_uuid, SyncMode::TwoWay)
		.await
		.expect(
			"a pair must register even when another pair's remote root is gone from the server",
		);

	// Another client trashes the pair's remote root. It is deleted for good only at the end, as the
	// backend purges a deleted folder seconds later; the first pair already stands for that state.
	// The trash lock is held from here to that delete: another test's account-wide empty-trash
	// would otherwise purge `doomed` mid-test, and the registrations below would never see it
	// trashed.
	let _trash_lock = resources
		.client
		.acquire_lock_with_default(test_utils::locks::TRASH)
		.await
		.unwrap();
	resources.client.trash_dir(&mut doomed).await.unwrap();
	assert_eq!(
		*resources
			.client
			.get_dir(doomed_uuid)
			.await
			.unwrap()
			.parent(),
		ParentUuid::Trash(resources.dir.uuid()),
		"the walks below must find the pair's root trashed, not gone"
	);

	// A brand-new sibling folder, plainly disjoint from the deleted ones. Registering it must not
	// fail on the OTHER pairs' roots failing to resolve.
	let fresh = cache
		.client
		.create_dir(&root_dt, "c09c_fresh")
		.await
		.unwrap();
	let pair_b = prepare_and_confirm(&engine, local_b.clone(), fresh.uuid(), SyncMode::TwoWay)
		.await
		.expect("a disjoint pair must register even when another pair's remote root is trashed");

	let pairs = engine.list_pairs().await.unwrap();
	assert_eq!(pairs.len(), 3, "{pairs:?}");
	assert!(pairs.iter().any(|p| p.id == pair_b), "{pairs:?}");

	// The registration still relates what it CAN: a root nested under the surviving pair is
	// refused, so passing over the gone roots did not degrade the check itself.
	let nested = resources
		.client
		.create_dir(
			&DirType::<Normal>::Dir(std::borrow::Cow::Owned(fresh.clone())),
			"c09c_nested",
		)
		.await
		.unwrap();
	let local_c = fresh_local_dir("c09cc");
	let error = prepare_and_confirm(&engine, local_c.clone(), nested.uuid(), SyncMode::TwoWay)
		.await
		.expect_err("a remote root inside a live pair's root must still be refused")
		.to_string();
	assert!(
		error.contains("inside sync pair"),
		"the refusal must name the nesting: {error}"
	);

	resources
		.client
		.delete_dir_permanently(doomed)
		.await
		.unwrap();
	std::fs::remove_dir_all(&local_a).ok();
	std::fs::remove_dir_all(&local_b).ok();
	std::fs::remove_dir_all(&local_c).ok();
	std::fs::remove_dir_all(&local_gone).ok();
}

/// CONTROL-09d — a pair whose remote root another client deletes while the engine runs. The cache
/// drops the root from its registrations without telling the engine's handle of it, so the pass
/// after must not take that handle for a live subscription and wait out the 15 minutes the cache
/// would never converge the root in: it asks the cache again and fails at once, as a pass of an
/// engine opened after the deletion does.
#[shared_test_runtime]
async fn control_09d_a_pass_over_a_root_deleted_under_the_engine_fails_at_once() {
	let (resources, cache, _root, local) = raw_setup("c09d").await;
	let engine = SyncEngine::open(cache.client.clone(), temp_cache_path())
		.await
		.unwrap();
	let root_dt = DirType::<Normal>::Dir(std::borrow::Cow::Borrowed(&resources.dir));
	let mut doomed = cache
		.client
		.create_dir(&root_dt, "c09d_doomed")
		.await
		.unwrap();
	let doomed_uuid = doomed.uuid();
	let pair = prepare_and_confirm(&engine, local.clone(), doomed_uuid, SyncMode::TwoWay)
		.await
		.unwrap();
	engine
		.sync_once(pair)
		.await
		.expect("the pair syncs while its remote root exists");

	// Held from here to the delete, so another test's account-wide empty-trash cannot purge
	// `doomed` mid-test.
	let _trash_lock = resources
		.client
		.acquire_lock_with_default(test_utils::locks::TRASH)
		.await
		.unwrap();
	resources.client.trash_dir(&mut doomed).await.unwrap();
	assert!(
		poll_for_item_absent(cache.db_path(), doomed_uuid, CACHE_CONVERGE_TIMEOUT).await,
		"the cache never heard the pair's remote root was trashed"
	);

	let failed = tokio::time::timeout(Duration::from_secs(120), engine.sync_once(pair))
		.await
		.expect("the pass waited for a remote root the cache no longer tracks")
		.expect_err("a pass over a trashed remote root cannot succeed");
	assert_eq!(
		failed.kind(),
		ErrorKind::InvalidState,
		"the cache's refusal of the trashed root, not a wait that ran out: {failed}"
	);

	resources
		.client
		.delete_dir_permanently(doomed)
		.await
		.unwrap();
	std::fs::remove_dir_all(&local).ok();
}

/// CONTROL-09 — overlapping REMOTE roots are refused: the same remote folder outright, and a
/// nested one whether or not the cache can already relate the two uuids.
#[shared_test_runtime]
async fn control_09_nested_remote_roots_deterministic() {
	let (resources, cache, _root, local_a) = raw_setup("c09a").await;
	let local_b = fresh_local_dir("c09b");
	let engine = SyncEngine::open(cache.client.clone(), temp_cache_path())
		.await
		.unwrap();

	// The pair's root is a SUBFOLDER, so a later sibling folder is genuinely disjoint from it.
	let root_dt = DirType::<Normal>::Dir(std::borrow::Cow::Borrowed(&resources.dir));
	let docs = cache.client.create_dir(&root_dt, "c09_docs").await.unwrap();
	let remote = docs.uuid();
	let p1 = prepare_and_confirm(&engine, local_a.clone(), remote, SyncMode::TwoWay)
		.await
		.unwrap();

	// The SAME remote folder from a different local root: refused without needing the cache.
	let error = prepare_and_confirm(&engine, local_b.clone(), remote, SyncMode::TwoWay)
		.await
		.expect_err("two pairs may not share one remote root")
		.to_string();
	assert!(
		error.contains("already syncs the remote root"),
		"the refusal must name the conflict: {error}"
	);

	// A folder INSIDE the pair's remote root, once the cache has learned about it.
	let nested = cache
		.client
		.create_dir(
			&DirType::<Normal>::Dir(std::borrow::Cow::Owned(docs.clone())),
			"reports",
		)
		.await
		.unwrap();
	assert!(
		poll_for_item(cache.db_path(), nested.uuid(), CACHE_CONVERGE_TIMEOUT).await,
		"cache never observed the nested remote folder"
	);
	let error = prepare_and_confirm(&engine, local_b.clone(), nested.uuid(), SyncMode::TwoWay)
		.await
		.expect_err("a remote root inside another pair's root must be refused")
		.to_string();
	assert!(
		error.contains("inside sync pair"),
		"the refusal must name the nesting: {error}"
	);

	// Only ONE pair is registered: every refusal left the registry alone.
	let pairs = engine.list_pairs().await.unwrap();
	assert_eq!(pairs.len(), 1, "{pairs:?}");
	assert_eq!(pairs[0].id, p1);

	// Disjoint roots are still fine — the check rejects overlap, not multi-pair use.
	let sibling = cache
		.client
		.create_dir(&root_dt, "c09_sibling")
		.await
		.unwrap();
	prepare_and_confirm(&engine, local_b.clone(), sibling.uuid(), SyncMode::TwoWay)
		.await
		.expect("a disjoint pair is accepted");
	assert_eq!(engine.list_pairs().await.unwrap().len(), 2);

	std::fs::remove_dir_all(&local_a).ok();
	std::fs::remove_dir_all(&local_b).ok();
}
