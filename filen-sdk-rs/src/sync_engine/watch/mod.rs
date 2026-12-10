//! The continuous engine: react to local and remote changes by running a debounced sync pass,
//! plus a periodic safety-net pass.
//!
//! Two trigger sources feed one "dirty" signal: a `notify` filesystem watcher on the local root,
//! and a cache sync-root subscription for remote changes. A burst is debounced (coalesced) into a
//! single [`sync_once`](super::SyncEngine::sync_once). A periodic tick re-syncs regardless, so
//! anything the watcher coalesces or drops (FSEvents/inotify are best-effort) is still caught; how
//! often it runs scales with what a whole-tree pass costs this pair (see
//! [`WatchConfig::safety_net`]), since that tick is the only pass an idle pair runs.
//!
//! Neither trigger source is required. A filesystem watcher that cannot start or cannot cover the
//! whole tree (on Linux, typically a tree with more directories than `fs.inotify.max_user_watches`
//! allows) and a cache subscription the cache refuses are logged, recorded on the
//! [`WatchStatus`], and leave that side on the safety net alone — a slower sync, not none. A
//! watcher error at runtime is recorded the same way, and wakes the loop for a pass. A refused
//! subscription is asked for again after every pass that succeeds, until the cache takes it.
//!
//! The watcher follows no symlink or junction below the root. Each directory outside the root that
//! the passes walk through one gets a watch of its own once a pass has walked it, at the path of the
//! link that won it (see `LocalWatch::watch_outside`), so a link the scan treats as a loop or an
//! alias is never gone through. A change made in such a directory before its watch began produces
//! no event, so the pass after that re-reads the directory. The watch is begun again after a pass
//! that finds another directory at the link's path (the link retargeted, or its target replaced),
//! or the watch gone. One the OS has no watch left for is left to the safety-net pass.
//!
//! A watcher that covers the whole tree still does not see everything the scan reads: a change
//! made on an SMB share by its server or another client is reported only as far as the server
//! sends change notifications. Nothing marks the watch degraded for it: such changes are synced
//! by the safety-net pass alone.
//!
//! Self-induced changes (the engine's own writes/uploads) re-trigger the watcher and the cache
//! subscription; that costs at most one extra pass, which the baseline recognizes as already
//! synced and no-ops. The engine's own *staging* writes — download temp files and the quarantine
//! bin — are filtered out instead (see [`triggers_pass`]): they are never content the next pass
//! would act on, so a pass for them is pure waste.
//!
//! A pair that is ALREADY paused cannot be watched — [`watch`](super::SyncEngine::watch) refuses
//! it, so a handle whose loop runs nothing is never handed out. Pausing a pair whose watch is
//! mid-pass reaches into that pass exactly as it does for a one-shot
//! [`sync_once`](super::SyncEngine::sync_once) (see
//! [`pause_pair_with`](super::SyncEngine::pause_pair_with)): it parks, or it unwinds. While a pair is
//! [`paused`](super::SyncEngine::pause_pair) under a running watch the loop runs no passes and leaves
//! the dirty signal alone, so it is still pending when the pair resumes: whatever happened during
//! the pause is picked up by the first pass afterwards — including the remainder of a pass the
//! pause itself cut short, which re-arms that signal on its way out. The watcher and the cache
//! subscription are left registered throughout — tearing either down would cost a full relist to
//! rebuild.

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::{
	borrow::Cow,
	collections::{BTreeMap, BTreeSet},
	ffi::OsStr,
	fmt::Display,
	io, mem,
	path::{Path, PathBuf},
	sync::Arc,
	time::Duration,
};

use filen_macros::js_type;
use notify::{EventHandler, PathOp, RecursiveMode, Watcher};
#[cfg(windows)]
use same_file::Handle;
use tokio::{sync::Notify, time::Instant};
use tracing::Instrument;
use uuid::Uuid;

#[cfg(windows)]
use super::changes::names_unlisted_short_name;
use super::{
	SyncEvent, SyncObserver, SyncReport,
	apply::local_path,
	baseline::PairId,
	changes::{FullPassReason, PairChanges, WatchId, removes_root},
	engine::SyncEngine,
	events::PassObserver,
	problem::{self, SyncFailure, SyncFailureStep},
	scan::{PairRoot, QUARANTINE_DIR, is_account_data, is_legacy_trash},
};
use crate::{
	Error, ErrorKind,
	auth::Client,
	cache::{SyncRootCallback, SyncRootHandle},
	io::DOWNLOAD_TMP_EXT,
	socket::{DecryptedSocketEvent, ListenerHandle},
};

/// Default quiet window a burst of change events is coalesced over before a sync pass runs.
pub const DEBOUNCE: Duration = Duration::from_millis(800);
/// How many debounce windows a burst of change events may hold a pass off for, whether or not it
/// ever goes quiet. A tree something writes into continuously — a build directory, a log — never
/// does, and the quiet window alone would hold the pass for as long as the writing lasts.
pub const MAX_DEBOUNCE_BURST: u32 = 8;
/// Default FLOOR for the periodic whole-tree pass — the backstop for anything the watchers miss or
/// coalesce. The interval actually used scales up from here with what such a pass costs this pair
/// (see [`net_interval`]).
pub const SAFETY_NET: Duration = Duration::from_secs(300);
/// How much wall time the safety net leaves between whole-tree passes per unit of time one COSTS:
/// a 1 % duty cycle, so a pair never spends more than about a hundredth of its life re-reading
/// itself for a change nothing announced.
const SAFETY_NET_DUTY: u32 = 100;
/// Ceiling on that scaled interval, however long a whole-tree pass takes: beyond this the backstop
/// is too rare to be one. A pair whose pass costs more than `MAX_SAFETY_NET / SAFETY_NET_DUTY`
/// (3.6 min) therefore runs a hotter duty cycle than 1 % — the deliberate trade, since a change no
/// notification carried must not wait most of a day to be found.
const MAX_SAFETY_NET: Duration = Duration::from_secs(6 * 60 * 60);
/// Delay after the first failed pass; doubles per consecutive failure up to [`MAX_BACKOFF`].
const BASE_BACKOFF: Duration = Duration::from_secs(2);
/// Ceiling on that backoff, so a persistent failure still retries about as often as the safety net.
const MAX_BACKOFF: Duration = Duration::from_secs(300);

/// The timings a continuous watch runs on. [`Default`] is what [`SyncEngine::watch`] and
/// [`SyncEngine::watch_observed`] use; [`SyncEngine::watch_with`] takes an explicit one — mainly so
/// a test can drive the loop faster than the production cadence, but also for a caller that wants a
/// tighter safety net (a shared folder several devices write to) or a looser one (a metered link).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WatchConfig {
	/// Quiet window a burst of change events is coalesced over before one pass runs. Every event
	/// restarts it, so a continuous stream of writes syncs once it stops, not repeatedly during.
	/// Must be non-zero: a zero debounce turns every filesystem event into its own pass.
	pub debounce: Duration,
	/// The FLOOR for how long after the last whole-tree pass another runs regardless of any trigger
	/// — the backstop for what the FS watcher and the cache subscription miss or coalesce. An
	/// event-triggered pass pushes the next net pass out by a full interval instead of being
	/// trailed by a redundant one. Must exceed [`debounce`](Self::debounce): a safety net inside the
	/// coalescing window would keep firing before a burst could ever settle.
	///
	/// The interval the loop actually waits is derived from this and from what READING both sides
	/// whole last cost this pair (`SyncReport::read_cost` — the baseline, the scan, the snapshot
	/// and the view, never the transfers or a wait for the drive-write lock): `SAFETY_NET_DUTY`
	/// (100) times that duration, clamped to this floor and to `MAX_SAFETY_NET` (6 h). A small pair
	/// measures a read in milliseconds and so keeps
	/// exactly this cadence; a pair large enough for a pass to take seconds polls proportionally
	/// less often, because that tick is the only work an idle pair does and a fixed interval would
	/// spend hours of CPU a day on a tree nothing is changing. A value above the ceiling is
	/// honoured as the floor it is: the caller asked for a slower backstop.
	pub safety_net: Duration,
}

impl Default for WatchConfig {
	fn default() -> Self {
		Self {
			debounce: DEBOUNCE,
			safety_net: SAFETY_NET,
		}
	}
}

impl WatchConfig {
	/// Reject a configuration the loop cannot honour, at `watch_with` time rather than as a
	/// misbehaving background task nobody is watching.
	fn validate(&self) -> Result<(), Error> {
		if self.debounce.is_zero() {
			return Err(Error::custom(
				ErrorKind::InvalidState,
				"watch debounce must be greater than zero",
			));
		}
		if self.safety_net <= self.debounce {
			return Err(Error::custom(
				ErrorKind::InvalidState,
				format!(
					"watch safety net ({:?}) must be longer than the debounce ({:?})",
					self.safety_net, self.debounce
				),
			));
		}
		Ok(())
	}
}

/// An active continuous sync. Dropping it stops the background loop, and with it the FS watcher and
/// the cache subscription, which live as long as the loop does; [`stop`](Self::stop) does the same
/// but waits for the loop to finish.
///
/// The loop can also end on its own, when the pair is removed underneath it (see
/// [`SyncEngine::remove_pair`](super::SyncEngine::remove_pair)); the handle stays usable either
/// way, and [`status`](Self::status) says which of the two it was (see [`WatchState`]).
pub struct WatchHandle {
	// Dropping the sender closes the channel, which breaks the loop's shutdown select arm.
	shutdown: tokio::sync::oneshot::Sender<()>,
	// Resolves when the background loop has returned; `stop` awaits it.
	loop_done: crate::runtime::TaskJoin<()>,
	status: tokio::sync::watch::Receiver<WatchStatus>,
}

impl WatchHandle {
	/// Stop the watch and wait for the background loop to finish (up to one in-flight pass), so a
	/// caller can be sure nothing is still touching either side when this returns. Dropping the
	/// handle stops the loop too, but does not wait for it.
	///
	/// A pass PARKED on a [`pause`](super::SyncEngine::pause_pair) does not hold either of those
	/// open: stopping the watch gives that pass's transfers up (as
	/// [`cancel_paused_actions`](super::SyncEngine::cancel_paused_actions) would) so it can unwind
	/// and release the drive-write lock — including a pause that lands after this was called, which
	/// is the one nobody is left to reverse. The pair itself stays paused. Nor does a pass waiting
	/// for the cache to finish listing the pair's remote folder: it ends at once, failed as a wait
	/// that ran out is.
	pub async fn stop(self) {
		let Self {
			shutdown,
			loop_done,
			status: _status,
		} = self;
		drop(shutdown);
		// The loop only fails to join if it panicked; nothing left to wait for either way.
		let _ = loop_done.await;
	}

	/// Watch the loop's health: every completed pass publishes a [`WatchStatus`], so a caller can
	/// react to a watch that is failing (its passes error out) instead of only seeing it go quiet.
	pub fn status(&self) -> tokio::sync::watch::Receiver<WatchStatus> {
		self.status.clone()
	}
}

/// What a watch loop is doing right now — and, once it has ended, WHY, which is what a caller
/// cannot otherwise see coming.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[js_type(export, no_deser, no_default, napi)]
pub enum WatchState {
	/// Live: running passes, or waiting for the next trigger.
	#[default]
	Running,
	/// Live but idle: the pair is [`paused`](super::SyncEngine::pause_pair), so the loop runs no
	/// passes until it is resumed. It keeps its filesystem watcher and cache subscription.
	/// Published once the loop reaches its idle poll, so a pass SUSPENDED part-way through by that
	/// same pause still reads as [`Running`](Self::Running) until it ends.
	Paused,
	/// Terminal — the watch was stopped: its handle was dropped or [`stop`](WatchHandle::stop)ped.
	Stopped,
	/// Terminal — the pair was removed underneath the loop (see
	/// [`SyncEngine::remove_pair`](super::SyncEngine::remove_pair)), so there was nothing left to
	/// sync. Neither side was touched by the removal itself.
	PairRemoved,
}

/// The health of a running watch, published after every pass. A pass failing outright (as opposed
/// to a single action inside it, which surfaces as [`SyncEvent::ActionFailed`]) is otherwise
/// invisible: the loop logs it and retries.
///
/// Not comparable: its failure holds an [`Error`], which is not.
#[derive(Debug, Clone, Default)]
#[js_type(export, no_deser, no_default, napi)]
pub struct WatchStatus {
	/// Passes that failed back to back; reset to zero by the next successful pass.
	pub consecutive_failures: u32,
	/// Why the last pass failed, or `None` while the watch is healthy. A pass that returned a report
	/// has the failure the report gives as its pass's ([`SyncReport::pass_failure`]): the lock's
	/// failure, or the failure it halted on or that stopped it at the store, which reads as what
	/// stopped it; the same failure as the pair's last pass failure in the bindings. One that failed
	/// outright has its error, at `""` and step [`Pass`](SyncFailureStep::Pass). Its error's
	/// [`kind`](Error::kind) is `Unauthenticated` when the server no longer accepts the session.
	pub last_failure: Option<SyncFailure>,
	/// What the loop is doing — including the two ways it can END, which a caller has no other way
	/// to tell apart.
	pub state: WatchState,
	/// Why the watch no longer hears about every LOCAL change as it happens, or `None` while the
	/// filesystem watcher covers the whole tree. Set when the watcher could not start or could not
	/// watch the whole tree, or reported an error while running (a directory created past the OS
	/// watch limit goes unwatched). Set too once the watch root is renamed, removed or replaced:
	/// seen by the watcher where it reports a change to the root itself, and otherwise by the check,
	/// before a pass narrows its read to what the watcher reported, that the directory at the
	/// root's path is still the one the watch started on, which also covers a root renamed or moved
	/// on Windows and an ancestor of it renamed on Linux; either way it says so with
	/// `FullPassReason::RootChanged`'s text. Local changes it misses are picked up by the
	/// safety-net pass. Holds the first error (or, for the root, why it lost coverage without one),
	/// and stays set for the life of the watch: the watcher does not recover the coverage it lost.
	pub local_events_degraded: Option<String>,
	/// Why the watch hears about no REMOTE changes as they happen, or `None` while its cache
	/// subscription is registered and the cache's socket is connected. Set when the cache refused
	/// the subscription: it holds the first refusal, and is cleared once a later attempt, made
	/// after a pass that succeeds, gets the subscription. Set too while the cache's socket is not
	/// connected (a firewall or proxy that blocks it, a server outage, a reconnect under way), and
	/// cleared as soon as it connects again; a socket still making its first connect as the watch
	/// subscribes gets a few seconds to do so first, so a launch does not flash it. Either way
	/// remote changes are then picked up by the safety-net pass and by
	/// [`request_pass`](super::SyncEngine::request_pass), which have the cache catch up with the
	/// server first.
	pub remote_events_degraded: Option<String>,
}

impl SyncEngine {
	/// Start a continuous sync of `pair`: an immediate pass, then a debounced pass on every local
	/// or remote change, plus a periodic safety-net pass. Returns a [`WatchHandle`] that stops
	/// everything when dropped. Requires a multi-threaded runtime (it spawns a background task).
	///
	/// A [`paused`](Self::pause_pair) pair cannot be watched: starting a watch on one is an error,
	/// because a handle whose loop is doing nothing (and says nothing about why) is indistinguishable
	/// from a broken watch. Resume the pair first, then watch it.
	pub async fn watch(self: Arc<Self>, pair: PairId) -> Result<WatchHandle, Error> {
		self.watch_observed(pair, Box::new(|_| {})).await
	}

	/// Like [`watch`](Self::watch), but `observer` receives a [`SyncEvent`] for everything every
	/// pass does (see [`SyncEvent`] for the order) — the only way to observe a continuous sync,
	/// which otherwise discards each pass's report. The observer is moved into the background task
	/// and called synchronously between async steps, so keep it quick (offload to a channel).
	pub async fn watch_observed(
		self: Arc<Self>,
		pair: PairId,
		observer: SyncObserver,
	) -> Result<WatchHandle, Error> {
		self.watch_with(pair, WatchConfig::default(), observer)
			.await
	}

	/// Like [`watch_observed`](Self::watch_observed), but on `config`'s timings instead of the
	/// defaults. Errors if the configuration is not one the loop can honour (see [`WatchConfig`]),
	/// and — like the other two — if the pair is paused.
	pub async fn watch_with(
		self: Arc<Self>,
		pair: PairId,
		config: WatchConfig,
		mut observer: SyncObserver,
	) -> Result<WatchHandle, Error> {
		self.watch_with_ids(pair, config, Box::new(move |_, event| observer(event)))
			.await
	}

	/// [`watch_with`](Self::watch_with), with each event handed to `observer` with the id of the
	/// pass it belongs to (see [`PassObserver`]).
	pub(super) async fn watch_with_ids(
		self: Arc<Self>,
		pair: PairId,
		config: WatchConfig,
		observer: PassObserver,
	) -> Result<WatchHandle, Error> {
		config.validate()?;
		// The pair AND the signal that ends the loop, in one step: everything below — the cache
		// registration especially — takes real time, and a removal that lands during it must not
		// find the loop unsubscribed (see [`SyncEngine::watchable_pair`]).
		let (record, removed) = self.watchable_pair(pair).await?;
		let local_root = PathBuf::from(&record.local_root);

		// The pair's changelists. The local handler below records what changed into them and a pass
		// takes them; the engine holds the same ones, so a one-shot `sync_once` reads the same set.
		let changes = self.pair_changes(pair).await;
		// The pair's own doorbell rather than one of this watch's: the engine rings it too, when a
		// caller approves held deletions (`approve_deletions`).
		let dirty = changes.doorbell();
		// Rung by `request_pass` alone, and heard even through a failure backoff (see
		// `wait_for_next_pass`).
		let requested = changes.request_signal();
		// Created before either trigger source, so a source that fails to start can say so.
		let (status_tx, status_rx) = tokio::sync::watch::channel(WatchStatus::default());

		// Remote-change trigger: a cache sync-root subscription that pings on any committed batch.
		// Best-effort, like the engine's own subscription (see `SyncEngine::observe_pair`): without
		// it remote changes wait for the safety net, which is better than no watch at all.
		//
		// A doorbell only. WHAT changed remotely is recorded by the engine's own per-pair
		// subscription, which exists with or without a watch, so this one failing costs wake-ups,
		// never the remote changelist. One the cache refuses here (offline, say) is asked for again
		// after the passes that succeed, until it is granted (see [`RemoteDoorbell`]).
		let mut remote = RemoteDoorbell::new(pair, Arc::clone(&dirty));
		remote
			.subscribe(
				|callback| Arc::clone(&self.client).add_sync_root(record.remote_root, callback),
				&status_tx,
			)
			.await;

		// Local-change trigger: a recursive filesystem watcher on the local root. The watcher
		// reports every path under the one it was given, in that path's spelling (on Windows its
		// separators too), so it is given the very root it filters against: canonical, and
		// simplified as a registration stores it, whichever spelling the baseline holds.
		let watch_root = dunce::canonicalize(&local_root).unwrap_or_else(|_| local_root.clone());
		// No `.await` from here to the spawn below: the pair's local coverage is this watch's from
		// the moment `start_local_watch` begins it, and the guard it returns hands it to the loop
		// in the same poll, so a caller that gives up on this future never holds it. Were the guard
		// dropped anyway, it gives the coverage up (see [`LocalWatch`]).
		let local = start_local_watch::<notify::RecommendedWatcher>(
			pair,
			watch_root,
			local_root,
			self.pair_root(record.remote_root),
			Arc::clone(&dirty),
			&status_tx,
			Arc::clone(&changes),
		);

		let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
		let stop = Stop {
			handle: shutdown_rx,
			removed,
			handle_gone: false,
		};
		let engine = Arc::clone(&self);
		// Subscribed before the loop starts, so a change made while it sets itself up is still
		// pending for its first wait rather than lost.
		let rules = self.user_ignore_changes();
		// In the caller's span: every pass the loop runs logs `pair N`, and pair ids are per engine
		// database, so two engines in one process are otherwise indistinguishable in the log.
		let loop_done = crate::runtime::spawn_erased(
			run_loop(WatchLoop {
				engine,
				pair,
				config,
				dirty,
				requested,
				rules,
				stop,
				observer,
				status: status_tx,
				remote_root: record.remote_root,
				remote,
				local,
			})
			.in_current_span(),
		);

		Ok(WatchHandle {
			shutdown: shutdown_tx,
			loop_done,
			status: status_rx,
		})
	}
}

/// Everything that ends a watch: the handle going away (its shutdown sender dropped), and the pair
/// being removed underneath the loop. Both are checked wherever the loop waits, so neither is
/// delayed by a backoff or by a paused poll.
struct Stop {
	handle: tokio::sync::oneshot::Receiver<()>,
	removed: tokio::sync::watch::Receiver<bool>,
	/// Set once the handle's signal has been seen. A `oneshot::Receiver` PANICS if it is polled
	/// again after it completed, and the loop awaits [`ended`](Self::ended) more than once: the
	/// running pass races it, and whatever the loop waits on next races it again.
	handle_gone: bool,
}

impl Stop {
	/// Whether it was the PAIR going away that ended the loop, rather than the handle.
	fn pair_removed(&self) -> bool {
		*self.removed.borrow()
	}

	/// Resolves once the watch must end. Level-triggered on both signals, not edge-triggered: a
	/// stop that already happened ends every later wait too, however often this is called.
	async fn ended(&mut self) {
		if self.handle_gone || *self.removed.borrow() {
			return;
		}
		tokio::select! {
			biased;
			_ = &mut self.handle => self.handle_gone = true,
			// An error here means the engine dropped the signal — with the pair, or with itself.
			// Either way there is nothing left to sync.
			_ = self.removed.changed() => {}
		}
	}
}

/// Everything the background loop of one watch owns (see [`run_loop`]).
struct WatchLoop {
	engine: Arc<SyncEngine>,
	pair: PairId,
	config: WatchConfig,
	/// The one signal both trigger sources ring — the local watcher and the remote sync root — and
	/// the engine rings on an approval of held deletions: the pair's doorbell
	/// (`PairChanges::doorbell`).
	dirty: Arc<Notify>,
	/// Rung when a caller asks for a pass (`SyncEngine::request_pass`): the pair's request signal
	/// (`PairChanges::request_signal`).
	requested: Arc<Notify>,
	/// Changes whenever the engine's user ignore rules do.
	rules: tokio::sync::watch::Receiver<u64>,
	stop: Stop,
	observer: PassObserver,
	status: tokio::sync::watch::Sender<WatchStatus>,
	/// The pair's remote root, which [`remote`](Self::remote) subscribes to.
	remote_root: Uuid,
	/// The watch's own cache subscription for remote changes, which rings `dirty`.
	remote: RemoteDoorbell<SyncRootHandle>,
	/// The FS watcher and the pair's local coverage it gives, held for as long as the loop runs (see
	/// [`LocalWatch`]).
	local: LocalWatch<notify::RecommendedWatcher>,
}

/// The background loop: an initial pass, then debounced passes on `dirty`, plus a periodic pass,
/// until the watch is stopped or its pair removed (see [`Stop`]). A pass that fails outright backs
/// the loop off (see [`backoff`]) so a persistent error does not hot-loop at the debounce cadence;
/// that backoff is also the retry timer, since an outage over a quiescent tree produces no trigger
/// of its own.
async fn run_loop(watch: WatchLoop) {
	let WatchLoop {
		engine,
		pair,
		config,
		dirty,
		requested,
		mut rules,
		mut stop,
		mut observer,
		status,
		remote_root,
		mut remote,
		mut local,
	} = watch;
	let mut failures: u32 = 0;
	// Held from the first pass of a run of failures that could not reach the server until a pass
	// succeeds (see [`Reconnects`]).
	let mut reconnects: Option<Reconnects> = None;
	// When a pass last read both sides whole — what the safety net measures from (see [`net_due`]).
	// The initial pass below is one: a pair's first pass of a process has no changelist to narrow
	// itself with.
	let mut last_whole_pass = Instant::now();

	// How long the net leaves between whole-tree passes. It starts at the configured floor and is
	// re-derived from every pass that reads both sides (see [`net_interval`]): a pair can only learn
	// what its tree costs by reading it once.
	let mut net_every = config.safety_net;

	let mut safety_net = tokio::time::interval(net_every);
	safety_net.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
	safety_net.tick().await; // consume the immediate first tick (the initial pass below covers it)

	loop {
		if engine.is_paused(pair).await {
			// A closed channel just means nobody is watching the health any more.
			let _ = status.send_if_modified(|status| {
				let changed = status.state != WatchState::Paused;
				status.state = WatchState::Paused;
				changed
			});
			if !wait_while_paused(&mut stop, config.debounce).await {
				break;
			}
			continue;
		}

		// The backstop for anything both changelists silently missed: a pass that reads both sides
		// whole, at most `net_every` after the last one that did.
		if net_due(last_whole_pass, Instant::now(), net_every) {
			engine
				.force_full_pass(pair, FullPassReason::SafetyNet)
				.await;
		}
		// A connection made while the pass runs comes after whatever it failed on, so it counts
		// for the wait after it; one from before it does not.
		if let Some(reconnects) = &mut reconnects {
			reconnects.connected.mark_unchanged();
		}
		let PassEnd {
			error,
			owed,
			read_whole,
			read_cost,
		} = tokio::select! {
			outcome = run_pass(&engine, pair, observer.as_mut()) => outcome,
			// Never resolves: it only makes sure a pass PARKED on a suspension gives up when the
			// watch is stopped, so the pass above can finish and this loop can end. Without it a
			// stop (or a dropped handle) waits out the suspension's escalation window — for ever if
			// it has none — while the pass sits on the drive-write lock.
			() = unpark_on_stop(&engine, pair, &mut stop, config.debounce) => unreachable!(),
		};
		if read_whole {
			last_whole_pass = Instant::now();
			// What that READ cost is the only measurement anyone has of what this pair's tree costs,
			// so the net re-scales from it — the pass's own wall time would fold in its transfers,
			// its wait for the drive-write lock and any stretch a suspension parked it in, and one
			// big upload on a ten-item pair would push the backstop out to the ceiling. A changed
			// interval needs a new timer — a tokio `Interval` has a fixed period — and recreating it
			// here starts the wait from now, which is the same phase reset a successful pass does
			// just below.
			let scaled = net_interval(config.safety_net, read_cost);
			if scaled != net_every {
				tracing::debug!(
					"sync pair {pair}: reading both sides took {read_cost:?}, so the safety net moves from {net_every:?} to {scaled:?}"
				);
				net_every = scaled;
				safety_net = tokio::time::interval_at(Instant::now() + net_every, net_every);
				safety_net.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
			}
		}
		let succeeded = error.is_none();
		if succeeded {
			failures = 0;
			reconnects = None;
		} else {
			failures = failures.saturating_add(1);
		}
		if owed {
			// What that pass did not get to is still owed, and the trigger that started it went
			// with it. Re-arm the signal, so the wait below ends at the debounce and hands over to
			// the paused branch above — which runs the remainder the moment the pair resumes.
			// Without it the loop sits in that wait until the safety net fires, minutes after the
			// resume, with nothing else to wake it (the work it skipped changed neither side).
			dirty.notify_one();
		}
		let offline = reached_no_server(error.as_ref());
		if offline && reconnects.is_none() {
			reconnects = Reconnects::listen(&engine.client, pair).await;
		}
		settle_pass(
			&mut remote,
			|callback| Arc::clone(&engine.client).add_sync_root(remote_root, callback),
			&status,
			failures,
			error,
		)
		.await;
		// The directories outside the root as the passes now walk them, whatever this one did: a
		// pass that did not get as far as a plan leaves the last one's.
		local.watch_outside(pair, &engine.outside_dirs(pair).await, &status);
		// The net measures time since the last SUCCESSFUL pass, not since the last tick: a pass
		// that just succeeded has already done everything the net would do, so a tick that came
		// due during it buys nothing but a no-op pass right after. A FAILED pass deliberately
		// leaves the interval alone — its own retry timer is the backoff, and a run of failures
		// must not push the net out indefinitely. So does a pass a pause cut short: it did not
		// do what the net would have done either.
		if succeeded && !owed {
			safety_net.reset();
		}
		let delay = backoff(failures);
		if let Some(delay) = delay {
			tracing::warn!(
				"sync pair {pair}: {failures} consecutive failure(s); waiting {delay:?} before the next pass"
			);
		}

		if !wait_for_next_pass(
			&mut stop,
			&dirty,
			&requested,
			&mut safety_net,
			&mut rules,
			config.debounce,
			delay.map(|delay| Backoff {
				delay,
				reconnected: reconnects
					.as_mut()
					.filter(|_| offline)
					.map(|reconnects| &mut reconnects.connected),
			}),
		)
		.await
		{
			break;
		}
	}

	// The watcher goes away with this loop, so nothing records this pair's local changes any more:
	// until another watch starts, every pass reads the local side whole (see [`LocalWatch`]).
	drop(local);
	// The terminal state, and which of the two it is: a caller watching the health is otherwise
	// left waiting on a report that will never come, unable to tell a stopped loop from a quiet one
	// — or a watch it stopped itself from a pair that was taken out from under it.
	let ended = if stop.pair_removed() {
		WatchState::PairRemoved
	} else {
		WatchState::Stopped
	};
	status.send_modify(|status| status.state = ended);
}

/// Wait for the watch to be stopped, then keep cutting loose a pass PARKED on the pair's
/// suspension, or waiting for the cache to finish listing the pair's remote folder — and never
/// resolve, so this only ever ends the pass it is racing, never the wait for it.
///
/// A suspended pass comes back when the pair is resumed or its actions cancelled; a stopped watch
/// has nobody left to ask for either, so without this the loop (and [`WatchHandle::stop`], and the
/// drive-write lock the pass is holding) would wait out the suspension's escalation window, or for
/// ever if the pause was made with no window at all. Repeated on a `poll` timer rather than done
/// once, because a pause can land at any moment while the pass runs — including AFTER the stop,
/// which is exactly when there is nobody left to un-park it. Polled for the same reason
/// [`wait_while_paused`] is: the alternative is per-pair wakeup plumbing through the engine. A
/// pass waiting for the listing would otherwise hold the stop for up to the whole wait, 15
/// minutes; cut loose, it fails as a wait that ran out does.
async fn unpark_on_stop(engine: &SyncEngine, pair: PairId, stop: &mut Stop, poll: Duration) {
	stop.ended().await;
	loop {
		engine.cut_loose_pass(pair).await;
		tokio::time::sleep(poll).await;
	}
}

/// Wait out one poll interval while the pair is paused. Returns `false` if the watch was stopped.
///
/// Deliberately does NOT touch `dirty`: a change that happens while the pair is paused leaves its
/// signal pending, so the first pass after the resume is the one that catches up on the lot. The
/// pause itself is polled rather than signalled — the alternative is per-pair wakeup plumbing
/// through the engine to save a timer that fires at the debounce cadence.
async fn wait_while_paused(stop: &mut Stop, poll: Duration) -> bool {
	tokio::select! {
		biased;
		_ = stop.ended() => false,
		_ = tokio::time::sleep(poll) => true,
	}
}

/// Wait for the next pass to be due. Returns `false` if the watch was stopped instead.
///
/// After a failed pass that `backoff` delay *is* the whole wait: it is the retry timer, so a
/// persistent failure retries on the backoff schedule rather than falling through to whatever the
/// safety net or a change event happens to offer next. Only a caller's request (`requested`) cuts
/// it short: someone asked for this retry, typically after fixing what failed. So does a socket
/// connection ([`Backoff::reconnected`], see [`Reconnects`]) after a pass that could not reach
/// the server: the network that pass was missing is back, and nothing else would retry before the
/// backoff runs out, up to [`MAX_BACKOFF`] later. While healthy the
/// wait ends on the periodic safety-net tick, on new device-wide user ignore patterns (`rules`), or
/// on a change event or a request once the burst behind it has gone quiet for `debounce`. New
/// patterns are not debounced: they arrive one deliberate call at a time, and a burst of calls is
/// already one wake-up (the signal carries the latest version, not each one).
///
/// A burst that never goes quiet is coalesced for at most [`MAX_DEBOUNCE_BURST`] debounces, and a
/// safety-net tick that comes due while it is being coalesced ends the wait too: neither the quiet
/// window nor a continuous writer may postpone a pass indefinitely.
async fn wait_for_next_pass(
	stop: &mut Stop,
	dirty: &Notify,
	requested: &Notify,
	safety_net: &mut tokio::time::Interval,
	rules: &mut tokio::sync::watch::Receiver<u64>,
	debounce: Duration,
	backoff: Option<Backoff<'_>>,
) -> bool {
	if let Some(Backoff { delay, reconnected }) = backoff {
		return tokio::select! {
			biased;
			_ = stop.ended() => false,
			_ = requested.notified() => true,
			() = connection_after(reconnected) => true,
			_ = tokio::time::sleep(delay) => true,
		};
	}

	tokio::select! {
		biased;
		_ = stop.ended() => return false,
		_ = safety_net.tick() => {}
		_ = user_ignore_changed(rules) => {}
		_ = async {
			tokio::select! {
				_ = dirty.notified() => {}
				_ = requested.notified() => {}
			}
		} => {
			// Coalesce the burst: wait for `debounce` of quiet (each new event restarts it) — but
			// for no longer than `MAX_DEBOUNCE_BURST` debounces all told, and no longer than the
			// periodic pass was going to wait anyway. A tree something writes into continuously
			// never goes quiet, and with the quiet window as the only way out of this loop such a
			// tree never gets a pass at all.
			let cap = tokio::time::sleep(debounce * MAX_DEBOUNCE_BURST);
			tokio::pin!(cap);
			loop {
				tokio::select! {
					biased;
					_ = stop.ended() => return false,
					_ = &mut cap => break,
					_ = safety_net.tick() => break,
					_ = dirty.notified() => continue,
					_ = tokio::time::sleep(debounce) => break,
				}
			}
		}
	}
	true
}

/// Whether a pass with this failure could not reach the server: the transport's own error, a pass
/// halted because the remote was unavailable, or a lock request that got no answer, which all
/// carry a kind that [`ErrorKind::reached_no_server`]. Such a failure's retry also waits for the network to come back
/// (see [`Reconnects`]); every other one waits out its backoff.
fn reached_no_server(failure: Option<&SyncFailure>) -> bool {
	failure.is_some_and(|failure| failure.error.kind().reached_no_server())
}

/// The wait after a failed pass (see [`wait_for_next_pass`]).
struct Backoff<'a> {
	/// How long it lasts at most: [`backoff`] for the run of failures.
	delay: Duration,
	/// What ends it on a socket connection, for a pass that could not reach the server
	/// ([`reached_no_server`]); `None` for every other failure.
	reconnected: Option<&'a mut tokio::sync::watch::Receiver<()>>,
}

/// Resolves once `reconnected` has seen a socket connection it had not yet seen — never without
/// one, nor once its sender is gone with the socket listener, so neither can end a wait early.
async fn connection_after(reconnected: Option<&mut tokio::sync::watch::Receiver<()>>) {
	if let Some(reconnected) = reconnected
		&& reconnected.changed().await.is_ok()
	{
		return;
	}
	std::future::pending().await
}

/// The watch's own cache subscription for remote changes: a registration on the pair's remote
/// root whose callback rings the pair's doorbell when a batch of remote changes lands.
///
/// Asked for as the watch starts, and again after every pass that succeeds while the cache has
/// not granted it, until it does: a watch that started offline would otherwise hear remote
/// changes only on the safety net for the rest of its life. A subscribed watch asks nothing again,
/// so there is never a second registration, and the retry costs a healthy watch nothing. Generic
/// over the handle so the retry can be driven without a cache.
///
/// Once granted, it also keeps the status saying whether the cache's socket is connected (see
/// [`publish_remote_liveness`]), with a task that lives as long as the doorbell.
struct RemoteDoorbell<H> {
	pair: PairId,
	dirty: Arc<Notify>,
	handle: Option<H>,
	/// The task that publishes the cache's socket liveness, once there is a subscription.
	liveness: Option<tokio::task::AbortHandle>,
}

/// What a granted subscription says about whether its cache hears remote changes as they happen:
/// a receiver of its socket listener's liveness, or `None` when it has nothing to say (a test's
/// stand-in).
trait RemoteLiveness {
	fn liveness(&self) -> Option<tokio::sync::watch::Receiver<bool>>;
}

impl RemoteLiveness for SyncRootHandle {
	fn liveness(&self) -> Option<tokio::sync::watch::Receiver<bool>> {
		Some(self.remote_events().liveness())
	}
}

impl RemoteLiveness for () {
	fn liveness(&self) -> Option<tokio::sync::watch::Receiver<bool>> {
		None
	}
}

impl<H> Drop for RemoteDoorbell<H> {
	fn drop(&mut self) {
		if let Some(liveness) = &self.liveness {
			liveness.abort();
		}
	}
}

impl<H: RemoteLiveness> RemoteDoorbell<H> {
	fn new(pair: PairId, dirty: Arc<Notify>) -> Self {
		Self {
			pair,
			dirty,
			handle: None,
			liveness: None,
		}
	}

	/// Ask `subscribe` for the registration if there is none yet, with a callback that rings the
	/// doorbell, and record on `status` whether remote changes are heard: the first refusal is
	/// kept until one is granted, which clears it.
	async fn subscribe<F, Fut>(
		&mut self,
		subscribe: F,
		status: &tokio::sync::watch::Sender<WatchStatus>,
	) where
		F: FnOnce(SyncRootCallback) -> Fut,
		Fut: Future<Output = Result<H, Error>>,
	{
		if self.handle.is_some() {
			return;
		}
		let dirty = Arc::clone(&self.dirty);
		let callback: SyncRootCallback = Box::new(move |_events| {
			dirty.notify_one();
		});
		let pair = self.pair;
		match subscribe(callback).await {
			Ok(handle) => {
				status.send_if_modified(|status| status.remote_events_degraded.take().is_some());
				// From here the subscription's cache says whether remote changes are heard, and
				// this task is the only writer of the field.
				if let Some(live) = handle.liveness() {
					self.liveness = Some(
						crate::runtime::spawn_erased(publish_remote_liveness(
							pair,
							live,
							status.clone(),
						))
						.abort_handle(),
					);
				}
				self.handle = Some(handle);
			}
			Err(error) => {
				status.send_if_modified(|status| {
					if status.remote_events_degraded.is_some() {
						tracing::debug!(
							"sync pair {pair}: remote change notifications are still unavailable ({error})"
						);
						return false;
					}
					tracing::warn!(
						"sync pair {pair}: remote change notifications are unavailable ({error}); remote changes will sync on the safety net until the cache takes the subscription"
					);
					status.remote_events_degraded = Some(error.to_string());
					true
				});
			}
		}
	}
}

/// Why [`WatchStatus::remote_events_degraded`] is set while the cache's socket is not connected.
const SOCKET_NOT_CONNECTED: &str = "the cache's socket to the server is not connected, so no remote change is announced; remote changes sync on the safety net and on requested passes";

/// How long a cache socket that is not connected as a watch subscribes has to connect before the
/// status says so: its first connect is usually still under way then, at every launch, and a socket
/// that connects within this never shows as down.
const SOCKET_CONNECT_GRACE: Duration = Duration::from_secs(15);

/// Keep `status` saying whether the cache serving the watch's subscription hears remote changes as
/// they happen, from its socket listener's liveness `live`, until the cache drops the sender or the
/// doorbell that spawned this aborts it. Each change is published as it happens, so a socket that
/// stays down shows at once and one that comes back clears it, with no pass in between; a socket
/// not yet connected at the start shows as down only once [`SOCKET_CONNECT_GRACE`] passes without
/// it connecting.
async fn publish_remote_liveness(
	pair: PairId,
	mut live: tokio::sync::watch::Receiver<bool>,
	status: tokio::sync::watch::Sender<WatchStatus>,
) {
	if !*live.borrow_and_update()
		&& let Ok(Err(_)) = tokio::time::timeout(SOCKET_CONNECT_GRACE, live.changed()).await
	{
		return;
	}
	loop {
		let connected = *live.borrow_and_update();
		status.send_if_modified(|status| {
			let degraded = (!connected).then(|| SOCKET_NOT_CONNECTED.to_owned());
			if status.remote_events_degraded == degraded {
				return false;
			}
			if connected {
				tracing::info!("sync pair {pair}: the cache's socket is connected");
			} else {
				tracing::warn!("sync pair {pair}: {SOCKET_NOT_CONNECTED}");
			}
			status.remote_events_degraded = degraded;
			true
		});
		if live.changed().await.is_err() {
			return;
		}
	}
}

/// Hears every connection the client's socket makes, while a watch's passes cannot reach the
/// server: the signal that the network a failed pass was missing is back (see
/// [`wait_for_next_pass`]).
///
/// It asks nothing of the server. The listener only filters for the socket's `authSuccess`, the
/// event the cache reads as `Connected`. While the cache keeps the socket open for its
/// subscriptions, which is whenever any registration is live, it is one more callback on that
/// connection; only when nothing else holds the socket does the listener keep it trying to
/// connect, at the socket's own reconnect cadence, which is the probe the wake-up needs. A socket
/// that keeps dropping and reconnecting while the gateway stays down costs one pass per
/// reconnect; a socket that stays connected costs none.
///
/// Held from the first pass of a run of failures that could not reach the server to the next pass
/// that succeeds, and dropped then, which removes the listener. A socket that is connected already
/// when the listener is added answers it with a connection at once, so the first wait after it may
/// end straight away; from then on only a new connection, after the socket lost the last one, ends
/// a wait.
struct Reconnects {
	_listener: ListenerHandle,
	/// Marked changed on every connection; what the backoff wait listens to.
	connected: tokio::sync::watch::Receiver<()>,
}

impl Reconnects {
	/// Listen to `client`'s socket, or `None` (logged) if it takes no listener, which leaves the
	/// pair on its backoff alone.
	async fn listen(client: &Client, pair: PairId) -> Option<Self> {
		let (connection, connected) = tokio::sync::watch::channel(());
		let callback = Box::new(move |event: &DecryptedSocketEvent<'_>| {
			if matches!(event, DecryptedSocketEvent::AuthSuccess) {
				connection.send_replace(());
			}
		});
		match client
			.add_event_listener_sync(
				callback,
				Some(vec![Cow::Borrowed(
					DecryptedSocketEvent::AuthSuccess.event_type(),
				)]),
			)
			.await
		{
			Ok(listener) => Some(Self {
				_listener: listener,
				connected,
			}),
			Err(error) => {
				tracing::warn!(
					"sync pair {pair}: socket connections cannot be heard ({error}); the pair retries on its backoff alone"
				);
				None
			}
		}
	}
}

/// Resolves once the device-wide user ignore patterns have changed since `rules` last saw them —
/// never, once the engine that owns the signal is gone. A closed channel means this loop is on its
/// way out too (it holds the engine), so parking is what lets its stop signal end the wait, where a
/// ready arm would spin.
async fn user_ignore_changed(rules: &mut tokio::sync::watch::Receiver<u64>) {
	if rules.changed().await.is_err() {
		std::future::pending().await
	}
}

/// How long to wait before the next pass after `failures` consecutive failed ones: nothing while
/// healthy, then [`BASE_BACKOFF`] doubling per failure, capped at [`MAX_BACKOFF`].
pub fn backoff(failures: u32) -> Option<Duration> {
	let doublings = failures.checked_sub(1)?.min(31);
	Some((BASE_BACKOFF * 2u32.pow(doublings)).min(MAX_BACKOFF))
}

/// Run one pass, logging (not propagating) any failure — the loop is best-effort and the next
/// trigger or the periodic tick retries. `observer` receives this pass's [`SyncEvent`]s, each with
/// the pass's id.
///
/// Returns the pass's own error, if any (per-action errors inside a completed pass do not count on
/// their own; a drive lock it could not take does, so does a pass that found a side full — see
/// [`halted`](SyncReport::halted) — and so does one whose record of work already done could not be
/// written — `store_failed` — so the loop backs off rather than running into the same full disk or
/// wedged store at the debounce cadence), and whether it left work owed (see [`pass_outcome`]).
async fn run_pass(
	engine: &SyncEngine,
	pair: PairId,
	observer: &mut (dyn FnMut(u64, SyncEvent) + Send),
) -> PassEnd {
	match engine
		.sync_pass(pair, observer, super::engine::WhenIdle::Skip)
		.await
	{
		Ok(report) => {
			if !report.failures.is_empty() {
				tracing::warn!(
					"sync pair {pair}: {} action error(s)",
					report.failures.len()
				);
			}
			pass_outcome(&report)
		}
		Err(e) => {
			tracing::warn!("sync pair {pair} failed: {e}");
			// A pass that failed outright read nothing it could finish with, so the net is still
			// owed a whole-tree read; the engine has already forced the next pass full.
			PassEnd {
				error: Some(SyncFailure::new(
					"",
					SyncFailureStep::Pass,
					problem::of_pass(&e),
					Arc::new(e),
				)),
				owed: false,
				read_whole: false,
				read_cost: Duration::ZERO,
			}
		}
	}
}

/// What one finished pass means for the loop.
struct PassEnd {
	/// The pass's own failure, if any.
	error: Option<SyncFailure>,
	/// Whether a pause cut it short, leaving the loop owing a pass (see [`owes_a_pass`]).
	owed: bool,
	/// Whether it read both sides whole (see [`read_both_sides_whole`]).
	read_whole: bool,
	/// What READING both sides cost it (see [`SyncReport::read_cost`]) — what the net scales by.
	/// Zero on a pass that never finished reading, which is also one that never set `read_whole`.
	read_cost: Duration,
}

/// Whether this pass read both sides WHOLE — what the safety net measures from.
///
/// Which is exactly the pass that recorded WHY it had to (see
/// [`full_pass`](SyncReport::full_pass)): a pass with no reason narrowed its read to the paths its
/// changelists named, an idle wake ran no pass at all, and a pause can still cut either short. All
/// three leave the net owing the whole-tree read it exists to be the backstop for.
fn read_both_sides_whole(report: &SyncReport) -> bool {
	report.full_pass.is_some()
}

/// Whether the safety net is due: no pass has read both sides whole for a whole `every`.
///
/// Measured from the last such pass rather than taken from the interval's own tick, so a tree busy
/// enough to keep the loop woken by its own changes cannot starve the backstop, and so the net
/// counts what it exists for — a whole-tree read — rather than merely a pass having run.
fn net_due(last_whole_pass: Instant, now: Instant, every: Duration) -> bool {
	now.saturating_duration_since(last_whole_pass) >= every
}

/// How long the safety net waits between whole-tree passes, given the configured `floor` and what
/// the pair's last whole-tree READ `cost` (see [`SyncReport::read_cost`]): [`SAFETY_NET_DUTY`]
/// times that cost, never below the floor and never above [`MAX_SAFETY_NET`].
///
/// The net is the only pass an idle pair runs, so its interval is that pair's whole idle cost. A
/// fixed one cannot serve both ends: 300 s is free for a pair whose read is milliseconds and hours
/// of CPU a day for one whose read is tens of seconds. Scaling with the measured read cost makes
/// the idle duty cycle roughly constant instead — the floor keeps a small pair exactly as
/// responsive as it is today, and the ceiling keeps a huge one's backstop from drifting out to a
/// working day. It is the READ and not the pass: a pair with ten items whose one pass uploaded a
/// 5 GB file, or sat parked on a suspension for an hour, has learnt nothing about how expensive its
/// tree is to read, and must come back to the floor rather than to the ceiling.
///
/// A `floor` above the ceiling wins: a caller asking for a slower backstop than 6 h gets it, and
/// clamping to a max below the min would panic.
pub fn net_interval(floor: Duration, cost: Duration) -> Duration {
	cost.saturating_mul(SAFETY_NET_DUTY)
		.clamp(floor, floor.max(MAX_SAFETY_NET))
}

/// What a pass that returned a report means for the loop: its own failure, if any, and whether it
/// left work owed (see [`owes_a_pass`]).
///
/// A pass that could not take the drive lock returns a report but applied nothing, so it is a
/// failed pass. Its backoff is the retry timer, which is why it owes no re-armed trigger on top.
/// A pass [`halted`](SyncReport::halted) for want of space is a failed pass too, so it backs off.
/// So is one whose baseline or journal write did not land, or whose staged plan could not be read
/// (`store_failed`): the act that write was recording stands, and the next pass would run straight
/// into the same wedged store, or stage its plan beside it on the same disk. Each publishes the
/// failure the report gives as its pass's ([`SyncReport::pass_failure`]).
fn pass_outcome(report: &SyncReport) -> PassEnd {
	PassEnd {
		error: report.pass_failure().cloned(),
		owed: report.lock_failed.is_none() && owes_a_pass(report),
		// A pass that could not take the drive lock still READ both sides: the lock is only asked
		// for once there is a plan to apply.
		read_whole: read_both_sides_whole(report),
		read_cost: report.read_cost,
	}
}

/// Whether a pause cut this pass short, leaving the loop owing a pass of its own.
///
/// Two shapes, one debt. A pass cancelled part-way through its plan reports what it did not do as
/// [`interrupted`](SyncReport::interrupted). A pass cancelled BEFORE it had a plan to count — a
/// pause landing while it read the two sides, or in the instant between the loop's own pause check
/// and the pass's — has nothing to count and reports itself
/// [`paused`](SyncReport::paused). Either way the pass did none of what the safety net would have
/// done and the trigger that started it is spent, so the loop must re-arm that trigger and leave
/// the net measuring from the last pass that actually ran.
fn owes_a_pass(report: &SyncReport) -> bool {
	report.interrupted > 0 || report.paused
}

/// Whether a filesystem event under `root` is worth waking the loop for.
///
/// Everything is, except the engine's own staging writes: the `<uuid>.filendl` temp file a
/// download writes before renaming it into place (the rename is itself an event), and the
/// quarantine bin, which the scan never descends into. Nor is anything at or under filen-sync's
/// trash folder, which the scan never reads either (see [`is_legacy_trash`]), or — in a pair
/// `pair_root` says is rooted at the drive — at or under the account's data directory (see
/// [`is_account_data`]). A user file that happens to end in `.filendl` is not lost, only delayed
/// to the next safety-net pass. A pathless event (a watcher rescan notice) always counts.
fn triggers_pass(root: &Path, pair_root: PairRoot, event: &notify::Event) -> bool {
	event.paths.is_empty()
		|| event
			.paths
			.iter()
			.any(|path| !is_engine_staging(root, pair_root, path))
}

/// Whether `path` is one of the engine's own staging locations under `root`, or at or under
/// filen-sync's trash folder at any depth, or under the account's data directory in a pair rooted
/// at the drive (see [`triggers_pass`]).
fn is_engine_staging(root: &Path, pair_root: PairRoot, path: &Path) -> bool {
	let Ok(rel) = path.strip_prefix(root) else {
		return false;
	};
	let top = rel.components().next().map(|c| c.as_os_str());
	rel.extension() == Some(OsStr::new(DOWNLOAD_TMP_EXT))
		|| top == Some(OsStr::new(QUARANTINE_DIR))
		|| rel.components().any(|c| is_legacy_trash(c.as_os_str()))
		|| top
			.and_then(OsStr::to_str)
			.is_some_and(|name| is_account_data(name, pair_root))
}

/// Publish a finished pass's health. Only the pass's own fields change: a degraded trigger source
/// recorded earlier is still degraded after the pass.
fn publish_pass(
	status: &tokio::sync::watch::Sender<WatchStatus>,
	failures: u32,
	failure: Option<SyncFailure>,
) {
	status.send_modify(|status| {
		status.consecutive_failures = failures;
		status.last_failure = failure;
		status.state = WatchState::Running;
	});
}

/// Publish a finished pass's health (see [`publish_pass`]) and, after one that succeeded, ask
/// `subscribe` for the watch's remote subscription if it has none yet.
///
/// A pass that succeeded holds the engine's own subscription to the same root (its wait for the
/// remote view asks for it), so a watch that has none joins that registration without the cache
/// asking the server anything. The pass's result goes out first: a grant clears
/// [`WatchStatus::remote_events_degraded`] in a send of its own, and published before the result
/// it would pair a healthy subscription with the failures that pass just ended.
async fn settle_pass<H, F, Fut>(
	remote: &mut RemoteDoorbell<H>,
	subscribe: F,
	status: &tokio::sync::watch::Sender<WatchStatus>,
	failures: u32,
	failure: Option<SyncFailure>,
) where
	H: RemoteLiveness,
	F: FnOnce(SyncRootCallback) -> Fut,
	Fut: Future<Output = Result<H, Error>>,
{
	let succeeded = failure.is_none();
	publish_pass(status, failures, failure);
	if succeeded {
		remote.subscribe(subscribe, status).await;
	}
}

/// The local half of a running watch: the filesystem watcher, and the pair's local coverage it
/// gives. Dropping it gives the coverage up first and drops the watcher after, whether the loop
/// ended, panicked or was cancelled: a pass that starts while the pair still counts as covered
/// reads the list this watcher fills, so the watcher must outlive the coverage.
///
/// Holds the pair's changelists itself rather than looking them up when it ends: the pair may be
/// exactly what ended the loop, and a removed pair's changelists are no one else's.
struct LocalWatch<W> {
	changes: Arc<PairChanges>,
	/// The watch this coverage belongs to: giving it up leaves a newer watch's alone.
	id: WatchId,
	/// `None` when the watcher could not be set up, and the status says so (see [`WatchStatus`]).
	watcher: Option<W>,
	/// The root as the watcher reports paths under it.
	root: PathBuf,
	/// The directories outside the root the watcher was given a watch of its own on, by the path of
	/// the link the passes walk each under (see [`watch_outside`](Self::watch_outside)).
	outside: BTreeMap<String, OutsideWatch>,
	/// The directories outside the root the passes walk that have no watch, and why: none is asked
	/// for again while it stays in this map (see [`watch_outside`](Self::watch_outside)).
	unwatched: BTreeMap<String, NoWatch>,
}

/// Why a directory outside the root that the passes walk has no watch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NoWatch {
	/// The OS has no watch left for it: on Linux the user's inotify watches, on macOS the stream
	/// roots `notify` allows a process. It is asked for again once this watch takes one off.
	Refused,
	/// The watcher failed it otherwise, and the watch is degraded for the rest of its life: the
	/// passes read the local side whole, which a watch on it would not change.
	Failed,
}

/// One directory outside the root that the watcher was given a watch of its own on, as it was just
/// before that watch began.
///
/// Not `scan::outside::TargetId`, which on Windows is only the canonical path:
/// [`RootIdentity`]'s handle there also tells a directory removed and made again at that path from
/// the one the watch began on. It costs a handle per watched directory, as `notify`'s own watch
/// does.
struct OutsideWatch {
	/// The directory's identity. A link retargeted since, or a directory replaced at its target,
	/// no longer has it: the watch is then on what was there before (FSEvents, Windows), or gone
	/// with it (inotify).
	identity: RootIdentity,
	/// The directory as the OS resolved the link. FSEvents registers the watch under this path, and
	/// once the link leads elsewhere finds it only by it.
	resolved: PathBuf,
}

impl OutsideWatch {
	/// What `path` leads to, resolved once, so that the identity and the path are of one directory
	/// even if the link is retargeted meanwhile.
	fn of(path: &Path) -> io::Result<Self> {
		let resolved = std::fs::canonicalize(path)?;
		Ok(Self {
			identity: RootIdentity::of(&resolved)?,
			resolved,
		})
	}
}

impl<W: Watcher> LocalWatch<W> {
	/// Give the watcher a watch of its own on each directory outside the root that the passes walk,
	/// `walked` ([`PairFacts::outside_dirs`](super::facts::PairFacts::outside_dirs)), and take it
	/// off each one they no longer walk.
	///
	/// The watcher follows no link inside the tree (see [`start_local_watcher`]), so these are the
	/// only links it goes through: each the one that won its target, so a directory several links
	/// reach is watched once, and never a link the scan treats as a loop or an alias. Each is
	/// watched at the link's path, which every backend reports the changes under, so they key as
	/// the scan keys them. Links inside such a directory are not followed either: the ones the scan
	/// walks are in `walked` themselves.
	///
	/// A watch is checked again after every pass, and begun again when the directory at the link's
	/// path is no longer the one it began on (the link retargeted, or the directory replaced), or
	/// when the watcher no longer has it: inotify drops the watch on a link that is removed, even
	/// one put straight back to the same directory, and the event that put it back starts none.
	///
	/// A directory that gets its watch here is re-read by the next pass, as if the watcher had
	/// reported a change on it, and the pair's doorbell rings for that pass: the pass that found it
	/// walked it before it had a watch, and a change made in between reported nothing. So is one
	/// with nothing at its path any more, a link removed or one whose target is: the pass drops it,
	/// or walks a directory made at the target since, which nothing else would report.
	///
	/// One the watcher refuses for want of OS watches, or on macOS of the stream roots `notify`
	/// allows a process (a budget every watch in the process shares), is left to the safety net, as
	/// every change the watcher cannot report is, and so are the ones after it in the batch, which
	/// are not tried; the watch's coverage of the root is unaffected. None of them is asked for
	/// again until this watch takes a watch off a directory the passes no longer walk, or the
	/// directory leaves the passes' set and comes back. On Linux each attempt walks the directory,
	/// adding watches until the user's limit runs out, and then removes them: tried after every
	/// pass, it would leave a directory made meanwhile, in this pair or anywhere else of the
	/// user's, without its watch. Watches freed elsewhere, by another pair or another program, go
	/// unnoticed until then: the safety net still reads those directories.
	///
	/// Any other failure, of a watch or of taking one off (on macOS that rebuilds the stream that
	/// watches the root as well), degrades the watch, as a root the watcher cannot cover does. The
	/// directory is not asked for again while the passes walk it: the degraded watch's passes read
	/// it whole regardless, and failing again would only start another pass.
	///
	/// The watches are begun in one batch, which FSEvents applies with one rebuild of its stream.
	/// Like the root's, they are begun on the loop's own task: on Linux that walks each directory.
	fn watch_outside(
		&mut self,
		pair: PairId,
		walked: &BTreeSet<String>,
		status: &tokio::sync::watch::Sender<WatchStatus>,
	) {
		let Some(watcher) = self.watcher.as_mut() else {
			return;
		};
		// What the watcher still has, by the paths it was given. Every backend answers; a watcher
		// that does not leaves only the identity to go by.
		let registered: Option<BTreeSet<PathBuf>> = match watcher.watched_paths() {
			Ok(paths) => Some(paths.into_iter().map(|watched| watched.path).collect()),
			Err(error) => {
				tracing::debug!("sync pair {pair}: listing the watched paths: {error}");
				None
			}
		};
		let mut failed: Option<notify::Error> = None;
		let mut reread: Vec<&str> = Vec::new();
		// Whether a watch came off a directory the passes no longer walk, which may leave room for
		// one the OS refused.
		let mut freed = false;

		for (rel, held) in mem::take(&mut self.outside) {
			let path = local_path(&self.root, &rel);
			let walks = walked.contains(&rel);
			let current = walks
				&& registered
					.as_ref()
					.is_none_or(|registered| registered.contains(&path))
				&& RootIdentity::of(&path).is_ok_and(|identity| identity == held.identity);
			if current {
				self.outside.insert(rel, held);
				continue;
			}
			match unwatch_outside(watcher, &path, &held.resolved) {
				Ok(()) => freed |= !walks,
				// Taking it off would make more stream roots of what it covers than the budget
				// allows, so it stays as it is until a later pass can.
				Err(error) if matches!(error.kind, notify::ErrorKind::MaxFilesWatch) => {
					tracing::debug!("sync pair {pair}: unwatching {rel} outside the root: {error}");
					self.outside.insert(rel, held);
				}
				Err(error) => {
					failed.get_or_insert(error);
					if walks {
						self.unwatched.insert(rel, NoWatch::Failed);
					}
				}
			}
		}
		self.unwatched
			.retain(|rel, why| walked.contains(rel) && !(freed && matches!(why, NoWatch::Refused)));

		// By the path each is watched at. Read before its watch begins: a directory replaced in
		// between then differs from it at the next check, instead of being the one it trusts.
		let mut pending: BTreeMap<PathBuf, (&String, OutsideWatch)> = BTreeMap::new();
		for rel in walked {
			if self.outside.contains_key(rel) || self.unwatched.contains_key(rel) {
				continue;
			}
			let path = local_path(&self.root, rel);
			match OutsideWatch::of(&path) {
				Ok(watch) => {
					pending.insert(path, (rel, watch));
				}
				Err(error) if error.kind() == io::ErrorKind::NotFound => reread.push(rel),
				Err(error) => {
					failed.get_or_insert(notify::Error::io(error).add_path(path));
					// Owned: the map lives as long as the watch, `walked` only for this call.
					self.unwatched.insert(rel.clone(), NoWatch::Failed);
				}
			}
		}
		let mut ops: Vec<PathOp> = pending
			.keys()
			.cloned()
			.map(PathOp::watch_recursive)
			.collect();
		while !ops.is_empty() {
			let Err(error) = watcher.update_paths(ops) else {
				break;
			};
			ops = error.remaining;
			// No operation of its own: the watcher took them all, then could not start again.
			let Some(op) = error.origin else {
				failed.get_or_insert(error.source);
				break;
			};
			let Some((rel, _)) = pending.remove(op.as_path()) else {
				continue;
			};
			let error = error.source;
			if names_nothing(&error) {
				reread.push(rel);
			} else if matches!(error.kind, notify::ErrorKind::MaxFilesWatch) {
				// On Linux the watches it did get are taken off again: they cover a directory the
				// passes treat as unwatched, and the root needs them more.
				let path = local_path(&self.root, rel);
				if let Err(error) = watcher.unwatch(&path)
					&& !names_nothing(&error)
				{
					tracing::warn!(
						"sync pair {pair}: unwatching what was covered of {rel} outside the root: {error}"
					);
				}
				// The rest would be refused the same way: none is tried, so a pass with many
				// outside directories over the budget costs one refusal, not one per directory.
				let refused: Vec<&String> = ops
					.iter()
					.filter_map(|op| pending.remove(op.as_path()))
					.map(|(rel, _)| rel)
					.chain([rel])
					.collect();
				tracing::warn!(
					"sync pair {pair}: {} directories outside the root get no watch, {rel} among them, so their changes wait for the safety net: {error}",
					refused.len()
				);
				// Owned: the map lives as long as the watch, `walked` only for this call.
				self.unwatched.extend(
					refused
						.into_iter()
						.map(|rel| (rel.clone(), NoWatch::Refused)),
				);
				break;
			} else {
				failed.get_or_insert(error);
				self.unwatched.insert(rel.clone(), NoWatch::Failed);
			}
		}
		for (rel, watch) in pending.into_values() {
			// Owned: the map lives as long as the watch, `walked` only for this call.
			self.outside.insert(rel.clone(), watch);
			reread.push(rel);
		}

		let ring = failed.is_some() || !reread.is_empty();
		if let Some(error) = failed {
			degrade_local(pair, status, &error);
			self.changes.mark_local_degraded(self.id);
		}
		self.changes.note_local_paths(reread);
		if ring {
			self.changes.ring();
		}
	}
}

/// Take the watch off one directory outside the root, at `link` and once resolved to `resolved`,
/// wherever the backend registered it: FSEvents under the directory the link led to when the watch
/// began, which it may no longer lead to, inotify and Windows under the link's own path. A watch
/// already gone, dropped by `notify` with its link or its directory, is not an error.
fn unwatch_outside<W: Watcher>(
	watcher: &mut W,
	link: &Path,
	resolved: &Path,
) -> notify::Result<()> {
	match watcher.unwatch(resolved) {
		Err(error) if names_nothing(&error) => {}
		done => return done,
	}
	match watcher.unwatch(link) {
		Err(error) if names_nothing(&error) => Ok(()),
		done => done,
	}
}

/// Whether a watch, or taking one off, failed for want of anything at its path or of a watch
/// there.
fn names_nothing(error: &notify::Error) -> bool {
	match &error.kind {
		notify::ErrorKind::PathNotFound | notify::ErrorKind::WatchNotFound => true,
		notify::ErrorKind::Io(error) => error.kind() == io::ErrorKind::NotFound,
		_ => false,
	}
}

impl<W> Drop for LocalWatch<W> {
	fn drop(&mut self) {
		self.changes.uncover_local(self.id);
		drop(self.watcher.take());
	}
}

/// Start the local half of a watch on `root`: the filesystem watcher, recording into `changes`,
/// and the pair's local coverage, published on `status`.
///
/// `read_root` is the root as the pair's passes read it, whose identity the watch checks (see
/// [`WatchedRoot`]). `root` is the same directory as the OS resolves it at the start, which the
/// watcher reports its paths under. The two part when the stored root is a link: one retargeted
/// later leaves the watcher on its old target while the passes read the new one, so the identity
/// follows the link as the passes do.
///
/// Generic over the watcher so a test can drive the watch's own start with a fake one; the watch
/// always uses [`notify::RecommendedWatcher`].
fn start_local_watch<W: Watcher>(
	pair: PairId,
	root: PathBuf,
	read_root: PathBuf,
	pair_root: PairRoot,
	dirty: Arc<Notify>,
	status: &tokio::sync::watch::Sender<WatchStatus>,
	changes: Arc<PairChanges>,
) -> LocalWatch<W> {
	// Begun before the handler exists, so an error the watcher reports while it is still being set
	// up is already this watch's.
	let id = changes.begin_watch();
	// The root's identity, taken before the watcher starts on it: a root replaced while the watcher
	// starts then differs from it at the first check, instead of being the directory the check
	// trusts. A root whose identity cannot be read leaves nothing to check against, so the watch is
	// degraded below, as for a watcher that could not cover the tree.
	match WatchedRoot::open(pair, id, read_root, status.clone()) {
		Ok(watched) => changes.watch_root(watched),
		Err(error) => degrade_local(pair, status, &error),
	}
	let handler = local_event_handler(
		pair,
		root.clone(),
		pair_root,
		dirty,
		status.clone(),
		Arc::clone(&changes),
		id,
	);
	let watcher = start_local_watcher::<W>(pair, &root, handler, status);
	if status.borrow().local_events_degraded.is_some() {
		// The root's identity could not be read, or the watcher could not be created or could not
		// cover the whole tree: what it misses is unknown, so no pass of this watch may narrow its
		// local half down.
		changes.mark_local_degraded(id);
	}
	// From here on something IS recording local changes, so a pass may narrow its local half down
	// to what the list holds, from the second pass on: the first reads the stretch before this,
	// which nothing recorded. Before this — and after the watch ends — an empty list means "nobody
	// was looking", which is not evidence of a quiet tree.
	changes.cover_local(id);
	LocalWatch {
		changes,
		id,
		watcher,
		root,
		outside: BTreeMap::new(),
		unwatched: BTreeMap::new(),
	}
}

/// The root of one watch, as the watch started on it: what a pass compares the directory now at
/// the root's path with before it narrows its local half to what the watcher reported (see
/// [`PairChanges::degrade_if_root_replaced`]).
///
/// The identity is the file system's own (see [`RootIdentity`]). It is compared only while the
/// watch covers the pair: a degraded watch lets go of its root (see
/// [`PairChanges::mark_local_degraded`]), and so does a watch that ends.
#[derive(Debug)]
pub(super) struct WatchedRoot {
	pair: PairId,
	watch: WatchId,
	path: PathBuf,
	identity: RootIdentity,
	/// The watch's status, which says why the watch lost coverage when the root changed.
	status: tokio::sync::watch::Sender<WatchStatus>,
}

impl WatchedRoot {
	/// Take `path`'s identity as the root of `watch`, whose status is `status`.
	pub(super) fn open(
		pair: PairId,
		watch: WatchId,
		path: PathBuf,
		status: tokio::sync::watch::Sender<WatchStatus>,
	) -> io::Result<Self> {
		Ok(Self {
			pair,
			watch,
			identity: RootIdentity::of(&path)?,
			path,
			status,
		})
	}

	/// The watch this is the root of.
	pub(super) fn watch(&self) -> WatchId {
		self.watch
	}

	/// Whether the directory at the root's path is no longer the one the watch started on: another
	/// one, or none that can be read (removed, renamed away, unreadable). One stat on Unix, one open
	/// and one stat on Windows.
	pub(super) fn replaced(&self) -> bool {
		match RootIdentity::of(&self.path) {
			Ok(now) => now != self.identity,
			Err(error) => {
				tracing::debug!(
					"sync pair {}: the watch root {} cannot be read ({error})",
					self.pair,
					self.path.display()
				);
				true
			}
		}
	}

	/// Say on the watch's status that it lost its root (see [`degrade_local`]).
	pub(super) fn degrade(&self) {
		degrade_local(self.pair, &self.status, &FullPassReason::RootChanged);
	}
}

/// The identity of a watch root: its device and inode on Unix, read from its metadata. A
/// preparation takes its local root's the same way, for its confirmation to compare (see
/// [`SyncEngine::confirm_pair`](super::SyncEngine::confirm_pair)).
///
/// Nothing is held open, so a volume holding the root can still be unmounted or ejected while the
/// watch runs, as it could before the watch compared anything. Only a removed directory's inode is
/// given to another, and inotify and FSEvents report the root's removal as an event on the root,
/// which degrades the watch before any later check (see [`removes_root`]) unless the kernel drops
/// it among others: the overflow makes the next pass read whole
/// ([`FullPassReason::KernelDropped`]), but a directory made at the root's path that got the
/// removed one's inode back then passes every check. A file system that
/// renumbers a directory nothing holds, such as CIFS mounted with `noserverino`, makes the root
/// look replaced, which degrades the watch: it fails closed.
#[cfg(unix)]
#[derive(Debug, PartialEq, Eq)]
pub(super) struct RootIdentity {
	device: u64,
	inode: u64,
}

#[cfg(unix)]
impl RootIdentity {
	pub(super) fn of(path: &Path) -> io::Result<Self> {
		let metadata = std::fs::metadata(path)?;
		Ok(Self {
			device: metadata.dev(),
			inode: metadata.ino(),
		})
	}
}

/// The identity of a watch root (or of a preparation's local root, see
/// [`SyncEngine::confirm_pair`](super::SyncEngine::confirm_pair)): its volume serial number and file
/// index on Windows, held open until the watch lets go of it, which keeps the system from giving that index to a directory
/// created after the root was removed. `notify` holds a handle on the root as well, with the same
/// sharing, so while both are open this one keeps nothing from being renamed or deleted that the
/// watcher would not. `notify` closes its own once it reports the root deleted, and the watch,
/// degraded by that report, closes this one too.
#[cfg(windows)]
#[derive(Debug, PartialEq, Eq)]
pub(super) struct RootIdentity(Handle);

#[cfg(windows)]
impl RootIdentity {
	pub(super) fn of(path: &Path) -> io::Result<Self> {
		Handle::from_path(path).map(Self)
	}
}

/// Start the filesystem watcher on `root`. Never fails the watch: a watcher that cannot be created
/// is recorded (see [`degrade_local`]) and `None` leaves local changes to the safety net. One that
/// starts but cannot watch the whole tree — on Linux, a tree with more directories than
/// `fs.inotify.max_user_watches` allows — is recorded too, but kept: it still reports changes in
/// the part of the tree it did cover.
///
/// The watcher follows no symlink below `root`. `notify` follows them by default on Linux, where
/// inotify's recursive watch checks a followed link only against the directories it is inside
/// below `root`: a link to an ancestor of the root (a Wine prefix's `dosdevices/z:`, which leads
/// to `/`) would put a watch on every directory under that ancestor until the watch limit ran out,
/// and degrade the pair. Neither FSEvents nor `ReadDirectoryChangesW` follows one anyway. The
/// directories outside the root that the passes do walk get watches of their own (see
/// [`LocalWatch::watch_outside`]); a link to a directory inside the root needs none, since the
/// directory is watched where it is.
///
/// Generic over the watcher so a test can make it fail; the watch always uses
/// [`notify::RecommendedWatcher`].
fn start_local_watcher<W: Watcher>(
	pair: PairId,
	root: &Path,
	handler: impl EventHandler,
	status: &tokio::sync::watch::Sender<WatchStatus>,
) -> Option<W> {
	let mut watcher = W::new(
		handler,
		notify::Config::default().with_follow_symlinks(false),
	)
	.inspect_err(|error| degrade_local(pair, status, error))
	.ok()?;
	if let Err(error) = watcher.watch(root, RecursiveMode::Recursive) {
		degrade_local(pair, status, &error);
	}
	Some(watcher)
}

/// The filesystem watcher's event handler: it records WHAT changed on the pair's local changelist
/// (see [`PairChanges::note_local_event`]) and then wakes the loop, unless the event is the
/// engine's own staging write (see [`triggers_pass`]).
///
/// An error wakes the loop too, and is recorded twice: on the watch's status for a caller to see,
/// and on the changelist, because it means the watcher may have missed something it cannot name —
/// a directory created past the OS watch limit goes unwatched, a failed read loses the events it
/// held — so no later pass of `watch` may narrow its local half down. An event that removes or
/// renames the watch root itself is recorded the same way: the watcher stops covering the tree
/// without an error of its own (see [`removes_root`], which also says which root changes arrive
/// as no event at all). The changelist collapses with
/// [`FullPassReason::RootChanged`], but the watch is degraded in the same call, so the passes after
/// it report [`FullPassReason::LocalEventsDegraded`], and the status holds `RootChanged`'s text.
/// An error that arrives after `watch` ended reaches only that watch's status: the pair's coverage
/// is a newer watch's by then, or nobody's.
///
/// `notify` delivers on its own thread, so everything here is a lock, a compare and a push, but
/// on Windows: an event path with a component that may be a short name also lists that
/// component's directory there (see `changes::names_unlisted_short_name`).
fn local_event_handler(
	pair: PairId,
	root: PathBuf,
	pair_root: PairRoot,
	dirty: Arc<Notify>,
	status: tokio::sync::watch::Sender<WatchStatus>,
	changes: Arc<PairChanges>,
	watch: WatchId,
) -> impl FnMut(notify::Result<notify::Event>) + Send + 'static {
	move |res| match res {
		Ok(event) => {
			// In place of the event's paths, not beside them: noted after the collapse, in a lock
			// hold of their own, they could land on a list a pass took in between, and narrow the
			// next pass to the short name.
			if names_a_short_name(&root, &event) {
				changes.collapse_local(FullPassReason::UnmappedLocalPath);
			} else {
				changes.note_local_event(&root, &event, |path| {
					is_engine_staging(&root, pair_root, path)
				});
			}
			if removes_root(&root, &event) {
				degrade_local(pair, &status, &FullPassReason::RootChanged);
				changes.mark_local_degraded(watch);
				dirty.notify_one();
			} else if triggers_pass(&root, pair_root, &event) {
				dirty.notify_one();
			}
		}
		Err(error) => {
			// The status first, so a pass that sees the watch degraded also finds why on its
			// status.
			degrade_local(pair, &status, &error);
			changes.mark_local_degraded(watch);
			dirty.notify_one();
		}
	}
}

/// Whether `event` names a path by an 8.3 short name its directory does not list (see
/// `changes::names_unlisted_short_name`): Windows reports a path as the change was made to it, a
/// short name included, which keys no node of the scan. An entry the listing fails to read is left
/// out, so it vouches for no name either.
#[cfg(windows)]
fn names_a_short_name(root: &Path, event: &notify::Event) -> bool {
	event.paths.iter().any(|path| {
		names_unlisted_short_name(root, path, |dir| {
			std::fs::read_dir(dir).map(|entries| {
				entries
					.filter_map(Result::ok)
					.map(|entry| entry.file_name())
			})
		})
	})
}

/// Whether `event` names a path by an 8.3 short name: never outside Windows, where a file has the
/// one name.
#[cfg(not(windows))]
fn names_a_short_name(_: &Path, _: &notify::Event) -> bool {
	false
}

/// Record on the status that the watch no longer hears about every local change, and why: the
/// watcher's error, or the reason it lost coverage without one. Keeps the FIRST, the one that cost
/// the coverage (a later error is usually the same limit hit again), and warns for that one only,
/// so a watcher reporting a stream of errors cannot flood the log.
fn degrade_local(
	pair: PairId,
	status: &tokio::sync::watch::Sender<WatchStatus>,
	error: &impl Display,
) {
	let first = status.send_if_modified(|status| {
		if status.local_events_degraded.is_some() {
			return false;
		}
		status.local_events_degraded = Some(error.to_string());
		true
	});
	if first {
		tracing::warn!(
			"sync pair {pair}: the filesystem watcher is not seeing every local change ({error}); what it misses will sync on the safety net"
		);
	} else {
		tracing::debug!("sync pair {pair}: filesystem watcher error: {error}");
	}
}

#[cfg(test)]
mod tests;
