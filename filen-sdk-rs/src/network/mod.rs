//! What the SDK knows of the device's network, and how a transfer rides out an outage.
//!
//! The host reports whether the device has a network at all ([`set_network_online`]): one state
//! for the process, online until told otherwise. A transfer's request that fails is sent again
//! within a budget of time in which its transfer moved nothing ([`TRANSFER_RETRY_BUDGET`]), after
//! a pause that doubles up to [`MAX_BACKOFF`]. While the device is offline no budget is spent:
//! the request waits for the network to come back, and sends one probe per
//! [`OFFLINE_PROBE_INTERVAL`] in case the host's signal is wrong. [`TRANSFER_RETRY_CAP`] bounds
//! all of it, offline time included.
//!
//! The transfer a request belongs to ([`TransferNet`]) is shared by all of its requests: any one
//! of them answered starts the budget over for every other, one of them probes for all while
//! offline, and the transfer's observer hears when it starts and stops waiting
//! ([`TransferNetState`]).
//!
//! A host with no word of its own on the network can leave it to the OS, with the `os-network`
//! feature (see `watch_os_network`).

use std::{
	cell::RefCell,
	pin::Pin,
	sync::{
		Mutex, PoisonError,
		atomic::{AtomicU64, AtomicUsize, Ordering},
	},
	task::{Context, Poll},
	time::Duration,
};

use filen_macros::js_type;
use tokio::sync::watch;

use crate::{
	ErrorKind,
	clock::{Instant, sleep},
	job::JobControl,
	schedule::{FileSlot, FileSlots, Lane, Priority, SlotHandle, next_seq},
	util::{MaybeArc, MaybeSendCallback},
};

#[cfg(all(
	feature = "os-network",
	not(all(target_family = "wasm", target_os = "unknown"))
))]
mod os;
#[cfg(all(
	feature = "os-network",
	not(all(target_family = "wasm", target_os = "unknown"))
))]
pub use os::watch_os_network;

// The service worker's pause signal is its own (`js::managed_futures`).
#[cfg(any(
	not(all(target_family = "wasm", target_os = "unknown")),
	feature = "wasm-full"
))]
mod pausable;
#[cfg(any(
	not(all(target_family = "wasm", target_os = "unknown")),
	feature = "wasm-full"
))]
pub(crate) use pausable::Pausable;

/// How long a transfer goes on sending its failed requests again while none of them is answered.
/// Time offline does not count.
pub(crate) const TRANSFER_RETRY_BUDGET: Duration = Duration::from_secs(15 * 60);

/// How long a request of a transfer goes on failing in all, offline time included.
pub(crate) const TRANSFER_RETRY_CAP: Duration = Duration::from_secs(24 * 60 * 60);

/// The pause before the first retry of a transfer's request, doubled for each one after it.
const BACKOFF_BASE: Duration = Duration::from_secs(1);

/// The longest pause between two attempts of a transfer's request while online.
pub(crate) const MAX_BACKOFF: Duration = Duration::from_secs(30);

/// While offline, how long a waiting request goes before it is sent once more anyway, in case the
/// host's signal is wrong. The only timer that runs while nothing changes.
pub(crate) const OFFLINE_PROBE_INTERVAL: Duration = Duration::from_secs(60);

/// How long the device must have been offline for its return to end the requests sent before it:
/// a shorter blip leaves their connections alive.
const ABANDON_AFTER_OFFLINE: Duration = Duration::from_secs(5);

/// How long a wait for a retry lasts before its transfer counts as waiting in its group (see
/// [`TransferNet::in_group`]): the first retries' pauses are over before anyone could use what the
/// group would let go of.
pub(crate) const LONG_WAIT: Duration = Duration::from_secs(3);

/// From which retry of a request on its transfer's observer hears of the wait: a blip the first
/// retry rides out goes unreported.
const REPORTED_FROM_RETRY: u32 = 2;

/// The process's network: whether the host says it is online, and how many times it came back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct NetState {
	pub(crate) online: bool,
	/// Bumped on every return to online the host reports after at least [`ABANDON_AFTER_OFFLINE`]
	/// offline: a request still waiting for its response since before it may sit on a connection
	/// that died with the network.
	pub(crate) epoch: u64,
	/// Since when the host says the device is offline.
	offline_since: Option<Instant>,
	/// When the outage the epoch last moved for began: only requests sent before it are ended.
	outage_began: Option<Instant>,
	/// The start of an outage of at least [`ABANDON_AFTER_OFFLINE`] that an answer, not the
	/// host, ended: the host's next word that the device is online still ends the requests sent
	/// before it.
	unconfirmed_outage: Option<Instant>,
}

const INITIAL: NetState = NetState {
	online: true,
	epoch: 0,
	offline_since: None,
	outage_began: None,
	unconfirmed_outage: None,
};

#[cfg(not(test))]
static NETWORK: std::sync::LazyLock<watch::Sender<NetState>> =
	std::sync::LazyLock::new(|| watch::Sender::new(INITIAL));

// A test's own, so that tests on other threads that take the network away touch none but their
// own requests: a test runs on its thread, and so does every request it sends.
#[cfg(test)]
thread_local! {
	static NETWORK: watch::Sender<NetState> = watch::Sender::new(INITIAL);
}

/// Runs `f` on the process's network state.
fn network<R>(f: impl FnOnce(&watch::Sender<NetState>) -> R) -> R {
	#[cfg(not(test))]
	{
		f(&NETWORK)
	}
	#[cfg(test)]
	{
		NETWORK.with(f)
	}
}

/// Tells the SDK whether the device has a network. Transfers that fail while it has none wait for
/// it instead of spending their retry budget. Without a call the SDK assumes it is online; any
/// request answered also counts as online.
#[cfg_attr(feature = "uniffi", uniffi::export)]
#[cfg_attr(
	all(target_family = "wasm", target_os = "unknown"),
	wasm_bindgen::prelude::wasm_bindgen(js_name = "setNetworkOnline")
)]
pub fn set_network_online(online: bool) {
	set_online(online);
}

/// Sets the process's network state as the host reports it, bumping its epoch on a return to
/// online after a real outage. Sends nothing when the state is unchanged.
pub(crate) fn set_online(online: bool) {
	change_online(online, true);
}

fn change_online(online: bool, from_host: bool) {
	network(|network| {
		network.send_if_modified(|state| {
			if state.online == online {
				// The host confirms a return an answer already made: the requests stuck since
				// before that outage are ended now.
				if online
					&& from_host && let Some(began) = state.unconfirmed_outage.take()
				{
					state.epoch += 1;
					state.outage_began = Some(began);
					return true;
				}
				return false;
			}
			state.online = online;
			if online {
				let outage = state
					.offline_since
					.take()
					.filter(|since| since.elapsed() >= ABANDON_AFTER_OFFLINE);
				match (outage, from_host) {
					(Some(began), true) => {
						state.epoch += 1;
						state.outage_began = Some(began);
						state.unconfirmed_outage = None;
					}
					(Some(began), false) => state.unconfirmed_outage = Some(began),
					// A blip right after an answer-driven return still confirms that return.
					(None, true) => {
						if let Some(began) = state.unconfirmed_outage.take() {
							state.epoch += 1;
							state.outage_began = Some(began);
						}
					}
					(None, false) => {}
				}
			} else {
				state.offline_since = Some(Instant::now());
			}
			true
		})
	});
}

/// Runs `fut` as a read the user waits on, a file opened or shown: its chunks and memory are
/// served ahead of every other transfer, and it takes no place among the files moving at once
/// (see [`Client::set_max_concurrent_files`](crate::auth::Client::set_max_concurrent_files)).
pub fn interactive<F: Future>(fut: F) -> impl Future<Output = F::Output> {
	TransferNet::current_or_new()
		.in_lane(Lane::Interactive)
		.scope(fut)
}

/// Whether the host last said the device is online.
pub(crate) fn is_online() -> bool {
	network(|network| network.borrow().online)
}

/// The process's network state now.
#[cfg(test)]
pub(crate) fn state() -> NetState {
	network(|network| *network.borrow())
}

/// A request was answered: the device is online, whatever the host last said. The requests in
/// flight are left alone: a host whose signal is wrong would otherwise have them ended over and
/// over.
pub(crate) fn note_answered() {
	if !is_online() {
		tracing::info!("a request was answered while offline; treating the network as back");
		change_online(true, false);
	}
}

/// Resolves once the network returns from an outage that began after the moment it is called:
/// for a request waiting for its response, whose connection may have died with the network. One
/// sent during an outage, a probe, is left alone.
pub(crate) fn returned() -> impl Future<Output = ()> + 'static {
	let mut changes = network(watch::Sender::subscribe);
	let sent = Instant::now();
	let epoch = changes.borrow_and_update().epoch;
	async move {
		// The sender lives for the process, so the wait never ends in an error.
		let _ = changes
			.wait_for(|state| {
				state.epoch > epoch && state.outage_began.is_some_and(|began| sent <= began)
			})
			.await;
	}
}

thread_local! {
	/// The stretches the host paused the future being polled on this thread, so far (see
	/// [`polled_with_pause`]).
	// Already const: clippy's missing_const_for_thread_local misreports this on Android targets.
	#[allow(clippy::missing_const_for_thread_local)]
	static PAUSES: RefCell<Vec<(Instant, Instant)>> = const { RefCell::new(Vec::new()) };

	/// The file slots of the future being polled, which its host's pause sets aside (see
	/// [`polled_with_pause`]); `None` for a future no host can pause.
	// Already const: clippy's missing_const_for_thread_local misreports this on Android targets.
	#[allow(clippy::missing_const_for_thread_local)]
	static PAUSE_SLOTS: RefCell<Option<Vec<SlotHandle>>> = const { RefCell::new(None) };

	/// What the host pauses the future being polled by (see [`host_pause`]).
	// Already const: clippy's missing_const_for_thread_local misreports this on Android targets.
	#[allow(clippy::missing_const_for_thread_local)]
	static HOST_PAUSE: RefCell<Option<watch::Receiver<bool>>> = const { RefCell::new(None) };
}

/// What the host pauses the future being polled by, `None` when no host can pause it: for a
/// future spawned off it, which the pause does not reach on its own (see [`Pausable`]).
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
pub(crate) fn host_pause() -> Option<watch::Receiver<bool>> {
	HOST_PAUSE.with_borrow(Option::clone)
}

/// Puts `slot`, taken by the future being polled, under its host's pause, if a host can pause it.
pub(crate) fn join_host_pause(slot: SlotHandle) {
	PAUSE_SLOTS.with(|slots| {
		if let Some(slots) = slots.borrow_mut().as_mut() {
			slots.retain(SlotHandle::is_live);
			slots.push(slot);
		}
	});
}

/// Runs `f` on the stretches the host paused the future being polled so far.
fn with_pauses<R>(f: impl FnOnce(&[(Instant, Instant)]) -> R) -> R {
	PAUSES.with(|pauses| f(&pauses.borrow()))
}

/// When the host last resumed the future being polled, if it paused it and resumed it after
/// `from`.
pub(crate) fn resumed_after(from: Instant) -> Option<Instant> {
	with_pauses(|pauses| {
		pauses
			.iter()
			.map(|&(_, end)| end)
			.filter(|&end| end > from)
			.max()
	})
}

/// The time between `from` and `to` the host paused the future being polled.
fn paused_between(from: Instant, to: Instant) -> Duration {
	with_pauses(|pauses| {
		pauses
			.iter()
			.map(|&(start, end)| end.min(to).saturating_duration_since(start.max(from)))
			.sum()
	})
}

/// Runs `poll`, the poll of a future its host can pause, with the stretches `clock` holds as the
/// ones it was paused: what a transfer's requests charge no budget for.
pub(crate) fn polled_with_pause<R>(clock: &mut PauseClock, poll: impl FnOnce() -> R) -> R {
	/// Puts back what the poll swapped in: the clock's own, and the outer poll's.
	struct Restore<'a> {
		clock: &'a mut PauseClock,
		outer_slots: Option<Vec<SlotHandle>>,
	}
	impl Drop for Restore<'_> {
		fn drop(&mut self) {
			PAUSES.with(|pauses| {
				std::mem::swap(&mut *pauses.borrow_mut(), &mut self.clock.stretches);
			});
			HOST_PAUSE.with(|signal| {
				std::mem::swap(&mut *signal.borrow_mut(), &mut self.clock.signal);
			});
			let slots = PAUSE_SLOTS.with(|slots| slots.replace(self.outer_slots.take()));
			self.clock.slots = slots.unwrap_or_default();
		}
	}
	PAUSES.with(|pauses| std::mem::swap(&mut *pauses.borrow_mut(), &mut clock.stretches));
	HOST_PAUSE.with(|signal| std::mem::swap(&mut *signal.borrow_mut(), &mut clock.signal));
	let outer_slots =
		PAUSE_SLOTS.with(|slots| slots.replace(Some(std::mem::take(&mut clock.slots))));
	let _restore = Restore { clock, outer_slots };
	poll()
}

/// The stretches a host's pause stopped a future, from when each pause began to when it ended.
#[derive(Debug, Default)]
pub(crate) struct PauseClock {
	since: Option<Instant>,
	stretches: Vec<(Instant, Instant)>,
	/// The file slots the future took, set aside while it is paused.
	slots: Vec<SlotHandle>,
	/// What pauses the future, for what it spawns (see [`host_pause`]), when a [`Pausable`]'s.
	signal: Option<watch::Receiver<bool>>,
}

impl PauseClock {
	/// The host paused the future, or resumed it.
	pub(crate) fn set(&mut self, paused: bool) {
		match (paused, self.since) {
			(true, None) => self.since = Some(Instant::now()),
			(false, Some(since)) => {
				self.since = None;
				let now = Instant::now();
				if now > since {
					self.stretches.push((since, now));
				}
			}
			// resumed and paused again since the last poll: the slots it was to take back are free
			(true, Some(_)) => {}
			(false, None) => return,
		}
		self.slots.retain(SlotHandle::is_live);
		for slot in &self.slots {
			slot.set_paused(paused, self.signal.as_ref());
		}
	}

	/// Whether the host pauses the future now.
	#[cfg(any(
		not(all(target_family = "wasm", target_os = "unknown")),
		feature = "wasm-full"
	))]
	fn is_paused(&self) -> bool {
		self.since.is_some()
	}
}

/// Resolves once the device is online.
async fn online() {
	let mut changes = network(watch::Sender::subscribe);
	let _ = changes.wait_for(|state| state.online).await;
}

/// Resolves once the host says the device went offline.
async fn went_offline() {
	let mut changes = network(watch::Sender::subscribe);
	let _ = changes.wait_for(|state| !state.online).await;
}

/// Where a transfer stands on the network, as its observer hears it: only when it changes.
#[js_type(export, no_deser, tagged, camel_case_fields, napi, wasm_all)]
pub enum TransferNetState {
	/// A request of the transfer failed and is sent again after `next_in_ms`; `attempt` is how
	/// many times it was sent again so far, counting this one.
	Retrying {
		attempt: u32,
		next_in_ms: u64,
		error_kind: ErrorKind,
	},
	/// The device is offline: the transfer waits for the network, spending none of its budget.
	WaitingForNetwork,
	/// The transfer's requests were answered after it waited, and none of them waits any more.
	Resumed,
	/// The transfer ended, done, failed or stopped, while its observer last heard of a wait.
	Ended,
}

impl TransferNetState {
	/// Whether `self` and `other` are the same state for an observer: a new retry of a transfer
	/// already retrying is no news.
	fn same_kind(&self, other: &Self) -> bool {
		std::mem::discriminant(self) == std::mem::discriminant(other)
	}
}

/// What hears a transfer's [`TransferNetState`], in order.
pub type TransferNetListener = MaybeSendCallback<'static, TransferNetState>;

/// Calls a JS `listener` with `state`, serialized as the SDK's other records are.
#[cfg(all(target_family = "wasm", target_os = "unknown"))]
pub(crate) fn call_js_listener(listener: &web_sys::js_sys::Function, state: &TransferNetState) {
	use serde::Serialize;

	let serializer = serde_wasm_bindgen::Serializer::new()
		.serialize_maps_as_objects(true)
		.serialize_large_number_types_as_bigints(true);
	if let Ok(state) = state.serialize(&serializer) {
		let _ = listener.call1(&wasm_bindgen::JsValue::UNDEFINED, &state);
	}
}

/// The transfer a request belongs to: shared by all of its requests, which reset each other's
/// budget when one is answered, and count how many of them wait.
#[derive(Clone)]
pub(crate) struct TransferNet {
	inner: MaybeArc<TransferNetInner>,
	/// What kind of transfer it is, which its requests and memory are served by.
	lane: Lane,
	/// Its place in line among the transfers (see [`crate::schedule`]); a directory's files each
	/// get their own (see [`TransferNet::next_file`]).
	seq: u64,
	/// What its host pauses it by, for a file that moves on a task of its own (see
	/// [`TransferNet::is_paused`]).
	pause: Option<JobControl>,
}

pub(crate) struct TransferNetInner {
	/// Bumped each time a request of the transfer is answered.
	progress: AtomicU64,
	/// How many of its requests are in flight, waiting or not.
	requests: AtomicUsize,
	/// How many of its requests wait now, for a pause or for the network.
	waiting: watch::Sender<usize>,
	/// How many of its waits have lasted (see [`LONG_WAIT`]), which its group counts.
	long_waits: AtomicUsize,
	/// How many of its files wait for their turn: a file slot, or memory.
	turn_waits: AtomicUsize,
	/// How many of those waits have lasted (see [`LONG_WAIT`]), which its group counts while none
	/// of its requests is in flight.
	lasting_turns: AtomicUsize,
	/// Whether its group counts it now (see [`TransferNet::regroup`]).
	grouped: Mutex<bool>,
	/// Whether one of its requests waiting offline probes for the others.
	probing: watch::Sender<bool>,
	/// When a wait of one of its requests last ended.
	last_wait_end: Mutex<Option<Instant>>,
	/// The time its requests were stopped from being polled, as late timers found it.
	stops: Mutex<Stops>,
	/// The time it waited offline, charged by its prober.
	offline: Mutex<Duration>,
	/// What the observer last heard, if anything since the transfer last moved.
	reported: Mutex<Option<TransferNetState>>,
	listener: Option<TransferNetListener>,
	/// How many transfers of a group have a request in a lasting wait: counts this one while any
	/// of its requests is in one.
	group: Option<std::sync::Arc<watch::Sender<usize>>>,
}

impl Drop for TransferNetInner {
	fn drop(&mut self) {
		let reported = self
			.reported
			.get_mut()
			.unwrap_or_else(PoisonError::into_inner);
		if reported.take().is_some()
			&& let Some(listener) = &self.listener
		{
			listener(TransferNetState::Ended);
		}
	}
}

/// The stretches a transfer's requests were stopped, merged, so that every moment counts once
/// however many of its timers found it, in whatever order.
#[derive(Default)]
struct Stops {
	/// Disjoint, by start.
	stretches: Vec<(Instant, Instant)>,
}

impl Stops {
	fn add(&mut self, from: Instant, to: Instant) {
		if to <= from {
			return;
		}
		let (mut from, mut to) = (from, to);
		self.stretches.retain(|&(start, end)| {
			let overlaps = start <= to && from <= end;
			if overlaps {
				from = from.min(start);
				to = to.max(end);
			}
			!overlaps
		});
		let at = self.stretches.partition_point(|&(start, _)| start < from);
		self.stretches.insert(at, (from, to));
	}

	/// The total, the host's pauses of the future being polled merged in first: a moment both a
	/// pause and a late timer found stopped counts once.
	fn with_pauses(&mut self) -> Duration {
		with_pauses(|pauses| {
			for &(from, to) in pauses {
				self.add(from, to);
			}
		});
		self.total()
	}

	fn total(&self) -> Duration {
		self.stretches
			.iter()
			.map(|&(from, to)| to.saturating_duration_since(from))
			.sum()
	}
}

impl std::fmt::Debug for TransferNet {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("TransferNet")
			.field("progress", &self.inner.progress.load(Ordering::Relaxed))
			.field("waiting", &*self.inner.waiting.borrow())
			.finish_non_exhaustive()
	}
}

thread_local! {
	/// The transfer the future being polled on this thread belongs to (see [`TransferNet::scope`]).
	// Already const: clippy's missing_const_for_thread_local misreports this on Android targets.
	#[allow(clippy::missing_const_for_thread_local)]
	static CURRENT: RefCell<Option<TransferNet>> = const { RefCell::new(None) };
}

/// When an attempt of a transfer's request started: whether the device was online then, and how
/// long its transfer had been stopped by then.
#[derive(Clone, Copy, Debug)]
pub(crate) struct AttemptStart {
	at: Instant,
	online: bool,
	stopped: Duration,
}

#[cfg(test)]
impl AttemptStart {
	/// An attempt that started `at`, online or not, its transfer stopped for `stopped` by then.
	pub(crate) fn for_test(at: Instant, online: bool, stopped: Duration) -> Self {
		Self {
			at,
			online,
			stopped,
		}
	}
}

impl TransferNet {
	pub(crate) fn new(listener: Option<TransferNetListener>) -> Self {
		Self::with_group(listener, None)
	}

	/// A transfer whose states `listener` hears, called on the thread the transfer runs on.
	#[cfg(all(
		target_family = "wasm",
		target_os = "unknown",
		feature = "service-worker"
	))]
	pub(crate) fn heard_here(listener: Option<web_sys::js_sys::Function>) -> Self {
		Self::new(listener.map(|listener| {
			MaybeArc::new(move |state: TransferNetState| call_js_listener(&listener, &state))
				as TransferNetListener
		}))
	}

	/// A transfer of a group, whose transfers in a lasting wait (or offline) `group` counts.
	#[cfg(any(feature = "sync-engine", test))]
	pub(crate) fn in_group(
		listener: Option<TransferNetListener>,
		group: std::sync::Arc<watch::Sender<usize>>,
	) -> Self {
		Self::with_group(listener, Some(group))
	}

	fn with_group(
		listener: Option<TransferNetListener>,
		group: Option<std::sync::Arc<watch::Sender<usize>>>,
	) -> Self {
		let inner = MaybeArc::new(TransferNetInner {
			progress: AtomicU64::new(0),
			requests: AtomicUsize::new(0),
			waiting: watch::Sender::new(0),
			long_waits: AtomicUsize::new(0),
			turn_waits: AtomicUsize::new(0),
			lasting_turns: AtomicUsize::new(0),
			grouped: Mutex::new(false),
			probing: watch::Sender::new(false),
			last_wait_end: Mutex::new(None),
			stops: Mutex::new(Stops::default()),
			offline: Mutex::new(Duration::ZERO),
			reported: Mutex::new(None),
			listener,
			group,
		});
		Self {
			inner,
			lane: Lane::File,
			seq: next_seq(),
			pause: None,
		}
	}

	/// The same transfer, as `lane`'s.
	pub(crate) fn in_lane(self, lane: Lane) -> Self {
		Self { lane, ..self }
	}

	/// The transfer of a file a directory transfer moves: one with it on the network, in line
	/// after the files it started before.
	#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
	pub(crate) fn next_file(&self) -> Self {
		Self {
			inner: MaybeArc::clone(&self.inner),
			lane: self.lane,
			seq: next_seq(),
			pause: self.pause.clone(),
		}
	}

	/// [`current`](Self::current) for the files of a directory transfer, each moved on a task of
	/// its own, with what the host pauses the future being polled by.
	#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
	pub(crate) fn current_for_tasks() -> Option<Self> {
		match host_pause() {
			None => Self::current(),
			signal => Some(Self {
				pause: Some(JobControl::from_receivers(signal, None)),
				..Self::current_or_new()
			}),
		}
	}

	/// Whether its host pauses it while it is polled on (see [`Pausable::draining`]): the requests
	/// it has in flight go on to their answers, sent again as ever if they fail, and give back
	/// what they hold; it takes no slot and no memory for more.
	pub(crate) fn is_paused(&self) -> bool {
		self.pause
			.as_ref()
			.is_some_and(JobControl::is_pause_requested)
	}

	/// Runs `wait`, a wait for something it is to hold, unless [paused](Self::is_paused): a pause
	/// drops the wait, with whatever it was given, and the resume makes it anew.
	pub(crate) async fn unless_paused<F: Future>(&self, wait: impl Fn() -> F) -> F::Output {
		let Some(pause) = &self.pause else {
			return wait().await;
		};
		loop {
			// fails only for a job stopped or cancelled, which nothing asks of this one
			let _ = pause.checkpoint().await;
			tokio::select! {
				biased;
				() = pause.pause_changed(false) => {}
				output = wait() => return output,
			}
		}
	}

	/// Where its requests and its memory stand in line.
	pub(crate) fn priority(&self) -> Priority {
		self.lane.priority(self.seq)
	}

	/// A slot of `slots` for one of its files to move in, unless it is no file's transfer.
	pub(crate) fn file_slot(&self, slots: &std::sync::Arc<FileSlots>) -> Option<FileSlot> {
		(self.lane == Lane::File).then(|| slots.slot(self.seq))
	}

	/// A slot of `slots` for a file of the transfer, once it has it: for a transfer that opens the
	/// file, or builds its keys, only once it may move. `None` for no file's transfer.
	#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
	pub(crate) async fn take_turn(&self, slots: &std::sync::Arc<FileSlots>) -> Option<FileSlot> {
		let slot = self.file_slot(slots)?;
		self.unless_paused(|| slot.admitted(self)).await;
		Some(slot)
	}

	/// Runs `turn`, a wait of a file of the transfer for its turn (a file slot, memory), counted
	/// as one from its first `Pending` on. While none of the transfer's requests is in flight the
	/// transfer moves nothing: it then counts as waiting at once, and in its group once the wait
	/// has lasted [`LONG_WAIT`], as a request's wait for a retry does.
	pub(crate) async fn wait_turn<F: Future>(&self, turn: F) -> F::Output {
		let mut turn = std::pin::pin!(turn);
		if let Poll::Ready(output) = futures::poll!(turn.as_mut()) {
			return output;
		}
		let mut guard = self.waiting_for_turn();
		// only a group counts a wait as lasting: none, no timer
		if self.inner.group.is_none() {
			return turn.await;
		}
		let lasted = async {
			sleep(LONG_WAIT).await;
			guard.lasted();
			std::future::pending::<()>().await;
		};
		tokio::select! {
			biased;
			output = turn => output,
			() = lasted => unreachable!("a lasting wait never ends on its own (should be impossible)"),
		}
	}

	/// Counts a wait of a file of the transfer for its turn until the guard is dropped (see
	/// [`wait_turn`](Self::wait_turn)).
	pub(crate) fn waiting_for_turn(&self) -> TurnWaitGuard {
		self.inner.turn_waits.fetch_add(1, Ordering::SeqCst);
		self.inner.waiting.send_modify(|_| {});
		TurnWaitGuard {
			net: self.clone(),
			lasting: false,
		}
	}

	/// Counts a request of the transfer as waiting while it waits for a place to be sent in,
	/// until the guard is dropped: a transfer whose requests all wait so moves nothing.
	pub(crate) fn waiting_for_place(&self) -> WaitGuard {
		self.enter_wait()
	}

	/// Puts the transfer in its group, or takes it out, as its waits now say: counted while a
	/// request of it is in a lasting wait, or a file of it waits its turn with none of its
	/// requests in flight. Called after any of those counts changed.
	fn regroup(&self) {
		let Some(group) = &self.inner.group else {
			return;
		};
		let mut grouped = self
			.inner
			.grouped
			.lock()
			.unwrap_or_else(PoisonError::into_inner);
		// SeqCst with the counters' changes: a request starting as a wait lasts sees the wait, or
		// the wait's regroup sees the request.
		let lasting = self.inner.long_waits.load(Ordering::SeqCst) > 0
			|| (self.inner.lasting_turns.load(Ordering::SeqCst) > 0
				&& self.inner.requests.load(Ordering::SeqCst) == 0);
		if lasting != *grouped {
			*grouped = lasting;
			group.send_modify(|waiting| {
				if lasting {
					*waiting += 1;
				} else {
					*waiting -= 1;
				}
			});
		}
	}

	/// A request of it started or ended: while a lasting wait of a file of it for its turn goes on,
	/// that may move it in or out of its group.
	fn requests_changed(&self) {
		if self.inner.group.is_some() && self.inner.lasting_turns.load(Ordering::SeqCst) > 0 {
			self.regroup();
		}
	}

	/// On the web, whether its chunks wait for the bandwidth limit before their memory is taken:
	/// a file's.
	#[cfg(any(all(target_family = "wasm", target_os = "unknown"), test))]
	pub(crate) fn paced_whole(&self) -> bool {
		self.lane == Lane::File
	}

	/// On the web, whether its requests wait for the bandwidth limit as they go out: a job's. A
	/// file's waited before its memory was taken, and a read the user waits on never waits.
	#[cfg(all(target_family = "wasm", target_os = "unknown"))]
	pub(crate) fn paced_per_request(&self) -> bool {
		self.lane == Lane::Job
	}

	/// The transfer of the future being polled, if one was scoped around it.
	pub(crate) fn current() -> Option<Self> {
		CURRENT.with(|current| current.borrow().clone())
	}

	/// [`current`](Self::current), or a transfer of its own for a request outside any.
	pub(crate) fn current_or_new() -> Self {
		Self::current().unwrap_or_else(|| Self::new(None))
	}

	/// Runs `fut` as part of this transfer: the transfer requests it sends belong to it.
	pub(crate) fn scope<F: Future>(self, fut: F) -> Scoped<F> {
		Scoped {
			net: Some(self),
			fut,
		}
	}

	/// Runs `fut` as part of `net`, or of no transfer: for a future spawned off the one that runs
	/// in `net`, which the scope does not reach on its own.
	#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
	pub(crate) fn within<F: Future>(net: Option<Self>, fut: F) -> Scoped<F> {
		Scoped { net, fut }
	}

	/// How many of its requests wait now, as it changes.
	#[cfg(any(feature = "sync-engine", test))]
	pub(crate) fn waiting(&self) -> watch::Receiver<usize> {
		self.inner.waiting.subscribe()
	}

	/// Whether every request of the transfer in flight waits, and one does, or none is in flight
	/// and a file of it waits its turn: it moves nothing.
	#[cfg(any(feature = "sync-engine", test))]
	pub(crate) fn all_waiting(&self) -> bool {
		let waiting = *self.inner.waiting.borrow();
		let requests = self.inner.requests.load(Ordering::SeqCst);
		(waiting > 0 && waiting >= requests)
			|| (requests == 0 && self.inner.turn_waits.load(Ordering::SeqCst) > 0)
	}

	/// Whether any of its requests waits now, or one did within `within`: a request that waited
	/// may still queue for its place, and start again.
	#[cfg(any(feature = "http-provider", test))]
	pub(crate) fn waited_within(&self, within: Duration) -> bool {
		*self.inner.waiting.borrow() > 0
			|| self
				.inner
				.last_wait_end
				.lock()
				.unwrap_or_else(PoisonError::into_inner)
				.is_some_and(|end| end.elapsed() < within)
	}

	/// Whether `other` is a handle of this same transfer.
	#[cfg(test)]
	pub(crate) fn is(&self, other: &Self) -> bool {
		MaybeArc::ptr_eq(&self.inner, &other.inner)
	}

	/// Its place in line, for a test that follows the order transfers are served in.
	#[cfg(test)]
	pub(crate) fn seq_for_test(&self) -> u64 {
		self.seq
	}

	/// Which transfer this is, for a test that cannot keep a handle to it.
	#[cfg(test)]
	pub(crate) fn id(&self) -> usize {
		MaybeArc::as_ptr(&self.inner).cast::<()>() as usize
	}

	/// Whether this handle is the only one left: the transfer has ended.
	#[cfg(feature = "http-provider")]
	pub(crate) fn is_held_here_alone(&self) -> bool {
		MaybeArc::strong_count(&self.inner) == 1
	}

	/// Counts a request of the transfer as in flight until the guard is dropped.
	pub(crate) fn request(&self) -> RequestGuard {
		if self.inner.requests.fetch_add(1, Ordering::SeqCst) == 0 {
			self.requests_changed();
		}
		RequestGuard(self.clone())
	}

	fn progress(&self) -> u64 {
		self.inner.progress.load(Ordering::Acquire)
	}

	/// An attempt of one of its requests starts now.
	pub(crate) fn attempt_start(&self) -> AttemptStart {
		AttemptStart {
			at: Instant::now(),
			online: is_online(),
			stopped: self.stopped(),
		}
	}

	/// The time it waited offline so far.
	fn offline(&self) -> Duration {
		*self
			.inner
			.offline
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
	}

	fn charge_offline(&self, waited: Duration) {
		let mut offline = self
			.inner
			.offline
			.lock()
			.unwrap_or_else(PoisonError::into_inner);
		*offline = offline.saturating_add(waited);
	}

	/// The time its requests were stopped so far.
	fn stopped(&self) -> Duration {
		self.inner
			.stops
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.with_pauses()
	}

	/// A timer of one of its requests due at `due` fired only `now`: the request was not polled
	/// in between, its transfer paused by the host. That time is charged to no budget.
	pub(crate) fn note_stopped(&self, due: Instant, now: Instant) {
		self.inner
			.stops
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.add(due, now);
	}

	/// A request of the transfer was answered: every other starts its budget over, and an
	/// observer that heard of a wait hears it is over once no request waits any more.
	pub(crate) fn note_answered(&self) {
		self.inner.progress.fetch_add(1, Ordering::AcqRel);
		if *self.inner.waiting.borrow() > 0 {
			return;
		}
		let mut reported = self
			.inner
			.reported
			.lock()
			.unwrap_or_else(PoisonError::into_inner);
		if reported.take().is_some()
			&& let Some(listener) = &self.inner.listener
		{
			listener(TransferNetState::Resumed);
		}
	}

	/// Tells the observer of `state`, unless it heard the same kind of state last. Under the lock,
	/// so that two requests' reports reach it in the order they were made.
	fn report(&self, state: TransferNetState) {
		let mut reported = self
			.inner
			.reported
			.lock()
			.unwrap_or_else(PoisonError::into_inner);
		if reported.as_ref().is_some_and(|last| last.same_kind(&state)) {
			return;
		}
		if let Some(listener) = &self.inner.listener {
			listener(state.clone());
		}
		*reported = Some(state);
	}

	/// Counts a request as waiting until the guard is dropped.
	fn enter_wait(&self) -> WaitGuard {
		self.inner.waiting.send_modify(|waiting| *waiting += 1);
		WaitGuard(self.clone())
	}

	/// Counts a wait as lasting, which the transfer's group hears of with its first, until the
	/// guard is dropped.
	fn enter_long_wait(&self) -> LongWaitGuard {
		if self.inner.long_waits.fetch_add(1, Ordering::AcqRel) == 0 {
			self.regroup();
		}
		LongWaitGuard(self.clone())
	}

	/// Makes the caller the transfer's prober while offline, unless another request is: the
	/// guard gives the role back.
	fn claim_probe(&self) -> Option<ProbeGuard> {
		self.inner
			.probing
			.send_if_modified(|probing| !std::mem::replace(probing, true))
			.then(|| ProbeGuard(self.clone()))
	}
}

/// See [`TransferNet::request`].
pub(crate) struct RequestGuard(TransferNet);

impl Drop for RequestGuard {
	fn drop(&mut self) {
		if self.0.inner.requests.fetch_sub(1, Ordering::SeqCst) == 1 {
			self.0.requests_changed();
		}
	}
}

/// A request of a transfer counted as waiting (see [`TransferNet::waiting_for_place`]).
pub(crate) struct WaitGuard(TransferNet);

/// See [`TransferNet::waiting_for_turn`].
pub(crate) struct TurnWaitGuard {
	net: TransferNet,
	/// Whether the wait has lasted, which its transfer's group counts.
	lasting: bool,
}

impl TurnWaitGuard {
	/// The wait has lasted [`LONG_WAIT`].
	fn lasted(&mut self) {
		if !self.lasting {
			self.lasting = true;
			self.net.inner.lasting_turns.fetch_add(1, Ordering::SeqCst);
			self.net.regroup();
		}
	}
}

impl Drop for TurnWaitGuard {
	fn drop(&mut self) {
		self.net.inner.turn_waits.fetch_sub(1, Ordering::SeqCst);
		self.net.inner.waiting.send_modify(|_| {});
		if self.lasting {
			self.net.inner.lasting_turns.fetch_sub(1, Ordering::SeqCst);
			self.net.regroup();
		}
	}
}

impl Drop for WaitGuard {
	fn drop(&mut self) {
		*self
			.0
			.inner
			.last_wait_end
			.lock()
			.unwrap_or_else(PoisonError::into_inner) = Some(Instant::now());
		self.0.inner.waiting.send_modify(|waiting| *waiting -= 1);
	}
}

struct LongWaitGuard(TransferNet);

impl Drop for LongWaitGuard {
	fn drop(&mut self) {
		if self.0.inner.long_waits.fetch_sub(1, Ordering::AcqRel) == 1 {
			self.0.regroup();
		}
	}
}

struct ProbeGuard(TransferNet);

impl Drop for ProbeGuard {
	fn drop(&mut self) {
		self.0.inner.probing.send_replace(false);
	}
}

/// A future run as part of a [`TransferNet`] (see [`TransferNet::scope`]).
#[pin_project::pin_project]
pub(crate) struct Scoped<F> {
	net: Option<TransferNet>,
	#[pin]
	fut: F,
}

impl<F: Future> Future for Scoped<F> {
	type Output = F::Output;

	fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
		let this = self.project();
		let outer = CURRENT.with(|current| current.replace(this.net.take()));
		// Put back on the way out, a panic included, so the thread's next poll sees its own.
		let restore = RestoreOnDrop {
			net: this.net,
			outer,
		};
		let poll = this.fut.poll(cx);
		drop(restore);
		poll
	}
}

struct RestoreOnDrop<'a> {
	net: &'a mut Option<TransferNet>,
	outer: Option<TransferNet>,
}

impl Drop for RestoreOnDrop<'_> {
	fn drop(&mut self) {
		*self.net = CURRENT.with(|current| current.replace(self.outer.take()));
	}
}

/// The time one request of a transfer spent failing, from which it decides whether to go on and
/// how long to pause first. Each request keeps its own, so that the requests of a transfer failing
/// side by side spend its budget at the pace of the clock, not once each; any request of the
/// transfer answered starts their budgets over, and a request's own answer its pauses.
///
/// The pauses count as nominal, and an attempt as the time it took less the time its transfer was
/// stopped (see [`TransferNet::note_stopped`]): a transfer the host paused spends nothing while it
/// is stopped. What fails of one paused but polled on (see [`TransferNet::is_paused`]) spends
/// nothing either, so that a pause never fails it. A native clock does not run while the device
/// sleeps.
#[derive(Clone, Debug, Default)]
pub(crate) struct OutageClock {
	/// Time spent failing since the transfer last moved, offline time not included.
	stretch: Duration,
	/// Time spent failing while online; its transfer's time offline counts with it towards the cap.
	total: Duration,
	/// The transfer's progress count `stretch` belongs to.
	progress: u64,
	/// Retries so far while online, which the pause doubles with.
	retries: u32,
	/// Whether the last pause was a wait for the network: the pauses start over after one.
	offline: bool,
	/// When the attempt under way started.
	attempt: Option<AttemptStart>,
}

/// The wait an [`OutageClock`] grants before a request is sent again.
#[derive(Clone, Debug)]
pub(crate) struct Pause {
	/// The pause while online; none while offline, where the network's return ends the wait.
	pub(crate) delay: Duration,
	/// What the transfer's observer hears of it, if anything.
	pub(crate) report: Option<TransferNetState>,
	/// The retries so far, and the kind of the error it follows, for the observer.
	attempt: u32,
	kind: ErrorKind,
}

impl OutageClock {
	/// An attempt of a request of `net` starts now.
	pub(crate) fn start_attempt(&mut self, net: &TransferNet) {
		self.attempt = Some(net.attempt_start());
	}

	/// The attempt that just failed started as `at` says, for a caller that noted it itself.
	pub(crate) fn attempted(&mut self, at: Option<AttemptStart>) {
		self.attempt = at;
	}

	/// The attempt under way failed with an error of `kind`: the pause before the next, or `None`
	/// once the budget or the cap is spent.
	pub(crate) fn after_failure(&mut self, net: &TransferNet, kind: ErrorKind) -> Option<Pause> {
		let progress = net.progress();
		if progress != self.progress {
			self.progress = progress;
			self.stretch = Duration::ZERO;
		}
		let paused = net.is_paused();
		if let Some(start) = self.attempt.take()
			&& !paused
		{
			let stopped = net.stopped().saturating_sub(start.stopped);
			let spent = start.at.elapsed().saturating_sub(stopped);
			self.total = self.total.saturating_add(spent);
			if start.online {
				self.stretch = self.stretch.saturating_add(spent);
			}
		}
		let online = is_online();
		if online && std::mem::take(&mut self.offline) {
			self.retries = 0;
		}
		let delay = if online {
			jittered(backoff(self.retries))
		} else {
			Duration::ZERO
		};
		if !paused {
			if self
				.total
				.saturating_add(net.offline())
				.saturating_add(delay)
				>= TRANSFER_RETRY_CAP
				|| self.stretch.saturating_add(delay) > TRANSFER_RETRY_BUDGET
			{
				return None;
			}
			self.total += delay;
			self.stretch += delay;
		}
		let report = if online {
			self.retries = self.retries.saturating_add(1);
			(self.retries >= REPORTED_FROM_RETRY).then(|| TransferNetState::Retrying {
				attempt: self.retries,
				next_in_ms: u64::try_from(delay.as_millis()).unwrap_or(u64::MAX),
				error_kind: kind,
			})
		} else {
			// a probe is no retry: the pauses do not grow while offline
			self.offline = true;
			Some(TransferNetState::WaitingForNetwork)
		};
		Some(Pause {
			delay,
			report,
			attempt: self.retries,
			kind,
		})
	}

	/// How many retries this clock granted while online.
	#[cfg(test)]
	pub(crate) fn retries(&self) -> u32 {
		self.retries
	}

	/// Time spent failing since the transfer last moved, offline time not included.
	#[cfg(test)]
	pub(crate) fn stretch(&self) -> Duration {
		self.stretch
	}

	/// Time spent failing in all, its transfer's time offline included.
	#[cfg(test)]
	pub(crate) fn total(&self, net: &TransferNet) -> Duration {
		self.total.saturating_add(net.offline())
	}
}

/// The pause before retry `retries`, before jitter.
fn backoff(retries: u32) -> Duration {
	BACKOFF_BASE
		.checked_mul(1u32.checked_shl(retries).unwrap_or(u32::MAX))
		.map_or(MAX_BACKOFF, |pause| pause.min(MAX_BACKOFF))
}

/// `pause` less up to half of it at random, so that requests failing together do not come back
/// together.
fn jittered(pause: Duration) -> Duration {
	let half = pause / 2;
	half + half.mul_f64(rand::random::<f64>())
}

/// Waits out `pause` for a request of `net`: the pause itself while online, and while offline the
/// network's return. Offline, one request of the transfer also probes once per
/// [`OFFLINE_PROBE_INTERVAL`], in case the host's signal is wrong; the others wait for it. A device
/// going offline during the pause waits for the network instead; one coming back ends the wait at
/// once. The request counts as waiting meanwhile, and in its transfer's group once offline or
/// once the wait has lasted [`LONG_WAIT`]. Dropping the future ends the wait.
pub(crate) async fn wait_out(net: TransferNet, pause: Pause) {
	let _waiting = net.enter_wait();
	if let Some(report) = pause.report.clone() {
		net.report(report);
	}
	if is_online() {
		let lasted = async {
			sleep(LONG_WAIT).await;
			let _lasting = net.enter_long_wait();
			std::future::pending::<()>().await;
		};
		tokio::select! {
			biased;
			() = sleep(pause.delay) => return,
			() = went_offline() => {}
			() = lasted => {}
		}
		net.report(TransferNetState::WaitingForNetwork);
	}
	let _lasting = net.enter_long_wait();
	loop {
		if is_online() {
			break;
		}
		if let Some(_probe) = net.claim_probe() {
			// The prober charges the transfer's time offline, once for all its requests; a pause
			// of the host's is no time offline.
			let started = Instant::now();
			tokio::select! {
				() = online() => {},
				() = sleep(OFFLINE_PROBE_INTERVAL) => {},
			}
			let now = Instant::now();
			let waited = now
				.saturating_duration_since(started)
				.saturating_sub(paused_between(started, now))
				.min(OFFLINE_PROBE_INTERVAL);
			if !net.is_paused() {
				net.charge_offline(waited);
			}
			break;
		}
		let mut probing = net.inner.probing.subscribe();
		tokio::select! {
			() = online() => {},
			// the prober is gone: another takes its place
			_ = probing.wait_for(|probing| !probing) => {},
		}
	}
	if is_online() {
		// the network is back: the observer hears so before the request goes out again
		net.report(TransferNetState::Retrying {
			attempt: pause.attempt,
			next_in_ms: 0,
			error_kind: pause.kind,
		});
	}
}

/// A wait of a request of the current transfer that lasts until it is dropped, for tests of what
/// watches a transfer's waits.
#[cfg(all(test, feature = "sync-engine"))]
pub(crate) async fn wait_out_for_test() {
	let net = TransferNet::current_or_new();
	let _waiting = net.enter_wait();
	let _lasting = net.enter_long_wait();
	std::future::pending::<()>().await;
}

/// Counts a wait of `net` until the guard is dropped, for tests of what watches its waits.
#[cfg(all(test, feature = "http-provider"))]
pub(crate) fn waiting_for_test(net: &TransferNet) -> impl Drop + use<> {
	net.enter_wait()
}

/// Tells the observer of the current transfer of `state`, for tests of what delivers it.
#[cfg(test)]
pub(crate) fn report_for_test(state: TransferNetState) {
	TransferNet::current_or_new().report(state);
}

/// The host of a transfer `url` is sent to next after a failed attempt: another of the hosts that
/// serve its kind, at random. `None` for a host that is no transfer host.
pub(crate) fn rotated_host(host: &str) -> Option<&'static str> {
	let hosts = crate::consts::transfer_hosts(host)?;
	let others = hosts.iter().filter(|candidate| **candidate != host).count();
	if others == 0 {
		return None;
	}
	hosts
		.iter()
		.copied()
		.filter(|candidate| *candidate != host)
		.nth(rand::random_range(0..others))
}

#[cfg(all(test, not(all(target_family = "wasm", target_os = "unknown"))))]
mod tests;

// Run by `tests/web_network_tests.rs`, on wasm32 under node.
#[cfg(all(test, target_family = "wasm", target_os = "unknown"))]
mod wasm_tests;
