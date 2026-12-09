//! Shared harness for the grouped sync-engine test suite.
//!
//! The suite is ONE integration-test binary (`sync_suite`) with one module per category (see
//! `sync_suite.rs`). Every category module does `use crate::harness::*;` for the suite's scaffolding
//! below (single-client and two-client setups, listing and staging helpers), and
//! `use crate::helpers::*;` for what it shares with the other engine test targets: fresh local dirs,
//! byte-exact tree comparison (ignoring the engine's quarantine bin) and a deterministic multi-pass
//! convergence helper.
//!
//! These are LIVE tests against the real backend (via `test_utils::RESOURCES`); each test scopes to
//! its own fresh remote dir (auto-cleaned) so they stay account-size-independent.

use std::{
	borrow::Cow,
	path::{Path, PathBuf},
	time::Duration,
};

use filen_sdk_rs::auth::Client;
use filen_sdk_rs::fs::{
	HasUUID,
	categories::{DirType, Normal},
	dir::RemoteDirectory,
	file::RemoteFile,
};
use filen_sdk_rs::sync_engine::{
	PairId, PlanOutcome, SyncEngine, SyncEvent, SyncMode, SyncReport, WatchHandle,
};
use uuid::Uuid;

#[cfg(feature = "malformed")]
use filen_sdk_rs::crypto::shared::MetaCrypter;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

use crate::helpers::*;

/// Whether this process is refused a file whose mode grants nothing. It is not when it runs as
/// root (or with `CAP_DAC_OVERRIDE`), and a test that relies on a chmod to deny access then has
/// nothing to observe.
#[cfg(unix)]
pub fn permissions_enforced() -> bool {
	let probe = tempfile::NamedTempFile::new().unwrap();
	std::fs::set_permissions(probe.path(), std::fs::Permissions::from_mode(0o000)).unwrap();
	let denied = std::fs::File::open(probe.path()).is_err();
	std::fs::set_permissions(probe.path(), std::fs::Permissions::from_mode(0o600)).unwrap();
	// Dropping `probe` removes the file.
	denied
}

/// Applies a temporary mode to a path and puts the previous one back on drop, so a test that
/// panics part-way does not leave behind a file it cannot read or a directory it cannot delete.
#[cfg(unix)]
pub struct ModeGuard {
	path: PathBuf,
	mode: u32,
}

#[cfg(unix)]
impl ModeGuard {
	pub fn new(path: impl Into<PathBuf>, temp_mode: u32) -> Self {
		let path = path.into();
		let mode = std::fs::metadata(&path).unwrap().permissions().mode();
		std::fs::set_permissions(&path, std::fs::Permissions::from_mode(temp_mode)).unwrap();
		Self { path, mode }
	}
}

#[cfg(unix)]
impl Drop for ModeGuard {
	fn drop(&mut self) {
		// Best effort: a failure here must not turn a test's own panic into an abort.
		let _ = std::fs::set_permissions(&self.path, std::fs::Permissions::from_mode(self.mode));
	}
}

/// Where `rel` sits in the engine's local bin under `root`, whichever day's bucket holds it (the
/// bin is filed as `.filen-sync-trash/YYYY-MM-DD/<rel>`, by the UTC day the item was binned):
/// `None` when no bucket does. A test cannot name the bucket up front without racing midnight, so it
/// looks the item up instead. Panics when several buckets hold `rel`, which no single test bins.
pub fn binned(root: &Path, rel: &str) -> Option<PathBuf> {
	let Ok(buckets) = std::fs::read_dir(root.join(".filen-sync-trash")) else {
		return None;
	};
	let mut found: Vec<PathBuf> = buckets
		.map(|bucket| bucket.unwrap().path().join(rel))
		.filter(|path| path.symlink_metadata().is_ok())
		.collect();
	assert!(
		found.len() <= 1,
		"{rel:?} sits in several buckets: {found:?}"
	);
	found.pop()
}

/// Assert two local trees are identical, naming the first divergence.
pub fn assert_trees_identical(a: &Path, b: &Path, label_a: &str, label_b: &str) {
	assert_tree_maps_identical(&walk_tree(a), &walk_tree(b), label_a, label_b);
}

/// Each watched side's health and local tree, for a watch test's failure message. A watch that
/// stops syncing says nothing on its own: its loop runs on a runtime worker, whose log output the
/// test harness does not capture.
pub fn describe_watches(sides: &[(&str, &WatchHandle, &Path)]) -> String {
	sides
		.iter()
		.map(|(label, handle, local)| {
			format!(
				"side {label}: {:?}; local tree {:?}",
				*handle.status().borrow(),
				walk_tree(local).keys().collect::<Vec<_>>()
			)
		})
		.collect::<Vec<_>>()
		.join("\n")
}

/// List the (dirs, files) directly under the remote directory `dir` through `client` (ground
/// truth).
pub async fn list_dir(
	client: &Client,
	dir: &RemoteDirectory,
) -> (Vec<RemoteDirectory>, Vec<RemoteFile>) {
	client
		.list_dir(
			&DirType::<Normal>::Dir(Cow::Borrowed(dir)),
			None::<&fn(u64, Option<u64>)>,
		)
		.await
		.unwrap()
}

/// Upload `data` as `name` directly under the remote directory `parent` through `client`,
/// returning the created file.
pub async fn upload_to(client: &Client, parent: Uuid, name: &str, data: &[u8]) -> RemoteFile {
	let builder = client.make_file_builder(name, parent).unwrap();
	client.upload_file(builder, data).await.unwrap()
}

impl TestCache {
	/// Wait until this cache (an engine's remote view) holds `uuid`, panicking after
	/// [`CACHE_CONVERGE_TIMEOUT`].
	pub async fn cache_sees(&self, uuid: Uuid) {
		assert!(
			poll_for_item(self.db_path(), uuid, CACHE_CONVERGE_TIMEOUT).await,
			"cache never observed item {uuid}"
		);
	}

	/// Wait until this cache (an engine's remote view) no longer holds `uuid`, panicking after
	/// [`CACHE_CONVERGE_TIMEOUT`].
	pub async fn cache_drops(&self, uuid: Uuid) {
		assert!(
			poll_for_item_absent(self.db_path(), uuid, CACHE_CONVERGE_TIMEOUT).await,
			"cache never dropped item {uuid}"
		);
	}
}

/// A single-client sync setup: one engine on its own derived cache, a fresh local dir, and a fresh
/// auto-cleaned remote dir already converged into the cache.
pub struct SingleClient {
	pub resources: test_utils::TestResources,
	pub cache: TestCache,
	pub engine: SyncEngine,
	pub pair: i64,
	pub local: PathBuf,
	pub remote: Uuid,
}

impl SingleClient {
	/// One sync pass; panics on engine error (per-action errors are still in the returned report).
	pub async fn sync(&self) -> SyncReport {
		self.engine.sync_once(self.pair).await.expect("sync_once")
	}

	pub fn cleanup(&self) {
		std::fs::remove_dir_all(&self.local).ok();
	}

	/// [`TestCache::cache_sees`] on the engine's cache.
	pub async fn cache_sees(&self, uuid: Uuid) {
		self.cache.cache_sees(uuid).await;
	}

	/// [`TestCache::cache_drops`] on the engine's cache.
	pub async fn cache_drops(&self, uuid: Uuid) {
		self.cache.cache_drops(uuid).await;
	}

	/// The pair's remote root as a `DirType`, for the client's list and create calls.
	pub fn root_dirtype(&self) -> DirType<'_, Normal> {
		DirType::Dir(Cow::Borrowed(&self.resources.dir))
	}

	/// Upload `data` as `name` directly under the remote root through the resources' client (the
	/// base client whose writes the derived cache observes).
	pub async fn upload_root(&self, name: &str, data: &[u8]) -> RemoteFile {
		let parent = self.resources.dir.uuid();
		upload_to(&self.resources.client, parent, name, data).await
	}

	/// List the (dirs, files) directly under the remote root through the resources' client.
	pub async fn list_root(&self) -> (Vec<RemoteDirectory>, Vec<RemoteFile>) {
		list_dir(&self.resources.client, &self.resources.dir).await
	}

	/// List the (dirs, files) directly under the remote directory `dir` through the resources'
	/// client.
	pub async fn list_dir(&self, dir: &RemoteDirectory) -> (Vec<RemoteDirectory>, Vec<RemoteFile>) {
		list_dir(&self.resources.client, dir).await
	}

	/// [`upload_root`](Self::upload_root) through the cache's client, the one the engine itself
	/// writes with, instead of the resources' client.
	pub async fn cache_upload_root(&self, name: &str, data: &[u8]) -> RemoteFile {
		upload_to(&self.cache.client, self.resources.dir.uuid(), name, data).await
	}

	/// [`list_root`](Self::list_root) through the cache's client (ground truth).
	pub async fn cache_list_root(&self) -> (Vec<RemoteDirectory>, Vec<RemoteFile>) {
		list_dir(&self.cache.client, &self.resources.dir).await
	}
}

/// `plan_pair` once the cache holds `pair`'s remote root converged. Unlike a pass, a dry run does
/// not wait for the cache's listing: it fails with `StaleState` at once while a resync is relisting
/// the root (the gap-check after the socket's subscription or a reconnect, a hole), and its caller
/// asks again. Asked again here every half second, for as long as a pass would wait on the cache.
pub async fn plan_settled(engine: &SyncEngine, pair: PairId) -> PlanOutcome {
	let deadline = tokio::time::Instant::now() + CACHE_CONVERGE_TIMEOUT;
	loop {
		match engine.plan_pair(pair).await {
			Ok(plan) => return plan,
			Err(e)
				if e.kind() == filen_sdk_rs::ErrorKind::StaleState
					&& tokio::time::Instant::now() < deadline =>
			{
				tokio::time::sleep(Duration::from_millis(500)).await;
			}
			Err(e) => panic!("plan_pair: {e:?}"),
		}
	}
}

/// Waits until `cache` has a converged listing of `root`, and fails the test if it never does, so
/// a setup timeout does not surface later as an unrelated failure. Uses `since = 0`: the initial
/// resync `TestCache::new` started may already have finished.
pub async fn settle_cache(cache: &TestCache, root: Uuid, timeout: Duration) {
	assert!(
		wait_for_converged_resync(&cache.messages, root, 0, timeout).await,
		"initial resync of remote root never converged"
	);
}

/// Build a single-client setup in `mode`, with the (empty) remote converged into the cache.
pub async fn single_client(mode: SyncMode) -> SingleClient {
	let resources = test_utils::RESOURCES.get_resources().await;
	let remote: Uuid = resources.dir.uuid();
	let cache = TestCache::new(&resources.client, remote).await;
	settle_cache(&cache, remote, CACHE_CONVERGE_TIMEOUT).await;
	let local = fresh_local_dir("sc");
	let engine = SyncEngine::open(cache.client.clone(), temp_cache_path())
		.await
		.unwrap();
	let pair = prepare_and_confirm(&engine, local.clone(), remote, mode)
		.await
		.unwrap();
	SingleClient {
		resources,
		cache,
		engine,
		pair,
		local,
		remote,
	}
}

/// Stage two directories under the single client's remote root whose names differ only in case
/// (`upper`, `lower`), each holding a `notes.txt` whose bytes are its directory's name, and wait for
/// the cache to hold all four items. Returns `(upper, lower)`.
///
/// The server dedups a parent's children case-insensitively on a client-supplied name hash, so the
/// second directory goes through `create_dir_with_name_hash` with a hash that does not match its
/// name. Asserts the remote really holds both before returning.
#[cfg(feature = "malformed")]
pub async fn stage_case_colliding_dirs(
	sc: &SingleClient,
	upper: &str,
	lower: &str,
) -> (
	filen_sdk_rs::fs::dir::RemoteDirectory,
	filen_sdk_rs::fs::dir::RemoteDirectory,
) {
	let client = &sc.cache.client;
	let root = sc.root_dirtype();
	let upper_dir = client.create_dir(&root, upper).await.unwrap();
	let bypass = client.hash_name(&format!("{lower}-case-collision-bypass"));
	let lower_dir = client
		.create_dir_with_name_hash(&root, lower, &bypass)
		.await
		.unwrap();
	for dir in [&upper_dir, &lower_dir] {
		let name = filen_sdk_rs::fs::HasName::name(dir).unwrap();
		let builder = client.make_file_builder("notes.txt", dir.uuid()).unwrap();
		let file = client.upload_file(builder, name.as_bytes()).await.unwrap();
		for uuid in [dir.uuid(), file.uuid()] {
			assert!(
				poll_for_item(sc.cache.db_path(), uuid, CACHE_CONVERGE_TIMEOUT).await,
				"the cache never observed {name}"
			);
		}
	}

	let (dirs, _files) = client
		.list_dir(&root, None::<&fn(u64, Option<u64>)>)
		.await
		.unwrap();
	let colliding = dirs
		.iter()
		.filter_map(filen_sdk_rs::fs::HasName::name)
		.filter(|n| n.eq_ignore_ascii_case(upper))
		.count();
	assert_eq!(
		colliding, 2,
		"precondition: the remote must hold both case-colliding dirs"
	);
	(upper_dir, lower_dir)
}

/// Stage a directory per name in `names` under the single client's remote root, each spelled
/// exactly as given — names no conforming client writes included: their metadata is encrypted with
/// the client's own crypter, so each decodes to its name, and its name hash is the one a client
/// spelling it so would send, so the server keeps two spellings of one name apart as it would for
/// two clients. Waits for the cache to hold all of them, and returns their uuids in order.
#[cfg(feature = "malformed")]
pub async fn stage_named_dirs(sc: &SingleClient, names: &[&str]) -> Vec<Uuid> {
	let client = &sc.resources.client;
	let root = sc.root_dirtype();
	let mut uuids = Vec::with_capacity(names.len());
	for name in names {
		let json = serde_json::json!({ "name": name }).to_string();
		let meta = client.crypter().encrypt_meta(&json).await;
		uuids.push(
			client
				.create_malformed_dir(&root, name, &meta.0)
				.await
				.unwrap(),
		);
	}
	for (name, uuid) in names.iter().zip(&uuids) {
		assert!(
			poll_for_item(sc.cache.db_path(), *uuid, CACHE_CONVERGE_TIMEOUT).await,
			"the cache never observed {name:?}"
		);
	}
	uuids
}

/// `events` without the [`SyncEvent::AwaitingRemote`] a pass sends before its `PassStarted` when
/// the cache has not yet converged the pair's remote root, which against the live backend depends
/// on how far the cache's listing has got.
pub fn pass_events(events: &[SyncEvent]) -> &[SyncEvent] {
	match events {
		[SyncEvent::AwaitingRemote, rest @ ..] => rest,
		_ => events,
	}
}

/// Assert a `SyncReport` is a perfectly clean no-op (every counter zero, no conflicts/errors). This
/// is the observable form of self-write loop-freedom: after convergence, the engine's own writes
/// must NOT generate any further transferring/deleting work.
pub fn assert_noop(r: &SyncReport) {
	assert_eq!(r.uploaded, 0, "no-op expected, got upload: {r:?}");
	assert_eq!(r.downloaded, 0, "no-op expected, got download: {r:?}");
	assert_eq!(r.local_dirs_created, 0, "{r:?}");
	assert_eq!(r.remote_dirs_created, 0, "{r:?}");
	assert_eq!(r.locally_deleted, 0, "{r:?}");
	assert_eq!(r.remotely_trashed, 0, "{r:?}");
	assert_eq!(r.moved_remote, 0, "{r:?}");
	assert_eq!(r.moved_local, 0, "{r:?}");
	assert_eq!(r.conflicts.len(), 0, "{r:?}");
	assert_eq!(r.held_deletions(), 0, "{r:?}");
	assert!(r.failures.is_empty(), "{r:?}");
	assert!(r.halted.is_none(), "{r:?}");
	assert!(r.deletion_decision.is_none(), "{r:?}");
}

/// Whether `report` holds back `names` — the top-level directories [`stage_case_colliding_dirs`]
/// made — as a remote name collision, and nothing for any other reason: the twins and the files
/// under them, which fold together too.
#[cfg(feature = "malformed")]
pub fn holds_back_remote_twins(report: &SyncReport, names: [&str; 2]) -> bool {
	let held: std::collections::BTreeSet<&str> = report
		.unsyncable
		.iter()
		.filter(|path| {
			path.reason == filen_sdk_rs::sync_engine::UnsyncableReason::RemoteNameCollision
		})
		.map(|path| path.rel_path.as_str())
		.collect();
	report.unsyncable.len() == held.len()
		&& names.iter().all(|name| held.contains(name))
		&& held.iter().all(|path| {
			names
				.iter()
				.any(|name| path.split('/').next() == Some(name))
		})
}

/// Two independent client+cache+engine stacks syncing the SAME remote dir, each with its own local
/// dir — for two-way / convergence / conflict / contention tests.
pub struct TwoClients {
	pub resources: test_utils::TestResources,
	pub cache_a: TestCache,
	pub cache_b: TestCache,
	pub engine_a: SyncEngine,
	pub engine_b: SyncEngine,
	pub pair_a: i64,
	pub pair_b: i64,
	pub local_a: PathBuf,
	pub local_b: PathBuf,
	pub remote: Uuid,
}

impl TwoClients {
	pub fn peer_a(&self) -> Peer<'_> {
		Peer {
			engine: &self.engine_a,
			pair: self.pair_a,
		}
	}

	pub fn peer_b(&self) -> Peer<'_> {
		Peer {
			engine: &self.engine_b,
			pair: self.pair_b,
		}
	}

	pub fn cleanup(&self) {
		std::fs::remove_dir_all(&self.local_a).ok();
		std::fs::remove_dir_all(&self.local_b).ok();
	}

	/// Upload `data` as `name` directly under the shared remote root through the resources' client
	/// (the ground-truth writer neither stack owns).
	pub async fn upload_root(&self, name: &str, data: &[u8]) -> RemoteFile {
		let parent = self.resources.dir.uuid();
		upload_to(&self.resources.client, parent, name, data).await
	}

	/// List the (dirs, files) directly under the shared remote root through the resources' client.
	pub async fn list_root(&self) -> (Vec<RemoteDirectory>, Vec<RemoteFile>) {
		list_dir(&self.resources.client, &self.resources.dir).await
	}
}

/// Build two clients on one shared remote dir, both in `mode`.
pub async fn two_clients(mode: SyncMode) -> TwoClients {
	two_clients_on(test_utils::RESOURCES.get_resources().await, mode).await
}

/// [`two_clients`] on a remote dir the caller already made — for a test that has to do something
/// between creating the dir and starting either stack.
pub async fn two_clients_on(resources: test_utils::TestResources, mode: SyncMode) -> TwoClients {
	let remote: Uuid = resources.dir.uuid();
	let cache_a = TestCache::new(&resources.client, remote).await;
	let cache_b = TestCache::new(&resources.client, remote).await;
	let local_a = fresh_local_dir("a");
	let local_b = fresh_local_dir("b");
	let engine_a = SyncEngine::open(cache_a.client.clone(), temp_cache_path())
		.await
		.unwrap();
	let engine_b = SyncEngine::open(cache_b.client.clone(), temp_cache_path())
		.await
		.unwrap();
	let pair_a = prepare_and_confirm(&engine_a, local_a.clone(), remote, mode)
		.await
		.unwrap();
	let pair_b = prepare_and_confirm(&engine_b, local_b.clone(), remote, mode)
		.await
		.unwrap();
	TwoClients {
		resources,
		cache_a,
		cache_b,
		engine_a,
		engine_b,
		pair_a,
		pair_b,
		local_a,
		local_b,
		remote,
	}
}
