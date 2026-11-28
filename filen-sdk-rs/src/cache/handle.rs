use std::{
	collections::HashMap,
	path::{Path, PathBuf},
	sync::{
		Arc, LazyLock, Weak,
		atomic::{AtomicU64, Ordering},
	},
	time::Duration,
};

#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
use tokio::time::timeout as ack_timeout;
#[cfg(all(target_family = "wasm", target_os = "unknown"))]
use wasmtimer::tokio::timeout as ack_timeout;

use crate::{
	Error, ErrorKind,
	auth::Client,
	fs::HasUUID,
	io::{RemoteDirectory, RemoteFile},
	socket::ListenerHandle,
};
use filen_types::fs::StableUuid;
use tokio::sync::mpsc::UnboundedSender;
use uuid::Uuid;

use crate::cache::{
	CacheControlMessage, CacheError, RootKey, SyncRootCallback,
	search::ReadTask,
	state::{
		CacheThreadEvent, CatchUp, CatchUpRequest, ManualEvent, ResyncReach, RootListener,
		WorkerChannels, WorkerSenders,
	},
};
#[cfg(all(target_family = "wasm", target_os = "unknown"))]
use crate::cache::{
	js_impl::CacheStatusMessage,
	opfs::OpfsRoot,
	state::PurgeAck,
	tabs::{StatusWire, TabWorker, WorkerNotice, mark_purge, page_state, run_tab_worker},
};
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
use crate::{
	cache::{CacheState, open_sqlite},
	sync::lock::LOCK_RELEASE_SETTLE_BOUND,
};

/// How long [`spawn_cache_worker`] waits for the new worker's init ack before presuming it dead.
/// Init is local-only (open the DB, build the schema — no network), so this is generous; it
/// exists for the wasm failure modes where a worker dies WITHOUT dropping its channels.
const CACHE_INIT_ACK_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug)]
pub enum CacheMessage {
	/// Non-fatal errors surfaced by the worker. The worker keeps running after emitting these — they are
	/// informational, not a shutdown signal — though repeated errors may warrant the app restarting it.
	Error(Vec<CacheError>),
	/// One or more configured sync roots were deleted server-side (a `Removed` of the root node, or a
	/// cascade when an ancestor was deleted or moved out). They have been dropped from the active set —
	/// their [`SyncRootHandle`]s are inert from here on — and the app must re-issue
	/// [`add_sync_root`](Client::add_sync_root) to resume syncing them.
	SyncRootsDeleted(Vec<Uuid>),
	/// Progress of a convergence resync (see [`ResyncProgress`] for the lifecycle and its
	/// attribution caveats). Lossy like every status message — a tick can be dropped under load —
	/// so treat each one as a fresh snapshot, never accumulate deltas.
	ResyncProgress(ResyncProgress),
}

/// One step of a convergence resync's lifecycle: the whole-subtree `dir/download` listings the
/// worker runs when a NEW sync root is added (e.g. by starting a
/// [`Search`](crate::cache::Search) on an uncovered directory) or when it heals a detected event
/// gap. Delivered via [`CacheMessage::ResyncProgress`] on the
/// [`configure_cache`](Client::configure_cache) status callback.
///
/// A resync is WORKER-GLOBAL: it relists EVERY registered root under one drive lock — quick
/// successive [`add_sync_root`](Client::add_sync_root) calls coalesce into ONE resync, and
/// gap-healing resyncs run with no add in flight at all — so progress is keyed by ROOT uuid
/// rather than by caller; correlate with [`SyncRootHandle::uuid`] /
/// [`Search::root_uuid`](crate::cache::Search::root_uuid). A COVERED add (a uuid already cached
/// under an active root) triggers no resync and therefore no progress messages at all. An add of
/// a root this cache DB already holds whole — listed by an earlier resync with no item in it the
/// cache could not read, registered for every event applied since, none of which could have left
/// its subtree short (a restore, a dir moved in from where nothing kept it current, an event the
/// cache could not apply; a dir created in it cannot), no resync pending — is confirmed with one
/// remote drive-id read instead of a listing: if the drive has not moved past what the cache
/// holds, it reports [`Started`](Self::Started) and [`Finished { converged: true }`](Self::Finished)
/// with no [`Listing`](Self::Listing) or [`Applying`](Self::Applying) in between; otherwise it
/// relists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResyncProgress {
	/// A resync attempt began. It first waits (bounded) on the drive lock, which another device
	/// may hold — a contended attempt ends in [`Finished { converged: false }`](Self::Finished)
	/// within seconds and is retried shortly, each retry emitting its own `Started`. `roots` is
	/// the full set being converged, in listing order — possibly empty (a watermark-only
	/// catch-up with no registered roots).
	Started { roots: Vec<Uuid> },
	/// Byte progress of one root's whole-subtree listing download (`root_index` indexes
	/// [`Started`](Self::Started)'s `roots`). `bytes_downloaded` is CUMULATIVE within one HTTP
	/// attempt (an internal retry restarts it from 0); `total_bytes` is present only when the
	/// server reports a length; ticks arrive at most every ~200 ms. After the last byte the
	/// listing is still decrypted before the next root starts, so expect a pause at 100%.
	Listing {
		root: Uuid,
		root_index: usize,
		root_count: usize,
		bytes_downloaded: u64,
		total_bytes: Option<u64>,
	},
	/// Every root listed (or was skipped); the worker is diffing and committing the listings into
	/// the cache. No finer-grained progress — on very large listings this phase can take a while.
	/// Reported again as the apply goes on (after each root's diff, every 50,000 events applied,
	/// and before the commit), as a sign that the worker still makes progress.
	Applying,
	/// The attempt ended — always fired once per [`Started`](Self::Started), so a consumer's
	/// spinner can never hang. `converged: true` means the convergence committed with nothing
	/// left pending: cache truth now holds a complete listing of every registered root's subtree
	/// (for a search, the result set is as complete as the server was at the snapshot). `false`
	/// means the attempt failed or partially failed — errors arrive separately as
	/// [`CacheMessage::Error`] — and the worker retries on a later cycle (which emits its own
	/// `Started`).
	Finished { converged: bool },
}

/// One-time cache configuration stored on the [`Client`]: the SQLite DB path and the global
/// status callback. Survives worker restarts — every (re)spawn clones it.
pub(crate) struct CacheConfig {
	path: PathBuf,
	status: StatusSink,
}

#[cfg(all(target_family = "wasm", target_os = "unknown"))]
impl CacheConfig {
	/// What a worker spawned to purge runs with on a client with no cache configured: it opens no
	/// DB (see `TabWorker::path`), so the path is never read, and nobody listens to its status.
	fn for_purge() -> Self {
		Self {
			path: PathBuf::new(),
			status: StatusSink::Core(Arc::new(drop::<Vec<CacheMessage>>)),
		}
	}
}

/// Where a worker's status messages go. On the web a tab whose worker follows another tab's
/// (see `cache::tabs`) gets the owner's messages as their JS mirror, whose errors are only their
/// messages: the JS binding takes them as they are, while a Rust callback gets what it can carry.
// `Arc` so each respawned worker's status-bridge task can reuse the same app callback.
#[derive(Clone)]
enum StatusSink {
	Core(Arc<dyn Fn(Vec<CacheMessage>) + Send + Sync + 'static>),
	#[cfg(all(target_family = "wasm", target_os = "unknown"))]
	Mirror(Arc<dyn Fn(Vec<CacheStatusMessage>) + Send + Sync + 'static>),
}

impl StatusSink {
	fn deliver(&self, messages: Vec<CacheMessage>) {
		match self {
			Self::Core(callback) => callback(messages),
			#[cfg(all(target_family = "wasm", target_os = "unknown"))]
			Self::Mirror(callback) => callback(messages.into_iter().map(Into::into).collect()),
		}
	}

	/// Deliver what the owner tab mirrored. A Rust callback gets progress and deleted roots; the
	/// owner's errors are logged instead, since they cannot be rebuilt as [`CacheError`]s.
	#[cfg(all(target_family = "wasm", target_os = "unknown"))]
	fn deliver_mirror(&self, messages: Vec<StatusWire>) {
		match self {
			Self::Mirror(callback) => callback(messages.into_iter().map(Into::into).collect()),
			Self::Core(callback) => {
				let mut core = Vec::with_capacity(messages.len());
				for message in messages {
					match message.into_core() {
						Ok(message) => core.push(message),
						Err(errors) => tracing::warn!("the cache owner tab reported {errors:?}"),
					}
				}
				if !core.is_empty() {
					callback(core);
				}
			}
		}
	}
}

/// The per-[`Client`] cache slot: the stored configuration plus a WEAK reference to the live
/// worker. The [`SyncRootHandle`]s hold the strong references — when the last one drops, the
/// shared state drops, the worker's control channel disconnects, and the worker drains and exits
/// (the socket-listener lifecycle).
#[derive(Default)]
pub(crate) struct CacheSlot {
	config: Option<Arc<CacheConfig>>,
	worker: Weak<CacheWorkerShared>,
	/// Resolves to `true` when the most recently spawned worker has fully exited (its SQLite
	/// connection is already closed by then). Deposited here IMMEDIATELY after the spawn (before
	/// any await) and awaited via [`wait_for_worker_exit`] before any respawn — and by
	/// [`Client::flush_cache`] — so even a CANCELLED spawn/flush future cannot leave a detached
	/// worker overlapping a successor on the DB file. The signal fires on every NATIVE exit
	/// path including panics (the unwind runs `SignalOnDrop`, which sends — and logs — the
	/// panic). On wasm, panics ABORT the
	/// worker without unwinding, leaking the sender: a post-init trap leaves this signal
	/// permanently pending, so the cache is unrecoverable without a page reload; init-time
	/// failures are bounded by the spawn ack timeout. Also on wasm, a worker that owns the cache
	/// for other tabs fires it as soon as this tab's handles are gone, and keeps serving them: there
	/// the Web Lock, not this signal, keeps two workers off the DB (see `cache::tabs`).
	finished: Option<tokio::sync::watch::Receiver<bool>>,
	/// The exit signal of the worker `worker` points at, spawned here or joined from another
	/// `Client` (see [`CacheWorkerShared::exited`]): what [`Client::settle_cache_worker`] waits on
	/// once the worker's last handle is gone.
	// Read only by what the sync engine's bindings (and their tests) close with.
	#[cfg_attr(
		not(all(
			feature = "sync-engine",
			any(feature = "napi", feature = "uniffi", test)
		)),
		allow(dead_code)
	)]
	worker_exited: Option<tokio::sync::watch::Receiver<bool>>,
}

impl CacheSlot {
	/// Point the slot at `shared`, the worker this client's handles use from now on.
	fn use_worker(&mut self, shared: &Arc<CacheWorkerShared>) {
		self.worker = Arc::downgrade(shared);
		self.worker_exited = Some(shared.exited.clone());
	}

	/// The configured cache DB path, if [`Client::configure_cache`] has run. Stable while a
	/// worker is live (reconfiguration is rejected then) — the search engine opens its own
	/// READ-ONLY connection on it.
	// Native-only: the wasm cache routes searches through the worker (`ReadConn::Worker`), not a
	// second connection opened on this path.
	#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
	pub(crate) fn db_path(&self) -> Option<PathBuf> {
		self.config.as_ref().map(|config| config.path.clone())
	}
}

/// Worker-side senders shared by every [`SyncRootHandle`] (strongly) and the [`Client`]'s slot
/// (weakly). Dropping the last strong reference drops `control_sender`, which the worker's run
/// loop treats as a clean shutdown (drain, close the DB, exit); dropping `listener_handle` then
/// unregisters the socket listener.
pub(crate) struct CacheWorkerShared {
	/// This worker's key in [`LIVE_WORKERS`] — the canonicalized path of the SQLite DB it owns.
	db_path: PathBuf,
	control_sender: UnboundedSender<CacheControlMessage>,
	manual_event_sender: tokio::sync::mpsc::Sender<CacheThreadEvent>,
	/// Ships search read queries to the worker's connection — the WASM read path (no WAL, no
	/// second connection there). Native searches read via their own connection instead.
	read_task_sender: UnboundedSender<ReadTask>,
	/// `true` while the worker applies a resync's listing (see `CacheState::resync_applying`).
	resync_applying: tokio::sync::watch::Receiver<bool>,
	next_registration_id: AtomicU64,
	/// `Some` until either the shared state drops (last handle gone) or [`Client::flush_cache`]
	/// takes it — inert handles outliving a flush must not keep the websocket subscribed (and
	/// decrypting every drive event) for a dead worker. Shared with the status bridge on the web,
	/// which registers it when a follower worker becomes the owner, and keeps it for a worker that
	/// owns the cache for other tabs after this tab's handles are gone. `None` for a follower.
	listener_handle: Arc<std::sync::Mutex<Option<ListenerHandle>>>,
	/// Whether the worker's latest attempt to converge its roots could reach the server (see
	/// [`Client::cache_unreachable`]), and whether its socket listener is live.
	reach: Arc<ResyncReach>,
	/// Asks the worker to catch up with the server now (see [`RemoteEvents::catch_up`]).
	// Used only by the native sync engine; other builds compile it unused.
	#[cfg_attr(
		not(all(
			feature = "sync-engine",
			not(all(target_family = "wasm", target_os = "unknown"))
		)),
		allow(dead_code)
	)]
	catch_up_sender: UnboundedSender<CatchUpRequest>,
	/// Tells the worker to stop a resync listing in progress (see `CacheState::stop`): sent by
	/// [`Client::flush_cache`], and dropped with this shared state, so the listing ends as the
	/// last handle goes. A worker several engines or `Client`s share keeps listing while any of
	/// them holds a handle.
	stop_listing: tokio::sync::watch::Sender<bool>,
	/// Resolves to `true` once the worker has exited, its lock releases settled (see
	/// [`CacheSlot::finished`]).
	exited: tokio::sync::watch::Receiver<bool>,
}

/// Every live cache worker in this PROCESS, keyed by the DB it owns. Weak on purpose: the registry
/// must never extend a worker's life — the [`SyncRootHandle`]s stay its only owners.
///
/// Each [`Client`] has its own [`CacheSlot`], so without this two `Client`s configured on the SAME
/// database (two file-provider instances overlapping across a replacement, or several domains
/// hosted in one process) would each spawn a worker: two socket consumers and two writers on one
/// `events` table, each advancing the one drive watermark past events the other never applied.
/// Acquisition JOINs instead — the engine already holds many `(registration_id, callback)` pairs
/// per root, so sharing costs the joiner nothing.
///
/// A joined worker keeps its FIRST creator's `Client`. Fine today: every instance authenticates
/// the same account from one shared auth file — revisit if per-instance auth can ever diverge.
/// Multi-account is a per-domain `db_dir` away, and needs nothing here: distinct paths key distinct
/// entries, so distinct domains get distinct workers for free.
///
/// Lock discipline: a LEAF lock, never held across an await or a call into a worker.
static LIVE_WORKERS: LazyLock<std::sync::Mutex<HashMap<PathBuf, Weak<CacheWorkerShared>>>> =
	LazyLock::new(Default::default);

fn live_workers() -> std::sync::MutexGuard<'static, HashMap<PathBuf, Weak<CacheWorkerShared>>> {
	LIVE_WORKERS.lock().unwrap_or_else(|e| e.into_inner())
}

/// The registry key for a configured cache path: the DB's file name under its CANONICALIZED PARENT.
/// Canonicalizing the parent rather than the file itself is what makes the key stable before the DB
/// exists — the first spawn runs on a path with no file yet, and its key must equal the one a later
/// joiner computes. An unresolvable parent falls back to the path as given (such spellings then
/// simply don't join, i.e. today's behavior).
fn registry_key(path: &Path) -> PathBuf {
	// wasm has no filesystem: the path names the wasm VFS's store, already canonical.
	#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
	if let (Some(parent), Some(name)) = (path.parent(), path.file_name())
		&& let Ok(dir) = std::fs::canonicalize(parent)
	{
		return dir.join(name);
	}
	path.to_path_buf()
}

/// The live worker on `key`, if there is one. A dead entry is REMOVED on the way, never handed
/// back — the caller spawns a fresh worker and registers it.
fn join_live_worker(key: &Path) -> Option<Arc<CacheWorkerShared>> {
	let mut workers = live_workers();
	match workers.get(key).and_then(Weak::upgrade) {
		Some(shared) => Some(shared),
		None => {
			workers.remove(key);
			None
		}
	}
}

fn register_worker(shared: &Arc<CacheWorkerShared>) {
	live_workers().insert(shared.db_path.clone(), Arc::downgrade(shared));
}

/// Forget a worker that has been told to stop ([`Client::flush_cache`]) or found dead
/// ([`Client::mark_worker_stale`]) so no other `Client` can join it: inert handles may still hold
/// strong references, which would keep its `Weak` looking alive. A NEWER entry for the same path (a
/// concurrent respawn) is left intact.
fn unregister_worker(shared: &Arc<CacheWorkerShared>) {
	let mut workers = live_workers();
	if workers
		.get(&shared.db_path)
		.is_some_and(|worker| worker.ptr_eq(&Arc::downgrade(shared)))
	{
		workers.remove(&shared.db_path);
	}
}

/// Sends `true` on the paired watch channel when dropped — the worker's exit signal, guaranteed
/// to fire on every NATIVE exit path including a panic (the unwind drops the run future's
/// locals; on wasm a panic aborts the worker without unwinding and the signal is lost — see
/// [`CacheSlot::finished`]). Declared FIRST in the worker future so it drops LAST, i.e. after
/// the `CacheState` (and its SQLite connection) is gone.
struct SignalOnDrop(tokio::sync::watch::Sender<bool>);

impl Drop for SignalOnDrop {
	fn drop(&mut self) {
		// Unwinding still SENDS the signal (the worker is gone either way), so this branch is
		// the only platform-visible record of a native worker panic — mobile's oslog/logcat
		// never see std's stderr panic message. (Irrelevant on wasm: panics abort, no unwind.)
		#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
		if std::thread::panicking() {
			tracing::error!("cache worker panicked; shutting down");
		}
		let _ = self.0.send(true);
	}
}

/// Wait (cancel-safely) for the slot's current worker to exit. The exit signal stays IN the slot
/// until the worker has actually finished, so a caller cancelled mid-await leaves it behind for
/// the next add/flush to await — a detached worker can never overlap a successor on the DB file.
/// No-op when nothing was spawned. (The worker is not joinable: on native it is a detached
/// `runtime::spawn_async` thread, on wasm a self-closing web worker — the watch signal, sent as
/// the worker's last action after its DB connection closes, IS the deterministic exit wait.)
async fn wait_for_worker_exit(slot: &mut CacheSlot) {
	if let Some(finished) = slot.finished.as_mut() {
		// `Err` means the sender dropped WITHOUT ever signalling. A panicking worker still
		// signals (its unwind runs `SignalOnDrop`, which also logs the panic), so this only
		// fires when the worker future was dropped un-run — e.g. the host thread failed to
		// build its runtime, or an abandoned late starter exited at its entry check.
		if finished.wait_for(|done| *done).await.is_err() {
			tracing::error!("cache worker was torn down before it ever ran");
		}
	}
	slot.finished = None;
}

/// RAII registration of one sync root, returned by [`Client::add_sync_root`].
///
/// Dropping the handle stops this registration NON-destructively (the cached subtree stays; use
/// [`evict`](SyncRootHandle::evict) to also delete it). Multiple live handles may target the same
/// uuid — each holds its own registration and the uuid stops being synced only when the last one
/// goes. Dropping the last handle overall shuts the cache worker down.
pub struct SyncRootHandle {
	key: RootKey,
	registration_id: u64,
	/// Set when the registration was already consumed (`evict`) or never became live (a rejected
	/// add), so `Drop` does not send a removal.
	disarmed: bool,
	shared: Arc<CacheWorkerShared>,
}

impl Client {
	/// One-time cache configuration: the SQLite DB `cache_path` and the global `status_callback`
	/// receiving worker status messages ([`CacheMessage::Error`] /
	/// [`CacheMessage::SyncRootsDeleted`]). Pure storage — the DB is opened lazily by the first
	/// [`add_sync_root`](Client::add_sync_root) — and the config survives worker restarts.
	/// Reconfiguring is allowed while NO worker is live (before the first sync root, or after
	/// [`flush_cache`](Client::flush_cache) / dropping every handle); it errors while one is.
	pub async fn configure_cache(
		&self,
		cache_path: PathBuf,
		status_callback: impl Fn(Vec<CacheMessage>) + Send + Sync + 'static,
	) -> Result<(), Error> {
		self.configure_cache_with(cache_path, StatusSink::Core(Arc::new(status_callback)))
			.await
	}

	/// [`configure_cache`](Client::configure_cache) with the JS status mirror's callback, which
	/// also takes what an owner tab mirrors to a follower whole.
	#[cfg(all(target_family = "wasm", target_os = "unknown"))]
	pub(crate) async fn configure_cache_mirrored(
		&self,
		cache_path: PathBuf,
		status_callback: impl Fn(Vec<CacheStatusMessage>) + Send + Sync + 'static,
	) -> Result<(), Error> {
		self.configure_cache_with(cache_path, StatusSink::Mirror(Arc::new(status_callback)))
			.await
	}

	async fn configure_cache_with(
		&self,
		cache_path: PathBuf,
		status: StatusSink,
	) -> Result<(), Error> {
		let mut slot = self.cache_slot.lock().await;
		if slot.worker.upgrade().is_some() {
			return Err(Error::custom(
				ErrorKind::InvalidState,
				"cannot reconfigure the cache while it is running; drop all sync-root handles or call flush_cache first",
			));
		}
		slot.config = Some(Arc::new(CacheConfig {
			path: cache_path,
			status,
		}));
		Ok(())
	}

	/// Register `uuid` as a sync root with its notification `callback`, returning an RAII
	/// [`SyncRootHandle`] — the cache analog of
	/// [`add_event_listener`](Client::add_event_listener). The first registration lazily opens the
	/// configured DB and starts the cache worker; dropping the last handle shuts it down again
	/// (drain + DB close — the next add respawns it, and the add-triggered convergence populates
	/// whatever it registers, retried durably until it succeeds; a root the DB already holds whole
	/// at the remote drive id converges without being listed again, see [`ResyncProgress`]).
	///
	/// Multiple live handles may target the same `uuid`: each gets its own registration whose
	/// callback is notified independently, and the uuid stops being synced only when the last one
	/// is dropped — so independent consumers never have to coordinate. One caveat: a server-side
	/// deletion of the root is announced ONLY on the global
	/// [`configure_cache`](Client::configure_cache) status callback
	/// ([`CacheMessage::SyncRootsDeleted`]); the other registrations' handles just go silently
	/// inert, so consumers that don't own the global callback must learn it from whoever does.
	///
	/// Errors if [`configure_cache`](Client::configure_cache) was never called, or if validation
	/// rejects `uuid` (it runs on the worker — the future resolves once the registration is live,
	/// which can wait on an in-flight resync). Downcast the error to [`CacheError`] to branch:
	/// [`CacheError::InvalidSyncRoot`] means the directory definitively no longer exists or is in
	/// the trash (any stale subtree a prior session cached under it has been wiped — do not retry
	/// unless it is restored);
	/// [`CacheError::SyncRootUnavailable`] means the validation itself failed (network/server —
	/// retry the same uuid), and the returned error then has the kind of the failed check
	/// ([`ErrorKind::Reqwest`] for a server that could not be reached); every other rejection is
	/// [`ErrorKind::InvalidState`]. Must be called from within the app's Tokio runtime.
	///
	/// Do NOT move the returned handle (or anything that owns it) into a [`SyncRootCallback`]: the
	/// worker owns the callbacks, so a captured handle keeps the worker's control channel open from
	/// inside the worker itself — the drop-the-last-handle shutdown can then never fire, and the
	/// worker (with its DB connection and socket listener) lives until
	/// [`flush_cache`](Client::flush_cache).
	pub async fn add_sync_root(
		self: Arc<Self>,
		uuid: Uuid,
		callback: SyncRootCallback,
	) -> Result<SyncRootHandle, Error> {
		self.add_root(RootKey::Dir(uuid), RootListener::Events(callback))
			.await
	}

	/// Register a FILE as a sync root, keyed by its whole-life [`StableUuid`] — the file analog of
	/// [`add_sync_root`](Client::add_sync_root), with identical handle/registration semantics.
	///
	/// Files must be keyed by the stable id because a content edit RE-MINTS a file's uuid: the
	/// engine follows the lineage across that re-mint (a `fileTrash` carrying a successor uuid is
	/// an identity update, never a removal), so the registration survives edits.
	///
	/// Unlike a directory, the lineage is NOT pre-validated: its existence check is the same
	/// `v3/file/stable` fetch the convergence resync issues, so registration always succeeds and a
	/// dead (or, until the endpoint ships, unreachable) lineage simply stays uncached — its live
	/// socket events still apply.
	pub async fn add_file_sync_root(
		self: Arc<Self>,
		stable_uuid: StableUuid,
		callback: SyncRootCallback,
	) -> Result<SyncRootHandle, Error> {
		self.add_root(RootKey::File(stable_uuid), RootListener::Events(callback))
			.await
	}

	/// Register `listener` for `key`: the body of [`add_sync_root`](Client::add_sync_root) and
	/// [`add_file_sync_root`](Client::add_file_sync_root), with the same handle semantics for any
	/// listener.
	pub(in crate::cache) async fn add_root(
		self: Arc<Self>,
		key: RootKey,
		listener: RootListener,
	) -> Result<SyncRootHandle, Error> {
		let mut listener = listener;
		// One respawn retry: the worker can exit between the slot's weak upgrade and the send
		// (e.g. a concurrent `flush_cache`, or it panicked while other handles kept it upgradable).
		// A failed SEND returns the message, so the listener is recovered for the retry.
		for _ in 0..2 {
			let shared = Client::get_or_spawn_worker(&self).await?;
			let registration_id = shared.next_registration_id.fetch_add(1, Ordering::Relaxed);
			let (ack_sender, ack_receiver) = tokio::sync::oneshot::channel();
			// Construct the handle BEFORE sending so that a caller dropping this future mid-await
			// still removes the registration: the handle's Drop queues a `RemoveRegistration` on
			// the same FIFO control channel, guaranteed to be processed after the `AddSyncRoot`.
			let mut handle = SyncRootHandle {
				key,
				registration_id,
				disarmed: false,
				shared: shared.clone(),
			};
			match shared
				.control_sender
				.send(CacheControlMessage::AddSyncRoot {
					key,
					registration_id,
					listener,
					ack: ack_sender,
				}) {
				Ok(()) => {}
				Err(tokio::sync::mpsc::error::SendError(CacheControlMessage::AddSyncRoot {
					listener: recovered,
					..
				})) => {
					handle.disarmed = true;
					listener = recovered;
					self.mark_worker_stale(&shared).await;
					continue;
				}
				Err(_) => unreachable!("send returns the message it was given"),
			}
			return match ack_receiver.await {
				Ok(Ok(())) => Ok(handle),
				Ok(Err(e)) => {
					// Rejected by validation — never registered, so disarm the handle (its Drop
					// removal would only be a logged no-op on the worker).
					handle.disarmed = true;
					Err(Error::custom_with_source(
						e.registration_kind(),
						*e,
						Some(format!("registering sync root {key:?}")),
					))
				}
				Err(_) => {
					// The worker shut down before processing the queued registration (e.g. a
					// concurrent `flush_cache` raced the send), dropping the message — and the
					// listener with it, so a transparent retry is impossible. The caller retries
					// with a fresh listener; the stale-marked slot respawns the worker then.
					handle.disarmed = true;
					self.mark_worker_stale(&shared).await;
					Err(Error::custom(
						ErrorKind::Internal,
						"cache worker shut down before the sync-root registration completed; retry",
					))
				}
			};
		}
		Err(Error::custom(
			ErrorKind::Internal,
			"cache worker repeatedly unavailable while registering a sync root",
		))
	}

	/// Deterministically stop the cache worker: signal shutdown, unregister its socket listener,
	/// then wait until the worker has drained its buffered events into the durable `events` store,
	/// applied them, and CLOSED the SQLite connection. Call on app close/suspend so the DB is fully
	/// flushed and nothing keeps decrypting socket events. The stored configuration is retained and
	/// existing [`SyncRootHandle`]s become INERT (their drops are no-ops); the next
	/// [`add_sync_root`](Client::add_sync_root) respawns the worker, and the add-triggered
	/// convergence populates whatever it registers.
	///
	/// NOT required for correctness: an un-joined drop (or an outright process kill) is recovered
	/// on the next startup by the gap-check — the watermark was never advanced for any un-drained
	/// event, so the remote drive id reads ahead of it and triggers a catch-up resync. This only
	/// makes shutdown deterministic. No-op when nothing is running.
	pub async fn flush_cache(&self) {
		let mut slot = self.cache_slot.lock().await;
		if let Some(shared) = slot.worker.upgrade() {
			// Signal shutdown synchronously (the control channel is unbounded; `send` never
			// blocks). If the worker already exited (e.g. every handle was dropped) the send
			// errors harmlessly. Also take + drop the socket listener registration NOW: inert
			// handles may outlive this flush, and they must not keep the websocket subscribed
			// (and decrypting every drive event) for a dead worker.
			let _ = shared.control_sender.send(CacheControlMessage::Shutdown);
			// And end a resync listing in progress, which reads no control message until it is
			// done, so its drive lock is released now rather than after the whole listing.
			shared.stop_listing.send_replace(true);
			drop(
				shared
					.listener_handle
					.lock()
					.unwrap_or_else(|e| e.into_inner())
					.take(),
			);
			// And take it out of the process registry: no other `Client` may join a worker we just
			// told to stop, even while inert handles still hold strong references to it.
			unregister_worker(&shared);
		}
		slot.worker = Weak::new();
		// Cancel-safe deterministic wait under the slot lock: a concurrent `add_sync_root` cannot
		// spawn a second worker onto the same DB file mid-shutdown, and a CANCELLED flush leaves
		// the JoinHandle + exit signal in the slot for the next add/flush to reap.
		wait_for_worker_exit(&mut slot).await;
	}

	/// Delete the persisted cache, on the web: what a logout calls, so nothing of the account stays
	/// in the browser's storage. It first leaves a purge mark beside the account's pool, which the
	/// next worker to install the pool carries out before it opens the database, whichever tab it
	/// is in: the purge holds even if no tab carries it out now (this one closes, the tab that
	/// holds the database goes before it gets the purge). Then the tab that holds the database
	/// stops it, deletes it, and hands it over; the account's tabs still using the cache, this one
	/// among them, go on with an empty one, which the next tab to hold it resyncs. Where no tab
	/// holds it, a worker spawned for the purge deletes it without opening it, configured or not.
	/// Resolves once the database is deleted. Fails with [`ErrorKind::CacheStorageUnavailable`]
	/// where the browser context has no usable OPFS, as the first sync root does, and with
	/// [`ErrorKind::InvalidState`] once the tab that holds the database has shown no progress for
	/// ten minutes, or does not respond when asked: its mark still carries the purge out later.
	#[cfg(all(target_family = "wasm", target_os = "unknown"))]
	pub(crate) async fn purge_cache(self: Arc<Self>) -> Result<(), Error> {
		let root = OpfsRoot::open().await?;
		mark_purge(&root, self.root().uuid(), Uuid::new_v4()).await?;
		// One respawn retry, as `add_root` does: the worker can exit between the slot's weak upgrade
		// and the send.
		for _ in 0..2 {
			let (ack, answer) = tokio::sync::oneshot::channel();
			let (live, config) = {
				let slot = self.cache_slot.lock().await;
				let live = slot.worker.upgrade().or_else(|| {
					let config = slot.config.as_ref()?;
					join_live_worker(&registry_key(&config.path))
				});
				(live, slot.config.clone())
			};
			let shared = match live {
				Some(shared) => {
					if shared
						.control_sender
						.send(CacheControlMessage::Purge { ack })
						.is_err()
					{
						self.mark_worker_stale(&shared).await;
						continue;
					}
					shared
				}
				None => self.spawn_purge_worker(config, ack).await?,
			};
			// `shared` is held until the answer, so a worker spawned for the purge lives that long.
			return match answer.await {
				Ok(result) => result,
				Err(_) => {
					self.mark_worker_stale(&shared).await;
					Err(Error::custom(
						ErrorKind::Internal,
						"cache worker shut down before the purge completed; retry",
					))
				}
			};
		}
		Err(Error::custom(
			ErrorKind::Internal,
			"cache worker repeatedly unavailable while purging the cache",
		))
	}

	/// Spawn a worker that carries `purge` from its start: as the owner it deletes the pool's files
	/// without opening the DB, which a DB that fails to open cannot stop, and as a follower it
	/// forwards the purge to the owner. It serves the purge alone: the slot does not point at it,
	/// so this client's next sync root spawns a worker of its own, and its exit signal is its own,
	/// as no DB of its own is open for a successor to wait out; the owner lock keeps the two apart.
	/// `config` is the client's, if it configured the cache, whose status listener then hears
	/// what the owner reports while the purge waits on it.
	#[cfg(all(target_family = "wasm", target_os = "unknown"))]
	async fn spawn_purge_worker(
		self: &Arc<Self>,
		config: Option<Arc<CacheConfig>>,
		purge: PurgeAck,
	) -> Result<Arc<CacheWorkerShared>, Error> {
		let config = config.unwrap_or_else(|| Arc::new(CacheConfig::for_purge()));
		let mut finished = None;
		spawn_cache_worker(
			Arc::clone(self),
			&config,
			config.path.clone(),
			&mut finished,
			Some(purge),
		)
		.await
	}

	/// Wait, for at most `bound`, for the cache worker this client's handles used to exit, once
	/// they and every other holder are gone: a resync listing it was running under the drive lock
	/// has ended, and its lock's release is sent or given up on (the worker settles its releases
	/// before it exits). What a sync engine's close waits for, as the host may exit right after.
	/// Returns at once while anything else still holds the worker (another engine on this
	/// client, or another `Client` that joined it): its listing goes on for them.
	#[cfg(all(
		feature = "sync-engine",
		any(feature = "napi", feature = "uniffi", test)
	))]
	pub(crate) async fn settle_cache_worker(&self, bound: Duration) {
		let exited = {
			let slot = self.cache_slot.lock().await;
			if slot.worker.strong_count() > 0 {
				return;
			}
			slot.worker_exited.clone()
		};
		let Some(mut exited) = exited else {
			return;
		};
		// `Err` is a worker gone without signalling, which is gone all the same.
		if tokio::time::timeout(bound, exited.wait_for(|exited| *exited))
			.await
			.is_err()
		{
			tracing::warn!(
				"the cache worker did not exit within {bound:?}; a drive lock it held may stand until its lease lapses"
			);
		}
	}

	/// Return the live worker, or (re)spawn one from the stored config. The slot lock is held
	/// across the whole spawn — including waiting out a previous worker's exit — so concurrent
	/// calls cannot double-spawn and two workers can never write the same DB file.
	async fn get_or_spawn_worker(client: &Arc<Client>) -> Result<Arc<CacheWorkerShared>, Error> {
		let mut slot = client.cache_slot.lock().await;
		let Some(config) = slot.config.clone() else {
			return Err(Error::custom(
				ErrorKind::InvalidState,
				"cache is not configured; call configure_cache first",
			));
		};
		if let Some(shared) = slot.worker.upgrade() {
			return Ok(shared);
		}
		// Another `Client` in this process may already run a worker on this DB — join it rather
		// than spawn a second one onto the same database (see [`LIVE_WORKERS`]).
		let key = registry_key(&config.path);
		if let Some(shared) = join_live_worker(&key) {
			slot.use_worker(&shared);
			return Ok(shared);
		}
		// The previous worker (if any) is gone or on its way out — its senders are dropped or
		// stale. Wait for it to fully exit and reap it, so the SQLite file is guaranteed closed
		// before the new worker reopens it. (Only THIS `Client`'s previous worker is waited out:
		// another `Client`'s worker that just lost its last handle drops out of the registry
		// before it has finished closing the DB, so a spawn racing that teardown can still
		// briefly overlap it — the same window a single `Client` closed for itself with the slot's
		// exit signal.)
		wait_for_worker_exit(&mut slot).await;
		#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
		let shared = spawn_cache_worker(client.clone(), &config, key, &mut slot.finished).await?;
		#[cfg(all(target_family = "wasm", target_os = "unknown"))]
		let shared = spawn_cache_worker(client.clone(), &config, key, &mut slot.finished, None).await?;
		slot.use_worker(&shared);
		register_worker(&shared);
		Ok(shared)
	}

	/// The transport failure that left the live cache worker unable to reach the server on its
	/// latest attempt to converge its roots, while it stands (see [`ResyncReach`]): what a sync pass
	/// waiting on a root the cache has not converged fails with instead of waiting on. `None` with
	/// no live worker, or when its latest attempt reached the server or is still waiting on it.
	#[cfg_attr(
		not(all(
			feature = "sync-engine",
			not(all(target_family = "wasm", target_os = "unknown"))
		)),
		allow(dead_code)
	)]
	pub(crate) async fn cache_unreachable(&self) -> Option<Arc<Error>> {
		let worker = self.cache_slot.lock().await.worker.upgrade()?;
		worker.reach.unreachable()
	}

	/// Clear the slot's weak worker pointer if it still references `shared`, so the next
	/// [`add_sync_root`](Client::add_sync_root) respawns instead of re-targeting a dead worker.
	/// The pointer comparison keeps a NEWER worker (spawned by a concurrent caller) intact.
	async fn mark_worker_stale(&self, shared: &Arc<CacheWorkerShared>) {
		// Registry first, so a dead worker stops being joinable by other `Client`s too.
		unregister_worker(shared);
		let mut slot = self.cache_slot.lock().await;
		if slot.worker.ptr_eq(&Arc::downgrade(shared)) {
			slot.worker = Weak::new();
		}
	}
}

/// Spawn the cache worker (a `runtime::spawn_async` host: a dedicated thread's current-thread
/// runtime on native, a web worker on wasm) plus its status-bridge task, and register the socket
/// listener. The exit signal is deposited into `finished` (the slot's) IMMEDIATELY after the
/// spawn — before the first await — so even if the caller's future is cancelled mid-spawn, the next
/// add/flush waits the (then channel-disconnected, self-exiting) worker out before touching the DB
/// file. Failure paths likewise just drop the worker's senders and leave the exit-wait to the slot.
async fn spawn_cache_worker(
	client: Arc<Client>,
	config: &CacheConfig,
	db_path: PathBuf,
	finished: &mut Option<tokio::sync::watch::Receiver<bool>>,
	// A purge the worker carries from its start (see `Client::spawn_purge_worker`).
	#[cfg(all(target_family = "wasm", target_os = "unknown"))] purge: Option<PurgeAck>,
) -> Result<Arc<CacheWorkerShared>, Error> {
	let (res_sender, res_receiver) = tokio::sync::oneshot::channel();
	let (msg_sender, mut msg_receiver) = tokio::sync::mpsc::channel(100);
	let (finished_sender, finished_receiver) = tokio::sync::watch::channel(false);
	let (stop_listing, stop) = tokio::sync::watch::channel(false);
	let (resync_applying_sender, resync_applying) = tokio::sync::watch::channel(false);
	let exited = finished_receiver.clone();
	let reach = Arc::new(ResyncReach::new(Arc::clone(
		client.unauthed().state().socket_connections(),
	)));
	let (channels, senders) =
		WorkerChannels::new(msg_sender, stop, resync_applying_sender, Arc::clone(&reach));

	let root_uuid = client.root().uuid();
	let cache_path = config.path.clone();
	// Set when the spawner gives up on this worker (init-ack timeout): a LATE-starting worker
	// (slow worker-script fetch on wasm; a thread unfrozen after a long stall on native) checks
	// it at entry and exits WITHOUT touching the DB — otherwise it could run its whole init
	// concurrently with a freshly spawned successor on the same database (destructive on a
	// version-mismatch wipe; undefined behavior on the single-threaded wasm SQLite build).
	let abandoned = Arc::new(std::sync::atomic::AtomicBool::new(false));
	let abandoned_for_worker = abandoned.clone();
	// The worker owns its own `Arc<Client>` clone; the original stays on this task for
	// `add_event_listener` below. The worker loop is async, so the resync listings are awaited in
	// place on the host runtime — no captured runtime handle, no `block_on`.
	let worker_client = client.clone();
	// For the worker's exit, which waits for its lock releases (on the web, the owner's does).
	#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
	let lock_client = client.clone();
	#[cfg(all(target_family = "wasm", target_os = "unknown"))]
	let (notices, mut notice_receiver) = tokio::sync::mpsc::unbounded_channel::<WorkerNotice>();
	crate::runtime::spawn_async(move || async move {
		// Declared first so it drops LAST — the exit signal fires only after `CacheState` (and its
		// SQLite connection) is gone, on every exit path including a native panic's unwind.
		let exit_signal = SignalOnDrop(finished_sender);
		// BEFORE opening the DB: a worker the spawner has already abandoned must not init (see
		// the flag's declaration). Its channel senders just drop, which nobody awaits anymore.
		if abandoned_for_worker.load(Ordering::Acquire) {
			tracing::warn!(
				"cache worker started after its spawner gave up on it; exiting untouched"
			);
			return;
		}
		// On the web the DB lives in OPFS and is shared by the account's tabs: this worker owns it
		// or follows the tab that does (see `cache::tabs`), and may hand `exit_signal` back early.
		#[cfg(all(target_family = "wasm", target_os = "unknown"))]
		{
			let worker = TabWorker {
				account: root_uuid,
				// A worker spawned to purge opens no DB.
				path: purge.is_none().then_some(cache_path),
				purge,
				client: worker_client,
				channels,
				ack: res_sender,
				notices,
				page: page_state(),
			};
			run_tab_worker(worker, exit_signal).await;
		}
		#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
		{
			let _exit_signal = exit_signal;
			let initialized = open_sqlite(&cache_path)
				.map_err(|e| {
					Error::custom_with_source(
						ErrorKind::Internal,
						e,
						Some("Failed to open SQLite database"),
					)
				})
				.and_then(|db| CacheState::new(db, root_uuid, worker_client, channels));
			let state = match initialized {
				Ok((state, callback)) => {
					if res_sender.send(Ok(Some(callback))).is_err() {
						// The spawning future was dropped (e.g. cancelled) before it received the
						// init result, so nobody is waiting. Exit the worker cleanly instead of
						// panicking.
						tracing::debug!(
							"cache init result receiver dropped before init completed; worker exiting"
						);
						return;
					}
					state
				}
				Err(e) => {
					if res_sender.send(Err(e)).is_err() {
						tracing::debug!(
							"cache init result receiver dropped before init failed; worker exiting"
						);
					}
					return;
				}
			};

			state.run().await;
			// A resync's drive lock is let go on this runtime, whose end would cancel its release.
			lock_client
				.settle_lock_releases(LOCK_RELEASE_SETTLE_BOUND)
				.await;
		}
	});
	*finished = Some(finished_receiver);

	// Bridge the worker's status channel to the app callback. The bridge handle is intentionally
	// dropped (detached): the loop ends on its own when the worker drops `msg_sender` — on
	// shutdown or if the worker dies — at which point `recv()` returns `None`.
	let status = config.status.clone();
	let listener_handle = Arc::new(std::sync::Mutex::new(None));
	#[cfg(all(target_family = "wasm", target_os = "unknown"))]
	let (bridge_client, bridge_listener) = (client.clone(), Arc::clone(&listener_handle));
	drop(crate::runtime::spawn_task_maybe_send(async move {
		#[cfg(all(target_family = "wasm", target_os = "unknown"))]
		loop {
			tokio::select! {
				msg = msg_receiver.recv() => match msg {
					Some(msg) => status.deliver(msg),
					None => break,
				},
				Some(notice) = notice_receiver.recv() => match notice {
					WorkerNotice::Mirror(messages) => status.deliver_mirror(messages),
					// A follower took over the cache: it hears of remote changes from here on.
					WorkerNotice::BecameOwner(callback) => {
						match bridge_client.add_event_listener_sync(callback, None).await {
							Ok(handle) => {
								*bridge_listener.lock().unwrap_or_else(|e| e.into_inner()) = Some(handle);
							}
							Err(e) => {
								tracing::error!("the cache could not listen for remote changes: {e}");
								status.deliver_mirror(vec![StatusWire::Errors(vec![format!(
									"the cache could not listen for remote changes: {e}"
								)])]);
							}
						}
					}
					// The owner handed the cache over: another tab's listener hears the changes.
					WorkerNotice::Demoted => {
						drop(bridge_listener.lock().unwrap_or_else(|e| e.into_inner()).take());
					}
				},
			}
		}
		#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
		while let Some(msg) = msg_receiver.recv().await {
			status.deliver(msg);
		}
	}));

	// BOUNDED wait for the init ack. Init is local-only work (DB open + schema), so a silent
	// worker past the deadline is presumed dead — on wasm a worker that never started (or
	// trapped during init: panic=abort leaks the ack sender instead of dropping it) would
	// otherwise hang this await forever WITH THE SLOT LOCK HELD, wedging every cache call for
	// the session. The `abandoned` flag (set in the timeout arm) stops a LATE starter at entry,
	// and one that got past the check exits at its failed ack send — but a straggler frozen
	// MID-init can still briefly overlap a successor; native therefore KEEPS the exit signal
	// (see the timeout arm) so respawns wait stragglers out.
	// `None` from a web worker that follows another tab's: it registers no socket listener.
	let callback = match ack_timeout(CACHE_INIT_ACK_TIMEOUT, res_receiver).await {
		Ok(Ok(Ok(callback))) => callback,
		// `CacheState::new` failed (or the worker died before reporting); the thread is
		// already exiting on its own and stays reapable via the slot.
		Ok(Ok(Err(e))) => return Err(e),
		Ok(Err(_)) => {
			return Err(Error::custom(
				ErrorKind::Internal,
				"cache worker thread exited before initialization completed",
			));
		}
		Err(_) => {
			tracing::error!(
				"cache worker did not acknowledge initialization within {CACHE_INIT_ACK_TIMEOUT:?}; presuming it dead"
			);
			// Tell a late starter to exit at entry instead of initializing onto a DB a
			// successor may be using (stored BEFORE any successor can spawn — the slot lock is
			// still held).
			abandoned.store(true, Ordering::Release);
			// NATIVE: keep the exit signal — a stalled-but-alive worker that got PAST the
			// abandoned check still owns the DB file and always fires the signal eventually
			// (unwind included), so the next add/flush waits it out rather than overlapping
			// it. WASM: a dead worker can never fire the signal (panic=abort leaks it, no
			// unwinding) and a late starter exits at the abandoned check, so clearing it here
			// is what keeps the cache recoverable.
			#[cfg(all(target_family = "wasm", target_os = "unknown"))]
			{
				*finished = None;
			}
			return Err(Error::custom(
				ErrorKind::Internal,
				"cache worker did not initialize in time (worker startup failure?)",
			));
		}
	};

	// Register the socket listener inline via `add_event_listener_sync`, which inserts the callback
	// into the routing table and returns its handle WITHOUT awaiting a connect ack. `add_event_listener`
	// (the ack-awaiting variant) only resolves once the socket connects or auth fails, so awaiting it
	// here — under the cache-slot lock the caller holds — wedges every cache/sync API when the app
	// starts offline. The sync path avoids that wedge while KEEPING the delivery guarantee: on return
	// the callback is live in the table, so every event the socket subsequently receives is delivered
	// to the worker (we subscribe to ALL event types with `None` so it advances its watermark
	// correctly). A registration error still surfaces synchronously and aborts the spawn.
	// On failure, returning drops the just-spawned worker's senders, which disconnects its
	// control channel; the worker treats that as a clean shutdown, and the slot retains its exit
	// signal for the next caller to wait out.
	if let Some(callback) = callback {
		let handle = client.add_event_listener_sync(callback, None).await?;
		*listener_handle.lock().unwrap_or_else(|e| e.into_inner()) = Some(handle);
	}
	let WorkerSenders {
		control,
		manual_events,
		read_tasks,
		catch_ups,
	} = senders;
	Ok(Arc::new(CacheWorkerShared {
		db_path,
		control_sender: control,
		manual_event_sender: manual_events,
		read_task_sender: read_tasks,
		resync_applying,
		next_registration_id: AtomicU64::new(0),
		listener_handle,
		reach,
		catch_up_sender: catch_ups,
		stop_listing,
		exited,
	}))
}

/// How a cache worker hears of remote changes, for the sync passes of the roots it serves: whether
/// its socket listener is live, and a way to bring it up to date when it is not. Holds neither the
/// worker's control channel nor its registrations, so it keeps no worker alive.
// Used only by the native sync engine; other builds compile it unused.
#[cfg_attr(
	not(all(
		feature = "sync-engine",
		not(all(target_family = "wasm", target_os = "unknown"))
	)),
	allow(dead_code)
)]
#[derive(Clone)]
pub(crate) struct RemoteEvents {
	reach: Arc<ResyncReach>,
	catch_up: UnboundedSender<CatchUpRequest>,
}

// Used only by the native sync engine; other builds compile it unused.
#[cfg_attr(
	not(all(
		feature = "sync-engine",
		not(all(target_family = "wasm", target_os = "unknown"))
	)),
	allow(dead_code)
)]
impl RemoteEvents {
	/// Whether the worker's socket listener is live: connected, authenticated and subscribed, so
	/// every remote change reaches the cache as it happens. While it is not, the cache is only as
	/// current as its last listing.
	pub(crate) fn live(&self) -> bool {
		self.reach.live()
	}

	/// Hears every change of [`live`](Self::live).
	pub(crate) fn liveness(&self) -> tokio::sync::watch::Receiver<bool> {
		self.reach.liveness()
	}

	/// Bring the worker up to date with the server now: it reads the remote drive id and relists
	/// its roots if the drive moved since what it holds (the gap-check its socket runs after every
	/// reconnect), coalescing requests that arrive together, and, as `wants` allows, answering from
	/// a catch-up that reached the server moments ago (see [`CatchUp`]). Resolves once that has
	/// run: `Ok` when the server was reached, and `Err` with the failure when it could not be (a
	/// transport failure is [`ErrorKind::Reqwest`]) or the worker has exited
	/// ([`ErrorKind::Internal`]). Unbounded: the worker answers between its other work, a relist
	/// under a contended drive lock included, so a caller bounds the wait.
	///
	/// A relist that has not converged when this returns (the drive lock is contended) is still
	/// pending; the root reads as not converged until it lands.
	pub(crate) async fn catch_up(&self, wants: CatchUp) -> Result<(), Arc<Error>> {
		let worker_gone = || {
			Arc::new(Error::custom(
				ErrorKind::Internal,
				"the cache worker exited before it caught up with the server",
			))
		};
		let (ack, answer) = tokio::sync::oneshot::channel();
		self.catch_up
			.send(CatchUpRequest { wants, ack })
			.map_err(|_| worker_gone())?;
		answer.await.map_err(|_| worker_gone())?
	}
}

impl std::fmt::Debug for SyncRootHandle {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("SyncRootHandle")
			.field("key", &self.key)
			.field("registration_id", &self.registration_id)
			.finish_non_exhaustive()
	}
}

impl SyncRootHandle {
	/// The sync root this handle registers — a directory uuid or a file's whole-life id.
	pub fn key(&self) -> RootKey {
		self.key
	}

	/// The directory this handle registers, or `None` when it registers a FILE root (which is
	/// keyed by a stable id, not a uuid).
	pub fn uuid(&self) -> Option<Uuid> {
		match self.key {
			RootKey::Dir(uuid) => Some(uuid),
			RootKey::File(_) => None,
		}
	}

	/// A sender for search read queries served by the worker's connection — the wasm read path
	/// (unused on native, where searches open their own connection).
	#[cfg_attr(
		not(all(target_family = "wasm", target_os = "unknown")),
		allow(dead_code)
	)]
	pub(crate) fn read_task_sender(&self) -> UnboundedSender<ReadTask> {
		self.shared.read_task_sender.clone()
	}

	/// Whether the worker serving this registration is applying a resync's listing right now,
	/// and when that changes.
	pub(crate) fn resync_applying(&self) -> tokio::sync::watch::Receiver<bool> {
		self.shared.resync_applying.clone()
	}

	/// How the worker serving this registration hears of remote changes (see [`RemoteEvents`]).
	// Used only by the native sync engine; other builds compile it unused.
	#[cfg_attr(
		not(all(
			feature = "sync-engine",
			not(all(target_family = "wasm", target_os = "unknown"))
		)),
		allow(dead_code)
	)]
	pub(crate) fn remote_events(&self) -> RemoteEvents {
		RemoteEvents {
			reach: Arc::clone(&self.shared.reach),
			catch_up: self.shared.catch_up_sender.clone(),
		}
	}

	/// Consume the handle, removing its registration AND — when it was the last registration for
	/// this uuid — deleting the root's cached subtree (protecting any still-active nested root).
	/// Returns `Ok(true)` iff the subtree was evicted; `Ok(false)` when other live registrations
	/// keep the root active (eviction is skipped — it would fight the membership gate), or when
	/// the registration was already gone (e.g. the root was deleted server-side).
	pub async fn evict(mut self) -> Result<bool, Error> {
		self.disarmed = true;
		let (ack_sender, ack_receiver) = tokio::sync::oneshot::channel();
		self.shared
			.control_sender
			.send(CacheControlMessage::RemoveRegistration {
				key: self.key,
				registration_id: self.registration_id,
				evict: true,
				ack: Some(ack_sender),
			})
			.map_err(|_| {
				Error::custom(
					ErrorKind::Internal,
					"cache control channel closed (evict); worker has shut down",
				)
			})?;
		match ack_receiver.await {
			Ok(Ok(evicted)) => Ok(evicted),
			Ok(Err(e)) => Err(Error::custom_with_source(
				ErrorKind::Internal,
				*e,
				Some(format!("evicting sync root {:?}", self.key)),
			)),
			Err(_) => Err(Error::custom(
				ErrorKind::Internal,
				"cache worker exited before acknowledging the eviction",
			)),
		}
	}

	/// Inject a recursive directory listing into the cache.
	///
	/// LEGACY initial-population path: it is upsert-only (it never deletes vanished items) and is
	/// applied WITHOUT watermark gating, so using it as a *live* refresh can resurrect items that
	/// socket events already deleted. Use only for initial population, not as a live refresh.
	///
	/// Despite living on a per-root handle, the injection is ACCOUNT-GLOBAL and unvalidated: the
	/// listed items are upserted regardless of this handle's uuid, membership gating, or whether
	/// the registration is even still live — the handle only provides the channel to the worker.
	pub async fn update_list_dir_recursive(
		&self,
		dirs: Vec<RemoteDirectory>,
		files: Vec<RemoteFile>,
	) -> Result<(), Error> {
		let event = CacheThreadEvent::Manual(ManualEvent::ListDirRecursive(dirs, files));
		// The worker's event channel is BOUNDED (the shed cap): socket events past the cap are
		// shed, but a Manual injection must never be — so this `send` AWAITS capacity instead.
		// It only waits while a 50k-event flood is in flight, but then possibly for a LONG time
		// (the worker frees no capacity while parked in a resync) — never call this from a
		// `SyncRootCallback` or anywhere that gates the worker's own progress. `map_err` drops
		// the (large) un-sent event held by `SendError` so the `Err` stays small.
		self.shared
			.manual_event_sender
			.send(event)
			.await
			.map_err(|_| {
				Error::custom(
					ErrorKind::Internal,
					"Failed to send manual event to cache thread (channel closed)",
				)
			})
	}
}

impl Drop for SyncRootHandle {
	fn drop(&mut self) {
		if self.disarmed {
			return;
		}
		// Best-effort, NON-destructive untrack (`Drop` is sync and must not block; the control
		// channel is unbounded so `send` never blocks). A failed send means the worker already
		// exited (e.g. after `flush_cache`) — nothing left to untrack. If this handle held the LAST
		// strong `Arc<CacheWorkerShared>`, the message is moot anyway: the shared state drops right
		// after, disconnecting the control channel, and the worker shuts down cleanly.
		let _ = self
			.shared
			.control_sender
			.send(CacheControlMessage::RemoveRegistration {
				key: self.key,
				registration_id: self.registration_id,
				evict: false,
				ack: None,
			});
	}
}

// Only the sync engine's tests hold handles they never use.
#[cfg(all(test, feature = "sync-engine"))]
impl SyncRootHandle {
	/// A handle to dir root `uuid` with no worker or registration behind it, whose drop sends
	/// nothing: for a test of a caller that holds handles, never one that uses them.
	pub(crate) fn unregistered_for_test(uuid: Uuid) -> Self {
		Self::unregistered_for_test_with(
			uuid,
			Arc::default(),
			tokio::sync::mpsc::unbounded_channel().0,
		)
	}

	/// Like [`unregistered_for_test`](Self::unregistered_for_test), with a worker whose socket
	/// liveness is `reach`'s and whose catch-ups go to `catch_up_sender`.
	pub(crate) fn unregistered_for_test_with(
		uuid: Uuid,
		reach: Arc<ResyncReach>,
		catch_up_sender: UnboundedSender<CatchUpRequest>,
	) -> Self {
		let (control_sender, _) = tokio::sync::mpsc::unbounded_channel();
		let (manual_event_sender, _) = tokio::sync::mpsc::channel(1);
		let (read_task_sender, _) = tokio::sync::mpsc::unbounded_channel();
		Self {
			key: RootKey::Dir(uuid),
			registration_id: 0,
			disarmed: true,
			shared: Arc::new(CacheWorkerShared {
				db_path: PathBuf::new(),
				control_sender,
				manual_event_sender,
				read_task_sender,
				resync_applying: tokio::sync::watch::Sender::new(false).subscribe(),
				next_registration_id: AtomicU64::new(0),
				listener_handle: Arc::default(),
				reach,
				catch_up_sender,
				stop_listing: tokio::sync::watch::Sender::new(false),
				exited: tokio::sync::watch::Sender::new(false).subscribe(),
			}),
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	impl CacheWorkerShared {
		/// A worker handle with disconnected channels: the registry only ever stores and compares
		/// IDENTITY, so nothing here needs a real worker behind it.
		fn fake(db_path: PathBuf) -> Arc<Self> {
			Self::fake_stopping(
				db_path,
				tokio::sync::watch::Sender::new(false),
				tokio::sync::watch::Sender::new(false).subscribe(),
			)
		}

		/// [`fake`](Self::fake), stopping a listing through `stop_listing` and exiting through
		/// `exited`.
		fn fake_stopping(
			db_path: PathBuf,
			stop_listing: tokio::sync::watch::Sender<bool>,
			exited: tokio::sync::watch::Receiver<bool>,
		) -> Arc<Self> {
			let (control_sender, _) = tokio::sync::mpsc::unbounded_channel();
			let (manual_event_sender, _) = tokio::sync::mpsc::channel(1);
			let (read_task_sender, _) = tokio::sync::mpsc::unbounded_channel();
			Arc::new(Self {
				db_path,
				control_sender,
				manual_event_sender,
				read_task_sender,
				resync_applying: tokio::sync::watch::Sender::new(false).subscribe(),
				next_registration_id: AtomicU64::new(0),
				listener_handle: Arc::default(),
				reach: Arc::default(),
				catch_up_sender: tokio::sync::mpsc::unbounded_channel().0,
				stop_listing,
				exited,
			})
		}
	}

	/// A worker's resync listing is told to stop only once its LAST handle goes, or the client
	/// flushes the cache: a worker shared by several sync engines keeps listing for the others
	/// while one of them closes.
	#[tokio::test]
	async fn a_listing_is_stopped_by_the_last_handle_or_a_flush() {
		let handle = |shared: &Arc<CacheWorkerShared>| SyncRootHandle {
			key: RootKey::Dir(Uuid::new_v4()),
			registration_id: 0,
			disarmed: true,
			shared: Arc::clone(shared),
		};
		let (stop_listing, stop) = tokio::sync::watch::channel(false);
		let shared = CacheWorkerShared::fake_stopping(
			temp_db_path("stop"),
			stop_listing,
			tokio::sync::watch::Sender::new(false).subscribe(),
		);
		let (first, second) = (handle(&shared), handle(&shared));
		drop(shared);
		drop(first);
		assert!(
			matches!(stop.has_changed(), Ok(false)),
			"another engine still holds the worker"
		);
		drop(second);
		assert!(stop.has_changed().is_err(), "the last handle stops it");

		let client = crate::auth::unauth::test_support::offline_client();
		let (stop_listing, mut stop) = tokio::sync::watch::channel(false);
		let shared = CacheWorkerShared::fake_stopping(
			temp_db_path("flush"),
			stop_listing,
			tokio::sync::watch::Sender::new(false).subscribe(),
		);
		let _held = handle(&shared);
		client.cache_slot.lock().await.use_worker(&shared);
		drop(shared);
		client.flush_cache().await;
		assert!(
			*stop.borrow_and_update(),
			"a flush stops it while a handle remains"
		);
	}

	/// A sync engine's close waits for the cache worker to exit only when nothing else holds it,
	/// and for its bound at most.
	#[cfg(feature = "sync-engine")]
	#[tokio::test(start_paused = true)]
	async fn settling_the_cache_worker_waits_only_for_one_going_away() {
		let client = crate::auth::unauth::test_support::offline_client();
		let bound = Duration::from_secs(5);
		let begin = tokio::time::Instant::now();
		client.settle_cache_worker(bound).await;
		assert_eq!(begin.elapsed(), Duration::ZERO, "no worker");

		let exit = tokio::sync::watch::Sender::new(false);
		let shared = CacheWorkerShared::fake_stopping(
			temp_db_path("settle"),
			tokio::sync::watch::Sender::new(false),
			exit.subscribe(),
		);
		client.cache_slot.lock().await.use_worker(&shared);
		client.settle_cache_worker(bound).await;
		assert_eq!(begin.elapsed(), Duration::ZERO, "another holder keeps it");

		drop(shared);
		client.settle_cache_worker(bound).await;
		assert_eq!(
			begin.elapsed(),
			bound,
			"a worker that never exits is waited for its bound"
		);

		let exiting = tokio::spawn(async move {
			tokio::time::sleep(Duration::from_secs(1)).await;
			exit.send_replace(true);
		});
		let begin = tokio::time::Instant::now();
		client.settle_cache_worker(bound).await;
		assert_eq!(
			begin.elapsed(),
			Duration::from_secs(1),
			"and one that exits until it has"
		);
		exiting.await.unwrap();
	}

	/// A unique DB path under the temp dir — these tests share the one process-global registry, so
	/// they must not collide with each other.
	fn temp_db_path(tag: &str) -> PathBuf {
		registry_key(
			&std::env::temp_dir().join(format!("filen-cache-registry-{tag}-{}.db", Uuid::new_v4())),
		)
	}

	#[test]
	fn a_second_client_joins_the_worker_already_on_the_path() {
		let key = temp_db_path("join");
		let first = CacheWorkerShared::fake(key.clone());
		register_worker(&first);
		let joined = join_live_worker(&key).expect("a live worker on this path is joinable");
		assert!(Arc::ptr_eq(&first, &joined));
	}

	#[test]
	fn distinct_paths_get_distinct_workers() {
		let (a, b) = (temp_db_path("distinct-a"), temp_db_path("distinct-b"));
		let (first, second) = (
			CacheWorkerShared::fake(a.clone()),
			CacheWorkerShared::fake(b.clone()),
		);
		register_worker(&first);
		register_worker(&second);
		assert!(Arc::ptr_eq(&first, &join_live_worker(&a).unwrap()));
		assert!(Arc::ptr_eq(&second, &join_live_worker(&b).unwrap()));
		assert!(!Arc::ptr_eq(&first, &second));
	}

	#[test]
	fn dropping_the_last_user_frees_the_path_and_a_reacquisition_is_fresh() {
		let key = temp_db_path("respawn");
		let first = CacheWorkerShared::fake(key.clone());
		register_worker(&first);
		let dead = Arc::downgrade(&first);
		// The last `SyncRootHandle` going away: the worker shuts down.
		drop(first);
		assert!(dead.upgrade().is_none());
		// The dead entry is dropped on the way, not handed back.
		assert!(join_live_worker(&key).is_none());
		assert!(!live_workers().contains_key(&key));
		let second = CacheWorkerShared::fake(key.clone());
		register_worker(&second);
		assert!(Arc::ptr_eq(&second, &join_live_worker(&key).unwrap()));
	}

	#[test]
	fn unregistering_a_stale_worker_keeps_its_replacement() {
		let key = temp_db_path("stale");
		let stale = CacheWorkerShared::fake(key.clone());
		register_worker(&stale);
		// A concurrent caller respawned onto the same path.
		let replacement = CacheWorkerShared::fake(key.clone());
		register_worker(&replacement);
		unregister_worker(&stale);
		assert!(Arc::ptr_eq(&replacement, &join_live_worker(&key).unwrap()));
		unregister_worker(&replacement);
		assert!(join_live_worker(&key).is_none());
	}

	#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
	#[test]
	fn two_spellings_of_one_database_share_a_key() {
		let dir = std::env::temp_dir();
		assert_eq!(
			registry_key(&dir.join("cache.db")),
			registry_key(&dir.join(".").join("cache.db"))
		);
	}
}
