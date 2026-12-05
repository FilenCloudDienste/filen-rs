use std::{
	collections::HashMap,
	iter::once,
	sync::{
		Arc,
		atomic::{AtomicBool, Ordering},
	},
	time::Duration,
};

use crate::{
	ErrorKind,
	auth::Client,
	fs::{
		HasUUID, cache::CacheableConversionError, categories::normal, dir::cache::CacheableDir,
		file::cache::CacheableFile,
	},
	io::{RemoteDirectory, RemoteFile},
	socket::DecryptedSocketEvent,
	util::{PeekableReceiver, panic_message},
};
use filen_types::{
	fs::{ParentUuid, StableUuid},
	traits::CowHelpers,
};
use futures::StreamExt;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use uuid::Uuid;

use reach::ReachMark;

#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
use std::{future::poll_fn, task::Poll};

// The worker is hosted by `runtime::spawn_async`: on native that is a dedicated thread's
// current-thread tokio runtime (tokio::time available); on wasm it is a web worker with no tokio
// runtime, so the worker's own `setTimeout` drives the retry timer (see `clock`).
use crate::clock::{Instant as TimerInstant, LoopTimer};

use crate::cache::{
	CacheError,
	handle::{CacheMessage, ResyncProgress},
	search::ReadTask,
	sql::{
		PersistedEvent, StageRelease, UndecodableItem, VACUUM_PIECE_PAGES,
		columns::{FILES_STABLE_UUID, ITEMS_PARENT},
		diff::{PlanPass, unstaged_upsert_error, write_stage},
	},
};
use stage::{ListingFailed, StageSink, StageWrite};
// Only the in-memory test constructors open an in-memory database.
#[cfg(test)]
use crate::cache::open_sqlite_in_memory;
// Only `new_on_path` opens a database by its path; the worker's comes from its spawner.
#[cfg(any(test, feature = "bench-internals"))]
use crate::cache::open_sqlite;
#[cfg(any(test, feature = "bench-internals"))]
use std::path::Path;
const BATCH_SIZE: usize = 256;

/// Whether the membership gate must vet an event's parent before an upsert. SOCKET events are
/// [`Checked`](Self::Checked): the account-wide subscription delivers events for the whole
/// drive, and out-of-root ones must not be stored. Resync synthetics are
/// [`TrustedSynthetic`](Self::TrustedSynthetic): the diff computed them against the ANCHORED
/// subtree listing, so in-root membership holds by construction and the per-event ancestry
/// walk (one recursive CTE per event, ~166k of them on a populate) is pure waste — a trusted
/// `Move` in particular is always an in-root re-parent, never a move-out delete.
#[derive(Clone, Copy, PartialEq)]
enum EventTrust {
	Checked,
	TrustedSynthetic,
}

/// Which sync root a registration, a control message, or a dispatch refers to.
///
/// Dirs are keyed by `uuid` — the server never re-mints a directory's. Files MUST be keyed by
/// their whole-life [`StableUuid`]: a content edit re-mints a file's uuid, so a uuid-keyed file
/// root would silently stop tracking its file on the first edit. The two id spaces stay apart by
/// TYPE — a stable id never sits in a uuid slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum RootKey {
	Dir(Uuid),
	File(StableUuid),
}

/// One post-commit dispatch unit: an applied event (shared via `Arc` so fan-out to multiple owning
/// roots reuses one allocation) paired with the sync roots that should receive it.
type DispatchEntry = (Arc<CacheEvent<'static>>, Vec<RootKey>);

/// The pre-apply identity of a delete/move target, read BEFORE the apply erases or rewrites it:
/// the enclosing `parent` (which dir root the event left) and, for a file, its whole-life id
/// (which file root it was). Both `None` when the target is not cached.
#[derive(Clone, Copy, Default)]
struct PreSnapshot {
	parent: Option<Uuid>,
	stable: Option<StableUuid>,
}

/// The drain's cross-batch state: the gap-free frontier (and whether it broke), plus the sticky
/// resync flag — threaded through [`CacheState::apply_drain_batch`] by value so an aborted bulk
/// pass leaves the caller's copy untouched for the per-event re-run.
#[derive(Clone, Copy)]
struct DrainCursor {
	frontier: Option<u64>,
	frontier_broken: bool,
	resync_needed: bool,
}
/// Bounded-memory backstop: when the worker cannot drain fast enough and the channel reaches this
/// many buffered events, the socket router SHEDS further events and latches a `shed` flag; the
/// worker then records a durable resync — so a shed costs a resync, never a silent loss.
/// This bounds the worst-case PEAK (each event is on the order of a few hundred bytes, so tens of
/// MiB here) — important on the mobile (UniFFI) target. The cap is the channel's CAPACITY, i.e.
/// semaphore permits: nothing is preallocated, and `try_send` enforces the bound atomically.
const EVENT_SHED_CAP: usize = 50_000;

/// The resync's drive-lock poll cadence (fibonacci ramp capped at 2 s) and how many polls one
/// acquisition makes before giving up. This is a SINGLE, PATIENT acquisition: the worker drains
/// events and serves read queries CONCURRENTLY while it waits (see `run_resync`), so it does not
/// need to give up early for liveness. The server keeps no queue of waiters: it answers every
/// Acquire at once, granted or refused, and a freed lock goes to whichever poll reaches it first.
/// So the resync wins the lock by polling soon after a release, which the 2 s cap keeps short
/// beside the longer ramps of the unbounded FS-op acquirers, and by not stopping: a resync that
/// gave up and came back on its retry timer missed the releases in between to them (the
/// starvation that froze resyncs under contention). ONE lock uuid for the whole wait is what the
/// lock protocol asks of a poll whose answer was lost: one sent again with the same uuid is
/// answered as the lease it may have been granted, not as another holder's.
/// ~60 polls x 2 s ~= 2 min before falling back to the retry timer. That is the schedule of a
/// client whose socket does not deliver the server's lock announcements. One whose socket does
/// polls as soon as a release is announced, and otherwise once a lock lease (60 s) after its last
/// scheduled poll, so the same 60 polls last about an hour; should the announcements stop while
/// the server still says it sends them, each release then reaches the resync up to a lease late.
const RESYNC_LOCK_MAX_SLEEP: Duration = Duration::from_secs(2);
const RESYNC_LOCK_PATIENT_ATTEMPTS: usize = 60;
/// After a patient acquisition still times out (or any listing failure but a refusal for memory,
/// see [`RootSkips`]), the worker waits this long before re-attempting — so even a quiet account
/// with no further events re-tries.
const RESYNC_RETRY_INTERVAL: Duration = Duration::from_secs(5);
/// How long a catch-up that reached the server answers every later one (see
/// [`CacheState::catch_up`]): the sync engine's default safety-net interval, so each pair's
/// safety net still reads a remote at most one interval old while N pairs sharing this cache cost
/// one gap-check, and at most one relist of every root, per interval instead of N of each.
const CATCH_UP_REUSE: Duration = Duration::from_secs(300);
/// How long the drive must stay quiet about the sync roots a socket write left short (see
/// [`ShortRoots`]) before the worker lists them again. For a moment after it answers a restore the
/// server lists the restored dir without what was in it (measured at well under a second), and a
/// listing taken then would record that short listing as whole, so the relist waits this long past
/// the last such write. A sync pass over such a root waits for the relist, so this is also what a
/// restore adds to the next pass.
const SHORT_ROOTS_SETTLE: Duration = Duration::from_secs(10);

/// Dir sync roots a socket write left short of the remote, or holding a version it replaced (a dir
/// moved in from outside or restored, a file restored, an event the cache could not apply): out of
/// the converged-roots record until the relist `due` lists them, which no resync that commits before
/// then may put them back in (see `converged_roots_on` in `sql/event`).
struct ShortRoots {
	roots: Vec<Uuid>,
	due: TimerInstant,
}

/// `None` under unit-test construction (no live client); the resync path logs and no-ops when
/// it is absent.
#[derive(Clone)]
pub(crate) struct ResyncDeps {
	pub(crate) client: Arc<Client>,
}

/// One sync root's lock-held listing, appended to `resync_listing` under the root's uuid and keyed
/// into `resync_stage` once every root is listed (see `sql/diff`): what the listing left beside the
/// listed rows.
struct ListedRoot {
	root: Uuid,
	/// The node to materialize as the diff anchor; `None` for the account root.
	node: Option<RemoteDirectory>,
	/// Whether the listing staged any item.
	listed_any: bool,
	/// The listed records that could not be made cacheable, in listing order.
	errors: Vec<CacheError>,
	/// Those of them whose metadata did not decode, kept on record (see [`UndecodableItem`]).
	undecodable: Vec<UndecodableItem>,
}

/// The whole lock-held resync listing handed from [`run_resync`](CacheState::run_resync)'s network
/// "island" to [`finalize_resync`](CacheState::finalize_resync). Named rather than a 4-tuple so the
/// scalar `any_transient`/`remote_under_lock` fields stay legible at the seam (and so the two
/// `#[allow(clippy::type_complexity)]`s the tuple needed are gone).
struct ResyncListing {
	/// Per-root listings to apply.
	per_root_raw: Vec<ListedRoot>,
	/// The freshly-fetched head of each tracked FILE root (one `get_file_by_stable_uuid` each).
	/// A lineage that failed to fetch is simply absent — see the fetch loop for why that never
	/// blocks convergence.
	file_root_heads: Vec<RemoteFile>,
	/// Lineages the server reported definitively gone — `finalize_resync` reaps their rows.
	deleted_file_roots: Vec<StableUuid>,
	/// Roots the server reported definitively gone — `finalize_resync` evicts their subtrees.
	deleted_roots: Vec<Uuid>,
	/// At least one DIR root failed with a transient (non-not-found) error this pass, a refusal
	/// for memory aside.
	any_transient: bool,
	/// DIR roots whose listing was refused for memory, each with its refusal (see [`RootSkips`]).
	memory_refused: Vec<(Uuid, crate::Error)>,
	/// FILE lineages whose head fetch failed transiently; folded into the failure ledger by
	/// `finalize_resync` (the island that builds this has no `&mut self`).
	file_transient: Vec<StableUuid>,
	/// The drive snapshot id read under the lock; the watermark advances to it on a clean apply.
	remote_under_lock: u64,
}

/// The DIR roots one resync pass skipped on a failure that may pass: they are retried, not dropped.
#[derive(Default)]
struct RootSkips {
	/// At least one root failed with a transient (non-not-found) error other than a refusal for
	/// memory.
	any_transient: bool,
	/// The first transport failure among them: an attempt it leaves unconverged could not reach
	/// the server.
	transport: Option<crate::Error>,
	/// Roots whose listing needs more memory than the client can grant
	/// ([`ErrorKind::InsufficientMemory`]). They keep the resync unconverged like a transient
	/// failure, but arm no retry timer: listing the same subtree again fails the same way, and
	/// each attempt holds the drive lock and downloads the listing up to the refusal. The next
	/// resync trigger retries them instead: with `needs_resync` left set, that is the next drain
	/// of socket events (see [`CacheState::maybe_run_resync`]) as well as a sync-root
	/// registration, an event gap, a gap-check or a restart.
	memory_refused: Vec<(Uuid, crate::Error)>,
}

impl RootSkips {
	fn note(&mut self, root: Uuid, error: crate::Error) {
		if error.kind() == ErrorKind::InsufficientMemory {
			self.memory_refused.push((root, error));
			return;
		}
		self.any_transient = true;
		if self.transport.is_none() && error.kind().reached_no_server() {
			self.transport = Some(error);
		}
	}
}

/// What an unconverged resync leaves to bring the next attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResyncRetry {
	/// Re-attempt after [`RESYNC_RETRY_INTERVAL`].
	Timer,
	/// Every root the resync left unconverged was refused for memory: arm no timer, and leave the
	/// retry to the next resync trigger, the next event drain included (see
	/// [`RootSkips::memory_refused`]).
	NextTrigger,
}

/// Whether a resync's apply took every root it was given.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResyncApplied {
	Whole,
	/// At least one root was left to the next resync: the cache changed under its staged listing
	/// before the diff (see [`CacheState::apply_resync`]). It needs the retry timer.
	SkippedRoots,
}

/// The outcome of one pass of per-lineage head fetches: the heads that resolved, and the lineages
/// the server reported definitively gone. Everything else was skipped (see
/// [`fetch_file_root_heads`](CacheState::fetch_file_root_heads)).
/// How many consecutive transient head-fetch failures a lineage may contribute to
/// `needs_resync` before it is quarantined; see `note_head_fetch_round`.
const MAX_HEAD_FETCH_TRANSIENT_RETRIES: u32 = 3;

struct FileRootHeads {
	heads: Vec<RemoteFile>,
	deleted: Vec<StableUuid>,
	/// Lineages whose fetch failed with a NON-not-found (network/server) error and were
	/// skipped. Callers fold these into the per-lineage failure ledger
	/// ([`CacheState::note_head_fetch_round`]): a bounded number of consecutive failures keeps
	/// `needs_resync` set so a later pass re-fetches the lineage (its offline-window change has
	/// no listing diff to re-detect it), while a lineage that keeps failing is quarantined so it
	/// cannot wedge the engine in an endless every-head resync loop.
	transient: Vec<StableUuid>,
}

pub(crate) struct CacheState {
	pub(crate) db: rusqlite::Connection,
	/// Bounded at [`EVENT_SHED_CAP`]: the socket router must never block, so it uses `try_send` and
	/// sheds + flags a resync when full.
	event_receiver: tokio::sync::mpsc::Receiver<CacheThreadEvent>,
	control_receiver: PeekableReceiver<CacheControlMessage>,
	msg_sender: tokio::sync::mpsc::Sender<Vec<CacheMessage>>,
	/// Shed latch: set by the socket router when the BOUNDED event channel was full and it had
	/// to drop events. The worker observes it once per drain and records a durable resync to recover the
	/// dropped events, then clears it.
	shed: Arc<AtomicBool>,
	/// The account-root uuid — the single `roots` row, used for DB init. NOT necessarily a sync root
	/// (see `sync_roots`).
	pub(crate) root_uuid: Uuid,
	/// The account-root rowid (the lone `roots.id`), cached by `init_db` and fixed for the DB's
	/// lifetime. Bound directly into every bulk upsert's `items.root_id` so the apply path never
	/// re-derives it via a per-row `roots` subquery. Placeholder `0` until `init_db` sets it (rowids
	/// start at 1, so `0` is never a valid value that could leak into a write).
	pub(crate) root_id: i64,
	/// How a resync gives back its stage's pages, by the DB's `auto_vacuum` mode as `init_db` reads
	/// it back. [`StageRelease::PerRow`], which needs nothing of the DB, until it has.
	pub(crate) stage_release: StageRelease,
	/// Configured sync roots → their live registrations. An item is cached iff it
	/// descends from one of these roots (the membership gate, in `sql/membership.rs`); EMPTY ⇒
	/// nothing is cached. The production worker starts EMPTY — registrations arrive via
	/// [`CacheControlMessage::AddSyncRoot`], and a uuid stops being a sync root when its LAST
	/// registration is removed.
	sync_roots: HashMap<Uuid, RootRegistrations>,
	/// Configured FILE sync roots → their live registrations, keyed by the lineage's whole-life
	/// id. A tracked file's row is cached (and kept fresh) regardless of where it sits, so these
	/// bypass the ancestry-based membership gate; everything else — multiple registrations, the
	/// post-commit dispatch, eviction on the last removal — matches [`sync_roots`](Self::sync_roots).
	/// The stable → current-uuid mapping is NOT duplicated here: `files.stable_uuid` already
	/// carries it (see `uuids_of_stable` / `stable_of_uuid`).
	file_roots: HashMap<StableUuid, RootRegistrations>,
	/// Consecutive head-fetch failures per tracked lineage; see
	/// [`note_head_fetch_round`](Self::note_head_fetch_round). Cleared by a successful
	/// fetch, a definitive not-found, or a fresh registration.
	head_fetch_failures: HashMap<StableUuid, u32>,
	/// Client + runtime handle for the write-locked resync island. `None` in unit tests.
	resync: Option<ResyncDeps>,
	/// Deadline of the one-shot retry timer armed by a NON-converged resync attempt (lock
	/// contention, transient listing failures, partial convergence): the run loop's
	/// lowest-priority select arm sleeps until it and re-attempts. The retry itself is gated on
	/// the durable `needs_resync` flag, so a stale fire is a no-op. `None` ⇒ nothing scheduled.
	resync_retry: Option<TimerInstant>,
	/// The roots a socket write left short and when the worker lists them again; `None` when no
	/// write did since the last such relist started.
	short_roots: Option<ShortRoots>,
	/// Search read queries served against THIS connection between drains — the wasm read path
	/// (the wasm VFS supports neither WAL nor a second connection). Native search engines read
	/// via their own connection and never send here. `None` once every sender is gone (the arm
	/// disables itself, like the engine's ping arm) and in unit-test construction.
	read_tasks: Option<UnboundedReceiver<ReadTask>>,
	/// Progress of the gap-check the socket's next subscription owes: the startup one, or a
	/// reconnect's, both deferred until the socket subscribes (see [`run`](Self::run)). It lives on
	/// the state — not as a `run` local — because ANY drain can observe the releasing `Connected`,
	/// including the one inside `run_resync`'s lock-wait; a local there would drop the release and
	/// strand the check.
	gap_check: GapCheck,
	/// Requests to catch up with the server now (see [`CatchUpRequest`]), answered between drains.
	/// `None` once every sender is gone (the arm disables itself, like `read_tasks`) and in
	/// unit-test construction.
	catch_ups: Option<UnboundedReceiver<CatchUpRequest>>,
	/// When the latest catch-up that reached the server ran (see [`CATCH_UP_REUSE`]).
	caught_up_at: Option<TimerInstant>,
	/// Set (or closed) once this worker is going away: its last handle dropped, or
	/// [`Client::flush_cache`](crate::auth::Client::flush_cache) told it to stop (see
	/// [`stopped`]). A resync listing under the drive lock ends at it, and lets the lock go, rather
	/// than holding the lease for the rest of a listing nothing will use. `None` in unit-test
	/// construction, where nothing stops the worker.
	stop: Option<tokio::sync::watch::Receiver<bool>>,
	/// `true` while a resync applies its listing: the search engines hold their window refreshes
	/// until it is `false` again, then refresh once, instead of re-running their queries on every
	/// batch the apply commits. Unit-test construction gives it no receivers.
	resync_applying: tokio::sync::watch::Sender<bool>,
	/// Whether this worker's latest attempt to converge its roots could reach the server, shared
	/// with the socket callback and with the worker's shared handle state, which a sync pass reads
	/// it through.
	reach: Arc<ResyncReach>,
}

/// The subscription gap-check's three states. A gap-check is only sound once the socket is
/// subscribed (see [`CacheState::run`]), so the boot check and a reconnect's WAIT for that signal
/// instead of racing it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GapCheck {
	/// Waiting for the socket's next live subscription: the boot state, and the state a disconnect
	/// (`ResyncSignal`) puts it back in — possibly forever, if the socket never connects. A pass
	/// that wants the remote current meanwhile asks for it (see [`CatchUpAck`]).
	AwaitingSubscription,
	/// The subscription is live and the run loop owes exactly one gap-check.
	Due,
	/// Ran, and the socket has stayed subscribed since. Later `Connected`s are no-ops for it.
	Done,
}

/// The answer to a request to catch up with the server now (`RemoteEvents::catch_up`): sent once
/// the worker has run its gap-check, and the resync that check found due, for it. `Err` when the
/// gap-check could not read the remote drive id, with that failure, or when a transport failure
/// left the cache unable to reach the server since (see [`ResyncReach::unreachable`]).
pub(crate) type CatchUpAck = tokio::sync::oneshot::Sender<Result<(), Arc<crate::Error>>>;

/// How current a request to catch up wants the cache (see `RemoteEvents::catch_up`). Ordered: of
/// requests answered together, the most demanding decides.
// Asked for only by the native sync engine; other builds construct neither variant.
#[cfg_attr(
	not(all(
		feature = "sync-engine",
		not(all(target_family = "wasm", target_os = "unknown"))
	)),
	allow(dead_code)
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum CatchUp {
	/// A catch-up that reached the server less than [`CATCH_UP_REUSE`] ago answers it: what the
	/// safety net asks, on a clock, for each pair the cache serves.
	Recent,
	/// Read the server now, whatever ran before: what a pass a caller asked for wants ("sync now"),
	/// which an answer from before the request would leave as stale as the cache it found.
	Now,
}

/// A request to catch up with the server, as the worker receives it.
pub(crate) struct CatchUpRequest {
	pub(crate) wants: CatchUp,
	pub(crate) ack: CatchUpAck,
}

#[cfg(test)]
impl CacheState {
	pub(crate) fn new_in_memory() -> Self {
		let root_uuid = Uuid::new_v4();
		let (event_sender, event_receiver) = tokio::sync::mpsc::channel(EVENT_SHED_CAP);
		let (control_sender, control_receiver) = tokio::sync::mpsc::unbounded_channel();
		drop(event_sender);
		drop(control_sender);
		let (msg_sender, msg_receiver) = tokio::sync::mpsc::channel(1);
		drop(msg_receiver);

		let mut state = Self {
			db: open_sqlite_in_memory().unwrap(),
			event_receiver,
			control_receiver: PeekableReceiver::new(control_receiver),
			msg_sender,
			shed: Arc::new(AtomicBool::new(false)),
			root_uuid,
			// Placeholder; `init_db` (called below) replaces it with the real account-root rowid.
			root_id: 0,
			stage_release: StageRelease::PerRow,
			sync_roots: whole_account_sync_roots(root_uuid),
			file_roots: HashMap::new(),
			head_fetch_failures: HashMap::new(),
			resync: None,
			resync_retry: None,
			short_roots: None,
			read_tasks: None,
			gap_check: GapCheck::AwaitingSubscription,
			catch_ups: None,
			caught_up_at: None,
			stop: None,
			resync_applying: tokio::sync::watch::Sender::new(false),
			reach: Arc::default(),
		};
		state.init_db().unwrap();
		state
	}
}

/// `new_on_path` is ALSO compiled under `bench-internals` (the criterion insertion benchmark needs a
/// file-backed `CacheState`); the in-memory test constructors stay test-only.
#[cfg(any(test, feature = "bench-internals"))]
impl CacheState {
	/// Open a file-backed cache at `path` with a caller-chosen `root_uuid`. Tests also use it to
	/// reopen the SAME DB and assert state survives a restart — `init_db` only wipes on a
	/// `user_version` mismatch, so a matching-version reopen preserves the data.
	pub(crate) fn new_on_path(path: &Path, root_uuid: Uuid) -> Self {
		let (event_sender, event_receiver) = tokio::sync::mpsc::channel(EVENT_SHED_CAP);
		let (control_sender, control_receiver) = tokio::sync::mpsc::unbounded_channel();
		drop(event_sender);
		drop(control_sender);
		let (msg_sender, msg_receiver) = tokio::sync::mpsc::channel(1);
		drop(msg_receiver);

		let mut state = Self {
			db: open_sqlite(path).unwrap(),
			event_receiver,
			control_receiver: PeekableReceiver::new(control_receiver),
			msg_sender,
			shed: Arc::new(AtomicBool::new(false)),
			root_uuid,
			// Placeholder; `init_db` (called below) replaces it with the real account-root rowid.
			root_id: 0,
			stage_release: StageRelease::PerRow,
			sync_roots: whole_account_sync_roots(root_uuid),
			file_roots: HashMap::new(),
			head_fetch_failures: HashMap::new(),
			resync: None,
			resync_retry: None,
			short_roots: None,
			read_tasks: None,
			gap_check: GapCheck::AwaitingSubscription,
			catch_ups: None,
			caught_up_at: None,
			stop: None,
			resync_applying: tokio::sync::watch::Sender::new(false),
			reach: Arc::default(),
		};
		state.init_db().unwrap();
		state
	}
}

#[cfg(test)]
impl CacheState {
	/// Like [`new_in_memory`](Self::new_in_memory) but RETAINS the producer side (the event sender, the
	/// control sender, and the shed latch) so a test can flood the worker the way the real callback does
	/// and then drive the drain.
	pub(crate) fn new_in_memory_with_producer() -> (Self, TestProducer) {
		let root_uuid = Uuid::new_v4();
		let (event_sender, event_receiver) = tokio::sync::mpsc::channel(EVENT_SHED_CAP);
		let (control_sender, control_receiver) = tokio::sync::mpsc::unbounded_channel();
		let (msg_sender, msg_receiver) = tokio::sync::mpsc::channel(100);
		drop(msg_receiver);
		let shed = Arc::new(AtomicBool::new(false));

		let mut state = Self {
			db: open_sqlite_in_memory().unwrap(),
			event_receiver,
			control_receiver: PeekableReceiver::new(control_receiver),
			msg_sender,
			shed: shed.clone(),
			root_uuid,
			// Placeholder; `init_db` (called below) replaces it with the real account-root rowid.
			root_id: 0,
			stage_release: StageRelease::PerRow,
			sync_roots: whole_account_sync_roots(root_uuid),
			file_roots: HashMap::new(),
			head_fetch_failures: HashMap::new(),
			resync: None,
			resync_retry: None,
			short_roots: None,
			read_tasks: None,
			gap_check: GapCheck::AwaitingSubscription,
			catch_ups: None,
			caught_up_at: None,
			stop: None,
			resync_applying: tokio::sync::watch::Sender::new(false),
			reach: Arc::default(),
		};
		state.init_db().unwrap();

		let producer = TestProducer {
			events: event_sender,
			control: control_sender,
			shed,
		};
		(state, producer)
	}

	pub(crate) fn set_test_sync_roots(&mut self, map: HashMap<Uuid, SyncRootCallback>) {
		self.sync_roots = map
			.into_iter()
			.map(|(uuid, callback)| (uuid, vec![(0, RootListener::Events(callback))]))
			.collect();
	}

	/// Validate the roots added from here on against `client`, as a worker does, where a unit
	/// construction validates nothing, and read its socket's connections as a worker does.
	pub(crate) fn set_test_resync_client(&mut self, client: Arc<Client>) {
		self.reach = Arc::new(ResyncReach::new(Arc::clone(
			client.unauthed().state().socket_connections(),
		)));
		self.resync = Some(ResyncDeps { client });
	}

	pub(crate) fn set_test_file_roots(&mut self, map: HashMap<StableUuid, SyncRootCallback>) {
		self.file_roots = map
			.into_iter()
			.map(|(stable, callback)| (stable, vec![(0, RootListener::Events(callback))]))
			.collect();
	}
}

/// Producer-side handles retained by [`CacheState::new_in_memory_with_producer`] for tests.
#[cfg(test)]
#[allow(dead_code)] // `control` kept for symmetry / future shutdown tests
pub(crate) struct TestProducer {
	pub(crate) events: tokio::sync::mpsc::Sender<CacheThreadEvent>,
	pub(crate) control: UnboundedSender<CacheControlMessage>,
	pub(crate) shed: Arc<AtomicBool>,
}

#[derive(Debug)]
pub(crate) enum ManualEvent {
	/// A directly-injected recursive directory listing (not from the socket). Upsert-only: it adds/
	/// refreshes the listed dirs and files but never deletes, and does not touch the drain watermark.
	ListDirRecursive(Vec<RemoteDirectory>, Vec<RemoteFile>),
}

#[allow(clippy::large_enum_variant)]
#[derive(Debug)]
pub(crate) enum CacheThreadEvent {
	Socket(CacheEventMaybeDecrypted<'static>),
	Manual(ManualEvent),
}

/// A per-sync-root notification callback. Invoked POST-COMMIT on the worker thread with a
/// borrowing iterator over the events applied to that root's subtree, each call wrapped in
/// `catch_unwind`. `Send` so it can be moved to the worker thread; the iterator borrows a local owned
/// `Vec`, never the rusqlite transaction.
pub type SyncRootCallback = Box<dyn Fn(&mut dyn Iterator<Item = &CacheEvent<'_>>) + Send + 'static>;

/// What a registration is told after a batch touching its root commits.
///
/// Dropping a listener is the registration's terminal signal: the worker drops it when it
/// removes the registration (a `RemoveRegistration`, the root deleted server-side, or a failed
/// validation), which for a [`Ping`](Self::Ping) closes the receiver.
pub(crate) enum RootListener {
	/// The public callback, given every event applied to the root's subtree.
	Events(SyncRootCallback),
	/// One `()` per batch in which an event [`touches_items`]. For listeners that re-read the DB
	/// and need no event payload (search), and so can be served without one crossing a thread or
	/// tab.
	Ping(UnboundedSender<()>),
}

/// Whether `event` can change the item rows a reader of a root's subtree sees. The globals that
/// never touch them, and `NoOp`, are skipped so a [`RootListener::Ping`] does not trigger a
/// spurious re-query.
fn touches_items(event: &CacheEvent<'_>) -> bool {
	!matches!(
		event.event,
		CacheEventType::NoOp
			| CacheEventType::Global(GlobalEvent::TrashEmpty)
			| CacheEventType::Global(GlobalEvent::DeleteVersioned)
	)
}

/// The live registrations for one sync root: `(registration_id, listener)` pairs. Multiple
/// [`SyncRootHandle`](crate::cache::SyncRootHandle)s may target the same uuid; each holds its own
/// registration, every listener is notified on dispatch, and the uuid stops being a sync root only
/// when its last registration is removed.
pub(crate) type RootRegistrations = Vec<(u64, RootListener)>;

/// Default whole-account sync: the root uuid gates all membership and its no-op callback lets tests
/// exercise the drain/apply/resync machinery without subscribing to notifications. Also compiled
/// under `bench-internals` (used by `new_on_path`).
#[cfg(any(test, feature = "bench-internals"))]
fn whole_account_sync_roots(account_root: Uuid) -> HashMap<Uuid, RootRegistrations> {
	let mut sync_roots: HashMap<Uuid, RootRegistrations> = HashMap::new();
	sync_roots.insert(
		account_root,
		vec![(0, RootListener::Events(Box::new(|_| {})))],
	);
	sync_roots
}

/// Ack for [`CacheControlMessage::AddSyncRoot`]: `Ok(())` once the registration is live
/// (validation passed), `Err` if the uuid was rejected.
pub(crate) type AddSyncRootAck = tokio::sync::oneshot::Sender<Result<(), Box<CacheError>>>;
/// Ack for [`CacheControlMessage::RemoveRegistration`]: `Ok(true)` iff the root's cached
/// subtree was evicted (the registration was the last one for its uuid and `evict` was requested).
pub(crate) type RemoveRegistrationAck = tokio::sync::oneshot::Sender<Result<bool, Box<CacheError>>>;
/// Ack for [`CacheControlMessage::Purge`]: `Ok(())` once the persisted cache is deleted.
#[cfg(any(test, all(target_family = "wasm", target_os = "unknown")))]
pub(crate) type PurgeAck = tokio::sync::oneshot::Sender<Result<(), crate::Error>>;

/// Control-plane messages delivered to the worker over the control channel — sync-root
/// reconfiguration that must be serialized against the drain. Distinct from the data-plane
/// [`CacheThreadEvent`] channel, which carries the events to apply.
pub(crate) enum CacheControlMessage {
	/// Register a `(registration_id, listener)` pair for `key`. A NEW dir root is validated
	/// (`get_dir`) and converged; an additional registration on an already-active key skips both.
	/// The ack fires after validation + insert, BEFORE the convergence resync.
	AddSyncRoot {
		key: RootKey,
		registration_id: u64,
		listener: RootListener,
		ack: AddSyncRootAck,
	},
	/// Remove one registration. When it was the last one for `key`, the key stops being a sync
	/// root, and if `evict` its cached subtree (dir) or row (file) is deleted — protecting any
	/// still-active nested root. `ack` is `None` for the fire-and-forget
	/// [`SyncRootHandle`](crate::cache::SyncRootHandle) Drop path.
	RemoveRegistration {
		key: RootKey,
		registration_id: u64,
		evict: bool,
		ack: Option<RemoveRegistrationAck>,
	},
	Shutdown,
	/// Hand the cache over to another tab, on the web (see `cache::tabs`): exit like a
	/// [`Shutdown`](Self::Shutdown), but give back the registrations and the channel ends instead
	/// of dropping them, so this worker serves its tab as a follower with the same ones. Its
	/// sender stops the state first, which ends a resync listing and lets its drive lock go.
	#[cfg(any(test, all(target_family = "wasm", target_os = "unknown")))]
	Yield,
	/// Delete the persisted cache, on the web (see `cache::tabs`). The owner tab's worker answers
	/// it, around the state: it stops the state, which closes the DB, then deletes what the pool
	/// holds. A state that gets one refuses it.
	#[cfg(any(test, all(target_family = "wasm", target_os = "unknown")))]
	Purge {
		ack: PurgeAck,
	},
}

/// How [`CacheState::run`] ended.
pub(crate) enum RunExit {
	/// Shut down: every registration is dropped, which ends them.
	Done,
	/// Handed over on a [`CacheControlMessage::Yield`].
	#[cfg(any(test, all(target_family = "wasm", target_os = "unknown")))]
	Yielded(Yielded),
}

/// What a state that yielded hands back: its registrations, every listener still live, and its
/// channel ends.
#[cfg(any(test, all(target_family = "wasm", target_os = "unknown")))]
pub(crate) struct Yielded {
	pub(crate) channels: YieldedChannels,
	pub(crate) registrations: Vec<YieldedRegistration>,
}

/// One registration a yielded state held.
#[cfg(any(test, all(target_family = "wasm", target_os = "unknown")))]
pub(crate) struct YieldedRegistration {
	pub(crate) key: RootKey,
	pub(crate) registration_id: u64,
	pub(crate) listener: RootListener,
}

/// A worker's channel ends but the socket callback's sender, which the state gave its callback:
/// [`WorkerChannels`] again once given a sender on the event channel.
#[cfg(any(test, all(target_family = "wasm", target_os = "unknown")))]
pub(crate) struct YieldedChannels {
	pub(in crate::cache) control: UnboundedReceiver<CacheControlMessage>,
	events: tokio::sync::mpsc::Receiver<CacheThreadEvent>,
	pub(in crate::cache) read_tasks: UnboundedReceiver<ReadTask>,
	catch_ups: UnboundedReceiver<CatchUpRequest>,
	pub(in crate::cache) stop: tokio::sync::watch::Receiver<bool>,
	pub(in crate::cache) status: tokio::sync::mpsc::Sender<Vec<CacheMessage>>,
	resync_applying: tokio::sync::watch::Sender<bool>,
	reach: Arc<ResyncReach>,
}

#[cfg(any(test, all(target_family = "wasm", target_os = "unknown")))]
impl YieldedChannels {
	/// The worker's channels, with `socket_events` for the next state's socket callback.
	pub(crate) fn with_socket_events(
		self,
		socket_events: tokio::sync::mpsc::Sender<CacheThreadEvent>,
	) -> WorkerChannels {
		let Self {
			control,
			events,
			read_tasks,
			catch_ups,
			stop,
			status,
			resync_applying,
			reach,
		} = self;
		WorkerChannels {
			control,
			events,
			socket_events,
			read_tasks,
			catch_ups,
			stop,
			status,
			resync_applying,
			reach,
		}
	}
}

/// How a burst of control messages ended.
enum BurstEnd {
	/// Keep running.
	Continue,
	Shutdown,
	#[cfg(any(test, all(target_family = "wasm", target_os = "unknown")))]
	Yield,
}

fn make_socket_event_callback(
	events: tokio::sync::mpsc::Sender<CacheThreadEvent>,
	shed: Arc<AtomicBool>,
	reach: Arc<ResyncReach>,
) -> impl Fn(&DecryptedSocketEvent<'_>) + Send + 'static {
	move |event| {
		note_liveness(&reach, event);
		if let Some(event) = CacheEventMaybeDecrypted::from_decrypted_event(event) {
			route_thread_event(
				CacheThreadEvent::Socket(event.into_owned_cow()),
				&events,
				&shed,
			);
		}
	}
}

/// Record on `reach` what the socket's own `event` says about the cache's listener: live from an
/// `authSuccess` (a connection's, or the replay a listener added while connected gets), and not
/// live from a disconnect, a refused authentication or the listener's removal. Drive events say
/// nothing about it.
fn note_liveness(reach: &ResyncReach, event: &DecryptedSocketEvent<'_>) {
	match event {
		DecryptedSocketEvent::AuthSuccess => reach.set_live(true),
		DecryptedSocketEvent::Reconnecting
		| DecryptedSocketEvent::AuthFailed
		| DecryptedSocketEvent::Unsubscribed => reach.set_live(false),
		_ => {}
	}
}

/// Route one event onto the worker's BOUNDED event channel — a full channel SHEDS the event
/// (drops it) and latches `shed`. This runs on the SDK socket runtime, which must not block or
/// touch the DB, so the non-blocking `try_send` is exactly right: the channel's capacity
/// ([`EVENT_SHED_CAP`]) bounds the worst-case PEAK memory atomically (no shadow counter to keep
/// in sync), and a shed is recovered by the resync the worker triggers when it sees the latch.
/// Because a single FIFO channel preserves order on its own, the capacity is the ONLY
/// backpressure — there is no second "overflow" channel or spill latch to manage.
fn route_thread_event(
	event: CacheThreadEvent,
	events: &tokio::sync::mpsc::Sender<CacheThreadEvent>,
	shed: &AtomicBool,
) {
	match events.try_send(event) {
		Ok(()) => {}
		Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
			// `event` intentionally dropped.
			if !shed.swap(true, Ordering::AcqRel) {
				tracing::warn!(
					"cache event channel reached its {EVENT_SHED_CAP}-event cap; shedding events under \
					 sustained load — a resync will recover the gap"
				);
			}
		}
		// The worker has shut down; nothing is listening.
		Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {}
	}
}

/// Let whatever the caller is polled beside run before it goes on. On the web that takes a timer:
/// a task that wakes itself runs again in a microtask, before the worker's event loop delivers
/// what arrived meanwhile (another tab asking who owns the cache, a new follower's hello), which
/// a timer's callback, a task of that loop, runs after.
#[cfg(all(target_family = "wasm", target_os = "unknown"))]
async fn yield_once() {
	// One `setTimeout` on this worker. Not `clock::sleep`, which is ready at once when nothing is
	// left to wait.
	futures_timer::Delay::new(Duration::ZERO).await;
}

/// Return `Pending` once, waking at once, so whatever the caller is polled beside runs before it
/// goes on, without tokio's `yield_now`: the tests drive the apply on no runtime.
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
async fn yield_once() {
	let mut yielded = false;
	poll_fn(|cx| {
		if yielded {
			return Poll::Ready(());
		}
		yielded = true;
		cx.waker().wake_by_ref();
		Poll::Pending
	})
	.await;
}

/// Holds a [`CacheState::resync_applying`] flag set while it lives and clears it when dropped, so
/// the search engines resume their refreshes however the apply ends, a panic unwinding out of it
/// included.
struct ApplyingFlag(tokio::sync::watch::Sender<bool>);

impl ApplyingFlag {
	/// Set the flag. The guard keeps its own handle on the channel (a refcount bump), so it
	/// borrows nothing from the state the apply mutates.
	fn raise(flag: &tokio::sync::watch::Sender<bool>) -> Self {
		flag.send_replace(true);
		Self(flag.clone())
	}
}

impl Drop for ApplyingFlag {
	fn drop(&mut self) {
		self.0.send_replace(false);
	}
}

/// How many events a resync's apply writes between two reports that it applies: one chunk's
/// worth. A chunk takes about 1.5 s on a native file-backed DB, and on OPFS tens of seconds, well
/// below a follower tab's patience with an owner that reports no progress (`tabs::BUSY_CEILING`).
/// The apply also reports after each root's diff, and before it commits, whatever the count.
const APPLY_BEAT_EVENTS: usize = crate::cache::sql::CHUNK_SIZE;

/// When a resync's apply reports `Applying` again (see [`CacheState::announce_applying`]): once
/// every [`APPLY_BEAT_EVENTS`] events it applied, counted across its roots and passes. Counted by
/// events rather than by time, so a small apply's chunks report nothing.
struct ApplyBeat {
	every: usize,
	since: usize,
}

impl ApplyBeat {
	fn new() -> Self {
		Self::every(APPLY_BEAT_EVENTS)
	}

	fn every(every: usize) -> Self {
		Self { every, since: 0 }
	}

	/// Count `applied` events more. Whether a report is due.
	fn count(&mut self, applied: usize) -> bool {
		self.since = self.since.saturating_add(applied);
		if self.since < self.every {
			return false;
		}
		self.since = 0;
		true
	}
}

/// How a resync's apply keeps the secondary indexes of `items` and `files`
/// (`raw/secondary_indexes.sql`), random-order trees that each upsert writes a page of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SecondaryIndexes {
	/// Each upsert updates them, as every other write does.
	Maintained,
	/// On the first resync of an empty cache: dropped before the creates and moves, and built in one
	/// sort once they are applied, before the deletes and changes and before the commit that reports
	/// the roots converged. In Chromium, deferring them took the page writes of an 800k-item first
	/// resync's apply from 1.13 M to 23k and its upserts from 191 s to 6.6 s. With the plan's
	/// records also read in rowid order, that apply took 20.9 s plus 2.2 s for the build, against
	/// 267.5 s, and the resync 116.4 s instead of 358.4 s (means of four runs each, in one session).
	///
	/// Nothing reads by parent or stable id meanwhile without an index to show for it. The apply's
	/// creates and moves read `items` only by uuid; the deletes, whose cascade reads by parent, come
	/// after the build. The worker serves no read task, socket event or file-root lookup while it
	/// applies, which on the web is every read, a follower tab's included. Natively a search or a
	/// sync pass reads on a connection of its own, and returns the same rows: a walk by parent there
	/// builds a transient index of `items` first (an in-memory walk of 800k items took 0.6 s instead
	/// of 0.4 s), a search of a dir's children scans `items`, and a search's refreshes wait for the
	/// apply anyway. A first resync that stops before the build leaves the indexes missing, which
	/// the next open and the next resync build ([`CacheState::ensure_secondary_indexes`]).
	Deferred,
}

/// Run one search read task against the worker's connection, catching panics: a poisoned query
/// must not kill the worker (native unwinds; on wasm panics abort regardless). The panicked
/// task's reply sender drops, surfacing as an error on the engine side.
fn serve_read_task(task: ReadTask, db: &rusqlite::Connection) {
	if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| task.serve(db))).is_err() {
		tracing::error!("a search read task panicked; the query errors on the engine side");
	}
}

/// The `None` receiver case is unreachable: the select arm is guarded by `is_some()`.
async fn recv_read_task(read_tasks: &mut Option<UnboundedReceiver<ReadTask>>) -> Option<ReadTask> {
	match read_tasks {
		Some(receiver) => receiver.recv().await,
		None => None,
	}
}

/// The `None` receiver case is unreachable: the select arm is guarded by `is_some()`.
async fn recv_catch_up(
	catch_ups: &mut Option<UnboundedReceiver<CatchUpRequest>>,
) -> Option<CatchUpRequest> {
	match catch_ups {
		Some(receiver) => receiver.recv().await,
		None => None,
	}
}

/// Resolves once the worker is told to stop (see [`CacheState::stop`]): `true` sent, or the sender
/// gone with the worker's last handle. Never without a stop channel.
async fn stopped(stop: &mut Option<tokio::sync::watch::Receiver<bool>>) {
	match stop {
		// `Err` is the sender dropped, which is a stop as well.
		Some(stop) => drop(stop.wait_for(|stop| *stop).await),
		None => std::future::pending().await,
	}
}

/// Body of the read-task `select!` arm, shared by the three select loops (the worker `run` loop and
/// `run_resync`'s lock-wait + listing loops). A FREE fn over the two fields it touches — not a
/// `&mut self` method — so it composes with the listing loop, where the `island` future holds a live
/// `&self.msg_sender` borrow across the same select (a whole-`self` borrow would conflict).
fn handle_read_task(
	read_task: Option<ReadTask>,
	read_tasks: &mut Option<UnboundedReceiver<ReadTask>>,
	db: &rusqlite::Connection,
) {
	match read_task {
		// Wasm search read: run against this connection, between drains. The query is a quick
		// indexed/scan SELECT — never a write. A poisoned query must not kill the worker (mirrors
		// `dispatch_batch`); its dropped reply sender surfaces as an error on the engine side.
		Some(task) => serve_read_task(task, db),
		// Every sender gone (no live searches and the shared state dropped): disable the arm —
		// polling a closed receiver in select would spin hot.
		None => *read_tasks = None,
	}
}

/// Stage one batch of a resync listing on the worker's connection and answer its sink (see
/// [`stage`]). A FREE fn over the connection, like [`handle_read_task`], so the select arm that
/// serves it borrows only the connection while the listing island holds its own borrows.
fn serve_stage_write(write: StageWrite, db: &rusqlite::Connection, sync_roots: &[Uuid]) {
	let StageWrite {
		anchor,
		replace,
		items,
		ack,
	} = write;
	let staged = write_stage(db, anchor, replace, &items, sync_roots).map_err(|e| {
		CacheError::stage_write(e, format!("staging the listing of sync root {anchor}"))
	});
	// The sink stopped waiting only if the listing was dropped, which no longer needs the answer.
	let _ = ack.send(staged);
}

/// The socket listener a worker hands back to its spawner to register: it routes every socket
/// event onto the worker's event channel.
pub(crate) type SocketCallback = Box<dyn Fn(&DecryptedSocketEvent<'_>) + Send + 'static>;

/// The channel ends a cache worker runs on. Its spawner builds them, keeping the other ends (see
/// [`WorkerSenders`]), so the handle side's senders exist before, and independently of, the
/// worker's state.
///
/// On the web, the tab roles (`cache::tabs`) reach into the handle side's ends: a follower serves
/// them by forwarding to another tab, and an owner splices itself between them and the state.
pub(crate) struct WorkerChannels {
	pub(in crate::cache) control: UnboundedReceiver<CacheControlMessage>,
	pub(in crate::cache) events: tokio::sync::mpsc::Receiver<CacheThreadEvent>,
	/// The socket callback's end of `events` (see [`CacheState::new`]).
	socket_events: tokio::sync::mpsc::Sender<CacheThreadEvent>,
	pub(in crate::cache) read_tasks: UnboundedReceiver<ReadTask>,
	catch_ups: UnboundedReceiver<CatchUpRequest>,
	pub(in crate::cache) stop: tokio::sync::watch::Receiver<bool>,
	pub(in crate::cache) status: tokio::sync::mpsc::Sender<Vec<CacheMessage>>,
	resync_applying: tokio::sync::watch::Sender<bool>,
	reach: Arc<ResyncReach>,
}

/// The spawner's ends of the channels [`WorkerChannels::new`] builds.
pub(crate) struct WorkerSenders {
	pub(crate) control: UnboundedSender<CacheControlMessage>,
	/// Manual events (`list_dir_recursive`) onto the channel the socket callback feeds.
	pub(crate) manual_events: tokio::sync::mpsc::Sender<CacheThreadEvent>,
	pub(crate) read_tasks: UnboundedSender<ReadTask>,
	pub(crate) catch_ups: UnboundedSender<CatchUpRequest>,
}

impl WorkerChannels {
	/// A worker's channels, around the ends whose other side the spawner hands elsewhere: the status
	/// batches (to the app's status callback), the stop signal and the resync-applying watch (to the
	/// shared handle state), and the reach the shared state reads.
	pub(crate) fn new(
		status: tokio::sync::mpsc::Sender<Vec<CacheMessage>>,
		stop: tokio::sync::watch::Receiver<bool>,
		resync_applying: tokio::sync::watch::Sender<bool>,
		reach: Arc<ResyncReach>,
	) -> (Self, WorkerSenders) {
		let (event_sender, events) = tokio::sync::mpsc::channel(EVENT_SHED_CAP);
		let (control_sender, control) = tokio::sync::mpsc::unbounded_channel();
		let (read_task_sender, read_tasks) = tokio::sync::mpsc::unbounded_channel();
		let (catch_up_sender, catch_ups) = tokio::sync::mpsc::unbounded_channel();
		let channels = Self {
			control,
			events,
			socket_events: event_sender.clone(),
			read_tasks,
			catch_ups,
			stop,
			status,
			resync_applying,
			reach,
		};
		let senders = WorkerSenders {
			control: control_sender,
			manual_events: event_sender,
			read_tasks: read_task_sender,
			catch_ups: catch_up_sender,
		};
		(channels, senders)
	}

	/// A sender on the event channel that does not keep it open: what a yielded state's channels
	/// are joined again with (see [`YieldedChannels::with_socket_events`]), while its socket
	/// callback, which holds the strong one, is still registered.
	#[cfg(all(target_family = "wasm", target_os = "unknown"))]
	pub(crate) fn socket_events(&self) -> tokio::sync::mpsc::WeakSender<CacheThreadEvent> {
		self.socket_events.downgrade()
	}

	/// These channels as a yielded state hands them back, for a fake state's.
	#[cfg(test)]
	pub(crate) fn into_yielded(self) -> YieldedChannels {
		let Self {
			control,
			events,
			socket_events: _,
			read_tasks,
			catch_ups,
			stop,
			status,
			resync_applying,
			reach,
		} = self;
		YieldedChannels {
			control,
			events,
			read_tasks,
			catch_ups,
			stop,
			status,
			resync_applying,
			reach,
		}
	}
}

impl CacheState {
	/// Set up a worker's state on the cache DB `connection` and `channels`, returning it with the
	/// socket callback the spawner registers.
	pub(crate) fn new(
		connection: rusqlite::Connection,
		root_uuid: Uuid,
		client: Arc<Client>,
		channels: WorkerChannels,
	) -> Result<(Self, SocketCallback), crate::Error> {
		let WorkerChannels {
			control,
			events,
			socket_events,
			read_tasks,
			catch_ups,
			stop,
			status,
			resync_applying,
			reach,
		} = channels;
		let shed = Arc::new(AtomicBool::new(false));

		let mut cache_state = CacheState {
			db: connection,
			event_receiver: events,
			control_receiver: PeekableReceiver::new(control),
			msg_sender: status,
			shed: shed.clone(),
			root_uuid,
			// Placeholder; `init_db` (called below) replaces it with the real account-root rowid.
			root_id: 0,
			stage_release: StageRelease::PerRow,
			// Starts EMPTY (nothing cached); registrations arrive via `AddSyncRoot` control messages.
			sync_roots: HashMap::new(),
			file_roots: HashMap::new(),
			head_fetch_failures: HashMap::new(),
			reach: Arc::clone(&reach),
			resync: Some(ResyncDeps { client }),
			resync_retry: None,
			short_roots: None,
			read_tasks: Some(read_tasks),
			gap_check: GapCheck::AwaitingSubscription,
			catch_ups: Some(catch_ups),
			caught_up_at: None,
			stop: Some(stop),
			resync_applying,
		};

		cache_state.init_db().map_err(|e| {
			crate::Error::custom_with_source(
				ErrorKind::Internal,
				e,
				Some("Failed to set up SQLite database"),
			)
		})?;

		// Register the search matcher on the worker's connection too: the wasm read path runs
		// search queries here (see `read_tasks`); on native this is a harmless extra (searches
		// use their own connection, which registers it itself).
		crate::cache::search::register_name_matches(&cache_state.db).map_err(|e| {
			crate::Error::custom_with_source(
				ErrorKind::Internal,
				e,
				Some("Failed to register the search matcher"),
			)
		})?;

		// The callback owns the socket's event sender + the shed latch, and records the listener's
		// liveness on `reach`; the spawner keeps another sender on the same channel for Manual
		// events (list_dir_recursive).
		let callback = make_socket_event_callback(socket_events, shed, reach);

		Ok((cache_state, Box::new(callback)))
	}

	pub(crate) async fn run(mut self) -> RunExit {
		// Startup / app-resume recovery, in order:
		// 1. Apply anything a prior session persisted to `events` but did not drain (e.g. an abrupt
		//    close) so the watermark reflects it BEFORE the gap-check — this lets a clean local catch-up
		//    avoid a needless network resync. This is purely LOCAL work, so it happens now.
		// 2. Catch up on changes that landed while the cache was entirely offline (a durably-flagged
		//    hole, or the remote drive id having advanced past our watermark) — DEFERRED to the loop
		//    below, which runs it once the socket says it is subscribed.
		//
		// INVARIANT (why the gap-check is deferred rather than run here): the check must read the
		// remote drive id at a moment when every EARLIER change is surfaced by that read and every
		// LATER change arrives on the live socket. Only a read taken strictly AFTER the subscription
		// is established has both halves. Running it here puts it CONCURRENTLY with the socket's
		// first subscription, so a remote change landing in between falls in neither half: the check
		// is too early to see it and the socket was not yet listening to deliver it, leaving it
		// unhealed until some later disconnect/hole/registration happens to force a resync. A
		// disconnect (`ResyncSignal`) defers the check of its window to the next subscription for the
		// same reason.
		//
		// Starting OFFLINE simply leaves the check pending: an eager one could not have reached the
		// network either, and now connectivity's eventual arrival TRIGGERS the catch-up instead of
		// silently losing it.
		self.drain_pending(None);
		// The resync retry's and the short roots' relist's, each kept across the turns below.
		let mut retry_timer = LoopTimer::default();
		let mut short_roots_timer = LoopTimer::default();
		loop {
			// Deferred gap-check, released by the subscription after the boot or a disconnect.
			// Checked at the top of the loop (not in the event arm) so it fires no matter WHICH
			// drain saw the signal — `run_resync`'s lock-wait drains events too.
			if self.gap_check == GapCheck::Due && !self.stopping() {
				self.gap_check = GapCheck::Done;
				// A failure is logged and recorded on `reach` by the check itself.
				let _ = self.run_gap_check().await;
			}
			// `biased` checks arms top-down: control (shutdown) first, then search read tasks
			// (quick SELECTs — prioritized over events so a sustained event flood can never
			// starve a search query; the engine's debounce bounds read volume, so reads cannot
			// starve events in return), then the single event channel, then the resync retry
			// timer. A lone FIFO event channel needs no spill latch or first-class overflow
			// arm — order is intrinsic, so the previous two-channel TOCTOU dance is gone.
			tokio::select! {
				biased;
				control_event = self.control_receiver.recv() => {
					// A pending control message is selected ahead of a non-empty event arm. `recv`
					// drains the peek buffer first, so a message a `run_resync` aborted on (peeked
					// but left queued) is applied HERE, before any event/read/retry work.
					// A `Shutdown` — or every control sender having been dropped WITHOUT one (the
					// `None` case: the last `SyncRootHandle` and the worker references are gone, or a
					// closed channel observed via the peek) — is the NORMAL clean-shutdown path.
					// Either way, drain everything currently buffered into the durable store before
					// exiting so it is not lost.
					let end = match control_event {
						Some(first) => self.process_control_burst(first).await,
						None => BurstEnd::Shutdown,
					};
					match end {
						BurstEnd::Continue => {}
						BurstEnd::Shutdown => {
							tracing::debug!("Cache shutting down; draining buffered events first...");
							self.drain_pending(None);
							return RunExit::Done;
						}
						// Buffered events are applied as on a shutdown: the next owner goes on from
						// the watermark they reach.
						#[cfg(any(test, all(target_family = "wasm", target_os = "unknown")))]
						BurstEnd::Yield => {
							tracing::debug!("Cache handing over; draining buffered events first...");
							self.drain_pending(None);
							return RunExit::Yielded(self.into_yielded());
						}
					}
				},
				read_task = recv_read_task(&mut self.read_tasks), if self.read_tasks.is_some() => {
					handle_read_task(read_task, &mut self.read_tasks, &self.db);
				},
				event = self.event_receiver.recv() => {
					let Some(event) = event else {
						tracing::debug!("Event channel closed, draining and shutting down cache...");
						self.drain_pending(None); // don't drop buffered events on disconnect
						return RunExit::Done;
					};
					self.drain_pending(Some(event));
					// A drain that observed a hole/corrupt row/failed apply set needs_resync; heal it
					// now. (A reconnect's gap-check waits for the subscription, at the loop's top.)
					self.maybe_run_resync().await;
				},
				request = recv_catch_up(&mut self.catch_ups), if self.catch_ups.is_some() => {
					match request {
						Some(request) => self.catch_up(request).await,
						// Every sender gone: disable the arm, as `handle_read_task` does.
						None => self.catch_ups = None,
					}
				},
				() = retry_timer.until(self.resync_retry), if self.resync_retry.is_some() => {
					// A previous resync attempt did not converge (drive-lock contention or a
					// transient failure) and scheduled this one-shot re-attempt. The flag-gated
					// retry makes a stale fire harmless.
					tracing::debug!("resync: retry timer fired");
					self.resync_retry = None;
					self.maybe_run_resync().await;
				},
				() = short_roots_timer.until(self.short_roots.as_ref().map(|short| short.due)), if self.short_roots.is_some() => {
					self.relist_short_roots().await;
				},
			}
		}
	}

	/// Sort one channel event for the drain: a Socket event becomes a `CacheEvent` to PERSIST (a
	/// `FrontierAdvance` becomes a `NoOp` marker so its id still joins the ordered frontier), while a
	/// Manual event is DEFERRED to apply AFTER the ordered socket drain (an inline Manual upsert
	/// must neither clobber, nor be clobbered by, socket events in the same drain). Pure classification —
	/// no DB access — so the whole drained burst can be persisted together in one transaction.
	fn classify_thread_event(
		event: CacheThreadEvent,
		to_persist: &mut Vec<CacheEvent<'static>>,
		deferred: &mut Vec<ManualEvent>,
		gap_check: &mut GapCheck,
	) {
		match event {
			CacheThreadEvent::Socket(CacheEventMaybeDecrypted::Decrypted(cache_event)) => {
				to_persist.push(cache_event);
			}
			CacheThreadEvent::Socket(CacheEventMaybeDecrypted::FrontierAdvance { id }) => {
				to_persist.push(CacheEvent {
					id: Some(id),
					event: CacheEventType::NoOp,
				});
			}
			// A disconnect: nothing to persist. The window it opens may hide drive events the socket
			// won't redeliver, so the next subscription owes a gap-check of it, read once the socket
			// is back (see `ResyncSignal`). A state, not a counter: a reconnect storm still owes one.
			CacheThreadEvent::Socket(CacheEventMaybeDecrypted::ResyncSignal) => {
				*gap_check = GapCheck::AwaitingSubscription;
			}
			// The subscription is live. Nothing to persist: it releases the gap-check a boot or a
			// disconnect left waiting for it, and only that — a connect with nothing owed (a
			// replayed `authSuccess`) leaves `Done` alone.
			CacheThreadEvent::Socket(CacheEventMaybeDecrypted::Connected) => {
				if *gap_check == GapCheck::AwaitingSubscription {
					*gap_check = GapCheck::Due;
				}
			}
			CacheThreadEvent::Manual(manual_event) => deferred.push(manual_event),
		}
	}

	/// Persist the buffered channel into `events`, apply the durable store in order, then apply any
	/// deferred Manual (legacy `list_dir`) events. `first` is the event that woke the select loop
	/// (already removed from the channel), or `None` when draining on shutdown/disconnect.
	///
	/// The socket's own signals in the burst — a disconnect (`ResyncSignal`) and a subscription
	/// (`Connected`) — are recorded on `self.gap_check`, in the order they arrived, for the run
	/// loop's top to act on. A disconnect is NOT recorded durably: it is a suspicion, not an observed
	/// hole, so it never touches `needs_resync`.
	fn drain_pending(&mut self, first: Option<CacheThreadEvent>) {
		let mut deferred = Vec::new();
		let mut to_persist: Vec<CacheEvent<'static>> = Vec::new();
		if let Some(event) = first {
			Self::classify_thread_event(event, &mut to_persist, &mut deferred, &mut self.gap_check);
		}
		while let Ok(event) = self.event_receiver.try_recv() {
			Self::classify_thread_event(event, &mut to_persist, &mut deferred, &mut self.gap_check);
		}

		// Persist the WHOLE drained burst in ONE transaction (a single WAL commit/fsync instead of one
		// per event), so the worker clears the channel fast and its in-RAM residency stays small. On
		// failure the batch rolls back and we record a DURABLE resync: the events were already
		// removed from the channel, but a resync is a full subtree reconcile, so it recovers them; if the
		// resync-flag write ALSO fails, the startup gap-check (`remote > watermark`) is the backstop.
		if let Err(e) = self.insert_events_batch(&to_persist) {
			self.surface_one(e);
			self.mark_needs_resync_surfacing_errors();
		}

		// Apply the ordered, persisted socket events first. The drain records `needs_resync` ATOMICALLY
		// (inside `commit_drain_batch`) when it observes a hole, so there is no separate best-effort flag
		// write here; a hole detected here is healed by the subsequent `maybe_run_resync`
		// in `run`, or by the startup gap-check on the next boot.
		if let Err(e) = self.drain_persisted() {
			self.surface_one(e);
		}

		// if the socket router shed events under sustained over-rate (the channel hit its cap),
		// record a durable resync so the dropped events are recovered — the subsequent `maybe_run_resync`
		// in `run` (or the startup gap-check) re-lists and converges. Consume the latch once; any shed
		// that happens after this re-sets it for the next cycle, so the signal is never lost.
		if self.shed.swap(false, Ordering::AcqRel) {
			tracing::warn!("cache shed events under load; recording a resync to recover them");
			if let Err(e) = self.mark_needs_resync() {
				// The durable flag write failed — RE-ARM the shed latch so the next drain
				// retries the mark instead of silently losing the resync signal. (The startup gap-check
				// remains a backstop, but it only fires on the next boot.)
				self.shed.store(true, Ordering::Release);
				self.surface_one(e);
			}
		}

		for manual in deferred {
			if let Err(errors) = self.handle_manual_event(manual) {
				self.surface_errors(errors);
			}
		}
	}

	// TODO: distinguish a Full status channel (keep running) from a Closed one (main thread gone →
	// shut down). For now errors are surfaced best-effort.
	fn surface_errors(&self, errors: Vec<CacheError>) {
		let _ = self.msg_sender.try_send(vec![CacheMessage::Error(errors)]);
	}

	/// Surface a single boxed error — the common `surface_errors(vec![*e])` shape unboxed once.
	fn surface_one(&self, e: Box<CacheError>) {
		self.surface_errors(vec![*e]);
	}

	/// Apply one decoded event to the cache. Every branch must be idempotent (the drain may re-apply
	/// a hole-held / crash-replayed event — see [`CacheState::drain_persisted`]).
	fn apply_event(
		&mut self,
		event: CacheEventType<'_>,
		trust: EventTrust,
	) -> Result<(), Vec<CacheError>> {
		match event {
			CacheEventType::File(file_event) => self.handle_file_event(file_event, trust),
			CacheEventType::Dir(dir_event) => self.handle_dir_event(dir_event, trust),
			CacheEventType::Global(global_event) => self.handle_global_event(global_event),
			// Frontier-advance marker: no item mutation; the drain still advances the watermark for
			// it. It stands for a drive event the cache could not apply, which may have changed a
			// listed root's subtree, so no root is held whole past it, nor converged until a relist.
			CacheEventType::NoOp => {
				self.forget_listed_roots().map_err(|e| vec![*e])?;
				let registered: Vec<Uuid> = self.sync_roots.keys().copied().collect();
				self.hold_short(&registered)
			}
		}
	}

	/// Drain the durable `events` store: load each batch in apply order, apply events idempotently,
	/// advance the contiguous-prefix watermark, and delete consumed rows, until the store is empty.
	/// Returns `true` if a resync is needed — a hole was observed (a genuinely SDK-dropped id), an event
	/// failed to apply, or a row was quarantined as corrupt. This return is informational: the drain ALSO
	/// records the durable `needs_resync` flag atomically with the batch commit, and that flag — not this
	/// bool — is what the subsequent `maybe_run_resync` acts on.
	///
	/// INVARIANTS (D1 — there is deliberately NO single grand transaction; these are load-bearing):
	/// - Every apply dispatched via [`CacheState::apply_event`] MUST be idempotent. On a crash,
	///   un-deleted rows re-load and either re-apply (upsert / delete-of-missing are no-ops) or are
	///   deduped (`id <= watermark`).
	/// - Watermark-before-delete: the watermark advance and the row deletions commit together, AFTER
	///   the applies (see [`CacheState::commit_drain_batch`]) — so a crash never deletes an
	///   applied-but-un-watermarked event from `events` (which would lose it).
	/// - The single-step frontier advance (`id == frontier + 1`) is correct ONLY because
	///   `load_event_batch` returns `ORDER BY synthetic DESC, drive_message_id ASC, seq ASC`.
	fn drain_persisted(&mut self) -> Result<bool, Box<CacheError>> {
		// Read the persisted watermark ONCE. Within a single drain, ids arrive strictly ascending and
		// unique (the `ORDER BY drive_message_id ASC` + the partial unique index), so the dedup gate
		// can only ever fire for an id already applied in a PRIOR (possibly crashed) drain — i.e.
		// `id <= watermark`. A running in-batch high-water-mark would be redundant and would not
		// survive a crash anyway.
		let watermark = self.watermark()?;
		// The contiguous-prefix frontier, carried across batches. Once the prefix breaks — a hole, a
		// failed apply, or a corrupt row — it stays broken for the rest of this drain (`frontier_broken`)
		// so no later id can free-seed or jump the watermark past the lost id (a `None` frontier
		// would otherwise accept ANY later id as "contiguous").
		let mut cursor = DrainCursor {
			frontier: watermark,
			frontier_broken: false,
			resync_needed: false,
		};

		loop {
			let (batch, corrupt_seqs) = self.load_event_batch(BATCH_SIZE)?;
			if batch.is_empty() && corrupt_seqs.is_empty() {
				break;
			}
			// FAST PATH: the whole batch's applies land in ONE write transaction — one WAL
			// commit instead of one per event, which dominated large resync drains (a 166k-item
			// populate paid 166k commits). A failed apply rolls the entire batch back (nothing
			// surfaced, nothing quarantined yet) and the SLOW PATH re-runs the same rows —
			// still present in `events` — with per-event transactions, isolating and
			// quarantining the poison event with unchanged semantics. Apply failures are
			// corruption/disk-full class, so the slow path effectively never runs.
			//
			// Known residual: a root-deletion event applying INSIDE the bulk tx mutates the
			// in-memory `sync_roots` map and notifies the app pre-commit; if the batch then
			// rolls back, the re-run converges (the map mutation is idempotent and the DB
			// delete re-lands), matching the old per-event behavior when a delete failed.
			cursor = match self.apply_drain_batch(batch, corrupt_seqs, watermark, cursor, true)? {
				Some(cursor) => cursor,
				None => {
					let (batch, corrupt_seqs) = self.load_event_batch(BATCH_SIZE)?;
					self.apply_drain_batch(batch, corrupt_seqs, watermark, cursor, false)?
						.expect("the per-event drain path never aborts")
				}
			};
		}
		Ok(cursor.resync_needed)
	}

	/// Process ONE loaded drain batch: apply every event, then commit the watermark advance +
	/// consumed-row deletes, then dispatch. `bulk` wraps all of it in a single transaction and
	/// returns `Ok(None)` (after rolling back) on the first apply failure so the caller can
	/// re-run the same rows with `bulk = false`, where each apply commits alone (via
	/// `execute_chunked`'s own transactions) and a failure quarantines just that event.
	fn apply_drain_batch(
		&mut self,
		batch: Vec<PersistedEvent>,
		corrupt_seqs: Vec<i64>,
		watermark: Option<u64>,
		cursor: DrainCursor,
		bulk: bool,
	) -> Result<Option<DrainCursor>, Box<CacheError>> {
		let mut cursor = cursor;
		if bulk {
			self.db
				.execute_batch("BEGIN")
				.map_err(|e| Box::new(CacheError::db(e, "begin drain batch".to_string())))?;
		}
		if !corrupt_seqs.is_empty() {
			// A corrupt row is a lost event of (conservatively) unknown id — break the prefix and
			// force a resync rather than risk advancing the watermark past it.
			cursor.resync_needed = true;
			cursor.frontier_broken = true;
		}

		let frontier_before = cursor.frontier;
		let mut to_delete = corrupt_seqs; // corrupt rows are quarantined (deleted) with this batch
		// Per-root dispatch: collect (applied event, owning roots) for delivery AFTER commit.
		// The event is held in an `Arc` so fan-out to multiple owning roots shares one allocation
		// instead of deep-cloning the (string-heavy) payload per root.
		let mut dispatch_buffer: Vec<DispatchEntry> = Vec::new();

		for pe in batch {
			to_delete.push(pe.seq);
			// snapshot the pre-delete/pre-move identity BEFORE applying, and keep a clone of the
			// event for the post-commit callback (the original's payload is moved into `apply_event`).
			let pre = self.pre_snapshot(&pe.event.event);
			let event_for_dispatch = Arc::new(pe.event.clone());
			let apply_result = match pe.id {
				// id = None: a synthetic diff event. Resyncs now apply synthetics directly
				// (apply_planned) — this arm only consumes LEGACY rows persisted by a
				// pre-direct-apply session. Idempotent (upsert / delete-of-missing), no
				// watermark interaction.
				None => self.apply_event(pe.event.event, EventTrust::Checked),
				// Already applied in a prior (possibly crashed) drain: skip, but still delete.
				Some(id) if watermark.is_some_and(|w| id <= w) => continue,
				Some(id) => {
					let result = self.apply_event(pe.event.event, EventTrust::Checked);
					if result.is_ok() {
						// Advance the frontier ONLY along an unbroken, gap-free run from `watermark`.
						// `checked_add` avoids a u64 overflow if a malformed id reached the store.
						if !cursor.frontier_broken
							&& cursor.frontier.is_none_or(|f| f.checked_add(1) == Some(id))
						{
							cursor.frontier = Some(id);
						} else {
							// a hole below `id` (an SDK-dropped event), or a
							// previously-broken prefix — never advance the watermark past it.
							cursor.frontier_broken = true;
							cursor.resync_needed = true;
						}
					}
					result
				}
			};
			match apply_result {
				Err(errors) => {
					// In bulk mode, abort the fast path: roll the whole batch back and report
					// NOTHING — the slow-path re-run owns the surfacing and quarantining
					// (reporting here too would double-count every error).
					if bulk {
						let _ = self.db.execute_batch("ROLLBACK");
						return Ok(None);
					}
					// Quarantine the failing event (already queued for deletion), surface the error,
					// break the prefix, and keep draining — do NOT abort the loop.
					self.surface_errors(errors);
					cursor.frontier_broken = true;
					cursor.resync_needed = true;
				}
				Ok(()) => {
					// Applied OK → resolve which sync roots this event touches and queue it for the
					// post-commit dispatch (using the post-apply state + the pre-snapshot parent).
					let owners = self.resolve_dispatch_owners(&event_for_dispatch, pre);
					if !owners.is_empty() {
						dispatch_buffer.push((event_for_dispatch, owners));
					}
				}
			}
		}

		// Write the watermark only if the frontier actually moved this batch (and past the value
		// the drain started from). Watermark-before-delete holds in both modes: per-event mode
		// committed each apply already, and bulk mode commits applies + watermark + deletes
		// together, which trivially cannot delete an unapplied event.
		let advanced = match cursor.frontier {
			Some(f) if cursor.frontier != frontier_before && watermark.is_none_or(|w| f > w) => {
				Some(f)
			}
			_ => None,
		};
		// Record `needs_resync` ATOMICALLY with this batch's watermark advance + row deletes when
		// the contiguous frontier is broken, so the "resync needed" signal can never be lost to a
		// failed best-effort write after the hole's evidence is already deleted. The
		// flag write is idempotent across batches.
		let committed = self
			.commit_drain_batch(advanced, &to_delete, cursor.resync_needed, &self.sync_roots)
			.and_then(|()| {
				if bulk {
					self.db
						.execute_batch("COMMIT")
						.map_err(|e| Box::new(CacheError::db(e, "commit drain batch".to_string())))
				} else {
					Ok(())
				}
			});
		if let Err(e) = committed {
			// Never leak an open transaction to the next select-loop arm.
			if bulk {
				let _ = self.db.execute_batch("ROLLBACK");
			}
			return Err(e);
		}

		self.dispatch_batch(dispatch_buffer);
		Ok(Some(cursor))
	}

	/// Resync core, independent of the async island so it is unit-testable. Given EACH sync root
	/// whose listing is staged (paired with whether it listed anything) and the snapshot's drive
	/// message id, converge the cache: diff every root's staged listing into its plan (anchored at
	/// that root) before any of them applies; then apply ALL roots' plans and commit the advanced
	/// watermark + cleared `needs_resync`, and drain.
	///
	/// The whole thing is crash-safe by re-listing: synthetics are idempotent upserts /
	/// delete-of-missing applied directly from the plan (see [`apply_planned`](Self::apply_planned)),
	/// and the watermark + flag commit LAST — so a crash mid-apply leaves the old watermark and the
	/// durable flag (or the startup gap-check) to force a fresh listing. All roots' synthetics
	/// apply before the ONE watermark commit, so a crash cannot clear `needs_resync` for a
	/// half-converged root set. If the post-commit drain observes a *fresh* gap (a real
	/// buffered event above the snapshot id), `needs_resync` is re-set so the next worker cycle
	/// resyncs.
	///
	/// `mark_resync` keeps the durable `needs_resync` flag SET in the commit (instead of clearing
	/// it) — passed when the listing pass skipped at least one root transiently, so the skipped
	/// root gets a durable retry while the converged roots' progress still commits.
	///
	/// `partial` names the roots whose listing held a record the cache could not store (see
	/// [`finalize_resync`](Self::finalize_resync)): they converge like the rest, but the commit
	/// does not record them as held whole, so their next add relists.
	///
	/// A root whose plan needs a record its listing was staged without (see
	/// [`write_stage`](crate::cache::sql::diff::write_stage)) is not applied: its error is surfaced,
	/// the commit keeps `needs_resync` set, and the answer is [`ResyncApplied::SkippedRoots`].
	///
	/// The apply reports `Applying` again as `beat` says, and lets what is polled beside the state
	/// run each time (see [`ApplyBeat`]).
	async fn apply_resync(
		&mut self,
		per_root: &[(Uuid, bool)],
		partial: &[Uuid],
		file_root_heads: Vec<RemoteFile>,
		remote_under_lock: u64,
		mark_resync: bool,
		beat: &mut ApplyBeat,
	) -> Result<ResyncApplied, Box<CacheError>> {
		let db_err =
			|e: rusqlite::Error, context: &str| Box::new(CacheError::db(e, context.to_string()));

		// Diff each sync root's listing against its cached subtree (anchored at that root) into the
		// plan, EVERY root before any apply: an apply changes the cache another root's diff reads.
		// They are committed together (below) so a crash mid-loop cannot clear `needs_resync` after
		// one root while leaving another un-converged.
		//
		// `per_root` contains only roots that listed successfully (deleted/transient roots were handled
		// before reaching here). An empty `per_root` means an empty config or an all-roots-deleted
		// resync — nothing to diff, so the empty-listing guard below must not fire for it.
		let had_listings = !per_root.is_empty();
		let mut planned: Vec<Uuid> = Vec::with_capacity(per_root.len());
		let mut any_listed = false;
		let mut removed = 0;
		let mut applied = ResyncApplied::Whole;
		for &(anchor, listed_any) in per_root {
			any_listed |= listed_any;
			removed += self
				.plan_resync(anchor)
				.map_err(|e| db_err(e, "computing resync diff"))?;
			// A root's diff is one statement over its whole subtree, as long as a chunk or longer.
			Self::announce_applying(&self.msg_sender).await;
			if let Some(uuid) = self
				.first_unstaged_upsert(anchor)
				.map_err(|e| db_err(e, "checking the resync plan"))?
			{
				tracing::warn!(
					"resync: sync root {anchor} changed in the cache after it was listed; leaving it \
					 to the next resync"
				);
				self.surface_one(Box::new(unstaged_upsert_error(uuid)));
				self.clear_resync_plan(anchor)
					.map_err(|e| db_err(e, "dropping a resync plan"))?;
				applied = ResyncApplied::SkippedRoots;
				continue;
			}
			planned.push(anchor);
		}
		let mark_resync = mark_resync || applied == ResyncApplied::SkippedRoots;

		// A successful-but-empty listing converges to a full subtree deletion. A transient
		// failure surfaces as a SKIP in `run_resync` (so that root is absent from `per_root`, never
		// reaching here), so an all-empty result among the roots that DID list is either a genuinely-emptied
		// drive or a rare backend glitch. We proceed — the cache is rebuildable from the server on the next
		// resync — but log loudly when every root that listed came back EMPTY while the cache still holds
		// items under them. (Guarded by `had_listings` so an all-skipped resync, which deletes nothing,
		// stays quiet.) The count is the removals the diff produced, so it names only cached items under
		// the listed roots: a root's own row, and items under roots that did not list, never count, and an
		// empty root with nothing cached under it (a new pair's empty remote) stays quiet.
		if had_listings && !any_listed && removed > 0 {
			tracing::warn!(
				"resync: every sync root listed EMPTY but the cache holds {removed} item(s) under \
				 them; converging will delete them. Proceeding — expected only if the drive was \
				 genuinely emptied."
			);
		}

		// The per-anchor fast owner path is only sound when EVERY active root listed this
		// cycle: a transiently-skipped nested root would otherwise permanently miss the
		// notifications an ancestor's converging diff carries for its subtree (the retry diff
		// sees already-converged rows and emits nothing). With partial coverage, fall back to
		// exact per-event owner resolution across the board.
		let all_roots_listed = self.sync_roots.keys().all(|root| planned.contains(root));
		// A root a socket write left short since its last relist was due is not whole in this listing
		// either, if the server had not yet caught up with the write when it listed: it waits for
		// the relist the write scheduled.
		let short = |anchor: &Uuid| {
			self.short_roots
				.as_ref()
				.is_some_and(|short| short.roots.contains(anchor))
		};
		let listed: Vec<Uuid> = planned
			.iter()
			.copied()
			.filter(|anchor| !partial.contains(anchor) && !short(anchor))
			.collect();
		// Every root listed here converges with the commit, the partial ones included: their
		// undecodable records are stored beside the rows, and a snapshot carries them.
		let converged: Vec<Uuid> = planned
			.iter()
			.copied()
			.filter(|anchor| !short(anchor))
			.collect();
		let indexes = self
			.secondary_indexes_for_apply(&planned)
			.map_err(|e| db_err(e, "dropping the cache's secondary indexes"))?;
		let creates = self
			.apply_pass(&planned, PlanPass::CreatesAndMoves, all_roots_listed, beat)
			.await;
		// Built however the creates ended: a failed apply leaves the cache answering reads.
		let built = match indexes {
			SecondaryIndexes::Maintained => Ok(()),
			SecondaryIndexes::Deferred => self.build_deferred_indexes(),
		};
		if let Err(e) = creates {
			if let Err(built) = built {
				self.surface_one(built);
			}
			return Err(e);
		}
		built?;
		self.apply_pass(
			&planned,
			PlanPass::DeletesAndChanges,
			all_roots_listed,
			beat,
		)
		.await?;
		// And so is what follows: the heads, the watermark's commit and the drain.
		Self::announce_applying(&self.msg_sender).await;
		self.apply_file_root_heads(file_root_heads)?;
		// The watermark jump + flag write commit LAST — strictly after every synthetic landed —
		// so a crash anywhere above leaves the old watermark and a detectable gap (the durable
		// flag for triggered resyncs; the startup gap-check otherwise), forcing a fresh listing.
		self.commit_resync_watermark(remote_under_lock, mark_resync, &listed, &converged)?;
		// The stage has served its listing: give its pages back before the drain and the
		// checkpoint below. `run_resync` drops it on every other way out.
		self.discard_resync_stage();

		// Drain any REAL events persisted before or during the resync. If the drain observes a
		// FRESH hole (a buffered event above the snapshot id broke the frontier),
		// `commit_drain_batch` re-sets `needs_resync` atomically — even though the commit above
		// just cleared it — so the next worker cycle resyncs again.
		self.drain_persisted()?;
		self.reclaim_free_pages().await;

		// Best-effort: fold the apply burst's WAL back into the main DB now, while we are idle
		// anyway. A populate-scale apply leaves a WAL as large as the data it wrote; without an
		// explicit checkpoint, the engine's read snapshots can pin it (blocking the passive
		// auto-checkpoints) and every post-resync read pays WAL-lookup overhead on top of a cold
		// page cache. TRUNCATE also returns the disk space. (No-op without WAL, e.g. wasm.)
		if let Err(e) = self
			.db
			.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
		{
			tracing::debug!("post-resync wal_checkpoint failed (non-fatal): {e}");
		}
		Ok(applied)
	}

	/// Apply every planned root's part of its plan in `pass`, root by root.
	async fn apply_pass(
		&mut self,
		planned: &[Uuid],
		pass: PlanPass,
		all_roots_listed: bool,
		beat: &mut ApplyBeat,
	) -> Result<(), Box<CacheError>> {
		for &anchor in planned {
			self.apply_planned(anchor, pass, all_roots_listed, beat)
				.await?;
		}
		Ok(())
	}

	/// How this resync's apply keeps the secondary indexes (see [`SecondaryIndexes`]), dropping
	/// them when it defers them: on the first resync of an empty cache, one that holds no row but
	/// the account root and the node of each sync root, which `finalize_resync` materializes before
	/// the apply. Any other cache keeps them.
	fn secondary_indexes_for_apply(&self, planned: &[Uuid]) -> rusqlite::Result<SecondaryIndexes> {
		if planned.is_empty() {
			return Ok(SecondaryIndexes::Maintained);
		}
		let empty_holds = self.sync_roots.len().saturating_add(1);
		if self.item_count_up_to(empty_holds.saturating_add(1))? > empty_holds {
			return Ok(SecondaryIndexes::Maintained);
		}
		self.drop_secondary_indexes()?;
		Ok(SecondaryIndexes::Deferred)
	}

	/// Build the secondary indexes a [`SecondaryIndexes::Deferred`] apply dropped. A failure keeps
	/// `needs_resync` set, and the next resync builds them before it lists. It reports no `Applying`
	/// of its own: at 800k items it takes less time than a chunk, and the apply reports again before
	/// it commits.
	fn build_deferred_indexes(&self) -> Result<(), Box<CacheError>> {
		self.ensure_secondary_indexes().map_err(|e| {
			self.mark_needs_resync_surfacing_errors();
			Box::new(CacheError::db(
				e,
				"building the cache's secondary indexes".to_string(),
			))
		})
	}

	/// Return the DB's free pages to the file system once a resync is applied, on a
	/// [`StageRelease::Vacuum`] DB: the pages of the stage just dropped, and whatever else was freed
	/// since the last resync (a resync that stopped before its commit, items deleted in between).
	/// In transactions of [`VACUUM_PIECE_PAGES`], each reporting `Applying` once it committed, as
	/// the apply's chunks do, so that a follower tab sees the owner make progress (see
	/// [`ApplyBeat`]); an 847k-item resync leaves 25.
	///
	/// Best-effort, as the resync it follows has committed: a piece that fails (a full disk, whose
	/// journal has no room) is rolled back and ends the reclaim, which is logged and touches neither
	/// `needs_resync` nor the retry timer. The pages it left stay free, and the DB's next writes
	/// reuse them until the next resync's reclaim returns the rest. A crash mid-piece rolls that
	/// piece back the same way. It stops between pieces once the worker is told to stop. It runs
	/// after the drive lock is let go, like the rest of the apply: it touches the DB alone.
	async fn reclaim_free_pages(&mut self) {
		match self.stage_release {
			StageRelease::Vacuum => {}
			StageRelease::PerRow => return,
		}
		while !self.stopping() {
			match self.return_free_pages(VACUUM_PIECE_PAGES) {
				Ok(returned) if returned < VACUUM_PIECE_PAGES.get() => return,
				Ok(_) => Self::announce_applying(&self.msg_sender).await,
				Err(e) => {
					tracing::warn!(
						"resync: could not return the cache's free pages (non-fatal, the next \
						 resync returns them): {e}"
					);
					return;
				}
			}
		}
	}

	/// Apply the root `anchor`'s planned synthetics of `pass` DIRECTLY — no durable events-store
	/// round-trip. The old path rkyv-serialized every synthetic into `events`, read them back in batches,
	/// applied, and deleted them again: pure overhead at populate scale, buying only crash-resume
	/// from the store — which the listing makes redundant, since synthetics are idempotent and the
	/// durable flag/startup gap-check re-derive them from a FRESH listing after a crash (recovery
	/// costs a re-download instead of a local replay; an accepted trade).
	///
	/// The plan is read and applied in [`crate::cache::sql::CHUNK_SIZE`]-sized transactions IN PLAN
	/// ORDER — the diff's creates/moves → deletes → changes ordering is load-bearing (a descendant
	/// moving out of a same-resync-deleted dir must re-land before the cascade delete), and the
	/// caller applies every root's creates and moves before any root's deletes, since the descendant
	/// can move into another root ([`PlanPass`]). On a [`StageRelease::PerRow`] DB each chunk drops
	/// the staged records it consumed in its own transaction; a [`StageRelease::Vacuum`] one leaves
	/// them to [`reclaim_free_pages`](Self::reclaim_free_pages). Each chunk dispatches to the
	/// sync-root callbacks post-commit, like the drain.
	/// The caller commits the watermark AFTER all of it. The per-chunk work is delegated to
	/// [`apply_synthetic_chunk`](Self::apply_synthetic_chunk), which multi-row-batches the dominant
	/// simple-upsert case. After a chunk's dispatch, the apply reports `Applying` again if `beat`
	/// says it is due.
	async fn apply_planned(
		&mut self,
		anchor: Uuid,
		pass: PlanPass,
		all_roots_listed: bool,
		beat: &mut ApplyBeat,
	) -> Result<(), Box<CacheError>> {
		let db_err = |e: rusqlite::Error, what: &str| Box::new(CacheError::db(e, what.to_string()));
		// Dispatch owners, resolved ONCE per anchor instead of one ancestry CTE per event:
		// every New/Changed/MetadataChanged synthetic's target sits inside the anchor's
		// subtree, and nested roots are covered by their OWN per-root diff emitting the same
		// items. Only Move/Removed/Archived need the exact per-event resolution — their
		// OLD-position roots (a nested root the item left, a deleted nested root itself) are
		// not derivable from the anchor — and those shapes are rare outside steady state.
		let mut anchor_owners = Vec::new();
		self.extend_owning_roots(anchor, &mut anchor_owners);
		let mut after = pass.start();
		loop {
			self.db
				.execute_batch("BEGIN")
				.map_err(|e| db_err(e, "begin synthetic apply chunk"))?;
			let applied = self
				.read_plan_chunk(anchor, pass, after, crate::cache::sql::CHUNK_SIZE)
				.map_err(|e| vec![*e])
				.and_then(|chunk| {
					let count = chunk.events.len();
					let mut events = chunk.events.into_iter().peekable();
					let dispatch =
						self.apply_synthetic_chunk(&mut events, &anchor_owners, all_roots_listed)?;
					match self.stage_release {
						StageRelease::PerRow => {
							self.drop_staged(anchor, &chunk.staged).map_err(|e| {
								vec![CacheError::db(
									e,
									"dropping applied records from the resync stage".to_string(),
								)]
							})?;
						}
						// The stage stays whole until the resync is over (see `StageRelease`).
						StageRelease::Vacuum => {}
					}
					Ok((chunk.last, dispatch, count))
				});
			match applied {
				Ok((last, dispatch_buffer, count)) => {
					self.db.execute_batch("COMMIT").map_err(|e| {
						let _ = self.db.execute_batch("ROLLBACK");
						db_err(e, "commit synthetic apply chunk")
					})?;
					self.dispatch_batch(dispatch_buffer);
					if beat.count(count) {
						Self::announce_applying(&self.msg_sender).await;
					}
					match last {
						Some(last) => after = last,
						None => return Ok(()),
					}
				}
				Err(mut errors) => {
					// Synthetics are our own diff output — a failure is corruption/disk-full
					// class. Roll the chunk back, keep the durable flag SET so the retry
					// re-lists, surface the rest, and abort with the first error (the caller
					// must NOT advance the watermark).
					let _ = self.db.execute_batch("ROLLBACK");
					let first = if errors.is_empty() {
						CacheError::db(
							rusqlite::Error::QueryReturnedNoRows,
							"synthetic apply failed without error detail".to_string(),
						)
					} else {
						errors.swap_remove(0)
					};
					self.surface_errors(errors);
					self.mark_needs_resync_surfacing_errors();
					return Err(Box::new(first));
				}
			}
		}
	}

	/// Apply up to [`CHUNK_SIZE`](crate::cache::sql::CHUNK_SIZE) synthetics from `events` inside the
	/// caller's already-open transaction, returning the post-commit dispatch buffer.
	///
	/// The dominant case at populate scale — `New`/`Changed` under a fully-listed resync, whose
	/// dispatch owners are exactly `anchor_owners` — is accumulated and applied as multi-row batches
	/// (one prepared statement per ~[`MULTI_ROW_CHUNK`](crate::cache::sql) rows instead of one per
	/// event). Everything else (moves, deletes, or any event needing exact per-event owner
	/// resolution) flushes the pending batch FIRST — preserving the diff's load-bearing creates/moves
	/// → deletes → changes ordering — then applies one event at a time exactly as the old path did.
	/// Dispatch entries are pushed in strict emission order regardless of batching, so the
	/// post-commit dispatch sequence is unchanged.
	///
	/// On the first apply failure, returns the collected errors so the caller can roll the chunk
	/// back; the per-batch precondition that a batch holds no duplicate uuid is met because synthetic
	/// uuids are unique within a resync.
	fn apply_synthetic_chunk(
		&mut self,
		events: &mut std::iter::Peekable<std::vec::IntoIter<CacheEvent<'static>>>,
		anchor_owners: &[RootKey],
		all_roots_listed: bool,
	) -> Result<Vec<DispatchEntry>, Vec<CacheError>> {
		let mut dispatch_buffer: Vec<DispatchEntry> = Vec::new();
		let mut file_batch: Vec<CacheableFile<'static>> = Vec::new();
		let mut dir_batch: Vec<CacheableDir<'static>> = Vec::new();
		let mut processed = 0;
		while processed < crate::cache::sql::CHUNK_SIZE {
			let Some(event) = events.next() else { break };
			processed += 1;
			let needs_exact_owners = !all_roots_listed
				|| matches!(
					&event.event,
					CacheEventType::File(
						FileEvent::Move(_)
							| FileEvent::Removed(_)
							| FileEvent::Archived { .. }
							| FileEvent::Trashed { .. }
					) | CacheEventType::Dir(DirEvent::Move(_) | DirEvent::Removed(_))
				);
			// Fast path: a simple upsert whose dispatch owners are the anchor's, plus — for a file —
			// its own file root, which the payload's stable id resolves with a hash lookup (no
			// ancestry walk, so the fast path survives having file roots registered). It needs no
			// pre-apply snapshot either, so it can be deferred into a multi-row batch without
			// changing what (or in what order) gets dispatched.
			if !needs_exact_owners
				&& matches!(
					&event.event,
					CacheEventType::File(FileEvent::New(_) | FileEvent::Changed(_))
						| CacheEventType::Dir(
							DirEvent::New(_) | DirEvent::Restored(_) | DirEvent::Changed(_)
						)
				) {
				let mut owners = anchor_owners.to_vec();
				if let CacheEventType::File(FileEvent::New(file) | FileEvent::Changed(file)) =
					&event.event
				{
					self.extend_owning_file_root(Some(file.stable_uuid), &mut owners);
				}
				if !owners.is_empty() {
					dispatch_buffer.push((Arc::new(event.clone()), owners));
				}
				match event.event {
					CacheEventType::File(FileEvent::New(file) | FileEvent::Changed(file)) => {
						file_batch.push(file)
					}
					CacheEventType::Dir(
						DirEvent::New(dir) | DirEvent::Restored(dir) | DirEvent::Changed(dir),
					) => dir_batch.push(dir),
					_ => unreachable!("guarded by the matches! above"),
				}
				continue;
			}

			// Anything else: flush the pending upsert batch FIRST so accumulated creates/moves land
			// before this event (the diff orders deletes after the creates/moves they may cascade),
			// then apply it one event at a time with the exact owner resolution the old path used.
			self.flush_synthetic_batches(&mut file_batch, &mut dir_batch)?;
			let pre = if needs_exact_owners {
				self.pre_snapshot(&event.event)
			} else {
				PreSnapshot::default()
			};
			let event_for_dispatch = Arc::new(event.clone());
			self.apply_event(event.event, EventTrust::TrustedSynthetic)?;
			let owners = if needs_exact_owners {
				self.resolve_dispatch_owners(&event_for_dispatch, pre)
			} else {
				anchor_owners.to_vec()
			};
			if !owners.is_empty() {
				dispatch_buffer.push((event_for_dispatch, owners));
			}
		}
		// Flush whatever the chunk ended on.
		self.flush_synthetic_batches(&mut file_batch, &mut dir_batch)?;
		Ok(dispatch_buffer)
	}

	/// Flush the accumulated multi-row upsert batches, draining both. Dirs go before files, but the
	/// order is immaterial: `items.parent` has no self-FK, and each `files`/`dirs` row derives its
	/// own `items.id` independently. A failure maps to a one-element error vec so the chunk caller
	/// rolls back.
	fn flush_synthetic_batches(
		&mut self,
		files: &mut Vec<CacheableFile<'static>>,
		dirs: &mut Vec<CacheableDir<'static>>,
	) -> Result<(), Vec<CacheError>> {
		if !dirs.is_empty() {
			self.upsert_dirs(dirs.drain(..))
				.map_err(|e| vec![CacheError::db(e, "bulk upsert synthetic dirs".to_string())])?;
		}
		if !files.is_empty() {
			self.upsert_files(files.drain(..))
				.map_err(|e| vec![CacheError::db(e, "bulk upsert synthetic files".to_string())])?;
		}
		Ok(())
	}

	/// Apply the freshly-fetched heads of the tracked file roots, in one transaction, dispatching
	/// post-commit like every other apply. A LIVE head is applied as a `Changed` — unconditionally,
	/// with no fingerprint comparison: a resync is rare and re-notifying a handful of tracked files
	/// is far cheaper than a diff pass for each. A TRASHED head is applied as the `Trashed` the
	/// socket path would have delivered had we been listening. `TrustedSynthetic`, because the
	/// fetch resolved the lineage the root is registered for, so membership holds by construction.
	fn apply_file_root_heads(&mut self, heads: Vec<RemoteFile>) -> Result<(), Box<CacheError>> {
		if heads.is_empty() {
			return Ok(());
		}
		let db_err = |e: rusqlite::Error, what: &str| Box::new(CacheError::db(e, what.to_string()));
		// A TRASHED head is the removal a `fileTrash` already is — the trash just happened while we
		// were not listening. Its parent is the trash, so `CacheableFile::try_from` would reject it
		// (`ParentNotUuid`) and the head would be DROPPED into the error bucket, leaving the engine
		// (and search) serving the live pre-trash row until someone browses its parent. Feed the
		// socket path's own event instead — `new_uuid: None`, because the head IS the lineage's
		// current state, not a superseding edit — and let the shared apply/dispatch do the rest:
		// the rows go, the registration stays (a trash is restorable, and a later restored head
		// comes back through the `Changed` arm below), the root's owners are told.
		let (trashed, live): (Vec<RemoteFile>, Vec<RemoteFile>) =
			heads.into_iter().partition(|head| head.parent.is_trash());
		let mut errors = Vec::new();
		// A head is one file of a file sync root, not a listing of a directory the engine reads.
		let (_, files) = convert_listing(Vec::new(), live, &mut errors, &mut Vec::new());
		if !errors.is_empty() {
			self.surface_errors(errors);
		}
		if files.is_empty() && trashed.is_empty() {
			return Ok(());
		}
		self.db
			.execute_batch("BEGIN")
			.map_err(|e| db_err(e, "begin file-root refresh"))?;
		// Rolls the open transaction back, durably flags a resync, and PROPAGATES: returning `Ok`
		// here would let a caller's watermark commit atomically clear the flag this failure just
		// set, erasing the retry. The mark stays as a belt for callers that never reach a commit.
		macro_rules! abort_refresh {
			($err:expr) => {{
				let _ = self.db.execute_batch("ROLLBACK");
				self.mark_needs_resync_surfacing_errors();
				return Err($err);
			}};
		}
		// Resolve each lineage's CACHED uuids first: a uuid re-minted while we were not listening
		// (an edit on a versioning-disabled account) leaves the cache holding the lineage under
		// one or more PREDECESSOR uuids. Applied keyed only on the head's uuid, a live head would
		// insert a duplicate row next to the stale one, and a trashed head's delete would no-op
		// past it — the trashed lineage kept being served as live. Mirror the socket path:
		// supersede predecessors into the live head's uuid before applying it, and trash every
		// cached predecessor alongside a trashed head.
		let mut events: Vec<CacheEventType> = Vec::new();
		for head in trashed {
			let mut uuids = match self.uuids_of_stable(head.stable_uuid) {
				Ok(uuids) => uuids,
				Err(e) => abort_refresh!(db_err(e, "resolving a trashed head's cached rows")),
			};
			if !uuids.contains(&head.uuid) {
				uuids.push(head.uuid);
			}
			for uuid in uuids {
				events.push(CacheEventType::File(FileEvent::Trashed {
					uuid,
					stable_uuid: head.stable_uuid,
					new_uuid: None,
				}));
			}
		}
		for file in files {
			let cached = match self.uuids_of_stable(file.stable_uuid) {
				Ok(cached) => cached,
				Err(e) => abort_refresh!(db_err(e, "resolving a live head's cached rows")),
			};
			for stale in cached
				.into_iter()
				.filter(|cached_uuid| *cached_uuid != file.uuid)
			{
				if let Err(e) = self.supersede_file_uuid(stale, file.uuid) {
					abort_refresh!(db_err(e, "superseding a tracked lineage's predecessor row"));
				}
			}
			events.push(CacheEventType::File(FileEvent::Changed(file)));
		}
		let mut dispatch_buffer: Vec<DispatchEntry> = Vec::new();
		for event in events {
			let event = CacheEvent { id: None, event };
			let event_for_dispatch = Arc::new(event.clone());
			// Cheap for the `Changed` heads (no pre-snapshot target → no query); the `Trashed` ones
			// need it to reach the dir root the file is being removed from.
			let pre = self.pre_snapshot(&event.event);
			if let Err(mut errors) = self.apply_event(event.event, EventTrust::TrustedSynthetic) {
				let first = errors.pop();
				self.surface_errors(errors);
				match first {
					Some(first) => abort_refresh!(Box::new(first)),
					// `apply_event` never errors with an empty vec; guard anyway.
					None => abort_refresh!(db_err(
						rusqlite::Error::InvalidQuery,
						"file-root head apply failed without a cause"
					)),
				}
			}
			let owners = self.resolve_dispatch_owners(&event_for_dispatch, pre);
			if !owners.is_empty() {
				dispatch_buffer.push((event_for_dispatch, owners));
			}
		}
		self.db.execute_batch("COMMIT").map_err(|e| {
			let _ = self.db.execute_batch("ROLLBACK");
			db_err(e, "commit file-root refresh")
		})?;
		self.dispatch_batch(dispatch_buffer);
		Ok(())
	}

	/// One `get_file_by_stable_uuid` per tracked lineage — a file root has no subtree to list, its
	/// whole state IS the head record. Three outcomes:
	///
	/// - `Ok` → the head, applied by [`apply_file_root_heads`](Self::apply_file_root_heads);
	/// - a definitive NOT-FOUND (`file_not_found`; verified live against `v3/file/stable` for both
	///   a permanently-deleted lineage and one that never existed) → the lineage is gone for good,
	///   so it is reaped, mirroring what `deleted_roots` does for a dir root. A TRASHED lineage is
	///   NOT this case: the endpoint still returns its head;
	/// - anything else → logged, SKIPPED, and counted TRANSIENT: the caller keeps `needs_resync`
	///   set (the watermark still advances, so the gap-check never wedges on it) and the
	///   drain-paced retry re-fetches the lineage instead of silently dropping whatever
	///   offline-window change it carried.
	async fn fetch_file_root_heads(
		client: &Arc<Client>,
		file_roots: &[StableUuid],
	) -> FileRootHeads {
		// The fetches are independent single-record requests and nothing here touches state, so
		// they run concurrently — serially, a large working set would pay one full round trip per
		// lineage (and at the locked call site, hold the drive lock for all of them). The cap is
		// the same one the other small-metadata fan-out uses (`dir_upload`); completion order is
		// irrelevant, the heads are applied as a batch afterwards.
		let mut fetched = FileRootHeads {
			heads: Vec::with_capacity(file_roots.len()),
			deleted: Vec::new(),
			transient: Vec::new(),
		};
		let mut results =
			futures::stream::iter(file_roots.iter().map(|stable| async move {
				(*stable, client.get_file_by_stable_uuid(*stable).await)
			}))
			.buffer_unordered(crate::consts::MAX_SMALL_PARALLEL_REQUESTS);
		while let Some((stable, result)) = results.next().await {
			match result {
				Ok(file) => fetched.heads.push(file),
				Err(e) if matches!(e.kind(), ErrorKind::FileNotFound) => {
					tracing::warn!("resync: file root {stable} no longer exists ({e}); reaping it");
					fetched.deleted.push(stable);
				}
				Err(e) => {
					tracing::debug!("resync: skipping file root {stable} (fetch failed: {e})");
					fetched.transient.push(stable);
				}
			}
		}
		fetched
	}

	/// Reap the lineages the server reported definitively GONE: delete their cached rows and
	/// dispatch a `Removed` for each, so a registration's owner learns the file is not coming back
	/// (on the mobile bridge that is the forget path, which fires the replica's tombstone).
	///
	/// The REGISTRATION is deliberately left in place — it belongs to whoever holds the handle, and
	/// dropping it here would race their own bookkeeping; they retire it once the removal lands.
	/// Re-reaping is therefore possible and harmless: with the rows already gone there is nothing
	/// left to delete or dispatch.
	///
	/// The rows deleted here are the ENGINE's own — cached remote metadata; this schema holds no
	/// local bytes and no pending-upload state, so there is nothing here to guard. An owner that
	/// DOES hold local data must guard the dispatched `Removed` itself before discarding
	/// anything: an un-uploaded local edit outranks the server's not-found. The mobile bridge's
	/// `forget_item` is that guard, pinned by
	/// `db_tests::test_a_not_found_refresh_keeps_an_unuploaded_edit`.
	fn reap_deleted_file_roots(&mut self, gone: Vec<StableUuid>) {
		let mut dispatch_buffer: Vec<DispatchEntry> = Vec::new();
		for stable in gone {
			let cached = match self.uuids_of_stable(stable) {
				Ok(cached) => cached,
				Err(e) => {
					self.surface_errors(db_err_vec(
						e,
						format!("resolving deleted file root {stable}"),
					));
					continue;
				}
			};
			for uuid in cached {
				let event = Arc::new(CacheEvent {
					id: None,
					event: CacheEventType::File(FileEvent::Removed(uuid)),
				});
				// The lineage id the dispatch resolves the file root by lives on the row, so the
				// snapshot has to be taken before the delete — exactly as the drain does.
				let pre = self.pre_snapshot(&event.event);
				if let Err(e) = self.delete_items(once(uuid)) {
					self.surface_errors(db_err_vec(
						e,
						format!("reaping deleted file root {stable}"),
					));
					continue;
				}
				let owners = self.resolve_dispatch_owners(&event, pre);
				if !owners.is_empty() {
					dispatch_buffer.push((event, owners));
				}
			}
		}
		self.dispatch_batch(dispatch_buffer);
	}

	/// Run the write-locked resync, surfacing any error to the main thread, then give back the page
	/// cache it filled.
	///
	/// A resync diffs the whole listing against the DB, which pages every row it compares through
	/// this connection's cache and leaves it at its ceiling (see `PAGE_CACHE_KIB`), where it would
	/// otherwise stay for the life of the worker. The drains between resyncs touch a few pages each
	/// and read them back from the OS page cache, so the cost is a cold first drain.
	///
	/// The release reaches this connection's cache only: the bundled SQLite gives every connection
	/// a page cache of its own (it is built without `SQLITE_ENABLE_MEMORY_MANAGEMENT`), so the
	/// search and snapshot readers, and a sync engine's baseline, keep theirs. Only clean pages are
	/// dropped.
	async fn run_resync_surfacing_errors(&mut self) {
		if let Err(e) = self.run_resync().await {
			self.surface_one(e);
		}
		if let Err(e) = self.db.release_memory() {
			tracing::warn!("cache: could not give back the page cache a resync filled: {e}");
		}
	}

	/// Folds one head-fetch round into the per-lineage failure ledger and answers whether the
	/// round counts as TRANSIENT (keep `needs_resync` set / the retry armed). Successes and
	/// definitive not-founds clear their lineage. A lineage failing past the cap is QUARANTINED
	/// — logged once, and no longer allowed to hold the flag hostage: `needs_resync` re-runs a
	/// FULL every-head pass on every drain, so one persistently erroring lineage (a 5xx, a
	/// deserialization failure) would otherwise wedge the engine in an endless resync loop. A
	/// later successful fetch, or re-registering the lineage, lifts the quarantine.
	fn note_head_fetch_round(
		&mut self,
		ok: &[RemoteFile],
		deleted: &[StableUuid],
		transient: &[StableUuid],
	) -> bool {
		for file in ok {
			self.head_fetch_failures.remove(&file.stable_uuid);
		}
		for stable in deleted {
			self.head_fetch_failures.remove(stable);
		}
		let mut any_transient = false;
		for stable in transient {
			let count = self.head_fetch_failures.entry(*stable).or_insert(0);
			*count += 1;
			if *count <= MAX_HEAD_FETCH_TRANSIENT_RETRIES {
				any_transient = true;
			} else if *count == MAX_HEAD_FETCH_TRANSIENT_RETRIES + 1 {
				tracing::warn!(
					"file root {stable} failed {count} consecutive head fetches; quarantining \
					 it from the resync-retry loop until a fetch succeeds"
				);
			}
		}
		any_transient
	}

	/// Record the durable `needs_resync` flag; if even that write fails, surface it best-effort (the
	/// next session's startup gap-check is the backstop). The bare `if let Err(e) = mark_needs_resync()
	/// { surface_errors(vec![*e]) }` shape recurs across the drain/resync paths; this names it.
	fn mark_needs_resync_surfacing_errors(&self) {
		if let Err(e) = self.mark_needs_resync() {
			self.surface_one(e);
		}
	}

	/// Abandon the in-flight (non-converged) resync attempt cleanly: drop its stage, durably flag
	/// `needs_resync`, tell progress consumers the attempt finished without converging, and — only when `arm_retry`
	/// — schedule a self-retry so a quiet account re-attempts. No lock is held and nothing is
	/// committed at any caller, so this drops no work. `arm_retry` is `false` where the worker is
	/// shutting down, so a timer would never fire, and where the caller decides the retry itself
	/// (see [`Self::abort_resync_stage_failed`]); it leaves `resync_retry` untouched then.
	fn abort_resync_unconverged(&mut self, arm_retry: bool) {
		self.discard_resync_stage();
		self.mark_needs_resync_surfacing_errors();
		Self::send_resync_progress(
			&self.msg_sender,
			ResyncProgress::Finished { converged: false },
		);
		if arm_retry {
			self.arm_resync_retry();
		}
	}

	/// Abandon a resync whose stage write failed with `error`, which the caller surfaces. The DB
	/// failed, not the listing, so nothing is committed and the next attempt lists again: after
	/// [`RESYNC_RETRY_INTERVAL`], unless the database's storage is full
	/// ([`CacheError::ResyncStorageFull`]). Staging the same listing then needs the same room, so
	/// no timer is armed and one already armed is cleared: the retry is left to the next resync
	/// trigger, as for a root refused for memory (see [`ResyncRetry::NextTrigger`]). Either way the
	/// stage is dropped here (each batch's write is one transaction, so a failed one left none of
	/// its rows), and the next attempt resets it before it lists.
	///
	/// The next trigger finds the attempt only through the durable `needs_resync` flag, which a
	/// resync the gap-check started never had set. Marking it is a write into the same full
	/// storage, so when the flag cannot be read back as set the timer is armed anyway: it is then
	/// the only retry left.
	fn abort_resync_stage_failed(&mut self, error: Box<CacheError>) -> Result<(), Box<CacheError>> {
		let storage_full = matches!(*error, CacheError::ResyncStorageFull(_));
		self.abort_resync_unconverged(false);
		if storage_full && matches!(self.needs_resync(), Ok(true)) {
			tracing::warn!(
				"resync: staging the listing failed ({error}); waiting for the next trigger"
			);
			self.resync_retry = None;
		} else {
			tracing::warn!(
				"resync: staging the listing failed ({error}); retrying in {RESYNC_RETRY_INTERVAL:?}"
			);
			self.arm_resync_retry();
		}
		Err(error)
	}

	/// Drop the resync's stage once the resync it served is over, however it ended: a whole drive's
	/// listing in DB pages, which the next resync's reset would only empty, leaving its pages on the
	/// freelist. Not fatal: the next open drops it too.
	fn discard_resync_stage(&self) {
		if let Err(e) = self.drop_resync_stage() {
			tracing::warn!("resync: could not drop the staged listing (non-fatal): {e}");
		}
	}

	/// Arm a one-shot resync re-attempt after [`RESYNC_RETRY_INTERVAL`].
	fn arm_resync_retry(&mut self) {
		self.resync_retry = Some(TimerInstant::now() + RESYNC_RETRY_INTERVAL);
	}

	/// Schedule a resync re-attempt iff this attempt did NOT converge, else clear any pending one. A
	/// non-converged attempt must self-arm: on a QUIET account (no events to trigger the next drain) a
	/// pending resync would otherwise sit until some unrelated event — e.g. a freshly added root
	/// staying unpopulated indefinitely.
	fn schedule_retry_if_unconverged(&mut self, converged: bool) {
		if converged {
			self.resync_retry = None;
		} else {
			tracing::debug!("resync: not converged; retrying in {RESYNC_RETRY_INTERVAL:?}");
			self.arm_resync_retry();
		}
	}

	/// Process `first` plus every control message already queued behind it, then converge the new
	/// sync roots the burst added AT MOST ONCE — so a multi-root startup (N `add_sync_root` calls in
	/// quick succession) converges with a single listing pass instead of N, and with none at all when
	/// this cache already holds every new root whole and the drive has not moved (see
	/// [`converge_listed_roots`](Self::converge_listed_roots)).
	/// Returns how the burst ended: on a `Shutdown` (or a `Yield`) the caller drains and exits, and
	/// messages queued behind it are intentionally not processed, nor are the new roots converged.
	async fn process_control_burst(&mut self, first: CacheControlMessage) -> BurstEnd {
		let mut new_dir_roots: Vec<Uuid> = Vec::new();
		let mut new_file_roots: Vec<StableUuid> = Vec::new();
		let mut message = Some(first);
		while let Some(msg) = message {
			match msg {
				CacheControlMessage::Shutdown => return BurstEnd::Shutdown,
				// The next owner validates and converges a root this burst added, as it is new there.
				#[cfg(any(test, all(target_family = "wasm", target_os = "unknown")))]
				CacheControlMessage::Yield => return BurstEnd::Yield,
				// Answered by the owner around the state, which holds the DB open.
				#[cfg(any(test, all(target_family = "wasm", target_os = "unknown")))]
				CacheControlMessage::Purge { ack } => {
					let _ = ack.send(Err(crate::Error::custom(
						ErrorKind::Internal,
						"the cache state cannot purge the database it holds open",
					)));
				}
				CacheControlMessage::AddSyncRoot {
					key,
					registration_id,
					listener,
					ack,
				} => match key {
					RootKey::Dir(uuid) => {
						if self
							.handle_add_sync_root(uuid, registration_id, listener, ack)
							.await
						{
							new_dir_roots.push(uuid);
						}
					}
					RootKey::File(stable) => {
						if self.handle_add_file_sync_root(stable, registration_id, listener, ack) {
							new_file_roots.push(stable);
						}
					}
				},
				CacheControlMessage::RemoveRegistration {
					key,
					registration_id,
					evict,
					ack,
				} => {
					self.handle_remove_registration(key, registration_id, evict, ack)
						.await;
				}
			}
			message = self.control_receiver.try_recv();
		}
		// A root removed again in the same burst needs no listing: a cache owner tab registers one
		// only to evict it (see `cache::tabs`).
		new_dir_roots.retain(|uuid| self.sync_roots.contains_key(uuid));
		new_file_roots.retain(|stable| self.file_roots.contains_key(stable));
		if !new_dir_roots.is_empty() && !self.converge_listed_roots(&new_dir_roots).await {
			// Durably schedule the convergence FIRST: the adds were already acked Ok, and a
			// transient resync failure returns Ok after only a log — without the flag the new
			// root(s) would silently stay unpopulated for the session (live events for them are
			// membership-gated out while the watermark keeps advancing, so no hole ever re-flags).
			// A fully successful resync clears the flag atomically in the watermark commit.
			self.mark_needs_resync_surfacing_errors();
			// Resync ALL roots so the new root(s) are populated AND the watermark stays accurate for
			// every root. Resyncing only the new roots could advance the watermark past a pending gap
			// in an existing root and clear `needs_resync`, masking it. Redundant listings of
			// already-current roots are accepted. (The full pass also covers `new_file_roots`, so no
			// separate populate.)
			tracing::debug!("sync root(s) added; resyncing to populate");
			self.run_resync_surfacing_errors().await;
		} else if !new_file_roots.is_empty() {
			self.populate_new_file_roots(new_file_roots).await;
		}
		BurstEnd::Continue
	}

	/// Close the DB and give back what a [`CacheControlMessage::Yield`] hands over: every
	/// registration with its listener, and the channel ends. A receiver the state closed already
	/// comes back as a closed stand-in, which reads the same.
	#[cfg(any(test, all(target_family = "wasm", target_os = "unknown")))]
	fn into_yielded(self) -> Yielded {
		let Self {
			event_receiver,
			control_receiver,
			msg_sender,
			sync_roots,
			file_roots,
			read_tasks,
			catch_ups,
			stop,
			resync_applying,
			reach,
			..
		} = self;
		let registrations = sync_roots
			.into_iter()
			.map(|(uuid, regs)| (RootKey::Dir(uuid), regs))
			.chain(
				file_roots
					.into_iter()
					.map(|(stable, regs)| (RootKey::File(stable), regs)),
			)
			.flat_map(|(key, regs)| {
				regs.into_iter()
					.map(move |(registration_id, listener)| YieldedRegistration {
						key,
						registration_id,
						listener,
					})
			})
			.collect();
		let channels = YieldedChannels {
			control: control_receiver.into_inner(),
			events: event_receiver,
			read_tasks: read_tasks.unwrap_or_else(|| tokio::sync::mpsc::unbounded_channel().1),
			catch_ups: catch_ups.unwrap_or_else(|| tokio::sync::mpsc::unbounded_channel().1),
			stop: stop.unwrap_or_else(|| tokio::sync::watch::channel(true).1),
			status: msg_sender,
			resync_applying,
			reach,
		};
		Yielded {
			channels,
			registrations,
		}
	}

	/// Converge a burst's new dir `roots` without listing them, when [`listings_current`] says this
	/// cache already holds every one whole as the drive stands now. Returns `false` when they still
	/// need the relist, which the caller then runs as it always did.
	///
	/// The remote drive id is read here, after the adds, so a converged answer means what one after
	/// a relist means: the cache held each subtree as the server had it at a moment after the root
	/// was added. A change after that read arrives on the live socket, or — when the socket has not
	/// subscribed yet — is caught by the startup gap-check, which still runs then. Announced with the
	/// same `Started` / `Finished { converged: true }` pair as a relist, minus `Listing` and
	/// `Applying`, so a caller waiting for the root to converge is not left waiting.
	///
	/// [`listings_current`]: Self::listings_current
	async fn converge_listed_roots(&mut self, roots: &[Uuid]) -> bool {
		let current = |state: &Self, remote_drive_id| {
			state
				.listings_current(roots, remote_drive_id)
				.unwrap_or_else(|e| {
					state.surface_one(e);
					false
				})
		};
		// The local evidence first, so a root that relists anyway costs no request.
		if !current(self, None) {
			return false;
		}
		// Unit-test construction has no client to ask, so the local evidence decides, as in
		// `run_gap_check`.
		if let Some(deps) = self.resync.clone() {
			let since = self.reach.mark();
			let remote = match deps.client.get_last_event_ids().await {
				Ok(ids) => {
					self.reach.reached();
					ids.drive
				}
				Err(e) => {
					tracing::debug!(
						"sync root(s) added; could not read the remote drive id ({e}), relisting"
					);
					self.reach.failed(since, e);
					return false;
				}
			};
			if !current(self, Some(remote)) {
				return false;
			}
		}
		// A root that cannot be recorded converged relists instead, which records it.
		if let Err(e) = self.add_converged_roots(roots) {
			self.surface_one(e);
			return false;
		}
		tracing::debug!(
			"sync root(s) {roots:?} added; already held whole at the remote drive id, no relist"
		);
		Self::send_resync_progress(
			&self.msg_sender,
			ResyncProgress::Started {
				roots: roots.to_vec(),
			},
		);
		Self::send_resync_progress(
			&self.msg_sender,
			ResyncProgress::Finished { converged: true },
		);
		true
	}

	/// Whether this cache holds the whole subtree of every one of `roots` as the drive stands at
	/// `remote_drive_id`: it holds them at its watermark (see
	/// [`holds_listings_of`](Self::holds_listings_of)), and the remote has not moved past that
	/// watermark ([`should_resync_for_remote`](Self::should_resync_for_remote)). `None` asks the
	/// local evidence alone.
	fn listings_current(
		&self,
		roots: &[Uuid],
		remote_drive_id: Option<u64>,
	) -> Result<bool, Box<CacheError>> {
		if !self.holds_listings_of(roots)? {
			return Ok(false);
		}
		match remote_drive_id {
			Some(remote) => Ok(!self.should_resync_for_remote(remote)?),
			None => Ok(true),
		}
	}

	/// Populate ONLY a burst's newly-tracked file lineages: one head fetch per NEW lineage,
	/// applied exactly like a resync's heads. Running the full `run_resync` here fetched the head
	/// of EVERY registered file root, making each registration burst cost O(N) requests — with a
	/// ~1000-file materialised working set, every thumbnail- or download-driven add re-fetched all
	/// ~1000 heads through the shared rate budget, back-to-back for as long as the user browsed. A
	/// file lineage's whole state is its single head record, so fetching just the new ones
	/// populates them without touching anything else — and the watermark is deliberately left
	/// alone: nothing here reconciles a gap, so nothing may advance past one. Gap-heal and shed
	/// resyncs still take the full every-root pass via `run_resync`.
	async fn populate_new_file_roots(&mut self, new_file_roots: Vec<StableUuid>) {
		let Some(deps) = self.resync.clone() else {
			tracing::warn!(
				"file-root populate requested but client/runtime deps are absent (test construction?); skipping"
			);
			return;
		};
		// The burst snapshot can outlive the registrations it named: a same-burst remove (or an
		// eviction racing the burst) must not have its head re-fetched and re-upserted through
		// the TrustedSynthetic membership bypass.
		let new_file_roots: Vec<StableUuid> = new_file_roots
			.into_iter()
			.filter(|stable| self.file_roots.contains_key(stable))
			.collect();
		if new_file_roots.is_empty() {
			return;
		}
		// A durable resync is already pending: run the FULL pass instead — it heals the flagged
		// gap AND populates the adds in one go, while a targeted populate that cleared the flag
		// afterwards would mask the gap.
		match self.needs_resync() {
			Ok(true) => {
				tracing::debug!(
					"file root(s) added with a resync already pending; running the full pass"
				);
				self.run_resync_surfacing_errors().await;
				return;
			}
			Ok(false) => {}
			// FAIL OPEN like the gap-check: an unreadable flag must not let the success path
			// below clear a durable request it never observed.
			Err(e) => {
				self.surface_one(e);
				self.run_resync_surfacing_errors().await;
				return;
			}
		}
		// Durably cover the populate FIRST, exactly like the full pass: the adds were already
		// acked Ok, so a crash or transient failure below must leave a flag that re-drives the
		// work — without it the new lineages would silently stay unpopulated for the session.
		self.mark_needs_resync_surfacing_errors();
		tracing::debug!(
			"file root(s) added; fetching {} new head(s)",
			new_file_roots.len()
		);
		let heads = Self::fetch_file_root_heads(&deps.client, &new_file_roots).await;
		let any_transient =
			self.note_head_fetch_round(&heads.heads, &heads.deleted, &heads.transient);
		self.reap_deleted_file_roots(heads.deleted);
		let applied = match self.apply_file_root_heads(heads.heads) {
			Ok(()) => true,
			Err(e) => {
				self.surface_one(e);
				false
			}
		};
		if applied && !any_transient {
			// The worker is single-threaded: nothing between the cover mark above and here can
			// have flagged a real gap, so clearing only un-does that mark.
			if let Err(e) = self.clear_needs_resync() {
				self.surface_one(e);
			}
		} else {
			// Leave the flag set — the drain-paced `maybe_run_resync` (or the retry timer on a
			// quiet account) re-runs the full pass, which re-fetches these lineages too.
			self.arm_resync_retry();
		}
	}

	/// Handle `AddSyncRoot`: register `(registration_id, listener)` for `uuid`, validating the
	/// uuid first when it is not already an active sync root. Returns whether `uuid` is NEWLY active
	/// (the caller converges the burst's new roots once).
	///
	/// VALIDATION: a subdir `uuid` is checked with `get_dir` BEFORE it is inserted, so a bad key
	/// can never enter `sync_roots` and make every later resync's `get_dir` fail (which would
	/// re-trigger a resync on each event: a tight loop). A DEFINITIVE not-found, or a dir the server
	/// reports in the trash (a live `folderTrash` drops a root the same way), rejects with
	/// [`CacheError::InvalidSyncRoot`] and ALSO wipes any stale subtree a prior session cached under
	/// the uuid — re-adding after a restart is the only path that learns about an offline deletion,
	/// and without the wipe those rows would be stranded forever (membership-gated out of live
	/// events, anchored by no resync diff). Any other validation failure (network/server) rejects
	/// with [`CacheError::SyncRootUnavailable`]; the app retries the same uuid. The account root
	/// needs no check — it always exists and resyncs via `client.root()`, not `get_dir`. (The
	/// validating `get_dir` is then repeated by `run_resync`'s listing; the extra round-trip is
	/// accepted since `AddSyncRoot` is rare.) An ALREADY-ACTIVE uuid skips validation and the resync —
	/// its existence is established and its subtree is already converged; the new listener simply
	/// joins the root's registrations. A COVERED uuid (cached, with its ancestry reaching an active
	/// root) likewise skips both — see the fast path comment in the body.
	async fn handle_add_sync_root(
		&mut self,
		uuid: Uuid,
		registration_id: u64,
		listener: RootListener,
		ack: AddSyncRootAck,
	) -> bool {
		if let Some(registrations) = self.sync_roots.get_mut(&uuid) {
			tracing::debug!("AddSyncRoot {uuid}: already active; joining its registrations");
			registrations.push((registration_id, listener));
			let _ = ack.send(Ok(()));
			return false;
		}
		// Covered-add fast path: a uuid whose CACHED ancestry reaches a currently-active sync
		// root needs neither validation nor a convergence resync. Coverage means the subtree's
		// events were flowing the whole time, so cached existence IS event-stream truth (a
		// server-side deletion would have arrived as an event and removed the rows), and any gap
		// is already durably flagged — the scheduled resync lists ALL roots including this one,
		// so skipping the immediate resync masks nothing. An uncached uuid has no ancestry rows
		// and falls through; a DB error here also just falls through to the (always-correct)
		// validate-and-converge slow path.
		if uuid != self.root_uuid
			&& matches!(self.in_any_sync_root(uuid, &self.sync_roots), Ok(true))
		{
			tracing::debug!(
				"AddSyncRoot {uuid}: covered by an active sync root; registering directly"
			);
			self.sync_roots
				.insert(uuid, vec![(registration_id, listener)]);
			// No convergence runs for it, so it is as converged as the root covering it, and
			// recorded so before the ack lets a sync pass ask.
			if let Err(e) = self
				.ancestors_of(uuid)
				.map_err(|e| {
					Box::new(CacheError::db(
						e,
						format!("reading the ancestry of covered sync root {uuid}"),
					))
				})
				.and_then(|ancestry| self.inherit_convergence(uuid, &ancestry))
			{
				self.surface_one(e);
			}
			let _ = ack.send(Ok(()));
			return false;
		}
		if uuid != self.root_uuid
			&& let Some(deps) = self.resync.clone()
		{
			// The server answers for a trashed dir, with the trash as its parent. A live
			// `folderTrash` removes a root exactly like a delete does, so a trashed root is gone too.
			let gone = match deps.client.get_dir(uuid).await {
				Ok(dir) if dir.parent.is_trash() => {
					Some("the directory is in the trash".to_owned())
				}
				Ok(_) => None,
				Err(e)
					if matches!(
						e.kind(),
						ErrorKind::FolderNotFound | ErrorKind::FileNotFound
					) =>
				{
					Some(e.to_string())
				}
				Err(e) => {
					tracing::warn!(
						"AddSyncRoot {uuid}: validation failed transiently ({e}); rejecting"
					);
					let error = CacheError::sync_root_unavailable(uuid, e);
					let _ = ack.send(Err(Box::new(error)));
					return false;
				}
			};
			if let Some(message) = gone {
				tracing::warn!("AddSyncRoot {uuid}: directory is gone ({message}); rejecting");
				// Definitively gone: wipe the stale cached subtree from any prior session
				// (the cascade trigger recurses). The cascade also wipes any still-registered
				// NESTED root, so snapshot + drop + notify those first, exactly like the socket
				// `DirEvent::Removed` arm. A delete of an uncached uuid is an idempotent no-op.
				// The wipe may take rows of a listed root nested under `uuid`, so the record goes
				// first; if even that fails, the wipe waits for the next add.
				let dead_roots = self.sync_roots_deleted_by(uuid);
				match self
					.forget_listed_roots()
					.map(|()| self.delete_items(once(uuid)))
				{
					Ok(Ok(())) => self.handle_deleted_sync_roots(dead_roots),
					Ok(Err(del_e)) => self.surface_errors(db_err_vec(
						del_e,
						format!("wiping the stale subtree of deleted sync root {uuid}"),
					)),
					Err(e) => self.surface_one(e),
				}
				let error = CacheError::invalid_sync_root(uuid, message);
				let _ = ack.send(Err(Box::new(error)));
				return false;
			}
		}
		// The get_dir validation above is the only network await between control-message receipt
		// and the ack; logging its successful side too keeps the registration path gap-free for
		// stall post-mortems.
		tracing::debug!("AddSyncRoot {uuid}: validated; registering as a new sync root");
		self.sync_roots
			.insert(uuid, vec![(registration_id, listener)]);
		let _ = ack.send(Ok(()));
		true
	}

	/// Handle `AddSyncRoot` for a FILE root: register `(registration_id, listener)` for the
	/// lineage's whole-life id. Returns whether the lineage is NEWLY tracked (the caller runs the
	/// convergence resync once per control burst).
	///
	/// NO separate validation round trip, unlike the dir path: the only existence check for a
	/// stable id IS `get_file_by_stable_uuid`, which the convergence resync issues anyway — so a
	/// dead lineage surfaces there (logged, the row left uncached) instead of costing every
	/// registration an extra request. Registration therefore always acks `Ok`.
	fn handle_add_file_sync_root(
		&mut self,
		stable_uuid: StableUuid,
		registration_id: u64,
		listener: RootListener,
		ack: AddSyncRootAck,
	) -> bool {
		let newly_tracked = match self.file_roots.get_mut(&stable_uuid) {
			Some(registrations) => {
				registrations.push((registration_id, listener));
				false
			}
			None => {
				self.file_roots
					.insert(stable_uuid, vec![(registration_id, listener)]);
				// A fresh registration is fresh interest: lift any quarantine so the populate
				// gets its full retry budget.
				self.head_fetch_failures.remove(&stable_uuid);
				true
			}
		};
		let _ = ack.send(Ok(()));
		newly_tracked
	}

	/// Handle `RemoveRegistration`: drop one `(key, registration_id)` registration and, when the
	/// ack is absent (the fire-and-forget Drop path), surface any eviction error to the status
	/// callback instead.
	async fn handle_remove_registration(
		&mut self,
		key: RootKey,
		registration_id: u64,
		evict: bool,
		ack: Option<RemoveRegistrationAck>,
	) {
		let result = match key {
			RootKey::Dir(uuid) => self.remove_registration(uuid, registration_id, evict).await,
			RootKey::File(stable) => self.remove_file_registration(stable, registration_id, evict),
		};
		match (ack, result) {
			(Some(ack), result) => {
				let _ = ack.send(result);
			}
			(None, Err(e)) => self.surface_one(e),
			(None, Ok(_)) => {}
		}
	}

	/// Drop one `(uuid, registration_id)` registration. The uuid stays an active sync root while
	/// other registrations remain — `evict` is then SKIPPED too (deleting the subtree out from under a
	/// still-active root would fight the membership gate). Removing the last registration stops
	/// syncing `uuid`, and with `evict` also deletes its cached subtree. An unknown uuid/registration
	/// (e.g. the root was already dropped server-side) is a harmless no-op — a stale handle's Drop
	/// must never error. Returns `Ok(true)` iff the subtree was evicted.
	async fn remove_registration(
		&mut self,
		uuid: Uuid,
		registration_id: u64,
		evict: bool,
	) -> Result<bool, Box<CacheError>> {
		let Some(registrations) = self.sync_roots.get_mut(&uuid) else {
			tracing::debug!("RemoveRegistration: {uuid} is not an active sync root; ignoring");
			return Ok(false);
		};
		let before = registrations.len();
		registrations.retain(|(id, _)| *id != registration_id);
		if registrations.len() == before {
			tracing::debug!(
				"RemoveRegistration: registration {registration_id} not found for sync root {uuid}; ignoring"
			);
			return Ok(false);
		}
		if !registrations.is_empty() {
			return Ok(false);
		}
		self.sync_roots.remove(&uuid);
		// Nothing keeps its rows current from here, and a later add converges it again.
		self.drop_converged_roots(&[uuid])?;
		if !evict {
			return Ok(false);
		}
		self.evict_removed_root(uuid).await?;
		Ok(true)
	}

	/// Drop one `(stable_uuid, registration_id)` FILE-root registration. Mirrors
	/// [`remove_registration`](Self::remove_registration): the lineage stays tracked while other
	/// registrations remain (and `evict` is then skipped), and an unknown key is a harmless no-op.
	/// Returns `Ok(true)` iff the cached row was evicted.
	///
	/// Eviction is SKIPPED when the file also sits inside an active dir root — deleting it would
	/// punch a hole in that root's cached subtree, which its own membership gate expects to be
	/// complete.
	fn remove_file_registration(
		&mut self,
		stable_uuid: StableUuid,
		registration_id: u64,
		evict: bool,
	) -> Result<bool, Box<CacheError>> {
		let Some(registrations) = self.file_roots.get_mut(&stable_uuid) else {
			tracing::debug!(
				"RemoveRegistration: {stable_uuid} is not an active file root; ignoring"
			);
			return Ok(false);
		};
		let before = registrations.len();
		registrations.retain(|(id, _)| *id != registration_id);
		if registrations.len() == before {
			tracing::debug!(
				"RemoveRegistration: registration {registration_id} not found for file root \
				 {stable_uuid}; ignoring"
			);
			return Ok(false);
		}
		if !registrations.is_empty() {
			return Ok(false);
		}
		self.file_roots.remove(&stable_uuid);
		// The failure ledger entry goes with the registration, or it leaks forever.
		self.head_fetch_failures.remove(&stable_uuid);
		if !evict {
			return Ok(false);
		}
		let db_err =
			|e: rusqlite::Error, context: &str| Box::new(CacheError::db(e, context.to_string()));
		let cached = self.uuids_of_stable(stable_uuid).map_err(|e| {
			db_err(
				e,
				&format!("resolving file root {stable_uuid} for eviction"),
			)
		})?;
		// A coverage lookup that FAILS must refuse the eviction, never wave it through: reading an
		// `Err` as "no dir root covers it" would delete a row a dir root's membership gate expects
		// to be there, on nothing but a transient DB error.
		let mut victims: Vec<Uuid> = Vec::new();
		for uuid in cached {
			let covered = self
				.in_any_sync_root(uuid, &self.sync_roots)
				.map_err(|e| db_err(e, &format!("checking dir-root coverage of {uuid}")))?;
			if !covered {
				victims.push(uuid);
			}
		}
		if victims.is_empty() {
			return Ok(false);
		}
		// A row no registered root covers can still sit under a listed root that is not registered
		// now, and the delete moves no watermark.
		self.forget_listed_roots()?;
		self.delete_items(victims.into_iter())
			.map_err(|e| db_err(e, &format!("evicting file root {stable_uuid}")))?;
		Ok(true)
	}

	/// Delete the cached subtree of a JUST-removed sync root (`uuid` must already be out of
	/// `sync_roots`), protecting any still-active nested root.
	async fn evict_removed_root(&mut self, uuid: Uuid) -> Result<(), Box<CacheError>> {
		let db_err =
			|e: rusqlite::Error, context: &str| Box::new(CacheError::db(e, context.to_string()));
		if uuid == self.root_uuid {
			// Evicting the account root = wipe every non-root item (the account-root node stays).
			self.delete_all_non_root()
				.map_err(|e| db_err(e, "evicting the account-root subtree"))?;
			// the flat `delete_all_non_root` also wiped any STILL-ACTIVE subdir sync
			// root's subtree (it cannot protect them — there is no per-root anchor for a flat delete). The
			// local map mutation is not an id event, so without an explicit resync those roots would stay
			// empty (their ancestry gone → the membership gate drops their live events, and dispatch
			// can't resolve them). Mark durably FIRST — exactly like the `DeleteAll` arm, whose wipe
			// creates the same ancestry-less state — so a transiently-failing re-convergence is
			// retried by a later drain instead of stranding the survivors empty; then re-converge.
			// Tracked FILE roots lose their rows to the same flat wipe, and a file root's row is
			// re-fetched only by a resync — so they count towards re-converging just as dir roots do.
			if !self.sync_roots.is_empty() || !self.file_roots.is_empty() {
				self.mark_needs_resync()?;
				self.run_resync_surfacing_errors().await;
			}
			return Ok(());
		}
		let protected: Vec<Uuid> = self.sync_roots.keys().copied().collect();
		self.evict_sync_root_subtree(uuid, &protected)
			.map_err(|e| db_err(e, &format!("evicting sync root {uuid}")))
	}

	/// The configured sync roots that a deletion of `deleted` removes: `deleted` itself if it
	/// is a sync root, plus any sync root NESTED under it (the `cascade_on_delete` trigger wipes the
	/// whole subtree). MUST be called BEFORE the delete, while the descendants' ancestry rows are still
	/// present. The account root is excluded from the nested scan — it can only be "deleted by" a removal
	/// of itself (the `== deleted` arm), never via an ancestor, and it is never removed server-side — so
	/// the common whole-account config issues no ancestry query here.
	fn sync_roots_deleted_by(&self, deleted: Uuid) -> Vec<Uuid> {
		self.sync_roots
			.keys()
			.copied()
			.filter(|&root| {
				root == deleted
					|| (root != self.root_uuid
						&& self
							.ancestors_of(root)
							.map(|ancestry| ancestry.contains(&deleted))
							.unwrap_or(false))
			})
			.collect()
	}

	/// Settle the listings in `per_root_raw` that a root in `deleted_roots` may hold, and return the
	/// rest along with whether any root was left for a retry. Right after a dir is trashed, the server
	/// can for a moment still answer for a dir under it as live, its listing included.
	///
	/// A root whose fresh parent is itself in `deleted_roots` is inside it: it moves over to
	/// `deleted_roots`, as a live `folderTrash` takes every root nested in the trashed dir, instead of
	/// staying registered with its rows stored again under a wiped ancestor. A root whose fresh parent
	/// is only CACHED under one is either such a live answer or was moved out, with a dir above it,
	/// while the cache did not hear it, and nothing fresh tells the two apart: it is neither dropped
	/// nor stored, and the retry reads it again once the dropped root is no longer registered. MUST be
	/// called BEFORE the delete erases that cached ancestry.
	fn take_roots_listed_inside(
		&self,
		per_root_raw: Vec<ListedRoot>,
		deleted_roots: &mut Vec<Uuid>,
	) -> Result<(Vec<ListedRoot>, bool), Box<CacheError>> {
		if deleted_roots.is_empty() {
			return Ok((per_root_raw, false));
		}
		let mut kept = Vec::with_capacity(per_root_raw.len());
		let mut deferred = false;
		for listing in per_root_raw {
			// The account root has no node and lies inside nothing.
			let Some(ParentUuid::Uuid(parent)) = listing.node.as_ref().map(|node| node.parent)
			else {
				kept.push(listing);
				continue;
			};
			let root = listing.root;
			if deleted_roots.contains(&parent) {
				tracing::warn!(
					"resync: sync root {root} lists inside sync root {parent}, which the server \
					 reported gone; dropping it"
				);
				deleted_roots.push(root);
			} else if self
				.ancestors_of(parent)
				.map_err(|e| {
					CacheError::db(e, format!("reading the ancestry of sync root {root}"))
				})?
				.iter()
				.any(|ancestor| deleted_roots.contains(ancestor))
			{
				tracing::debug!(
					"resync: sync root {root} lists under {parent}, cached inside a sync root the \
					 server reported gone; retrying it"
				);
				deferred = true;
			} else {
				kept.push(listing);
				continue;
			}
			// Neither dropped nor deferred roots are diffed: their staged listing goes.
			self.clear_resync_stage(root).map_err(|e| {
				CacheError::db(
					e,
					format!("dropping the staged listing of sync root {root}"),
				)
			})?;
		}
		Ok((kept, deferred))
	}

	/// Drop server-deleted sync roots from the active set and notify the app. After this the
	/// roots no longer gate membership or receive dispatch; the app must re-issue `add_sync_root` to
	/// resume syncing them (e.g. if the directory is restored from trash).
	fn handle_deleted_sync_roots(&mut self, deleted_roots: Vec<Uuid>) {
		if deleted_roots.is_empty() {
			return;
		}
		for root in &deleted_roots {
			self.sync_roots.remove(root);
			tracing::warn!("sync root {root} was deleted server-side; dropped from the active set");
		}
		// Their rows are gone, so no reader may take them for a converged view. Failing that, no
		// root's view is vouched for at all, rather than these ones wrongly.
		if let Err(e) = self.drop_converged_roots(&deleted_roots) {
			self.surface_one(e);
			if let Err(e) = self.reset_converged_roots() {
				self.surface_one(e);
			}
		}
		// The app MUST learn these roots are gone (it has to re-issue `add_sync_root` to resume them —
		// see `CacheMessage::SyncRootsDeleted`). If the status channel is full the notification is lost
		// and the roots stay silently unsynced until restart, so at least make that visible in the log.
		if self
			.msg_sender
			.try_send(vec![CacheMessage::SyncRootsDeleted(deleted_roots.clone())])
			.is_err()
		{
			tracing::error!(
				"status channel full; dropped SyncRootsDeleted notification for {deleted_roots:?} \
				 — app will not resume these roots until restart"
			);
		}
	}

	/// The PRE-apply identity of a delete/move target. A `Removed`/`Archived`/`Trashed` erases the
	/// item and a `Move` rewrites its parent, so the dispatcher must read both the parent (which
	/// dir root the event left) and the file's whole-life id (which file root it was) BEFORE
	/// applying. Empty if the target is not (or no longer) cached.
	fn pre_snapshot(&self, event: &CacheEventType<'_>) -> PreSnapshot {
		let Some(target) = dispatch_presnapshot_target(event) else {
			return PreSnapshot::default();
		};
		let row: rusqlite::Result<(Option<Uuid>, Option<StableUuid>)> = self.db.query_row(
			"SELECT i.parent, f.stable_uuid FROM items AS i \
			 LEFT JOIN files AS f ON f.id = i.id WHERE i.uuid = ?1",
			rusqlite::params![target],
			|row| Ok((row.get(ITEMS_PARENT)?, row.get(FILES_STABLE_UUID)?)),
		);
		match row {
			Ok((parent, stable)) => PreSnapshot { parent, stable },
			Err(_) => PreSnapshot::default(),
		}
	}

	fn extend_owning_roots(&self, uuid: Uuid, owners: &mut Vec<RootKey>) {
		if let Ok(roots) = self.owning_sync_roots(uuid, &self.sync_roots) {
			owners.extend(roots.into_iter().map(RootKey::Dir));
		}
	}

	/// Add the file root owning `stable_uuid`, if that lineage is tracked.
	fn extend_owning_file_root(&self, stable_uuid: Option<StableUuid>, owners: &mut Vec<RootKey>) {
		if let Some(stable) = stable_uuid
			&& self.file_roots.contains_key(&stable)
		{
			owners.push(RootKey::File(stable));
		}
	}

	/// Which sync roots should be notified of `event`. A create/change/metadata event is
	/// resolved from the target's post-apply position; a `Move` notifies BOTH the old (pre-move) and new
	/// enclosing roots; a delete notifies the old enclosing root (from the pre-snapshot) plus the target
	/// itself if it was a sync root; `DeleteAll` notifies every root (account-global).
	fn resolve_dispatch_owners(&self, event: &CacheEvent<'_>, pre: PreSnapshot) -> Vec<RootKey> {
		let mut owners = Vec::new();
		match &event.event {
			CacheEventType::File(file_event) => match file_event {
				FileEvent::New(f) | FileEvent::Changed(f) => {
					self.extend_owning_roots(f.uuid, &mut owners);
					self.extend_owning_file_root(Some(f.stable_uuid), &mut owners);
				}
				FileEvent::Move(f) => {
					self.extend_owning_roots(f.uuid, &mut owners);
					self.extend_owning_file_root(Some(f.stable_uuid), &mut owners);
					if let Some(parent) = pre.parent {
						self.extend_owning_roots(parent, &mut owners);
					}
				}
				// A trash/archive of a tracked lineage: the lineage is what OUR row carried before
				// the apply, as for `Removed`. With no row, the event's own stable id stands in
				// where it names the lineage: always for an archive (a version joins its lineage),
				// and for a trash only without a successor — with one it names the retired row,
				// freshly minted on a versioning-disabled account, which no root is keyed by.
				FileEvent::Trashed {
					stable_uuid,
					new_uuid,
					..
				} => {
					let lineage = pre.stable.or(new_uuid.is_none().then_some(*stable_uuid));
					self.extend_owning_file_root(lineage, &mut owners);
					if let Some(parent) = pre.parent {
						self.extend_owning_roots(parent, &mut owners);
					}
				}
				FileEvent::Archived { stable_uuid, .. } => {
					self.extend_owning_file_root(pre.stable.or(Some(*stable_uuid)), &mut owners);
					if let Some(parent) = pre.parent {
						self.extend_owning_roots(parent, &mut owners);
					}
				}
				FileEvent::Removed(uuid) => {
					if self.sync_roots.contains_key(uuid) {
						owners.push(RootKey::Dir(*uuid));
					}
					// uuid-only: the lineage id comes from the pre-apply row.
					self.extend_owning_file_root(pre.stable, &mut owners);
					if let Some(parent) = pre.parent {
						self.extend_owning_roots(parent, &mut owners);
					}
				}
				FileEvent::MetadataChanged { uuid, .. } => {
					self.extend_owning_roots(*uuid, &mut owners);
					// uuid-only, but the row SURVIVES a metadata patch, so it is still readable.
					self.extend_owning_file_root(
						self.stable_of_uuid(*uuid).ok().flatten(),
						&mut owners,
					);
				}
			},
			CacheEventType::Dir(dir_event) => match dir_event {
				DirEvent::New(d) | DirEvent::Restored(d) | DirEvent::Changed(d) => {
					self.extend_owning_roots(d.uuid, &mut owners)
				}
				DirEvent::Move(d) => {
					self.extend_owning_roots(d.uuid, &mut owners);
					if let Some(parent) = pre.parent {
						self.extend_owning_roots(parent, &mut owners);
					}
				}
				DirEvent::Removed(uuid) => {
					if self.sync_roots.contains_key(uuid) {
						owners.push(RootKey::Dir(*uuid));
					}
					if let Some(parent) = pre.parent {
						self.extend_owning_roots(parent, &mut owners);
					}
				}
				DirEvent::MetadataChanged { uuid, .. } | DirEvent::ColorChanged { uuid, .. } => {
					self.extend_owning_roots(*uuid, &mut owners)
				}
			},
			// Account-global wipe → every sync root is affected.
			CacheEventType::Global(GlobalEvent::DeleteAll) => {
				owners.extend(self.sync_roots.keys().copied().map(RootKey::Dir));
				owners.extend(self.file_roots.keys().copied().map(RootKey::File));
			}
			// Cache no-ops (trash/version) and frontier markers notify nobody.
			CacheEventType::Global(_) | CacheEventType::NoOp => {}
		}
		owners.sort();
		owners.dedup();
		owners
	}

	/// Deliver the batch's applied events to each owning sync root's listeners, POST-COMMIT
	/// on the worker thread over an owned `Vec`. Each callback is wrapped in `catch_unwind` so a panic
	/// in one root's external code is surfaced as a status error and never stalls other roots or the
	/// drain; a ping runs no external code. (No-op when there is nothing to dispatch.)
	fn dispatch_batch(&self, dispatch: Vec<DispatchEntry>) {
		if dispatch.is_empty() {
			return;
		}
		let mut per_root: HashMap<RootKey, Vec<Arc<CacheEvent<'static>>>> = HashMap::new();
		for (event, owners) in dispatch {
			for owner in owners {
				// Cheap `Arc` clone (refcount bump), not a deep payload clone.
				per_root.entry(owner).or_default().push(event.clone());
			}
		}
		for (root, events) in per_root {
			// A root deleted during this same drain has already been removed from `sync_roots` by
			// `handle_deleted_sync_roots` (which notified the app via `SyncRootsDeleted`). Skipping its
			// now-absent listeners here is correct — those events belonged to a root the app knows is gone.
			let registrations = match root {
				RootKey::Dir(uuid) => self.sync_roots.get(&uuid),
				RootKey::File(stable) => self.file_roots.get(&stable),
			};
			let Some(registrations) = registrations else {
				continue;
			};
			// Every registration on the root gets the full batch, each callback under its own
			// `catch_unwind`, so one handle's panicking callback never starves a sibling registration.
			for (registration_id, listener) in registrations {
				let callback = match listener {
					RootListener::Events(callback) => callback,
					RootListener::Ping(ping) => {
						if events.iter().any(|event| touches_items(event)) {
							// A closed channel is the normal state after the listener's owner
							// went away, until the worker processes its registration removal.
							let _ = ping.send(());
						}
						continue;
					}
				};
				let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
					callback(&mut events.iter().map(|event| &**event));
				}));
				if let Err(panic) = result {
					let message = panic_message(&panic);
					tracing::error!(
						"sync-root {root:?} callback (registration {registration_id}) panicked: {message}"
					);
					let _ = self.msg_sender.try_send(vec![CacheMessage::Error(vec![
						CacheError::sync_root_callback_panic(format!(
							"sync root {root:?}: {message}"
						)),
					])]);
				}
			}
		}
	}

	/// Per-drain check: a hole/corrupt-row/failed-apply observed during LIVE operation set
	/// `needs_resync`; heal it now. A no-op when the flag is clear, so the common path costs one cheap
	/// `cache_meta` read per drain.
	async fn maybe_run_resync(&mut self) {
		match self.needs_resync() {
			Ok(true) => {
				tracing::debug!("resync pending (hole flagged during live operation); resyncing");
				self.run_resync_surfacing_errors().await;
			}
			Ok(false) => {}
			Err(e) => self.surface_one(e),
		}
	}

	/// Whether the gap-check should resync, given the latest remote drive message id.
	///
	/// Resync iff EITHER a hole was durably flagged in a prior session (`needs_resync`), OR the remote
	/// drive counter has advanced past our watermark — i.e. events landed on the drive while this cache
	/// was offline (app closed / socket down / a disconnect window) and the socket will never redeliver
	/// them. When the remote id EQUALS the watermark, the cache is fully caught up, so we skip: this is
	/// the "do not resync if the drive id has not increased" gate. `get_last_event_ids().drive` is the
	/// same strictly-monotonic counter as the watermark's `drive_message_id`. A `None` watermark
	/// (nothing applied yet) compares as `0`, so a fresh cache against a non-empty drive resyncs to
	/// populate.
	fn should_resync_for_remote(&self, remote_drive_id: u64) -> Result<bool, Box<CacheError>> {
		Ok(self.needs_resync()? || remote_drive_id > self.watermark()?.unwrap_or(0))
	}

	/// Cheap gap-check: read the remote drive id and resync ONLY if it advanced past the watermark
	/// (or a hole is durably flagged), per [`should_resync_for_remote`](Self::should_resync_for_remote).
	/// Run at the socket's FIRST subscription (the deferred startup check — see [`run`](Self::run)
	/// for why it may not run before it), at the subscription after every disconnect, and for a
	/// pass that asks the cache to catch up while its socket is not live
	/// ([`catch_up`](Self::catch_up)). Each is a *suspicion* of a gap, not a certain hole, so it
	/// must never force a resync when nothing changed (that is the difference from `needs_resync`,
	/// which is reserved for observed holes). Falls back to the durable-flag-only check if there is
	/// no client (unit tests) or the remote read fails (the live socket will still surface any later
	/// hole, and the next boot's gap-check is the backstop).
	///
	/// `Err` is the failure to read the remote drive id, whatever its kind, for a caller that must
	/// not take the check as run.
	async fn run_gap_check(&mut self) -> Result<(), Arc<crate::Error>> {
		let Some(deps) = self.resync.clone() else {
			self.maybe_run_resync().await;
			return Ok(());
		};
		let since = self.reach.mark();
		let remote = match deps.client.get_last_event_ids().await {
			Ok(ids) => {
				self.reach.reached();
				ids.drive
			}
			Err(e) => {
				tracing::warn!(
					"gap-check: could not read the remote drive id ({e}); falling back to the \
					 durable resync flag"
				);
				let e = Arc::new(e);
				self.reach.failed(since, Arc::clone(&e));
				self.maybe_run_resync().await;
				return Err(e);
			}
		};
		match self.should_resync_for_remote(remote) {
			Ok(true) => {
				tracing::debug!(
					"gap-check: remote drive id {remote} is ahead of watermark {:?} (or a hole was \
					 flagged); catching up",
					self.watermark().ok().flatten()
				);
				self.run_resync_surfacing_errors().await;
			}
			Ok(false) => tracing::debug!(
				"gap-check: cache is up to date (remote drive id {remote} == watermark); no resync"
			),
			// FAIL OPEN: if the decision itself errors (a `cache_meta` read failed), resync
			// rather than skip — a needless full listing is far cheaper than silently missing a gap.
			Err(e) => {
				tracing::warn!("gap-check failed to read cache state; resyncing to be safe");
				self.surface_one(e);
				self.run_resync_surfacing_errors().await;
			}
		}
		Ok(())
	}

	/// Answer `first` and every other request to catch up already queued behind it with ONE
	/// gap-check: the remote drive id read now, and the resync it finds due, so every sync root
	/// this worker serves is as current as the server once it returns. What a sync pass that
	/// reads the remote whole asks for while the socket is not live, as nothing announces what the
	/// drive did meanwhile (see `RemoteEvents::catch_up`). Several pairs' passes asking at once
	/// cost one read of the drive id, and a relist only when the drive moved.
	///
	/// A catch-up that reached the server less than [`CATCH_UP_REUSE`] ago answers the requests
	/// instead, with nothing read, unless a hole is durably flagged since (a relist that did not
	/// converge flags one): one relist serves every pair this worker serves for that long, where
	/// each pair's safety net asking on its own clock would relist every root once per pair. Not
	/// when any of them wants the server read now ([`CatchUp::Now`]): a pass a caller asked for.
	///
	/// Each request is answered with the failure to read the remote drive id, or else the transport
	/// failure that left the cache unable to reach the server, while one stands; a request whose
	/// asker has gone is dropped unanswered.
	async fn catch_up(&mut self, first: CatchUpRequest) {
		let mut wants = first.wants;
		let mut acks = vec![first.ack];
		if let Some(catch_ups) = &mut self.catch_ups {
			while let Ok(request) = catch_ups.try_recv() {
				wants = wants.max(request.wants);
				acks.push(request.ack);
			}
		}
		let recent = match wants {
			CatchUp::Recent => self.recent_catch_up(),
			CatchUp::Now => None,
		};
		let outcome = if let Some(ago) = recent {
			tracing::debug!(
				"catch-up: {} request(s) answered by the catch-up of {ago:?} ago",
				acks.len()
			);
			Ok(())
		} else {
			tracing::debug!(
				"catch-up: {} request(s) for the remote as it stands now",
				acks.len()
			);
			let outcome = match self.run_gap_check().await {
				Ok(()) => self.reach.unreachable().map_or(Ok(()), Err),
				Err(e) => Err(e),
			};
			if outcome.is_ok() {
				self.caught_up_at = Some(TimerInstant::now());
			}
			outcome
		};
		for ack in acks {
			let _ = ack.send(outcome.clone());
		}
	}

	/// Whether the worker has been told to stop (see [`stop`](Self::stop)): it applies what it
	/// holds and exits, and reads nothing more from the server on the way.
	fn stopping(&self) -> bool {
		self.stop
			.as_ref()
			.is_some_and(|stop| *stop.borrow() || stop.has_changed().is_err())
	}

	/// How long ago the latest catch-up that reached the server ran, while it still answers for
	/// the remote (see [`catch_up`](Self::catch_up)).
	fn recent_catch_up(&self) -> Option<Duration> {
		let ago = TimerInstant::now().duration_since(self.caught_up_at?);
		// A flag that cannot be read counts as set: a needless gap-check beats a missed hole.
		(ago < CATCH_UP_REUSE && !self.needs_resync().unwrap_or(true)).then_some(ago)
	}

	/// The write-locked resync: list every sync root's subtree under the drive lock, read the
	/// snapshot drive message id under the SAME lock (so listing + watermark are consistent), then
	/// converge the cache via [`apply_resync`].
	///
	/// The drive lock is acquired with a SINGLE patient acquisition
	/// ([`RESYNC_LOCK_MAX_SLEEP`]/[`RESYNC_LOCK_PATIENT_ATTEMPTS`]) that drains events and serves
	/// read queries CONCURRENTLY while it waits (so event application is never frozen), rather
	/// than a short attempt that gives up: giving up re-acquired with a fresh lock uuid each
	/// retry, forfeiting our place behind the unbounded FS-op acquirers and starving the resync
	/// under contention. If even the patient acquisition times out, nothing is committed — it
	/// durably marks `needs_resync` and arms [`RESYNC_RETRY_INTERVAL`]; any listing failure but a
	/// refusal for memory does the same (see [`RootSkips`]). The listing reads happen UNDER the
	/// lock; events are NOT drained then (that would advance the watermark past the snapshot id
	/// being committed).
	///
	/// CONTRACT: each root's listing is a single `dir/download` of the whole subtree, so
	/// the returned tree is ANCESTOR-CLOSED — every returned item's parent chain up to the sync root is
	/// also returned. The diff passes (orphan sweep, cascade-on-delete) rely on this: an item absent
	/// from the listing cannot have a listed descendant. MEMORY: no listing is held whole. Each one is
	/// decoded, decrypted and staged in the DB a batch at a time (see `stage` and `sql/diff`), and
	/// the apply reads its plan back a chunk at a time, so what a resync holds in memory grows with
	/// those batches and chunks, not with the drive. What it cannot bound are the records that fail
	/// to convert, each of which its error holds whole until it is surfaced.
	async fn run_resync(&mut self) -> Result<(), Box<CacheError>> {
		let Some(deps) = self.resync.clone() else {
			tracing::warn!(
				"resync requested but client/runtime deps are absent (test construction?); skipping"
			);
			return Ok(());
		};
		// A resync runs because the cache may have missed what the drive did, and its apply lands
		// in chunks: from here until its commit no root's rows are a view a sync pass may plan
		// against. The commit names the roots it converged again.
		self.reset_converged_roots()?;
		let since = self.reach.mark();

		let account_root = self.root_uuid;
		let sync_roots: Vec<Uuid> = self.sync_roots.keys().copied().collect();
		let file_roots: Vec<StableUuid> = self.file_roots.keys().copied().collect();

		// Entry marker for post-mortems: a resync that silently never STARTS is otherwise
		// indistinguishable from one that parked mid-way (nightly test_search stalls, 2026-08-08 /
		// 2026-08-18, produced 240s of captured silence with no way to tell which).
		tracing::debug!(
			"resync: starting ({} dir root(s), {} file root(s))",
			sync_roots.len(),
			file_roots.len()
		);

		// Progress brackets: `Started` fires BEFORE the drive-lock wait (another device can hold
		// the lock for a while), and every exit path past this point fires `Finished`, so a
		// consumer's spinner can never hang on a failed attempt.
		Self::send_resync_progress(
			&self.msg_sender,
			ResyncProgress::Started {
				roots: sync_roots.clone(),
			},
		);

		// FAST PATH — no DIR sync roots: there is nothing to list, so nothing needs the drive lock
		// OR a consistent snapshot (the lock only ever made the listing consistent with the
		// snapshot id). Read the remote drive id WITHOUT the lock and advance the watermark to it,
		// so the startup gap-check stops re-firing. This is the common fresh-worker-boot case (a
		// worker whose roots are still empty when a check fires) and every integration test's
		// worker startup — taking the account-wide WRITE lock there is pure waste and serializes
		// the whole suite. SAFE: with zero dir roots the cache mirrors no SUBTREE, so jumping the
		// watermark cannot skip an event that affects one, and a later add's convergence resync
		// re-reads a fresh snapshot UNDER the lock to populate its root consistently (the commit
		// below records no listed root, so that add relists).
		//
		// FILE roots do not change that: each one's whole state is a single head record fetched by
		// its lineage id, which needs no consistent snapshot with anything (there is no listing to
		// be consistent WITH). Their heads are fetched here, outside the lock — the snapshot id is
		// read FIRST so a head newer than it is simply re-delivered by the live drain, never
		// skipped. Only dir listings put us on the locked path below.
		if sync_roots.is_empty() {
			Self::send_resync_progress(&self.msg_sender, ResyncProgress::Applying);
			let converged = match deps.client.get_last_event_ids().await {
				Ok(ids) => {
					self.reach.reached();
					let heads = Self::fetch_file_root_heads(&deps.client, &file_roots).await;
					// A transiently-skipped head keeps `needs_resync` SET through the commit
					// (`mark_resync`) while the watermark still advances, so the drain-paced
					// retry re-fetches the skipped lineage instead of dropping its
					// offline-window change on the floor — bounded per lineage by the ledger.
					let any_transient =
						self.note_head_fetch_round(&heads.heads, &heads.deleted, &heads.transient);
					self.reap_deleted_file_roots(heads.deleted);
					match self.apply_file_root_heads(heads.heads).and_then(|()| {
						self.commit_resync_watermark(ids.drive, any_transient, &[], &[])
					}) {
						Ok(()) => !any_transient,
						Err(e) => {
							// The head apply or the watermark write failed; keep the durable flag
							// set (best-effort — it is the same DB) so the armed retry actually
							// re-fires this session, matching the listing-failure arm below.
							self.surface_one(e);
							self.mark_needs_resync_surfacing_errors();
							false
						}
					}
				}
				Err(e) => {
					// Couldn't reach the server to read the snapshot id — leave the watermark be
					// (the gap-check re-fires on the next event) and arm the retry timer for a
					// quiet account.
					tracing::debug!("resync: no dir sync roots; deferring watermark advance ({e})");
					self.reach.failed(since, e);
					self.mark_needs_resync_surfacing_errors();
					false
				}
			};
			Self::send_resync_progress(&self.msg_sender, ResyncProgress::Finished { converged });
			self.schedule_retry_if_unconverged(converged);
			return Ok(());
		}

		// List EACH sync root's subtree under ONE drive lock, reading the snapshot id under the same lock
		// so every root's listing is consistent at `remote_under_lock`. A subdir root is resolved via
		// `get_dir` (which also yields the node to materialize so the diff has an anchor row); the account
		// root uses its already-materialized `roots` row.
		// PATIENT lock acquisition. A SINGLE acquisition (one lock uuid) that NEVER gives up early:
		// the server queues no waiter and a freed lock goes to the first poll that reaches it, so a
		// resync that gave up and re-acquired on its retry timer missed the releases in between,
		// and the unbounded FS-op acquirers (which keep polling) starved it under contention. We
		// drain events and serve read queries CONCURRENTLY while we wait, so the worker stays live
		// (the reason the acquisition used to be bounded — but bounding is what lost the race).
		// Draining happens only BEFORE we hold the lock; the
		// snapshot id we read once we hold it is >= any drained watermark (remote ids are
		// monotonic), so committing it never regresses the watermark.
		// The diff walks `items` by parent: build the secondary indexes a first resync that stopped
		// before building them left missing. A failure is a write's, as a stage write's is.
		if let Err(e) = self.ensure_secondary_indexes() {
			return self.abort_resync_stage_failed(Box::new(CacheError::stage_write(
				e,
				"building the cache's secondary indexes".to_string(),
			)));
		}
		// The listing goes into an empty stage, set up before the lock is held.
		if let Err(e) = self.reset_resync_stage() {
			return self.abort_resync_stage_failed(Box::new(CacheError::stage_write(
				e,
				"resetting the resync stage".to_string(),
			)));
		}
		tracing::debug!(
			"resync: listing {} dir root(s) under the drive lock",
			sync_roots.len()
		);
		let lock = {
			let mut acquire = std::pin::pin!(
				deps.client
					.lock_drive_bounded(RESYNC_LOCK_MAX_SLEEP, RESYNC_LOCK_PATIENT_ATTEMPTS)
			);
			loop {
				tokio::select! {
					biased;
					acquired = &mut acquire => break acquired,
					event = self.event_receiver.recv() => match event {
						// `drain_pending` also drains the rest of the channel and handles its own
						// errors, so one recv keeps the whole backlog applied during the wait. A
						// disconnect or subscription seen here is recorded on `gap_check`, for the
						// run loop to act on after this resync.
						Some(event) => {
							self.drain_pending(Some(event));
						}
						// Channel closed = all event senders gone = the worker is shutting down.
						// Abandon the resync (don't wait out the lock). Mark `needs_resync` so next
						// session re-runs it — consistent with every other non-converged exit here;
						// the startup gap-check is the backstop if even this write fails. Emitting
						// `Finished` keeps progress consumers tidy.
						None => {
							// A queued Shutdown will re-drive the run loop, so no retry timer.
							self.abort_resync_unconverged(false);
							return Ok(());
						}
					},
					_ = self.control_receiver.peek() => {
						// A `Shutdown` or a registration change (Add/Remove) arrived mid-wait (or the
						// channel closed). STOP waiting on the contended lock either way: a Shutdown must
						// let the worker exit promptly instead of blocking out the patient wait, and an
						// add/remove makes this attempt's root snapshot stale so it should restart against
						// the new set. Aborting here is clean — NO lock is held yet and nothing is
						// committed. `peek` LEFT the message queued (a closed channel stays observable as
						// `None`), so whoever consumes the channel next applies it: the enclosing
						// `process_control_burst`'s drain loop, or `run`'s control arm. Mark `needs_resync`
						// so a fresh resync follows an add/remove, and finish. Arm the retry timer too:
						// only an add of a NEW root re-runs the resync on its own, and a join of a root
						// that is already active or a removal re-drives nothing — on a quiet account the
						// flag would then wait for an unrelated event, leaving the roots unpopulated.
						self.abort_resync_unconverged(true);
						return Ok(());
					},
					read_task = recv_read_task(&mut self.read_tasks), if self.read_tasks.is_some() => {
						handle_read_task(read_task, &mut self.read_tasks, &self.db);
					},
				}
			}
		};
		let lock = match lock {
			Ok(lock) => {
				self.reach.reached();
				lock
			}
			Err(e) => {
				if matches!(e.kind(), ErrorKind::RetryFailed) {
					tracing::debug!(
						"resync: drive lock still contended after a patient wait; retrying in {RESYNC_RETRY_INTERVAL:?}"
					);
				} else {
					tracing::warn!(
						"resync: drive lock acquisition failed ({e}); retrying in {RESYNC_RETRY_INTERVAL:?}"
					);
				}
				// A lock still contended is the server answering.
				self.reach.failed(since, e);
				self.abort_resync_unconverged(true);
				return Ok(());
			}
		};

		// Now hold the lock and list each root into the stage. Serve read queries during the network
		// listing, but do NOT drain events here — that would advance the watermark past
		// `remote_under_lock`, the snapshot id we commit below.
		let msg_sender = &self.msg_sender;
		// The island's listing sinks hand each batch over here for the worker to stage (see
		// `stage`). One write in flight: a sink awaits its write before the listing reads on.
		let (stage_writes, mut stage_requests) = tokio::sync::mpsc::channel::<StageWrite>(1);
		let island = async {
			let remote_under_lock = deps.client.get_last_event_ids().await?.drive;
			let mut per_root_raw: Vec<ListedRoot> = Vec::with_capacity(sync_roots.len());
			// Roots the server reported GONE (a definitive not-found, or a dir in the trash or under a
			// trashed dir): `finalize_resync` deletes their cached subtrees, drops them from the active
			// set, and notifies the app. Kept distinct from a transient skip so a deleted root is
			// removed rather than re-listed (and re-failed) forever.
			let mut deleted_roots: Vec<Uuid> = Vec::new();
			// The roots that fail with a NON-not-found (network/server) error. `finalize_resync` uses
			// them to keep an all-transient resync from advancing the watermark past a gap it never
			// reconciled.
			let mut skips = RootSkips::default();
			for (root_index, root) in sync_roots.iter().enumerate() {
				let root_node: Option<RemoteDirectory> = if *root == account_root {
					// The account root always exists and resyncs via `client.root()`, not `get_dir`.
					None
				} else {
					match deps.client.get_dir(*root).await {
						// The server still answers for a dir in the trash, and for one anywhere under a
						// trashed dir, with the trash as its parent, and its listing fails
						// (`folder_inside_trash`). A live `folderTrash` drops a root, and every root
						// nested under it, exactly like a delete does, so such a root is gone too: drop
						// it like the not-found below.
						Ok(node) if node.parent.is_trash() => {
							tracing::warn!("resync: sync root {root} is in the trash; dropping it");
							deleted_roots.push(*root);
							continue;
						}
						Ok(node) => Some(node),
						Err(e)
							if matches!(
								e.kind(),
								ErrorKind::FolderNotFound | ErrorKind::FileNotFound
							) =>
						{
							// Gone server-side (deleted while offline, or a cascade we missed). A not-found
							// is definitive, so drop it rather than skip-and-retry.
							tracing::warn!(
								"resync: sync root {root} no longer exists ({e}); dropping it"
							);
							deleted_roots.push(*root);
							continue;
						}
						Err(e) => {
							// Transient: skip and retry on a later resync (a single unreachable root must
							// not stall the others). The lock + snapshot-id calls above stay fatal.
							tracing::debug!(
								"resync: skipping sync root {root} (get_dir failed: {e})"
							);
							skips.note(*root, e);
							continue;
						}
					}
				};
				let listed_uuid = match &root_node {
					Some(node) => node.uuid(),
					None => deps.client.root().uuid(),
				};
				// Forward the listing's byte ticks (cumulative; the HTTP layer throttles them to
				// ~200 ms) straight onto the status channel.
				let progress = |bytes_downloaded: u64, total_bytes: Option<u64>| {
					Self::send_resync_progress(
						msg_sender,
						ResyncProgress::Listing {
							root: *root,
							root_index,
							root_count: sync_roots.len(),
							bytes_downloaded,
							total_bytes,
						},
					);
				};
				let sink = StageSink::new(*root, normal::decrypter(&deps.client), &stage_writes);
				let listed =
					normal::list_recursive_into(&deps.client, listed_uuid, &sink, Some(&progress))
						.await;
				match sink.finish(listed).await {
					Ok(staged) => per_root_raw.push(ListedRoot {
						root: *root,
						node: root_node,
						listed_any: staged.listed_any,
						errors: staged.errors,
						undecodable: staged.undecodable,
					}),
					Err(ListingFailed::Stage(e)) => return Err(ListingFailed::Stage(e)),
					// A folder deleted between `get_dir` and the listing reads as not-found here too —
					// treat it the same (drop), but never the account root (it cannot be deleted).
					Err(ListingFailed::Request(e))
						if *root != account_root
							&& matches!(
								e.kind(),
								ErrorKind::FolderNotFound | ErrorKind::FileNotFound
							) =>
					{
						tracing::warn!(
							"resync: sync root {root} vanished during listing ({e}); dropping it"
						);
						deleted_roots.push(*root);
					}
					// Right after a dir is trashed, `get_dir` can still answer for a dir under it as
					// live while its listing already answers that it is inside the trash: drop it
					// like the trashed answer above instead of retrying it.
					Err(ListingFailed::Request(e))
						if *root != account_root
							&& e.server_code().as_deref() == Some("folder_inside_trash") =>
					{
						tracing::warn!(
							"resync: sync root {root} is in the trash ({e}); dropping it"
						);
						deleted_roots.push(*root);
					}
					Err(ListingFailed::Request(e)) => {
						tracing::debug!("resync: skipping sync root {root} (listing failed: {e})");
						skips.note(*root, e);
					}
				}
			}
			let file_heads = Self::fetch_file_root_heads(&deps.client, &file_roots).await;
			let RootSkips {
				any_transient,
				transport,
				memory_refused,
			} = skips;
			let listing = ResyncListing {
				per_root_raw,
				file_root_heads: file_heads.heads,
				deleted_file_roots: file_heads.deleted,
				deleted_roots,
				any_transient,
				memory_refused,
				// A transiently-skipped file-root head keeps `needs_resync` set exactly like a
				// transiently-skipped dir root: its offline-window change has no listing diff to
				// re-detect it, so only the durable flag brings the retry. Folded into the
				// bounded per-lineage ledger in `finalize_resync`.
				file_transient: file_heads.transient,
				remote_under_lock,
			};
			Ok::<_, ListingFailed>((listing, transport))
		};
		// Serve search read queries WHILE the listing runs (minutes on a large account): the wasm
		// read path has no other server, so without this every search query would queue for the
		// listing's duration. The tasks are pure SELECTs against `self.db`. The island itself never
		// touches `self.db`: its sinks hand each batch to the stage arm below, which writes it in
		// one synchronous transaction, so a read task runs only between two batches' transactions,
		// never inside one, and no reader queries the stage. (Events are served the same way during
		// the lock wait above, but NOT here — see the snapshot-consistency note.)
		//
		// A stop ends the listing where it stands (its requests are dropped mid-flight), so the
		// drive lock goes now and its release, counted in the client's pending releases, is sent
		// while the worker settles them on its way out (see `spawn_cache_worker`). Listed to the
		// end, a worker whose app is quitting would hold the lease until the process exits, and the
		// server for its whole TTL after. A registration change does not end it: other roots this
		// worker serves still want the listing, and the change is applied once it lands.
		let listing: Option<Result<_, ListingFailed>> = {
			let mut island = std::pin::pin!(island);
			loop {
				tokio::select! {
					biased;
					listing = &mut island => break Some(listing),
					() = stopped(&mut self.stop) => break None,
					Some(write) = stage_requests.recv() => {
						serve_stage_write(write, &self.db, &sync_roots);
					},
					read_task = recv_read_task(&mut self.read_tasks), if self.read_tasks.is_some() => {
						handle_read_task(read_task, &mut self.read_tasks, &self.db);
					},
				}
			}
		};
		// Release the drive lock now — `finalize_resync` is local-only DB work.
		drop(lock);

		let Some(listing) = listing else {
			tracing::debug!(
				"resync: the worker is stopping; listing abandoned, drive lock released"
			);
			// Nothing is committed: the next worker on this DB resyncs. No retry timer, as the
			// worker is on its way out.
			self.abort_resync_unconverged(false);
			return Ok(());
		};

		let (listing, transport) = match listing {
			Ok(listing) => listing,
			Err(ListingFailed::Stage(e)) => return self.abort_resync_stage_failed(e),
			Err(ListingFailed::Request(e)) => {
				// A snapshot-id read or per-root listing failed (the lock was already held) —
				// nothing is committed. Durably mark the flag rather than relying on the trigger
				// having set it (the startup gap-check resyncs on a watermark lag WITHOUT
				// marking), then arm the retry timer so even a quiet account re-attempts.
				tracing::debug!(
					"resync listing failed ({e}); retrying in {RESYNC_RETRY_INTERVAL:?}"
				);
				self.reach.failed(since, e);
				self.abort_resync_unconverged(true);
				return Ok(());
			}
		};

		Self::announce_applying(&self.msg_sender).await;
		// A root the finalize drops is cleared from the keyed stage then.
		if let Err(e) = self.key_resync_listing() {
			return self.abort_resync_stage_failed(e);
		}
		let finalized = self.apply_resync_listing(listing).await;
		// A finalize that returned before its commit, or failed, left the stage in place.
		self.discard_resync_stage();
		self.settle_resync(finalized, transport, since)
	}

	/// Key the listing once every root is listed (see [`Self::key_resync_stage`]). Keying is part of
	/// staging it, and the part that needs the most room: the listing and the keyed stage both
	/// exist until it commits. So it fails as a batch's write does, and is abandoned the same way
	/// ([`Self::abort_resync_stage_failed`]).
	fn key_resync_listing(&self) -> Result<(), Box<CacheError>> {
		self.key_resync_stage().map_err(|e| {
			Box::new(CacheError::stage_write(
				e,
				"keying the resync stage".to_string(),
			))
		})
	}

	/// Report how a finalized resync ended and schedule what brings the next attempt.
	///
	/// `converged` is read back from the durable flag — the engine's own definition of "work
	/// remains": a partial or all-transient resync keeps it set (or re-marks it) in the same
	/// transaction that commits any progress, so `Ok` + a clear flag is exactly "nothing pending".
	/// An unconverged resync arms the retry timer unless every root it left was refused for memory.
	fn settle_resync(
		&mut self,
		finalized: Result<ResyncRetry, Box<CacheError>>,
		transport: Option<crate::Error>,
		since: ReachMark,
	) -> Result<(), Box<CacheError>> {
		let converged = finalized.is_ok() && matches!(self.needs_resync(), Ok(false));
		match transport {
			Some(error) if !converged => self.reach.failed(since, error),
			_ => self.reach.reached(),
		}
		Self::send_resync_progress(&self.msg_sender, ResyncProgress::Finished { converged });
		let retry = finalized
			.as_ref()
			.map_or(ResyncRetry::Timer, |retry| *retry);
		if !converged && retry == ResyncRetry::NextTrigger {
			tracing::debug!(
				"resync: not converged, every unlisted root refused for memory; waiting for the next trigger"
			);
			self.resync_retry = None;
		} else {
			self.schedule_retry_if_unconverged(converged);
		}
		finalized.map(drop)
	}

	/// Best-effort resync-progress emission: lossy `try_send` like every status-channel message,
	/// so a tick can never block the worker (or the listing's HTTP task it is called from) and
	/// is harmless to drop. An associated fn taking the sender directly, so the listing progress
	/// closure can emit while `self` is otherwise borrowed.
	fn send_resync_progress(
		msg_sender: &tokio::sync::mpsc::Sender<Vec<CacheMessage>>,
		progress: ResyncProgress,
	) {
		let _ = msg_sender.try_send(vec![CacheMessage::ResyncProgress(progress)]);
	}

	/// Report `Applying` before an apply, and again between its chunks (see [`ApplyBeat`]), and
	/// let what is polled beside the state run once. On the web an owner tab relays the report to
	/// the other tabs from the loop the state runs in, which each chunk of the apply blocks: they
	/// take each report as a sign that the owner makes progress, and wait for it instead of
	/// calling it unresponsive (see `tabs::follower`).
	pub(in crate::cache) async fn announce_applying(
		msg_sender: &tokio::sync::mpsc::Sender<Vec<CacheMessage>>,
	) {
		Self::send_resync_progress(msg_sender, ResyncProgress::Applying);
		yield_once().await;
	}

	/// [`finalize_resync`](Self::finalize_resync) with [`Self::resync_applying`] raised for as long
	/// as it runs, so the search engines hold their window refreshes until the apply is done.
	async fn apply_resync_listing(
		&mut self,
		listing: ResyncListing,
	) -> Result<ResyncRetry, Box<CacheError>> {
		let _applying = ApplyingFlag::raise(&self.resync_applying);
		self.finalize_resync(listing).await
	}

	/// Apply the outcome of [`run_resync`]'s locked listing: drop any sync roots the server reported
	/// GONE, decide whether the listing is trustworthy enough to commit, then converge the roots that
	/// listed.
	///
	/// `deleted_roots` returned a definitive not-found, or are in the trash or under a trashed dir: each
	/// is removed from the cache (subtree included), dropped from the active set, and reported to the
	/// app, regardless of the commit decision below, and so is a root whose fresh parent is one of
	/// them. Either answer is definite, so this is done unconditionally; it is crash-idempotent (a
	/// crash before the watermark advances just re-detects the same answer next resync). A root listed
	/// under a dir only cached inside one of them is neither dropped nor stored but retried like a
	/// transient failure (see [`Self::take_roots_listed_inside`]).
	///
	/// `any_transient` records that at least one root failed with a NON-not-found (network/server) error.
	/// If NO root listed successfully yet something failed transiently, the resync reconciled nothing it
	/// can trust: it sets `needs_resync` (the gap-check starts a resync without it) and does NOT advance
	/// the watermark, so a later cycle retries.
	/// Committing an empty convergence here would advance the watermark past — and clear the resync flag
	/// for — a gap that was never healed (silent data loss). An empty config or an all-roots-deleted resync
	/// has `any_transient == false`, so it still commits + advances the watermark, keeping the gap-check
	/// from looping.
	///
	/// `memory_refused` roots count as transient for all of the above, and each is surfaced as a
	/// [`CacheError::SyncRootListingRefused`]. The answer is [`ResyncRetry::NextTrigger`] when they
	/// are the only roots left to retry, and [`ResyncRetry::Timer`] otherwise: a root that failed
	/// any other way, its sync-root node failing to materialize included, keeps the timer.
	async fn finalize_resync(
		&mut self,
		listing: ResyncListing,
	) -> Result<ResyncRetry, Box<CacheError>> {
		let ResyncListing {
			per_root_raw,
			file_root_heads,
			deleted_file_roots,
			mut deleted_roots,
			any_transient,
			memory_refused,
			file_transient,
			remote_under_lock,
		} = listing;
		// Every write below moves rows ahead of the watermark until the commit at the end records
		// what was listed; until then no root is held whole at the watermark, and an apply that
		// stops partway (an error, a crash) must leave its roots to relist.
		self.forget_listed_roots()?;
		let any_transient = any_transient
			| self.note_head_fetch_round(&file_root_heads, &deleted_file_roots, &file_transient);
		let memory_refused_any = !memory_refused.is_empty();
		if memory_refused_any {
			self.surface_errors(
				memory_refused
					.into_iter()
					.map(|(root, error)| CacheError::sync_root_listing_refused(root, error))
					.collect(),
			);
		}
		// Same rule as `deleted_roots`, for lineages: a not-found is definitive, so reap
		// unconditionally and before the commit decision below.
		self.reap_deleted_file_roots(deleted_file_roots);
		let (per_root_raw, deferred) =
			self.take_roots_listed_inside(per_root_raw, &mut deleted_roots)?;
		if deferred {
			// The deferred roots need the retry even when the flag did not start this resync (the
			// gap-check runs one without it).
			self.mark_needs_resync()?;
		}
		let any_transient = any_transient | deferred;
		// Whether anything but a refusal for memory left work for the retry timer.
		let mut needs_timer = any_transient;
		let any_transient = any_transient | memory_refused_any;
		// Remove the deleted roots' cached subtrees (the cascade trigger recurses) so we don't leak items
		// under a root that no longer gates membership, then drop them from the active set + notify. The
		// account root is never in `deleted_roots` (it is never `get_dir`'d and cannot be deleted).
		if !deleted_roots.is_empty() {
			match self.delete_items(deleted_roots.iter().copied()) {
				// Only drop the roots from the active set + notify the app once their subtrees are
				// actually gone, mirroring the socket `DirEvent::Removed` path.
				Ok(()) => self.handle_deleted_sync_roots(deleted_roots),
				Err(e) => {
					// The delete failed mid-run. Do NOT remove these roots from `sync_roots`: leaving
					// them active lets the next resync re-detect the server-side deletion and retry the
					// cleanup, instead of stranding their rows untracked forever. Flag a resync so that
					// retry actually happens.
					self.surface_errors(db_err_vec(
						e,
						"deleting server-deleted sync-root subtrees".to_string(),
					));
					self.mark_needs_resync_surfacing_errors();
					needs_timer = true;
				}
			}
		}
		let retry = |needs_timer: bool| {
			if memory_refused_any && !needs_timer {
				ResyncRetry::NextTrigger
			} else {
				ResyncRetry::Timer
			}
		};

		// An all-transient resync must not advance the watermark / clear the flag. It sets the flag
		// rather than leaving it as it is: the gap-check runs a resync without it, and a clear flag
		// would report the resync converged and leave no event drain to retry it.
		if per_root_raw.is_empty() && file_root_heads.is_empty() && any_transient {
			tracing::debug!(
				"resync: every sync root failed to list transiently; setting needs_resync for retry"
			);
			self.mark_needs_resync()?;
			return Ok(retry(needs_timer));
		}

		// Surface each root's non-cacheable records (not fatal), and materialize each subdir root's
		// node so the diff's subtree CTE and the membership ancestry walk have an anchor row.
		let mut errors = Vec::new();
		let mut per_root: Vec<(Uuid, bool)> = Vec::with_capacity(per_root_raw.len());
		// Roots whose listing held a record the cache could not store. The cache has no row for it,
		// so events under it are gated out, a move into it deletes what moved, and a rename that makes
		// it readable patches nothing: only a relist brings it in, so these are not held whole.
		let mut partial = Vec::new();
		for listing in per_root_raw {
			let ListedRoot {
				root,
				node,
				listed_any,
				errors: listing_errors,
				undecodable,
			} = listing;
			if let Some(node) = node {
				// Materialize the subdir root's own node so the diff CTE + the membership ancestry walk
				// have an anchor row. If that fails, SKIP this root: diffing without an anchor row could
				// emit spurious synthetics (no subtree to scope deletes, no parent context for creates).
				// Leaving the root un-converged is safe — the next resync retries it.
				let materialized = match CacheableDir::try_from(node) {
					Ok(cacheable) => self.upsert_dirs(once(&cacheable)).map_err(|e| {
						CacheError::db(e, format!("materializing sync-root node {root}"))
					}),
					Err((node, e)) => Err(CacheError::dir_cacheable_conversion(node, e.into())),
				};
				if let Err(err) = materialized {
					errors.push(err);
					needs_timer = true;
					if let Err(e) = self.clear_resync_stage(root) {
						errors.push(CacheError::db(
							e,
							format!("dropping the staged listing of sync root {root}"),
						));
					}
					continue;
				}
			}
			let mut root_partial = !listing_errors.is_empty();
			errors.extend(listing_errors);
			// Before the diff deletes the rows these records used to be: a reader never sees such an
			// item gone without its record in place.
			if let Err(e) = self.replace_undecodable(root, &undecodable) {
				errors.push(CacheError::db(
					e,
					format!("recording the undecodable items of sync root {root}"),
				));
				root_partial = true;
			}
			if root_partial {
				partial.push(root);
			}
			per_root.push((root, listed_any));
		}
		if !errors.is_empty() {
			self.surface_errors(errors);
		}

		// A PARTIAL transient (some roots listed, some skipped) commits the converged roots'
		// progress but keeps `needs_resync` SET in the same transaction, so the skipped roots are
		// durably retried by a later drain instead of stranded stale (or, for a freshly added
		// root, stranded empty) until the next unrelated gap.
		let applied = self
			.apply_resync(
				&per_root,
				&partial,
				file_root_heads,
				remote_under_lock,
				any_transient,
				&mut ApplyBeat::new(),
			)
			.await?;
		Ok(retry(needs_timer || applied == ResyncApplied::SkippedRoots))
	}

	/// Membership gate: is the upsert target's `parent` inside any configured sync root? An
	/// out-of-root `New`/`Move`/`Changed` must NOT be stored — the account-wide socket subscription
	/// would otherwise mirror the whole account into `items` — but the event still advances the
	/// watermark (the caller returns `Ok(())` so the drain treats it as applied). `Removed`/`Archived`
	/// need no gate (delete-of-missing is already idempotent), nor do metadata patches (they no-op on a
	/// row that is not cached). Errors surface as the apply path's `Vec<CacheError>`.
	///
	/// KNOWN LIMITATION: membership is resolved from the CACHED ancestry. If a `New`
	/// arrives for an in-root item whose parent chain is not yet cached (a gap dropped the parent's
	/// `New`), this returns false and the item is dropped, watermark-advanced. This does NOT occur in
	/// whole-account mode (the account root is the seed, so under ascending delivery every parent is
	/// cached before its child). In a selective (subdir-root) config it can occur during a gap, but the
	/// gap itself is detected (a hole → `needs_resync`) and the resync re-lists the root ancestor-closed,
	/// re-creating the chain — so it self-heals on the next resync. The narrow unhealed edge (the dropped
	/// `New` is the latest event with no follow-up to expose a hole) is accepted in v1: the alternatives
	/// (mark `needs_resync` on every gated event → resync storm in selective mode; or upsert optimistically
	/// → re-mirror the account + un-GC-able orphans) are worse than the bounded staleness.
	fn parent_in_sync_root(&self, parent: Uuid) -> Result<bool, Vec<CacheError>> {
		self.in_any_sync_root(parent, &self.sync_roots)
			.map_err(|e| {
				db_err_vec(
					e,
					format!("checking sync-root membership for parent {parent}"),
				)
			})
	}

	/// Before a socket event upserts `dir` into a sync root, take the roots it lands in (those
	/// holding its parent, and the dir itself if it is one) out of the listed-roots record, unless a
	/// root the cache holds whole, and that is registered, already holds `kept_through`: the item
	/// whose position decides whether what comes in with the dir is current. For a created dir that
	/// is its parent: it has no contents yet, and what goes into it arrives as events of its own,
	/// which that root applies. For a moved or changed dir it is the dir itself, whose contents come
	/// along from where they were. A restored dir has none: the trash cascaded its contents out of
	/// the cache, and the restore does not send them again. Anything not kept lands as the dir's row
	/// alone, and its contents never arrive: a dir moved in from outside was never listed, or was
	/// left by a root nothing kept current or by one whose listing held an item the cache could not
	/// store. The roots it lands in relist on their next add; every other root keeps its claim. In
	/// the drain's bulk transaction the write rolls back with the batch. With no record there is
	/// nothing to take out, and no write.
	fn forget_listings_unless_kept(
		&self,
		dir: &CacheableDir<'_>,
		kept_through: Option<Uuid>,
	) -> Result<(), Vec<CacheError>> {
		let held = self.roots_held_whole().map_err(|e| vec![*e])?;
		if held.is_empty() {
			return Ok(());
		}
		if let Some(seed) = kept_through {
			let keepers: HashMap<Uuid, ()> = held
				.into_iter()
				.filter(|root| self.sync_roots.contains_key(root))
				.map(|root| (root, ()))
				.collect();
			let kept = self
				.in_any_sync_root(seed, &keepers)
				.map_err(|e| db_err_vec(e, format!("checking sync-root membership of {seed}")))?;
			if kept {
				return Ok(());
			}
		}
		let mut landing = self.roots_holding(dir.parent)?;
		landing.push(dir.uuid);
		self.forget_listed_roots_among(&landing)
			.map_err(|e| vec![*e])
	}

	/// The roots an item put under `parent` joins, for the listed-roots record: `parent` and every
	/// cached ancestor of it. Every row under a root the cache holds whole is cached, so the walk
	/// reaches each such root that holds `parent`.
	fn roots_holding(&self, parent: Uuid) -> Result<Vec<Uuid>, Vec<CacheError>> {
		let mut holding = self
			.ancestors_of(parent)
			.map_err(|e| db_err_vec(e, format!("reading the ancestry of {parent}")))?;
		holding.push(parent);
		Ok(holding)
	}

	/// Before a socket event upserts `dir` into a sync root, take the roots it lands in out of the
	/// converged-roots record and schedule their relist (see [`hold_short`](Self::hold_short)),
	/// unless a converged, registered root already holds `kept_through`: the rule of
	/// [`forget_listings_unless_kept`](Self::forget_listings_unless_kept), held against the roots
	/// the drain keeps current rather than those an add may skip the relist for.
	fn unconverge_unless_kept(
		&mut self,
		dir: &CacheableDir<'_>,
		kept_through: Option<Uuid>,
	) -> Result<(), Vec<CacheError>> {
		if let Some(seed) = kept_through {
			let keepers: HashMap<Uuid, ()> = self
				.converged_roots()
				.map_err(|e| vec![*e])?
				.into_iter()
				.filter(|root| self.sync_roots.contains_key(root))
				.map(|root| (root, ()))
				.collect();
			let kept = self
				.in_any_sync_root(seed, &keepers)
				.map_err(|e| db_err_vec(e, format!("checking sync-root membership of {seed}")))?;
			if kept {
				return Ok(());
			}
		}
		let mut landing = self.roots_holding(dir.parent)?;
		landing.push(dir.uuid);
		self.hold_short(&landing)
	}

	/// Take the registered sync roots among `roots` out of the converged-roots record ahead of a
	/// socket write that leaves their rows short of the remote, or holding a version it replaced,
	/// and (re)schedule their relist [`SHORT_ROOTS_SETTLE`] from now: until a listing taken then
	/// commits, no sync pass may plan against them. In the drain's bulk transaction the record
	/// write rolls back with the batch; the schedule stays, which costs at most a relist.
	fn hold_short(&mut self, roots: &[Uuid]) -> Result<(), Vec<CacheError>> {
		let registered: Vec<Uuid> = roots
			.iter()
			.copied()
			.filter(|root| self.sync_roots.contains_key(root))
			.collect();
		if registered.is_empty() {
			return Ok(());
		}
		self.drop_converged_roots(&registered)
			.map_err(|e| vec![*e])?;
		let due = TimerInstant::now() + SHORT_ROOTS_SETTLE;
		let short = self.short_roots.get_or_insert_with(|| ShortRoots {
			roots: Vec::new(),
			due,
		});
		short.due = due;
		for root in registered {
			if !short.roots.contains(&root) {
				short.roots.push(root);
			}
		}
		tracing::debug!(
			"a socket event left sync roots {:?} short; relisting them in {SHORT_ROOTS_SETTLE:?}",
			short.roots
		);
		Ok(())
	}

	/// The relist [`hold_short`](Self::hold_short) scheduled is due: record the resync that lists
	/// every root, and run it. A write that leaves roots short from here on schedules its own.
	async fn relist_short_roots(&mut self) {
		self.short_roots = None;
		self.mark_needs_resync_surfacing_errors();
		self.maybe_run_resync().await;
	}

	/// Upsert the dir of a socket `New`, `Restored` or `Changed`, gated like every socket upsert,
	/// taking the roots it lands in out of the listed-roots record unless `kept_through` is held
	/// (see [`forget_listings_unless_kept`](Self::forget_listings_unless_kept)).
	fn upsert_event_dir(
		&mut self,
		dir: &CacheableDir<'_>,
		kept_through: Option<Uuid>,
		trust: EventTrust,
	) -> Result<(), Vec<CacheError>> {
		// Skip the upsert for an out-of-root dir, but still advance the watermark. A dir that IS
		// itself a sync root is the exception (same as the Move arm): a root whose own parent is
		// out-of-root must still apply its own New/Changed, else its metadata goes stale.
		if trust == EventTrust::Checked
			&& !self.sync_roots.contains_key(&dir.uuid)
			&& !self.parent_in_sync_root(dir.parent)?
		{
			return Ok(());
		}
		if trust == EventTrust::Checked {
			self.forget_listings_unless_kept(dir, kept_through)?;
			self.unconverge_unless_kept(dir, kept_through)?;
		}
		self.upsert_dirs(once(dir))
			.map_err(|e| db_err_vec(e, format!("failed to upsert dir: {}", dir.uuid)))
	}

	fn handle_file_event(
		&mut self,
		event: FileEvent,
		trust: EventTrust,
	) -> Result<(), Vec<CacheError>> {
		let changed = matches!(event, FileEvent::Changed(_));
		match event {
			FileEvent::New(file) | FileEvent::Changed(file) => {
				// skip the upsert for an out-of-root file, but still advance the watermark. (A
				// New/Changed has no prior in-root row to leave stale, unlike a Move — see below.)
				// A tracked FILE root is cached wherever it lives, so it bypasses the parent gate.
				if trust == EventTrust::Checked
					&& !self.file_roots.contains_key(&file.stable_uuid)
					&& !self.parent_in_sync_root(file.parent)?
				{
					return Ok(());
				}
				// A `Changed` of a file the cache holds no row for restores it, from the trash or as
				// an older version, and a version restore can leave the version it replaced cached
				// beside it, under the same lineage wherever that row is: no root holding either
				// is held whole after it.
				if changed
					&& trust == EventTrust::Checked
					&& self
						.stable_of_uuid(file.uuid)
						.map_err(|e| db_err_vec(e, format!("looking up file {}", file.uuid)))?
						.is_none()
				{
					let mut touched = self.roots_holding(file.parent)?;
					let replaced = self.uuids_of_stable(file.stable_uuid).map_err(|e| {
						db_err_vec(e, format!("looking up the lineage of file {}", file.uuid))
					})?;
					for uuid in replaced {
						touched.extend(self.ancestors_of(uuid).map_err(|e| {
							db_err_vec(e, format!("reading the ancestry of file {uuid}"))
						})?);
					}
					self.forget_listed_roots_among(&touched)
						.map_err(|e| vec![*e])?;
					self.hold_short(&touched)?;
				}
				self.upsert_files(once(&file)).map_err(|e| {
					// Identify the item by uuid only — the file payload carries the FileKey, which must
					// never reach an error string or log.
					db_err_vec(e, format!("failed to upsert file: {}", file.uuid))
				})
			}
			FileEvent::Move(file) => {
				// A move WITHIN/INTO a sync root re-parents (upsert). A move OUT of every sync root must
				// DELETE the now-stale cached row: skipping would leave the item under its
				// OLD parent, where a later cascade-delete of that parent would wrongly remove a still-live
				// item. delete-of-missing is a no-op if it was never cached; dispatch still notifies the
				// old root via the pre-move parent snapshot.
				//
				// EXCEPTION, as for a dir that IS a sync root: a tracked FILE root follows its file
				// wherever it moves, so it is upserted, never deleted.
				if trust == EventTrust::TrustedSynthetic
					|| self.file_roots.contains_key(&file.stable_uuid)
					|| self.parent_in_sync_root(file.parent)?
				{
					self.upsert_files(once(&file)).map_err(|e| {
						// uuid only — the file payload carries the FileKey (never log key material).
						db_err_vec(e, format!("failed to upsert moved file: {}", file.uuid))
					})
				} else {
					self.delete_items(once(file.uuid)).map_err(|e| {
						db_err_vec(e, format!("failed to delete moved-out file: {}", file.uuid))
					})
				}
			}
			FileEvent::Removed(uuid) => self
				.delete_items(once(uuid))
				.map_err(|e| db_err_vec(e, format!("failed to delete file with uuid: {}", uuid))),
			// An EDIT of a TRACKED lineage — `fileTrash` with a successor on a versioning-disabled
			// account, `fileArchived` with one otherwise — is an identity update, not a removal:
			// the row is re-filed under the successor uuid (or, if the paired `fileNew` already
			// landed, the superseded row is dropped in favour of the fresh one). Which lineage
			// that is comes from OUR row for `uuid`, never from the event: with a successor the
			// event's stable id names the thing that retires, and on a versioning-disabled
			// account the server mints the trashed row a fresh one at that moment — it must, or
			// a `fileTrash` naming the lineage next to the successor's `fileNew` naming it too
			// would let a stable-keyed consumer tombstone the live file. The file root itself is
			// never dropped here — a genuine trash (`new_uuid: None`) can be undone by a restore,
			// and the registration's owner learns of it through the dispatch. Everything
			// untracked keeps the historical behaviour: both events delete the row.
			FileEvent::Trashed { uuid, new_uuid, .. }
			| FileEvent::Archived { uuid, new_uuid, .. } => {
				let lineage = match new_uuid {
					Some(_) => self.stable_of_uuid(uuid).map_err(|e| {
						db_err_vec(
							e,
							format!("resolving the lineage of superseded file {uuid}"),
						)
					})?,
					None => None,
				};
				match new_uuid {
					Some(new_uuid)
						if lineage.is_some_and(|stable| self.file_roots.contains_key(&stable)) =>
					{
						self.supersede_file_uuid(uuid, new_uuid)
							.map_err(|e| db_err_vec(e, format!("superseding tracked file {uuid}")))
					}
					_ => self.delete_items(once(uuid)).map_err(|e| {
						db_err_vec(e, format!("failed to trash file with uuid: {uuid}"))
					}),
				}
			}
			FileEvent::MetadataChanged { uuid, meta } => {
				self.update_file_meta(uuid, &meta).map_err(|e| {
					// uuid only — `meta` holds the FileKey; never serialize it into an error/log.
					db_err_vec(e, format!("updating file meta for uuid: {uuid}"))
				})
			}
		}
	}

	fn handle_dir_event(
		&mut self,
		event: DirEvent,
		trust: EventTrust,
	) -> Result<(), Vec<CacheError>> {
		match event {
			// What a registered root held whole must hold for the dir to leave the listed-roots
			// record standing: for a created dir, which has no contents yet, its parent;
			DirEvent::New(dir) => self.upsert_event_dir(&dir, Some(dir.parent), trust),
			// for a restored one nothing, as the trash cascaded its contents out of the cache and
			// the restore does not send them again;
			DirEvent::Restored(dir) => self.upsert_event_dir(&dir, None, trust),
			// for a changed one the dir itself, its contents where they were.
			DirEvent::Changed(dir) => self.upsert_event_dir(&dir, Some(dir.uuid), trust),
			DirEvent::Move(dir) => {
				// As for files: a move OUT of every sync root deletes the stale cached
				// subtree (cascade handles its children) rather than leaving it under the old parent.
				//
				// EXCEPTION: a dir that IS itself a sync root must be UPSERTED (re-parented), never
				// deleted — it stays a configured root wherever it moves, so its subtree must survive. The
				// parent gate would otherwise see its new (out-of-root) parent and wrongly wipe the whole
				// root. (Files are never sync roots, so the file arm above needs no such check.)
				if trust == EventTrust::TrustedSynthetic
					|| self.sync_roots.contains_key(&dir.uuid)
					|| self.parent_in_sync_root(dir.parent)?
				{
					if trust == EventTrust::Checked {
						self.forget_listings_unless_kept(&dir, Some(dir.uuid))?;
						self.unconverge_unless_kept(&dir, Some(dir.uuid))?;
					}
					self.upsert_dirs(once(&dir)).map_err(|e| {
						db_err_vec(e, format!("failed to upsert moved dir: {}", dir.uuid))
					})
				} else {
					// The cascade also wipes any nested sync root under this dir, so drop + notify them
					// here (as the Removed arm does) — otherwise a nested root lingers as a zombie.
					let deleted_roots = self.sync_roots_deleted_by(dir.uuid);
					self.delete_items(once(dir.uuid)).map_err(|e| {
						db_err_vec(e, format!("failed to delete moved-out dir: {}", dir.uuid))
					})?;
					self.handle_deleted_sync_roots(deleted_roots);
					Ok(())
				}
			}
			DirEvent::Removed(uuid) => {
				// snapshot which sync roots this removal drops (the target itself, or — via the
				// cascade trigger — nested roots under it) BEFORE the delete erases their ancestry, then
				// drop + notify only once the delete actually lands.
				let deleted_roots = self.sync_roots_deleted_by(uuid);
				self.delete_items(once(uuid)).map_err(|e| {
					db_err_vec(e, format!("failed to delete dir with uuid: {}", uuid))
				})?;
				self.handle_deleted_sync_roots(deleted_roots);
				Ok(())
			}
			DirEvent::MetadataChanged { uuid, meta } => self
				.update_dir_name(uuid, &meta)
				.map_err(|e| db_err_vec(e, format!("failed to update dir name for uuid: {uuid}"))),
			DirEvent::ColorChanged { uuid, color } => {
				self.update_dir_color(uuid, &color).map_err(|e| {
					db_err_vec(
						e,
						format!(
							"failed to update dir color for uuid {} and color {:?}",
							uuid, color
						),
					)
				})
			}
		}
	}

	fn handle_global_event(&mut self, event: GlobalEvent) -> Result<(), Vec<CacheError>> {
		match event {
			GlobalEvent::DeleteAll => {
				self.delete_all_non_root().map_err(|e| {
					db_err_vec(
						e,
						"failed to delete all non-root items from cache".to_string(),
					)
				})?;
				// The wipe also removed the ancestry rows the membership gate walks, so every subsequent
				// live event for a configured sync root would be dropped until a resync re-lists it.
				// Schedule one (the next drain's maybe_run_resync heals it). Whole-account mode keeps its
				// account-root row, so a resync there just re-lists the now-empty drive — also correct.
				self.mark_needs_resync().map_err(|e| vec![*e])
			}
			GlobalEvent::TrashEmpty => {
				Ok(())
				// noop, we don't track trashed items
			}
			GlobalEvent::DeleteVersioned => {
				Ok(())
				// todo, implement version tracking
			}
		}
	}

	fn handle_manual_event(&mut self, event: ManualEvent) -> Result<(), Vec<CacheError>> {
		match event {
			ManualEvent::ListDirRecursive(dirs, files) => {
				// The upserts are not ordered against the watermark and can put back what a listed
				// root no longer has, so no root is held whole after them.
				self.forget_listed_roots().map_err(|e| vec![*e])?;
				// Nor converged: the record goes whole, as the listing names no root, and no relist is
				// scheduled (see `converged_roots_on`).
				self.reset_converged_roots().map_err(|e| vec![*e])?;
				// Eagerly convert FIRST (collecting any per-item conversion errors), then upsert, so a DB
				// error on the bulk insert is surfaced ALONGSIDE the conversion errors rather than
				// discarding the ones accumulated so far.
				let mut errors = Vec::new();
				// A manual listing is not scoped to a sync root, so it has no root's records to replace.
				let (cdirs, cfiles) = convert_listing(dirs, files, &mut errors, &mut Vec::new());
				if let Err(e) = self.upsert_dirs(cdirs.iter()) {
					errors.push(CacheError::db(
						e,
						"failed bulk-inserting listed dirs".to_string(),
					));
				} else if let Err(e) = self.upsert_files(cfiles.iter()) {
					errors.push(CacheError::db(
						e,
						"failed bulk-inserting listed files".to_string(),
					));
				}
				if errors.is_empty() {
					Ok(())
				} else {
					Err(errors)
				}
			}
		}
	}
}

/// Convert a freshly-listed remote subtree into owned cacheables. A record that cannot be made
/// cacheable is skipped and surfaced (see [`convert_dir`]).
fn convert_listing(
	dirs: Vec<RemoteDirectory>,
	files: Vec<RemoteFile>,
	errors: &mut Vec<CacheError>,
	undecodable: &mut Vec<UndecodableItem>,
) -> (Vec<CacheableDir<'static>>, Vec<CacheableFile<'static>>) {
	let cacheable_dirs = dirs
		.into_iter()
		.filter_map(|dir| convert_dir(dir, errors, undecodable))
		.collect();
	let cacheable_files = files
		.into_iter()
		.filter_map(|file| convert_file(file, errors, undecodable))
		.collect();
	(cacheable_dirs, cacheable_files)
}

/// Convert a listed remote dir into its owned cacheable form. A record that cannot be made cacheable
/// (e.g. a non-uuid parent) is pushed to `errors` (non-fatal) and skipped, so one bad record never
/// aborts the whole resync. One skipped because its metadata did not decode is ALSO pushed to
/// `undecodable`: it still exists, and a caller listing a sync root keeps that on record (see
/// [`UndecodableItem`]).
fn convert_dir(
	dir: RemoteDirectory,
	errors: &mut Vec<CacheError>,
	undecodable: &mut Vec<UndecodableItem>,
) -> Option<CacheableDir<'static>> {
	match CacheableDir::try_from(dir) {
		Ok(cacheable) => Some(cacheable),
		Err((dir, e)) => {
			if let (CacheableConversionError::MetadataNotDecrypted(_), ParentUuid::Uuid(parent)) =
				(&e, &dir.parent)
			{
				undecodable.push(UndecodableItem {
					uuid: dir.uuid,
					parent: *parent,
					stable_uuid: None,
				});
			}
			errors.push(CacheError::dir_cacheable_conversion(dir, e.into()));
			None
		}
	}
}

/// [`convert_dir`] for a listed remote file.
fn convert_file(
	file: RemoteFile,
	errors: &mut Vec<CacheError>,
	undecodable: &mut Vec<UndecodableItem>,
) -> Option<CacheableFile<'static>> {
	match CacheableFile::try_from(file) {
		Ok(cacheable) => Some(cacheable),
		Err((file, e)) => {
			if let (CacheableConversionError::MetadataNotDecrypted(_), ParentUuid::Uuid(parent)) =
				(&e, &file.parent)
			{
				undecodable.push(UndecodableItem {
					uuid: file.uuid,
					parent: *parent,
					stable_uuid: Some(file.stable_uuid),
				});
			}
			errors.push(CacheError::file_cacheable_conversion(file, e.into()));
			None
		}
	}
}

fn db_err_vec(error: rusqlite::Error, context: String) -> Vec<CacheError> {
	vec![CacheError::db(error, context)]
}

/// The target uuid whose PRE-apply parent the dispatcher must snapshot — only delete/move events erase
/// or rewrite the parent; everything else resolves from the post-apply `items` state.
fn dispatch_presnapshot_target(event: &CacheEventType<'_>) -> Option<Uuid> {
	match event {
		CacheEventType::File(FileEvent::Move(f)) => Some(f.uuid),
		CacheEventType::File(
			FileEvent::Removed(uuid)
			| FileEvent::Archived { uuid, .. }
			| FileEvent::Trashed { uuid, .. },
		) => Some(*uuid),
		CacheEventType::Dir(DirEvent::Move(d)) => Some(d.uuid),
		CacheEventType::Dir(DirEvent::Removed(uuid)) => Some(*uuid),
		_ => None,
	}
}

mod event;
mod reach;
mod stage;
pub(crate) use reach::ResyncReach;
// The applied-event types are part of the public API (the `SyncRootCallback` receives `&CacheEvent`).
pub use event::{CacheEvent, CacheEventType, DirEvent, FileEvent, GlobalEvent};
// Internal only: the channel-carried wrapper never reaches a callback.
pub(crate) use event::CacheEventMaybeDecrypted;

#[cfg(test)]
mod tests;
