//! Live tests of the sync engine's mobile binding: `JsClient::open_sync_engine` and the objects it
//! hands out, driven only through what the binding exports, the way the app's JS drives them.
//!
//! Run: `cargo test -p filen-sdk-rs -F uniffi,sync-engine --test sync_engine_js_tests --
//! --test-threads=1` (needs TEST_EMAIL / TEST_PASSWORD, and TEST_SHARE_EMAIL /
//! TEST_SHARE_PASSWORD for the second account a refused open uses).

// The sync engine's and the cache's futures nest deep enough that computing the layout of a
// future awaiting them overflows the default limit of 128 queries.
#![recursion_limit = "256"]

use std::{
	borrow::Cow,
	collections::BTreeSet,
	path::{Path, PathBuf},
	sync::{Arc, Mutex},
};

use filen_macros::shared_test_runtime;
use filen_sdk_rs::{
	Error, ErrorKind,
	auth::{Client, JsClient, http::JsClientConfig, js_impls::UnauthJsClient},
	cache::js_impl::{CacheStatusListener, CacheStatusMessage, ResyncProgressMessage},
	fs::{
		HasName, HasUUID,
		categories::{DirType, Normal},
	},
	js::ManagedFuture,
	sync_engine::{
		Backlog, ConflictReason, ConflictResolution, FullPassReason, IgnoreLevel, JsSyncEngine,
		JsSyncWatch, PauseMode, PlannedConflict, PlannedNodeKind, SyncEngineListener,
		SyncEventMessage, SyncMode, SyncPairParams, SyncPassEvent, SyncPassReport, SyncRefusal,
		SyncRemoteRootCheck, WatchState, WatchStatus,
	},
};
use uuid::Uuid;

mod helpers;
use helpers::{CACHE_CONVERGE_TIMEOUT, poll_for_item, poll_until};

/// A `JsClient` for `base`'s account, made the way the app restores a session.
fn js_client(base: &Client) -> JsClient {
	let config = JsClientConfig {
		concurrency: None,
		rate_limit_per_sec: None,
		upload_bandwidth_kilobytes_per_sec: None,
		download_bandwidth_kilobytes_per_sec: None,
		log_level: None,
		file_io_memory_budget: None,
		thumbnail_mem_budget: None,
		thumbnail_max_source_bytes: None,
		thumbnail_decode_concurrency: None,
		#[cfg(feature = "archive")]
		archive_codec_mem_budget: None,
		#[cfg(feature = "archive")]
		archive_retained_budget: None,
		#[cfg(feature = "archive")]
		archive_job_concurrency: None,
		batch_window_ms: None,
		max_concurrent_files: None,
	};
	UnauthJsClient::from_config(config)
		.unwrap()
		.from_stringified(base.to_stringified())
		.unwrap()
}

/// The report `event` completed its pass with, if it is a completion.
fn completed_report(event: Option<&SyncEventMessage>) -> Option<&SyncPassReport> {
	match event? {
		SyncEventMessage::PassCompleted { report } => Some(report),
		_ => None,
	}
}

/// Asserts `actual` is `expected`. A report is compared by its `Debug` text, as it has no `PartialEq`:
/// the error a failure holds has none.
#[track_caller]
fn assert_same_report(actual: Option<&SyncPassReport>, expected: &SyncPassReport) {
	assert_eq!(
		actual.map(|report| format!("{report:?}")),
		Some(format!("{expected:?}"))
	);
}

/// A managed future nothing pauses or aborts.
fn unmanaged() -> ManagedFuture {
	ManagedFuture {
		abort_signal: None,
		pause_signal: None,
		interactive: None,
	}
}

/// Prepare a pair of `local` and `remote` in `mode` through `engine` and confirm it, checking that
/// the prepare found the remote folder.
async fn register(engine: &JsSyncEngine, local: &Path, remote: Uuid, mode: SyncMode) -> u64 {
	let prepared = engine
		.prepare_pair(
			SyncPairParams {
				local_root: path_string(local),
				remote_root: remote,
				mode,
			},
			None,
			unmanaged(),
		)
		.await
		.unwrap();
	let summary = prepared.summary();
	assert_eq!(summary.refusal, None);
	assert_eq!(summary.remote_root_check, Some(SyncRemoteRootCheck::Exists));
	engine
		.confirm_pair(summary.token.expect("an unrefused prepare has a token"))
		.await
		.unwrap()
}

fn path_string(path: &Path) -> String {
	path.to_str().unwrap().to_owned()
}

/// Every cache status message, in the order the cache sent them.
#[derive(Default)]
struct CacheLog(Mutex<Vec<CacheStatusMessage>>);

impl CacheStatusListener for CacheLog {
	fn on_messages(&self, messages: Vec<CacheStatusMessage>) {
		self.0.lock().unwrap().extend(messages);
	}
}

impl CacheLog {
	/// Whether a resync covering `root` has committed a converged listing. Resyncs run one at a
	/// time, so the `Finished` after a `Started` is that resync's.
	fn converged_on(&self, root: Uuid) -> bool {
		let mut covers_root = false;
		for message in self.0.lock().unwrap().iter() {
			match message {
				CacheStatusMessage::ResyncProgress {
					progress: ResyncProgressMessage::Started { roots },
				} => covers_root = roots.contains(&root),
				CacheStatusMessage::ResyncProgress {
					progress: ResyncProgressMessage::Finished { converged: true },
				} if covers_root => return true,
				_ => {}
			}
		}
		false
	}
}

/// Every delivery the engine's listener got, in the order it got them.
#[derive(Default)]
struct Recorder {
	events: Mutex<Vec<SyncPassEvent>>,
	statuses: Mutex<Vec<(u64, WatchStatus)>>,
}

impl SyncEngineListener for Recorder {
	fn on_events(&self, events: Vec<SyncPassEvent>) {
		self.events.lock().unwrap().extend(events);
	}

	fn on_watch_status(&self, pair_id: u64, status: WatchStatus) {
		self.statuses.lock().unwrap().push((pair_id, status));
	}
}

impl Recorder {
	fn events(&self) -> Vec<SyncPassEvent> {
		self.events.lock().unwrap().clone()
	}

	fn delivered(&self) -> usize {
		self.events.lock().unwrap().len()
	}

	/// Pass `pass_id`'s events.
	fn pass(&self, pass_id: u64) -> Vec<SyncPassEvent> {
		self.events()
			.into_iter()
			.filter(|event| event.pass_id == pass_id)
			.collect()
	}

	/// The first `PassCompleted` delivered at index `from` or later that `accept` takes, waiting
	/// for it as long as a pass can wait for the drive lock.
	async fn completed(
		&self,
		from: usize,
		accept: impl Fn(&SyncEventMessage) -> bool,
	) -> SyncPassEvent {
		let mut found = None;
		let arrived = poll_until(CACHE_CONVERGE_TIMEOUT, || {
			found = self.events.lock().unwrap()[from..]
				.iter()
				.find(|event| {
					matches!(event.event, SyncEventMessage::PassCompleted { .. })
						&& accept(&event.event)
				})
				.cloned();
			found.is_some()
		})
		.await;
		assert!(
			arrived,
			"no such pass completed; delivered since: {:?}",
			&self.events()[from..]
		);
		found.unwrap()
	}

	/// The first `PassCompleted` or `PassFailed` whose pass id is at least `after`, which is what
	/// answers a request `request_pass` returned `after` for, waiting for it as long as a pass can
	/// wait for the drive lock.
	async fn ended_from(&self, after: u64) -> SyncPassEvent {
		let mut found = None;
		let arrived = poll_until(CACHE_CONVERGE_TIMEOUT, || {
			found = self
				.events
				.lock()
				.unwrap()
				.iter()
				.find(|event| event.pass_id >= after && ends_a_pass(&event.event))
				.cloned();
			found.is_some()
		})
		.await;
		assert!(
			arrived,
			"no pass with an id of at least {after} ended; delivered: {:?}",
			self.events()
		);
		found.unwrap()
	}

	/// The id of the first pass that reported how far its walk of the local tree has got: one that
	/// has taken its changelists and is still reading, waiting for it as long as a pass can wait for
	/// the cache to finish listing the remote.
	async fn reading_pass(&self) -> u64 {
		let mut found = None;
		let arrived = poll_until(CACHE_CONVERGE_TIMEOUT, || {
			found = self.events.lock().unwrap().iter().find_map(|event| {
				matches!(event.event, SyncEventMessage::Scanning { .. }).then_some(event.pass_id)
			});
			found.is_some()
		})
		.await;
		assert!(
			arrived,
			"no pass reported its walk; delivered: {:?}",
			self.events()
		);
		found.unwrap()
	}

	/// Whether pass `pass_id` has reported its `PassStarted`, which it sends once its read is done.
	fn started(&self, pass_id: u64) -> bool {
		self.events.lock().unwrap().iter().any(|event| {
			event.pass_id == pass_id && matches!(event.event, SyncEventMessage::PassStarted { .. })
		})
	}

	/// Where pass `pass_id`'s `PassCompleted` or `PassFailed` sits among the deliveries, if it has
	/// arrived.
	fn end_of(&self, pass_id: u64) -> Option<usize> {
		self.events
			.lock()
			.unwrap()
			.iter()
			.position(|event| event.pass_id == pass_id && ends_a_pass(&event.event))
	}
}

/// Whether `event` is the last one of its pass.
fn ends_a_pass(event: &SyncEventMessage) -> bool {
	matches!(
		event,
		SyncEventMessage::PassCompleted { .. } | SyncEventMessage::PassFailed { .. }
	)
}

/// The report of `event`, which must be the `PassCompleted` of a pass that read both sides whole
/// because a caller asked for it.
fn requested_report(event: &SyncPassEvent) -> &SyncPassReport {
	match &event.event {
		SyncEventMessage::PassCompleted { report }
			if report.full_pass_reason == Some(FullPassReason::Requested.to_string()) =>
		{
			report
		}
		other => panic!(
			"pass {} ended other than as a requested pass: {other:?}",
			event.pass_id
		),
	}
}

/// The rel paths of `events` of one kind.
fn paths(events: &[SyncPassEvent], pick: impl Fn(&SyncEventMessage) -> Option<&str>) -> Vec<&str> {
	events
		.iter()
		.filter_map(|event| pick(&event.event))
		.collect()
}

/// A fresh remote directory (deleted when this drops), a local root and the engine's files in a
/// temp directory, an engine open through the binding with one pair between them, two-way unless
/// made with [`in_mode`](Self::in_mode), and the pair's cache converged on the remote directory.
struct Scene {
	resources: test_utils::TestResources,
	dir: tempfile::TempDir,
	listener: Arc<Recorder>,
	engine: JsSyncEngine,
	pair: u64,
}

impl Scene {
	async fn new() -> Self {
		Self::in_mode(SyncMode::TwoWay).await
	}

	async fn in_mode(mode: SyncMode) -> Self {
		let resources = test_utils::RESOURCES.get_resources().await;
		let remote = resources.dir.uuid();
		// The cache refuses a root the server does not show yet, and the engine then only warns.
		assert!(
			resources.wait_visible().await,
			"the server never showed the new test directory"
		);
		let dir = tempfile::tempdir().unwrap();
		std::fs::create_dir(dir.path().join("local")).unwrap();
		let client = js_client(&resources.client);
		let cache = Arc::new(CacheLog::default());
		client
			.configure_cache(path_string(&dir.path().join("cache.db")), cache.clone())
			.await
			.unwrap();
		let listener = Arc::new(Recorder::default());
		let engine = client
			.open_sync_engine(
				path_string(&dir.path().join("baseline.db")),
				listener.clone(),
			)
			.await
			.unwrap();
		let pair = register(&engine, &dir.path().join("local"), remote, mode).await;
		assert!(
			poll_until(CACHE_CONVERGE_TIMEOUT, || cache.converged_on(remote)).await,
			"the cache never converged on the test directory"
		);
		Self {
			resources,
			dir,
			listener,
			engine,
			pair,
		}
	}

	fn local(&self) -> PathBuf {
		self.dir.path().join("local")
	}

	fn write(&self, rel_path: &str, bytes: &[u8]) {
		let path = self.local().join(rel_path);
		std::fs::create_dir_all(path.parent().unwrap()).unwrap();
		std::fs::write(path, bytes).unwrap();
	}

	/// A file of `len` zero bytes at `rel_path` in the local root, which takes no disk space where
	/// the filesystem keeps holes (ext4, APFS) but is read in full by a pass that hashes it.
	fn write_sparse(&self, rel_path: &str, len: u64) {
		std::fs::File::create(self.local().join(rel_path))
			.unwrap()
			.set_len(len)
			.unwrap();
	}

	/// The names directly in the remote directory.
	async fn remote_names(&self) -> BTreeSet<String> {
		let (dirs, files) = self
			.resources
			.client
			.list_dir(
				&DirType::<Normal>::Dir(Cow::Borrowed(&self.resources.dir)),
				None::<&fn(u64, Option<u64>)>,
			)
			.await
			.unwrap();
		dirs.iter()
			.filter_map(HasName::name)
			.chain(files.iter().filter_map(HasName::name))
			.map(str::to_owned)
			.collect()
	}
}

fn strings<'a>(items: impl IntoIterator<Item = &'a str>) -> BTreeSet<String> {
	items.into_iter().map(str::to_owned).collect()
}

#[shared_test_runtime]
async fn a_dry_run_is_read_a_page_at_a_time_names_what_the_user_ignores_and_releases() {
	let scene = Scene::new().await;
	scene.write("a.txt", b"alpha");
	scene.write("held.txt", b"base");
	scene.write("docs/b.txt", b"bravo!");
	scene.write("skip.tmp", b"scratch");
	scene
		.engine
		.set_user_ignore("*.tmp".to_owned())
		.await
		.unwrap();
	assert_eq!(scene.engine.user_ignore().await.unwrap(), "*.tmp");

	let plan = scene.engine.plan_pair(scene.pair).await.unwrap();
	let summary = plan.summary();
	assert_eq!(summary.actions_total, 4, "{summary:?}");
	assert_eq!(summary.upload_bytes, 5 + 4 + 6, "{summary:?}");
	assert_eq!(
		(
			summary.ignored_total,
			summary.conflicts_total,
			summary.held_total
		),
		(1, 0, 0),
		"{summary:?}"
	);
	let first = plan.actions(0, 3);
	let rest = plan.actions(3, 3);
	assert_eq!((first.len(), rest.len()), (3, 1));
	assert!(plan.actions(4, 3).is_empty(), "a page past the end");
	assert_eq!(
		first
			.iter()
			.chain(&rest)
			.map(ToString::to_string)
			.collect::<BTreeSet<_>>(),
		strings([
			"create remote dir \"docs\"",
			"upload file \"a.txt\"",
			"upload file \"held.txt\"",
			"upload file \"docs/b.txt\"",
		])
	);
	let ignored = plan.ignored(0, 10);
	assert_eq!(ignored.len(), 1, "{ignored:?}");
	assert_eq!(
		(
			ignored[0].rel_path.as_str(),
			&ignored[0].level,
			ignored[0].pattern.as_str()
		),
		("skip.tmp", &IgnoreLevel::User, "*.tmp")
	);
	plan.release();
	assert!(
		plan.actions(0, 10).is_empty(),
		"a released plan keeps a list"
	);
	assert_eq!(plan.summary(), summary, "release changed the summary");
	assert!(
		scene.remote_names().await.is_empty(),
		"a dry run changed the remote side"
	);
	scene.engine.close().await.unwrap();
}

#[shared_test_runtime]
async fn a_one_shot_pass_is_announced_in_order_and_reported() {
	let scene = Scene::new().await;
	scene.write("a.txt", b"alpha");
	scene.write("docs/b.txt", b"bravo!");

	let from = scene.listener.delivered();
	let report = scene.engine.sync_once(scene.pair).await.unwrap();
	assert_eq!(
		(report.uploaded, report.remote_dirs_created),
		(2, 1),
		"{report:?}"
	);
	assert!(
		report.failures.is_empty() && report.pass_failure.is_none(),
		"{report:?}"
	);
	let done = scene.listener.completed(from, |_| true).await;
	let events = scene.listener.pass(done.pass_id);
	assert!(
		events.iter().all(|event| event.pair_id == scene.pair),
		"{events:?}"
	);
	assert!(
		matches!(
			events.first().map(|event| &event.event),
			Some(SyncEventMessage::PassStarted {
				mode: SyncMode::TwoWay
			})
		),
		"{events:?}"
	);
	assert_same_report(
		completed_report(events.last().map(|event| &event.event)),
		&report,
	);
	let planned = events
		.iter()
		.position(|event| matches!(event.event, SyncEventMessage::Planned { actions: 3 }))
		.expect("the pass never said what it planned");
	let first_upload = events
		.iter()
		.position(|event| matches!(event.event, SyncEventMessage::Uploading { .. }))
		.expect("the pass announced no upload");
	assert!(planned < first_upload, "{events:?}");
	assert_eq!(
		strings(paths(&events, |event| match event {
			SyncEventMessage::Uploading { rel_path } => Some(rel_path),
			_ => None,
		})),
		strings(["a.txt", "docs/b.txt"])
	);
	assert_eq!(
		paths(&events, |event| match event {
			SyncEventMessage::CreatingRemoteDir { rel_path } => Some(rel_path),
			_ => None,
		}),
		["docs"]
	);

	// What a screen mounted after the pass reads back.
	assert_same_report(
		scene.engine.last_report(scene.pair).await.unwrap().as_ref(),
		&report,
	);
	let recent = scene.engine.recent_events().await.unwrap();
	assert!(
		recent.iter().any(|event| event.pass_id == done.pass_id
			&& matches!(event.event, SyncEventMessage::PassStarted { .. })),
		"{recent:?}"
	);
	assert!(
		!recent.iter().any(|event| matches!(
			event.event,
			SyncEventMessage::Progress { .. } | SyncEventMessage::PassCompleted { .. }
		)),
		"{recent:?}"
	);
	assert_eq!(scene.remote_names().await, strings(["a.txt", "docs"]));
	let pairs = scene.engine.list_pairs().await.unwrap();
	assert_eq!(pairs.len(), 1, "{pairs:?}");
	assert_eq!(
		(
			pairs[0].id,
			pairs[0].remote_root,
			pairs[0].paused,
			pairs[0].pass_in_flight
		),
		(scene.pair, scene.resources.dir.uuid(), false, None),
		"{pairs:?}"
	);
	assert!(pairs[0].last_pass_completed_at_ms.is_some(), "{pairs:?}");
	scene.engine.close().await.unwrap();
}

#[shared_test_runtime]
async fn a_paused_pair_s_pass_does_nothing_and_announces_nothing_until_resumed() {
	let scene = Scene::new().await;
	scene.engine.pause_pair(scene.pair, None).await.unwrap();
	let paused = &scene.engine.list_pairs().await.unwrap()[0];
	assert!(paused.paused && paused.paused_at_ms.is_some(), "{paused:?}");
	assert_eq!(
		paused
			.pause_options
			.as_ref()
			.map(|options| (options.mode, options.cancel_after_ms)),
		Some((PauseMode::Suspend, Some(300_000)))
	);
	scene.write("a.txt", b"alpha, written while paused");
	let from = scene.listener.delivered();
	let report = scene.engine.sync_once(scene.pair).await.unwrap();
	assert!(report.paused && report.uploaded == 0, "{report:?}");

	scene.engine.resume_pair(scene.pair).await.unwrap();
	let resumed = &scene.engine.list_pairs().await.unwrap()[0];
	assert!(
		!resumed.paused && resumed.pause_options.is_none(),
		"{resumed:?}"
	);
	let report = scene.engine.sync_once(scene.pair).await.unwrap();
	assert_eq!(report.uploaded, 1, "{report:?}");
	// Deliveries keep their order, so the resumed pass's events coming first proves the paused
	// one announced nothing.
	let done = scene.listener.completed(from, |_| true).await;
	assert_same_report(completed_report(Some(&done.event)), &report);
	let first = scene.listener.events()[from].clone();
	assert!(
		first.pass_id == done.pass_id
			&& matches!(
				first.event,
				SyncEventMessage::PassStarted {
					mode: SyncMode::TwoWay
				}
			),
		"the paused pass announced something: {first:?}"
	);
	scene.engine.close().await.unwrap();
}

#[shared_test_runtime]
async fn a_file_both_sides_edit_is_held_as_a_conflict() {
	let scene = Scene::new().await;
	scene.write("held.txt", b"base");
	let report = scene.engine.sync_once(scene.pair).await.unwrap();
	assert_eq!(report.uploaded, 1, "{report:?}");

	scene.write("held.txt", b"local edit");
	let builder = scene
		.resources
		.client
		.make_file_builder("held.txt", scene.resources.dir.uuid())
		.unwrap();
	let remote_edit = scene
		.resources
		.client
		.upload_file(builder, b"remote edit".as_slice())
		.await
		.unwrap();
	assert!(
		poll_for_item(
			&scene.dir.path().join("cache.db"),
			remote_edit.uuid(),
			CACHE_CONVERGE_TIMEOUT
		)
		.await,
		"the cache never saw the remote edit"
	);
	let from = scene.listener.delivered();
	let report = scene.engine.sync_once(scene.pair).await.unwrap();
	let held = PlannedConflict {
		rel_path: "held.txt".to_owned(),
		local: Some(PlannedNodeKind::File),
		remote: Some(PlannedNodeKind::File),
		reason: ConflictReason::Diverged,
	};
	assert_eq!(
		(
			report.uploaded,
			report.conflicts_total,
			report.conflicts.as_slice()
		),
		(0, 1, [held.clone()].as_slice()),
		"{report:?}"
	);
	let done = scene.listener.completed(from, |_| true).await;
	assert!(
		scene
			.listener
			.pass(done.pass_id)
			.iter()
			.any(|event| matches!(
				&event.event,
				SyncEventMessage::Conflict {
					rel_path,
					reason: ConflictReason::Diverged,
				} if rel_path == "held.txt"
			)),
		"the conflict was never announced"
	);
	let conflicts = scene
		.engine
		.list_conflicts(scene.pair, 0, 10)
		.await
		.unwrap();
	assert_eq!(
		(conflicts.total, conflicts.conflicts.as_slice()),
		(1, [held].as_slice())
	);
	let count_only = scene.engine.list_conflicts(scene.pair, 0, 0).await.unwrap();
	assert_eq!(
		(count_only.total, count_only.conflicts.len()),
		(1, 0),
		"limit 0 gives only the total"
	);
	scene.engine.close().await.unwrap();
}

#[shared_test_runtime]
async fn removing_a_pair_forgets_it_and_leaves_both_sides_alone() {
	let scene = Scene::new().await;
	scene.write("docs/b.txt", b"bravo!");
	let report = scene.engine.sync_once(scene.pair).await.unwrap();
	assert_eq!(report.uploaded, 1, "{report:?}");

	scene.engine.remove_pair(scene.pair).await.unwrap();
	assert!(scene.engine.list_pairs().await.unwrap().is_empty());
	assert!(scene.local().join("docs/b.txt").exists());
	assert_eq!(scene.remote_names().await, strings(["docs"]));
	scene.engine.close().await.unwrap();
}

#[shared_test_runtime]
async fn a_watch_syncs_a_local_change_and_a_requested_pass_then_reports_stopped() {
	let scene = Scene::new().await;
	scene.write("first.txt", b"first");
	let watch = scene.engine.watch_pair(scene.pair, None).await.unwrap();
	assert_eq!(watch.pair_id(), scene.pair);
	let uploads_one = |event: &SyncEventMessage| matches!(event, SyncEventMessage::PassCompleted { report } if report.uploaded == 1);
	scene.listener.completed(0, uploads_one).await;

	// While watched, the pair takes no second watch and no one-shot pass.
	let second = scene.engine.watch_pair(scene.pair, None).await;
	assert_eq!(
		second.err().map(|error| error.kind()),
		Some(ErrorKind::InvalidState)
	);
	let once = scene.engine.sync_once(scene.pair).await;
	assert_eq!(
		once.err().map(|error| error.kind()),
		Some(ErrorKind::InvalidState)
	);

	// A file written into the local root is picked up by the watcher, with no call.
	let from = scene.listener.delivered();
	scene.write("second.txt", b"second");
	scene.listener.completed(from, uploads_one).await;
	assert_eq!(
		scene.remote_names().await,
		strings(["first.txt", "second.txt"])
	);

	// A requested pass reads both sides whole, and is the first to end under an id at least the one
	// the request returned.
	let after = scene.engine.request_pass(scene.pair).await.unwrap();
	let requested = scene.listener.ended_from(after).await;
	let report = requested_report(&requested);
	assert!(
		report.failures.is_empty() && report.uploaded == 0,
		"{report:?}"
	);

	let events = scene.listener.events();
	assert!(
		events.iter().all(|event| event.pair_id == scene.pair),
		"{events:?}"
	);
	let started: Vec<u64> = events
		.iter()
		.filter(|event| matches!(event.event, SyncEventMessage::PassStarted { .. }))
		.map(|event| event.pass_id)
		.collect();
	assert!(
		started.len() >= 3 && started.is_sorted_by(|a, b| a < b),
		"pass ids must increase: {started:?}"
	);

	// Stopped, the watch says so, and so does the last status the listener got.
	watch.stop().await.unwrap();
	assert_eq!(watch.status().state, WatchState::Stopped);
	let stopped = poll_until(CACHE_CONVERGE_TIMEOUT, || {
		scene
			.listener
			.statuses
			.lock()
			.unwrap()
			.last()
			.is_some_and(|(_, status)| status.state == WatchState::Stopped)
	})
	.await;
	let statuses = scene.listener.statuses.lock().unwrap().clone();
	assert!(stopped, "{statuses:?}");
	assert!(
		statuses.iter().all(|(pair_id, _)| *pair_id == scene.pair),
		"{statuses:?}"
	);
	assert_eq!(
		statuses.first().map(|(_, status)| &status.state),
		Some(&WatchState::Running)
	);
	assert!(
		scene.engine.list_pairs().await.unwrap()[0]
			.watch_status
			.is_none(),
		"a stopped watch still shows on its pair"
	);
	scene.engine.close().await.unwrap();
}

/// The size of the local file that keeps a pair's first pass reading for seconds: that pass hashes
/// every local file, and this one is sparse (see [`Scene::write_sparse`]).
const SLOW_READ_BYTES: u64 = 16 << 30;

/// Watch a backup pair whose local root holds a file large enough that its first pass, which hashes
/// every local file, reads for seconds, and once that pass has reported its walk, ask for a pass as
/// a host retrying the pair does: `retry_all`, then `request_pass`. Returns the watch, the id of the
/// pass that was reading, and the id `request_pass` returned.
///
/// The pair only pulls, so every whole pass reads the file and none uploads it.
async fn request_while_a_whole_pass_reads(scene: &Scene) -> (JsSyncWatch, u64, u64) {
	scene.write_sparse("large.bin", SLOW_READ_BYTES);
	let watch = scene.engine.watch_pair(scene.pair, None).await.unwrap();
	let reading = scene.listener.reading_pass().await;
	scene.engine.retry_all(scene.pair).await.unwrap();
	let after = scene.engine.request_pass(scene.pair).await.unwrap();
	assert!(
		!scene.listener.started(reading),
		"pass {reading} was done reading before the request returned"
	);
	assert!(
		after > reading,
		"pass {reading} took its changelists before the request, yet the request returned {after}"
	);
	(watch, reading, after)
}

/// The `PassCompleted` that pass `pass_id` of `scene`'s pair ended with, which must not be one of a
/// pass a caller asked for: the pass took its changelists before any request.
fn unrequested_end(scene: &Scene, pass_id: u64) -> SyncPassEvent {
	let at = scene
		.listener
		.end_of(pass_id)
		.unwrap_or_else(|| panic!("pass {pass_id} never ended"));
	let ended = scene.listener.events()[at].clone();
	assert!(
		matches!(&ended.event, SyncEventMessage::PassCompleted { report }
			if report.full_pass_reason != Some(FullPassReason::Requested.to_string())),
		"{ended:?}"
	);
	ended
}

/// A host retrying a watched pair while its first pass reads both sides whole: that pass took its
/// changelists before the request, so it ends under an id below the one the request returned, and
/// the first pass to end at or above that id is the one after it, which reads whole because it was
/// asked to.
#[shared_test_runtime]
async fn a_pass_requested_while_a_whole_pass_reads_is_served_by_the_next_one() {
	let scene = Scene::in_mode(SyncMode::RemoteBackup).await;
	let (watch, reading, after) = request_while_a_whole_pass_reads(&scene).await;

	let served = scene.listener.ended_from(after).await;
	requested_report(&served);
	unrequested_end(&scene, reading);
	assert!(
		scene.listener.end_of(reading) < scene.listener.end_of(served.pass_id),
		"{:?}",
		scene.listener.events()
	);
	watch.stop().await.unwrap();
	scene.engine.close().await.unwrap();
}

/// As [`a_pass_requested_while_a_whole_pass_reads_is_served_by_the_next_one`], with the pair
/// suspended while that pass still reads: a suspension lets a read run on, so the pass ends under
/// its own id, below the request's, and once the pair is resumed the pass after it serves the
/// request.
#[shared_test_runtime]
async fn a_pass_requested_while_a_whole_pass_reads_is_served_after_a_suspension() {
	let scene = Scene::in_mode(SyncMode::RemoteBackup).await;
	let (watch, reading, after) = request_while_a_whole_pass_reads(&scene).await;

	// `None` suspends.
	scene.engine.pause_pair(scene.pair, None).await.unwrap();
	assert!(
		!scene.listener.started(reading),
		"pass {reading} was done reading before the pause returned"
	);
	assert!(
		poll_until(CACHE_CONVERGE_TIMEOUT, || scene.listener.started(reading)).await,
		"the suspended read of pass {reading} never finished: {:?}",
		scene.listener.events()
	);
	scene.engine.resume_pair(scene.pair).await.unwrap();

	let served = scene.listener.ended_from(after).await;
	requested_report(&served);
	let SyncEventMessage::PassCompleted { report } = unrequested_end(&scene, reading).event else {
		unreachable!("unrequested_end() returns a PassCompleted");
	};
	assert!(!report.paused, "{report:?}");
	watch.stop().await.unwrap();
	scene.engine.close().await.unwrap();
}

/// As [`a_pass_requested_while_a_whole_pass_reads_is_served_by_the_next_one`], with the pass that
/// was reading cancelled before it is done (a suspension, then `cancel_paused_actions`): it reports
/// nothing more, no terminal event under its id included, and once the pair is resumed the pass
/// after it serves the request.
#[shared_test_runtime]
async fn a_pass_requested_while_a_whole_pass_reads_is_served_after_a_cancel() {
	let scene = Scene::in_mode(SyncMode::RemoteBackup).await;
	let (watch, reading, after) = request_while_a_whole_pass_reads(&scene).await;

	scene.engine.pause_pair(scene.pair, None).await.unwrap();
	scene
		.engine
		.cancel_paused_actions(scene.pair)
		.await
		.unwrap();
	// The watch shows the pause once the pass it was running has ended.
	assert!(
		poll_until(CACHE_CONVERGE_TIMEOUT, || watch.status().state
			== WatchState::Paused)
		.await,
		"the cancelled pass never ended: {:?}",
		watch.status()
	);
	scene.engine.resume_pair(scene.pair).await.unwrap();

	let served = scene.listener.ended_from(after).await;
	requested_report(&served);
	// The serving pass ran after the cancelled one, so everything the cancelled one reported has
	// been delivered by now: a `PassStarted` means its read ended before the cancel reached it.
	assert!(
		!scene.listener.started(reading),
		"pass {reading} was done reading before the cancel reached it, so this test cancelled no read"
	);
	let unscanned: Vec<SyncPassEvent> = scene
		.listener
		.pass(reading)
		.into_iter()
		.filter(|event| !matches!(event.event, SyncEventMessage::Scanning { .. }))
		.collect();
	assert!(
		unscanned.is_empty(),
		"pass {reading}, cancelled while reading, reported more than its walk: {unscanned:?}"
	);
	watch.stop().await.unwrap();
	scene.engine.close().await.unwrap();
}

/// Assert `result` is the refusal every verb of a closed engine gets.
fn assert_closed<T: std::fmt::Debug>(verb: &str, result: Result<T, Error>) {
	let error = result.expect_err(verb);
	assert_eq!(error.kind(), ErrorKind::InvalidState, "{verb}: {error}");
	assert!(
		error.to_string().contains("the sync engine is closed"),
		"{verb}: {error}"
	);
}

/// An engine open through the binding on a baseline in a fresh temp directory, which the caller
/// keeps alive, with no pairs.
async fn bare_engine(dir: &tempfile::TempDir) -> JsSyncEngine {
	let base = test_utils::RESOURCES.client().await;
	js_client(&base)
		.open_sync_engine(
			path_string(&dir.path().join("baseline.db")),
			Arc::new(Recorder::default()),
		)
		.await
		.unwrap()
}

#[shared_test_runtime]
async fn prepare_reports_the_tree_and_confirm_registers_it() {
	let resources = test_utils::RESOURCES.get_resources().await;
	assert!(
		resources.wait_visible().await,
		"the server never showed the new test directory"
	);
	let dir = tempfile::tempdir().unwrap();
	let engine = js_client(&resources.client)
		.open_sync_engine(
			path_string(&dir.path().join("baseline.db")),
			Arc::new(Recorder::default()),
		)
		.await
		.unwrap();
	let local = dir.path().join("local");
	std::fs::create_dir_all(local.join("sub")).unwrap();
	std::fs::write(local.join("a.txt"), b"abc").unwrap();
	std::fs::write(local.join("sub").join("b.txt"), b"de").unwrap();

	let prepared = engine
		.prepare_pair(
			SyncPairParams {
				local_root: path_string(&local),
				remote_root: resources.dir.uuid(),
				mode: SyncMode::TwoWay,
			},
			None,
			unmanaged(),
		)
		.await
		.unwrap();
	let summary = prepared.summary();
	assert_eq!(summary.remote_root_check, Some(SyncRemoteRootCheck::Exists));
	assert_eq!((summary.dirs, summary.files, summary.bytes), (1, 2, 5));
	assert!(engine.list_pairs().await.unwrap().is_empty());

	let pair = engine
		.confirm_pair(summary.token.expect("an unrefused prepare has a token"))
		.await
		.unwrap();
	let pairs: Vec<u64> = engine
		.list_pairs()
		.await
		.unwrap()
		.into_iter()
		.map(|info| info.id)
		.collect();
	assert_eq!(pairs, [pair]);
	engine.close().await.unwrap();
}

#[shared_test_runtime]
async fn an_open_baseline_refuses_another_account() {
	let dir = tempfile::tempdir().unwrap();
	let engine = bare_engine(&dir).await;

	let share = test_utils::SHARE_RESOURCES.client().await;
	let db = path_string(&dir.path().join("baseline.db"));
	let refused = js_client(&share)
		.open_sync_engine(db.clone(), Arc::new(Recorder::default()))
		.await
		.err()
		.expect("a second account opened a baseline the first has open");
	assert_eq!(
		refused.sync_refusal(),
		Some(SyncRefusal::BaselineInUse { path: db })
	);
	engine.close().await.unwrap();
}

#[shared_test_runtime]
async fn a_closed_engine_refuses_every_verb() {
	let dir = tempfile::tempdir().unwrap();
	let engine = bare_engine(&dir).await;

	engine.close().await.unwrap();
	engine.close().await.expect("close is idempotent");
	let pair = 1;
	let local = path_string(dir.path());
	assert_closed("list_pairs", engine.list_pairs().await);
	assert_closed("last_report", engine.last_report(pair).await);
	assert_closed("recent_events", engine.recent_events().await);
	assert_closed(
		"import_legacy_state",
		engine.import_legacy_state(pair, local.clone()).await,
	);
	assert_closed(
		"prepare_pair",
		engine
			.prepare_pair(
				SyncPairParams {
					local_root: local,
					remote_root: Uuid::from_u128(1),
					mode: SyncMode::TwoWay,
				},
				None,
				unmanaged(),
			)
			.await
			.map(|_| ()),
	);
	assert_closed(
		"confirm_pair",
		engine.confirm_pair("token".to_owned()).await,
	);
	assert_closed("remove_pair", engine.remove_pair(pair).await);
	assert_closed(
		"watch_pair",
		engine.watch_pair(pair, None).await.map(|_| ()),
	);
	assert_closed("stop_watch", engine.stop_watch(pair).await);
	assert_closed("sync_once", engine.sync_once(pair).await);
	assert_closed("request_pass", engine.request_pass(pair).await);
	assert_closed(
		"reconfigure_pair",
		engine
			.reconfigure_pair(pair, SyncMode::TwoWay, Backlog::Propagate)
			.await,
	);
	assert_closed(
		"set_delete_guard",
		engine.set_delete_guard(pair, 10, 0.5).await,
	);
	assert_closed(
		"set_delete_guard_unlimited",
		engine.set_delete_guard_unlimited(pair).await,
	);
	assert_closed("pause_pair", engine.pause_pair(pair, None).await);
	assert_closed(
		"cancel_paused_actions",
		engine.cancel_paused_actions(pair).await,
	);
	assert_closed("resume_pair", engine.resume_pair(pair).await);
	assert_closed(
		"approve_deletions",
		engine.approve_deletions(pair, "token".to_owned()).await,
	);
	assert_closed(
		"restore_deletions",
		engine.restore_deletions(pair, "token".to_owned()).await,
	);
	assert_closed("list_conflicts", engine.list_conflicts(pair, 0, 10).await);
	assert_closed(
		"list_problems",
		engine.list_problems(pair, None, 0, 10).await,
	);
	assert_closed(
		"get_problem",
		engine.get_problem(pair, "at:a.txt".to_owned()).await,
	);
	assert_closed(
		"resolve_conflict",
		engine
			.resolve_conflict(pair, "a.txt".to_owned(), ConflictResolution::KeepLocal)
			.await,
	);
	assert_closed(
		"retry_path",
		engine.retry_path(pair, "a.txt".to_owned()).await,
	);
	assert_closed("retry_all", engine.retry_all(pair).await);
	assert_closed("user_ignore", engine.user_ignore().await);
	assert_closed(
		"set_user_ignore",
		engine.set_user_ignore("*.tmp".to_owned()).await,
	);
	assert_closed("plan_pair", engine.plan_pair(pair).await.map(|_| ()));
}
