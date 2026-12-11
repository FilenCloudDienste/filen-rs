use std::cmp::min;
use std::future::Future;
use std::pin::pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use std::{
	borrow::Cow,
	sync::{Arc, PoisonError, RwLock, Weak},
	time,
};

use chrono::{DateTime, Utc};
use filen_macros::js_type;
use filen_types::{
	api::v3::user::lock::{LockType, Request, Response},
	fs::Uuid,
};
use futures::{FutureExt, future::join_all};
use tokio::sync::Notify;
use tracing::debug;

// The keep-alive schedule must use the same clock as the async timers so that the
// paused-clock unit tests (and wasm) stay coherent: tokio's Instant on native, the clock every
// thread shares on wasm.
use crate::clock::{Instant, sleep, timeout};
use crate::network::{OutageClock, TransferNet};

use crate::{
	ErrorKind, api,
	auth::{
		Client,
		http::{AuthClient, failed_before_sending, is_lost_transport},
	},
	consts::gateway_url,
	error::{Error, LockLostError},
	util::{MaybeSend, MaybeSendSync},
};

mod board;
mod route;
mod terms;
mod wait;

pub(crate) use board::LockBoard;
// Fed by the websocket task, which builds without a socket (`service-worker`) do not have.
#[cfg(any(
	not(all(target_family = "wasm", target_os = "unknown")),
	feature = "wasm-full"
))]
pub(crate) use board::lock_announced;
#[cfg(test)]
pub(crate) use board::{Holder, OpenLease};
pub(crate) use route::LockPayload;
use route::route_lock_op;
use terms::LeaseTerms;
pub(crate) use terms::LeaseTermsSlot;
use wait::{LockWakes, NextPoll, noting_refusal, wait_socket, while_contended};

pub(crate) const MAX_SLEEP_TIME_DEFAULT: time::Duration = time::Duration::from_secs(30);
pub(crate) const ATTEMPTS_DEFAULT: usize = 8640; // 8640

/// When the server last confirmed a lock's lease: the send time of the confirming request
/// (the acquire, or a refresh) on the monotonic clock the async timers use, and on the wall
/// clock, which keeps running while the system sleeps and the monotonic clock does not.
#[derive(Debug, Clone, Copy)]
struct Confirmed {
	at: Instant,
	wall: DateTime<Utc>,
}

impl Confirmed {
	fn now() -> Self {
		Self {
			at: Instant::now(),
			wall: Utc::now(),
		}
	}

	/// The time since, by whichever clock ran further: the monotonic one stops during a system
	/// suspend, the wall clock can be set back.
	///
	/// Neither clock covers every case. A wall clock set forward reads as a suspend, so a lock
	/// may be taken for lost while the server still holds it; one set back while the system
	/// is suspended hides that suspend from both clocks. Telling them apart takes a clock that
	/// counts suspended time, which the platforms only offer through calls this crate does not
	/// make.
	fn age(&self) -> Duration {
		let wall = (Utc::now() - self.wall).to_std().unwrap_or(Duration::ZERO);
		self.at.elapsed().max(wall)
	}

	/// Whether this confirmation was sent after `other`: by the monotonic clock, which is not set
	/// back, and on a tie (no time passed on it, as on a paused test clock) by the wall clock.
	fn is_newer_than(&self, other: &Self) -> bool {
		(self.at, self.wall) > (other.at, other.wall)
	}
}

/// Records `sent` as the lease's latest confirmation unless a later one is recorded already.
fn record_confirmation(confirmed: &tokio::sync::watch::Sender<Confirmed>, sent: Confirmed) {
	confirmed.send_if_modified(|current| {
		let later = sent.is_newer_than(current);
		if later {
			*current = sent;
		}
		later
	});
}

/// The socket's lock announcements that said a held lease may be lost, and which of them the
/// server has answered since: [`ResourceLock::is_valid`] reads the lease as unconfirmed while
/// one is unanswered. A refresh answers the suspicions raised before its send
/// ([`Self::mark`]) once the server confirms it ([`Self::answered`]), and the keep-alive sends
/// one as soon as a suspicion is raised.
///
/// Counted rather than timed: a suspicion raised while a refresh is on its way may have been
/// announced after the server processed it, so that refresh cannot answer it, however close the
/// clocks read.
#[derive(Debug, Clone, Default)]
struct Suspicion(tokio::sync::watch::Sender<Suspicions>);

#[derive(Debug, Clone, Copy, Default)]
struct Suspicions {
	raised: u64,
	/// The highest [`SuspicionMark`] a confirmation answered.
	answered: u64,
}

/// The suspicions of a lease raised before a refresh of it was sent, which its confirmation
/// answers.
#[derive(Debug, Clone, Copy)]
struct SuspicionMark(u64);

impl Suspicion {
	/// An announcement says the lease may be lost.
	fn raise(&self) {
		// Saturating: a lease sees nowhere near `u64::MAX` announcements.
		self.0
			.send_modify(|suspicions| suspicions.raised = suspicions.raised.saturating_add(1));
	}

	/// Whether a suspicion is raised and not answered yet.
	fn is_raised(&self) -> bool {
		let suspicions = self.0.borrow();
		suspicions.raised > suspicions.answered
	}

	/// The suspicions a refresh sent now answers once confirmed.
	fn mark(&self) -> SuspicionMark {
		SuspicionMark(self.0.borrow().raised)
	}

	/// The server confirmed a refresh sent at `mark`.
	fn answered(&self, mark: SuspicionMark) {
		self.0.send_if_modified(|suspicions| {
			let later = mark.0 > suspicions.answered;
			if later {
				suspicions.answered = mark.0;
			}
			later
		});
	}
}

/// Where a lock request goes: a gateway's lock endpoint.
fn lock_url() -> String {
	gateway_url(api::v3::user::lock::ENDPOINT)
}

/// How long a shutdown waits for the lock releases still in flight
/// ([`Client::settle_lock_releases`]): long enough for a round trip on a slow network, short
/// enough that a dead one does not hold the shutdown up. A release left unsent costs the
/// account's other devices the rest of the lease, up to [`LOCK_SERVER_TTL`].
// Reached by what shuts down a cache worker or a sync engine.
#[cfg(any(
	feature = "cache",
	all(test, not(all(target_family = "wasm", target_os = "unknown")))
))]
pub(crate) const LOCK_RELEASE_SETTLE_BOUND: Duration = Duration::from_secs(5);

/// A client's lock requests that may leave a lease behind and are not answered yet: releases,
/// and acquisitions whose grant is released by their own task (see `request_acquire`). They run
/// detached, so this count is what lets a shutdown wait for them before the process exits
/// ([`Client::settle_lock_releases`], [`Client::wait_for_lock_releases`]).
#[derive(Debug)]
pub(crate) struct PendingReleases(tokio::sync::watch::Sender<usize>);

impl Default for PendingReleases {
	fn default() -> Self {
		Self(tokio::sync::watch::Sender::new(0))
	}
}

impl PendingReleases {
	/// Counts one request until the returned guard drops: with the [`OwedRelease`] that holds it,
	/// once the release is answered or given up on, or no longer needed.
	fn track(&self) -> PendingRelease {
		self.0.send_modify(|pending| *pending += 1);
		PendingRelease(self.0.clone())
	}

	/// Waits until no request is pending, for at most `bound`. `false` if some still were.
	#[cfg(any(
		feature = "cache",
		all(test, not(all(target_family = "wasm", target_os = "unknown")))
	))]
	pub(crate) async fn settle(&self, bound: Duration) -> bool {
		timeout(bound, self.settled()).await.is_ok()
	}

	/// Resolves once no request is pending, at once when none is.
	pub(crate) async fn settled(&self) {
		// The sender is a field of `self`, so the channel cannot close while this waits.
		let _ = self.0.subscribe().wait_for(|pending| *pending == 0).await;
	}
}

/// One request counted in [`PendingReleases`] while it lives.
struct PendingRelease(tokio::sync::watch::Sender<usize>);

impl Drop for PendingRelease {
	fn drop(&mut self) {
		self.0.send_modify(|pending| *pending -= 1);
	}
}

/// One lock as the server knows it: the uuid its lease is held under, which no other lock shares,
/// and its resource. The server releases a lease only for its uuid, so a release of a lock that was
/// released already, lapsed, or was never granted frees nothing.
#[js_type(import, export)]
pub struct LockId {
	pub uuid: Uuid,
	pub resource: String,
}

/// What became of a lock a client may owe a release for (see [`LockEvent`]).
#[js_type(export)]
pub enum LockEventKind {
	/// The client may owe the lock's release: from the send of its first Acquire, while it is held,
	/// and while its release is in flight.
	Owed,
	/// The client owes the lock's release no more: it was answered or given up on, or the lock was
	/// never granted.
	Settled,
}

/// One change to the locks a client may owe a release for, reported to the listener set with
/// [`Client::set_lock_listener`]. Each lock is reported [`LockEventKind::Owed`] once, and
/// [`LockEventKind::Settled`] once after that.
#[js_type(export, no_deser)]
pub struct LockEvent {
	pub kind: LockEventKind,
	pub lock: LockId,
}

/// What a client reports its locks to (see [`Client::set_lock_listener`]).
type LockListener = Arc<dyn Fn(LockEvent) + Send + Sync>;

/// A client's lock listener, if one is set.
#[derive(Default)]
pub(crate) struct LockListenerSlot(RwLock<Option<LockListener>>);

impl LockListenerSlot {
	fn set(&self, listener: LockListener) {
		*self.0.write().unwrap_or_else(PoisonError::into_inner) = Some(listener);
	}

	/// The record of the lock `uuid` on `resource`, reported owed from now on, or `None`, at no
	/// further cost, while no listener is set.
	fn record(&self, uuid: Uuid, resource: &str) -> Option<Arc<LockRecord>> {
		// refcount bump, so the listener is called outside the slot's lock
		let listener = self
			.0
			.read()
			.unwrap_or_else(PoisonError::into_inner)
			.clone()?;
		Some(LockRecord::new(
			listener,
			LockId {
				uuid,
				resource: resource.to_owned(),
			},
		))
	}
}

/// A lock reported to a lock listener: owed when made, settled once its last handle drops. Its
/// handles are held by what may still leave the lock's lease on the server: the acquisition, each
/// of its lock requests, the held lock, and each release of it.
struct LockRecord {
	/// The listener that saw the lock become owed, so a listener set later does not see it settle.
	listener: LockListener,
	lock: LockId,
}

impl LockRecord {
	fn new(listener: LockListener, lock: LockId) -> Arc<Self> {
		listener(LockEvent {
			kind: LockEventKind::Owed,
			// the record keeps its own for the Settled event
			lock: lock.clone(),
		});
		Arc::new(Self { listener, lock })
	}
}

impl Drop for LockRecord {
	fn drop(&mut self) {
		let lock = LockId {
			uuid: self.lock.uuid,
			resource: std::mem::take(&mut self.lock.resource),
		};
		(self.listener)(LockEvent {
			kind: LockEventKind::Settled,
			lock,
		});
	}
}

impl std::fmt::Debug for LockRecord {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_tuple("LockRecord").field(&self.lock).finish()
	}
}

/// A release the client may still have to send for the lock `uuid` on `resource`: one being sent,
/// or one a lock request needs should the server grant it to a caller that stopped waiting. It
/// counts in the client's [`PendingReleases`] until [`Self::send`] got an answer or gave up (see
/// [`release`]), or until [`Self::settle`] says none is needed.
///
/// A task that holds one and is cancelled before either, as a runtime shutting down cancels its
/// tasks, drops it unsettled. The release then goes out from a thread of its own, still counted,
/// so the server does not hold the lock until its lease runs out. On wasm, where a task is not
/// cancelled that way (`runtime::spawn_local` holds its worker open), it is not sent and stops
/// counting. Either way the client's lock board retires its uuid at the drop.
///
/// For a lock request that release is best-effort only. Its task was cancelled with the
/// request's outcome unknown, and the Acquire may still be on its way: a release that reaches the
/// server first releases nothing, and a grant that follows holds the resource until its lease
/// runs out.
struct OwedRelease(Option<ReleaseRequest>);

/// The release an [`OwedRelease`] sends, and its part of the count.
struct ReleaseRequest {
	client: Arc<AuthClient>,
	url: Arc<str>,
	uuid: Uuid,
	resource: Arc<str>,
	confirmed: LeaseConfirmed,
	_pending: PendingRelease,
	// keeps the lock owed until this release is answered or given up on
	_record: Option<Arc<LockRecord>>,
	// settles the lease's release state once this release is answered or given up on: the
	// release of a held lease's last handle only
	_settles: Option<SettlesRelease>,
}

/// Where the release of a held lease stands (see [`ResourceLock::release_watch`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LeaseRelease {
	/// A handle of the lease is still held, so no release was sent.
	Held,
	/// The last handle was dropped, and its release is on its way.
	Sent,
	/// The server answered the release `at` this time, or it was given up on then: retried
	/// past the lease, or cancelled.
	Settled { at: Instant },
}

/// Settles a lease's [`LeaseRelease`] when dropped, with the release request it travels in.
#[derive(Debug)]
struct SettlesRelease(tokio::sync::watch::Sender<LeaseRelease>);

impl Drop for SettlesRelease {
	fn drop(&mut self) {
		self.0
			.send_replace(LeaseRelease::Settled { at: Instant::now() });
	}
}

/// When the server last confirmed the lease a release frees, which bounds its retries (see
/// [`release_loop`]).
enum LeaseConfirmed {
	/// A held lease's confirmations, read as they come, so a refresh the keep-alive records after
	/// the drop still extends the retries.
	Watched(tokio::sync::watch::Sender<Confirmed>),
	/// A lock request's grant, which runs from no earlier than the request's send, which comes
	/// after this, or a grant that may have been made to an attempt whose answer was lost, which
	/// failed then ([`LostAnswers`]). Also the start of a release of a lock an earlier run of the
	/// app held (see [`Client::release_locks`]), whose lease cannot stand longer than one
	/// confirmed then.
	Sent(Confirmed),
}

impl LeaseConfirmed {
	fn age(&self) -> Duration {
		match self {
			Self::Watched(confirmed) => confirmed.borrow().age(),
			Self::Sent(sent) => sent.age(),
		}
	}
}

impl OwedRelease {
	fn new(
		client: Arc<AuthClient>,
		url: Arc<str>,
		uuid: Uuid,
		resource: Arc<str>,
		confirmed: LeaseConfirmed,
		record: Option<Arc<LockRecord>>,
	) -> Self {
		let pending = client.pending_lock_releases.track();
		Self(Some(ReleaseRequest {
			client,
			url,
			uuid,
			resource,
			confirmed,
			_pending: pending,
			_record: record,
			_settles: None,
		}))
	}

	/// The release, which settles `settles` once it is answered or given up on.
	fn settling(mut self, settles: SettlesRelease) -> Self {
		if let Some(request) = &mut self.0 {
			request._settles = Some(settles);
		}
		self
	}

	/// Sends the release and waits for the server's answer, or until it is given up on.
	async fn send(mut self) {
		if let Some(request) = &self.0 {
			request.send().await;
		}
		self.0 = None;
	}

	/// No release is needed after all: nothing was granted, or the caller took the grant.
	fn settle(mut self) {
		self.0 = None;
	}

	/// The release of a lock request with an attempt that may have been granted with its answer
	/// lost, which failed `at` ([`LostAnswers`]): its retries are bounded from then.
	fn lost_at(mut self, at: Confirmed) -> Self {
		if let Some(request) = &mut self.0 {
			request.confirmed = LeaseConfirmed::Sent(at);
		}
		self
	}
}

impl Drop for OwedRelease {
	fn drop(&mut self) {
		if let Some(request) = self.0.take() {
			// Here, not only once the release goes out: on wasm it never does, and the uuid is let
			// go all the same.
			request
				.client
				.lock_board
				.retire(request.uuid, &request.resource);
			request.send_detached();
		}
	}
}

impl ReleaseRequest {
	async fn send(&self) {
		self.client.lock_board.retire(self.uuid, &self.resource);
		release(&self.client, &self.url, self.uuid, &self.resource, || {
			self.confirmed.age()
		})
		.await;
	}

	/// Sends the release from a new thread, on a runtime of its own that ends with it.
	#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
	fn send_detached(self) {
		// for the warning should the thread not start, which drops `self`
		let resource = Arc::clone(&self.resource);
		let spawned = std::thread::Builder::new()
			.name("lock-release".to_owned())
			.spawn(move || {
				match tokio::runtime::Builder::new_current_thread()
					.enable_all()
					.build()
				{
					Ok(runtime) => runtime.block_on(self.send()),
					Err(e) => tracing::warn!(
						"No runtime to release lock {} on, relying on server-side expiry: {e}",
						self.resource
					),
				}
			});
		if let Err(e) = spawned {
			tracing::warn!(
				"No thread to release lock {resource} from, relying on server-side expiry: {e}"
			);
		}
	}

	#[cfg(all(target_family = "wasm", target_os = "unknown"))]
	fn send_detached(self) {
		tracing::warn!(
			"The release of lock {} was cancelled, relying on server-side expiry",
			self.resource
		);
	}
}

/// Represents a lock on a resource, which can be acquired using the [`Client::acquire_lock`] method.
/// The lock is released when the [`ResourceLock`] is dropped; its clones share the lock, which
/// is released once the last of them is dropped.
///
/// While the lock is held, no other client can acquire the lock on the same resource.
/// The lock is automatically released [`LOCK_SERVER_TTL`] after the last refresh the
/// server processed, so a background task refreshes it every [`LOCK_REFRESH_INTERVAL`],
/// retrying a failed refresh. These timings, and the [`LOCK_LOSS_BUDGET`] below, are for that
/// 60 s lease: once a connection of the client's socket announces shorter leases, its locks are
/// kept under timings shortened in proportion, which do not lengthen again.
///
/// A lock whose last confirmed refresh is older than [`LOCK_LOSS_BUDGET`] (by the monotonic or
/// the wall clock, so a system suspend counts) is unconfirmed: [`Self::is_valid`] reads false
/// until the server confirms it again. So is one a lock announcement over the client's socket
/// says may be lost (its lease ended, or another lease of its resource began), until the server
/// confirms a refresh sent after it, which the keep-alive sends at once. It is LOST once the
/// server refuses a refresh, or no refresh was confirmed within [`LOCK_SERVER_TTL`]:
/// [`Self::wait_for_loss`] resolves, the keep-alive stops, a release of the lease is sent in
/// case the server still holds it after all, and the cached [`Client::lock_drive`] family
/// acquires a new lock instead of handing it out — another client may hold the resource from
/// that point on.
///
/// The release request is spawned onto the ambient tokio runtime at drop time when one exists,
/// falling back to the runtime the lock was acquired on. When neither is available, or the
/// runtime it went to shuts down before the server answered it, the release is sent from a thread
/// of its own instead. A release failing in transport is sent again while the lease could still
/// stand. Closing the sync engine waits for the releases still in flight, retries included, for a
/// few seconds at most; any other process that exits does not wait for them, so it awaits
/// [`Client::wait_for_lock_releases`] first.
#[derive(Debug, Clone)]
pub struct ResourceLock {
	lease: Arc<SharedLease>,
}

/// The server-side lease a [`ResourceLock`] and its clones hold together, released once the
/// last of them is dropped.
#[derive(Debug)]
struct SharedLease {
	uuid: Uuid,
	client: Arc<AuthClient>,
	resource: String,
	// Flipped to false (never back) once the lease is lost. See [`ResourceLock::is_valid`].
	valid: tokio::sync::watch::Sender<bool>,
	// The lease's latest confirmation, shared with the keep-alive task.
	confirmed: tokio::sync::watch::Sender<Confirmed>,
	// The announcements that said the lease may be lost, shared with the keep-alive task, which
	// refreshes the lease as soon as one comes.
	suspicion: Suspicion,
	// One [`ResourceLock::confirm`] asks the server at a time; the others wait for its outcome.
	// Holds the error the last one failed with, for those that waited for it.
	confirming: tokio::sync::Mutex<Option<Arc<Error>>>,
	// How many confirmations asked the server so far.
	confirmations: AtomicU64,
	// The runtime the lock was acquired on. The refresh task is spawned on it, and the release —
	// which can be sent from a thread with no ambient tokio runtime (e.g. a foreign FFI finalizer
	// thread) — falls back to it when there is no ambient runtime to spawn it on.
	#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
	handle: Option<tokio::runtime::Handle>,
	// The lock's report to the client's lock listener, kept until its releases took theirs.
	record: Option<Arc<LockRecord>>,
	// Where the release sent once the last handle drops stands, shared with that release.
	release: tokio::sync::watch::Sender<LeaseRelease>,
}

impl PartialEq for ResourceLock {
	fn eq(&self, other: &Self) -> bool {
		let (this, other) = (&self.lease, &other.lease);
		this.uuid == other.uuid && this.client == other.client && this.resource == other.resource
	}
}

impl Eq for ResourceLock {}

impl ResourceLock {
	pub fn resource(&self) -> &str {
		&self.lease.resource
	}

	/// Whether the server confirmed this lock's lease within [`LOCK_LOSS_BUDGET`] and has not
	/// refused it since, and no lock announcement over the client's socket said since that the
	/// lease may be lost.
	///
	/// `false` means another client may already hold the resource, or soon may: the lock is
	/// lost, or unconfirmed: its last confirmation is too old to rely on (a refresh failing, or
	/// the system was suspended), or an announcement said its lease ended or another lease of
	/// its resource began. An unconfirmed lock turns valid again once the keep-alive gets a
	/// refresh through, which it sends at once after such an announcement; a lost one never
	/// does, and holders should re-acquire.
	pub fn is_valid(&self) -> bool {
		!self.lease.is_lost()
			&& !self.lease.suspicion.is_raised()
			&& self.lease.age() < self.lease.terms().loss_budget()
	}

	/// `Ok` once the lease is confirmed: at once while [`Self::is_valid`], otherwise after
	/// asking the server with a refresh, which an announcement that the lease may be lost
	/// raised since must have been sent after. A lost lease is an [`ErrorKind::LockLost`] error.
	///
	/// A refresh failing in transport ([`ErrorKind::reached_no_server`]) says nothing about the lease, so
	/// the server is asked again, every [`LOCK_RETRY_INTERVAL`], until the lease is confirmed or
	/// lost: no refresh confirmed while the lease could stand loses it, as for the keep-alive. A
	/// refresh failing otherwise is returned as is, without marking the lock lost.
	///
	/// Each refresh is given as long as the lease could still stand, which a newer confirmation
	/// (the keep-alive's) extends, and the wait ends early once a confirmation makes the lease
	/// confirmed or the lock is lost. Concurrent calls share one confirmation: the others wait
	/// for its outcome rather than each asking the server.
	///
	/// An operation that holds the lock across an await calls this right before each write it
	/// sends after that await, so it never writes under a lease another client may hold. A
	/// request sent while the lease is confirmed normally reaches the server inside it: the
	/// confirmation is at most [`LOCK_LOSS_BUDGET`] old against a [`LOCK_SERVER_TTL`] lease, or,
	/// right after the server answered this call's refresh, as old as that round trip.
	pub(crate) async fn confirm(&self) -> Result<(), Error> {
		let lease = &*self.lease;
		let url = lock_url();
		self.confirm_via(|| {
			let socket_wait = lease.refresh_socket_wait();
			send_refresh(
				&lease.client,
				&url,
				lease.uuid,
				&lease.resource,
				socket_wait,
			)
		})
		.await
	}

	/// [`Self::confirm`] with the refresh round-trip `refresh`, so it can be scripted in tests.
	async fn confirm_via<Fut>(&self, refresh: impl FnMut() -> Fut) -> Result<(), Error>
	where
		Fut: Future<Output = Result<bool, Error>>,
	{
		let lease = &*self.lease;
		if let Some(settled) = lease.settled() {
			return settled;
		}
		let finished = lease.confirmations.load(Ordering::SeqCst);
		let mut last_failure = lease.confirming.lock().await;
		// A confirmation that finished while this one waited answers for it too.
		if let Some(settled) = lease.settled() {
			return settled;
		}
		if lease.confirmations.load(Ordering::SeqCst) != finished
			&& let Some(failure) = &*last_failure
		{
			return Err(Error::unshared(Arc::clone(failure)));
		}
		let outcome = lease.ask(refresh).await;
		lease.confirmations.fetch_add(1, Ordering::SeqCst);
		match outcome {
			Err(error) if error.kind() != ErrorKind::LockLost => {
				let error = Arc::new(error);
				*last_failure = Some(Arc::clone(&error));
				Err(Error::unshared(error))
			}
			outcome => {
				*last_failure = None;
				outcome
			}
		}
	}

	/// Resolves once the server-side lease is lost; resolves immediately if it already is.
	/// Pends indefinitely while the lock stays held, so callers should race it against their
	/// work. An unconfirmed lock (see [`Self::is_valid`]) is not lost yet.
	pub async fn wait_for_loss(&self) {
		let mut receiver = self.lease.valid.subscribe();
		// The sender is a field of `self`, so it cannot close while borrowed
		// here; a closed channel would mean the lock is gone anyway.
		let _ = receiver.wait_for(|valid| !*valid).await;
	}

	/// Watches where the release of this lock's lease stands: [`LeaseRelease::Held`] while a
	/// handle of it is held, then [`LeaseRelease::Sent`] once the last one is dropped, and
	/// [`LeaseRelease::Settled`] once the server answered that release or it was given up on.
	#[cfg(any(test, feature = "sync-engine"))]
	pub(crate) fn release_watch(&self) -> tokio::sync::watch::Receiver<LeaseRelease> {
		self.lease.release.subscribe()
	}
}

impl SharedLease {
	/// The lease, registered on its client's [`LockBoard`] as held until it is dropped.
	fn hold(self) -> Arc<Self> {
		let lease = Arc::new(self);
		lease.client.lock_board.hold(&lease);
		lease
	}

	fn is_lost(&self) -> bool {
		!*self.valid.borrow()
	}

	/// How long a refresh of the lease sent now waits for the socket's answer before it goes
	/// over HTTP as well (see [`refresh_socket_wait`]).
	fn refresh_socket_wait(&self) -> Duration {
		refresh_socket_wait(self.age(), self.terms().loss_budget())
	}

	fn age(&self) -> Duration {
		self.confirmed.borrow().age()
	}

	/// The timings the lease is kept under, as its client's socket last tightened them.
	fn terms(&self) -> LeaseTerms {
		self.client.lease_terms.current()
	}

	/// How long the lease stands after its last confirmation, by its [`Self::terms`].
	fn ttl(&self) -> Duration {
		self.terms().ttl()
	}

	/// Marks the lease lost, and sends a release for it in case the server still holds it after
	/// all (a refresh answered too late, a suspend the clocks overstate): the release only frees a
	/// lease this lock's uuid holds, so it never touches another client's.
	fn mark_lost(&self) {
		if self.valid.send_replace(false) {
			tracing::warn!(
				"Lost lock '{}', releasing it in case the server still holds it",
				self.resource,
			);
			self.spawn_release(None);
		}
	}

	fn lost_error(&self) -> Error {
		LockLostError {
			// the error outlives the lock
			resource: self.resource.clone(),
		}
		.into()
	}

	/// What a confirmation is answered with without asking the server: lost, confirmed recently
	/// enough with no suspicion raised since, or lapsed, which loses it. `None` while it is
	/// unconfirmed and could still stand.
	fn settled(&self) -> Option<Result<(), Error>> {
		if self.is_lost() {
			return Some(Err(self.lost_error()));
		}
		let (age, terms) = (self.age(), self.terms());
		if age < terms.loss_budget() && !self.suspicion.is_raised() {
			return Some(Ok(()));
		}
		// Past the lease, a confirmation could not be trusted (see `ask`): it has lapsed.
		if age >= terms.ttl() {
			self.mark_lost();
			return Some(Err(self.lost_error()));
		}
		None
	}

	/// Asks the server whether it still holds the lease, with the refresh round-trip `refresh`,
	/// until the lease is confirmed or lost (see [`ResourceLock::confirm`]). Only the server's
	/// refusal, or the lease's age, loses it: a refresh that is not answered in time is cut off
	/// once the lease could have lapsed, judged by the newest confirmation, the keep-alive's
	/// included.
	async fn ask<Fut>(&self, mut refresh: impl FnMut() -> Fut) -> Result<(), Error>
	where
		Fut: Future<Output = Result<bool, Error>>,
	{
		let mut lost = self.valid.subscribe();
		let mut confirmations = self.confirmed.subscribe();
		loop {
			if let Some(settled) = self.settled() {
				return settled;
			}
			let sent = Confirmed::now();
			let mark = self.suspicion.mark();
			let request = refresh();
			let mut request = pin!(request);
			let answer = loop {
				let seen = *confirmations.borrow_and_update();
				let terms = self.terms();
				// the lease could stand this long, by the newest confirmation and the terms
				let remaining = terms.ttl().saturating_sub(seen.age());
				tokio::select! {
					answer = timeout(remaining, request.as_mut()) => break answer,
					() = lost.wait_for(|valid| !*valid).map(drop) => return Err(self.lost_error()),
					() = confirmations.wait_for(|newest| newest.is_newer_than(&seen)).map(drop) => {
						if let Some(settled) = self.settled() {
							return settled;
						}
					}
					// a shorter lease announced meanwhile cuts the request off sooner
					() = self.client.lease_terms.changed_from(terms) => {}
				}
			};
			match answer {
				// Only an answer received inside the lease, for a lock not lost meanwhile, is
				// trusted: an older server confirms any refresh, also one for a lease that lapsed
				// and was handed to another client.
				Ok(Ok(true)) if !self.is_lost() && self.age() < self.ttl() => {
					// Before the confirmation, which wakes whoever waits for it.
					self.suspicion.answered(mark);
					record_confirmation(&self.confirmed, sent);
					// A suspicion raised while it was on its way is asked about again.
					if !self.suspicion.is_raised() {
						return Ok(());
					}
				}
				Ok(Ok(false)) => {
					self.mark_lost();
					return Err(self.lost_error());
				}
				// Failed in transport: the server may still hold the lease, so it is asked again
				// after a pause, unless a confirmation or the loss arrives first.
				// So does an answer cut short on its way, which the request's stack does not
				// send a Refresh again for.
				Ok(Err(error))
					if error.kind().reached_no_server() || error.kind() == ErrorKind::Response =>
				{
					let seen = *confirmations.borrow_and_update();
					tokio::select! {
						() = sleep(LOCK_RETRY_INTERVAL) => {}
						() = lost.wait_for(|valid| !*valid).map(drop) => {}
						() = confirmations.wait_for(|newest| newest.is_newer_than(&seen)).map(drop) => {}
					}
				}
				Ok(Err(error)) => return Err(error),
				// Answered after the loss or past the lease, or unanswered while the lease could
				// stand: the next look at the lease settles it.
				Ok(Ok(true)) | Err(_) => {}
			}
		}
	}

	// The release is attempted even for a lock marked lost: if the loss was a false positive
	// (the server still holds our lease), releasing frees the resource for everyone immediately
	// instead of stalling it out to the TTL, and if the lease is truly gone the Release is a
	// harmless no-op keyed to our uuid.
	#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
	fn spawn_release(&self, settles: Option<SettlesRelease>) {
		// Prefer the ambient runtime: it is alive by definition, while the captured handle's
		// runtime may have shut down since acquisition (spawning there would silently cancel
		// the release).
		let handle = tokio::runtime::Handle::try_current()
			.ok()
			.or_else(|| self.handle.clone());
		let owed = self.owed_release(settles);
		match handle {
			// Spawning on a handle whose runtime has shut down does not panic: the task is
			// cancelled without being polled, and `owed` sends the release from its own thread.
			Some(handle) => drop(handle.spawn(owed.send())),
			// dropped unsent, `owed` sends the release from its own thread
			None => drop(owed),
		}
	}

	#[cfg(all(target_family = "wasm", target_os = "unknown"))]
	fn spawn_release(&self, settles: Option<SettlesRelease>) {
		let owed = self.owed_release(settles);
		// `runtime::spawn_local` (unlike raw `wasm_bindgen_futures::spawn_local`) holds the
		// spawning SDK worker open until the future completes, so a worker whose other tasks
		// finish cannot close mid-request and silently skip the release. On the main thread it
		// degrades to a plain `spawn_local`.
		crate::runtime::spawn_local(owed.send());
	}

	/// The release of this lease, counted in the client's [`PendingReleases`] from now until it
	/// is answered or given up on (see [`release`]). It reads the lease's confirmations as they
	/// come, so a refresh the keep-alive records after the drop still extends the retries. It
	/// settles `settles`, if any, once it is answered or given up on.
	fn owed_release(&self, settles: Option<SettlesRelease>) -> OwedRelease {
		let owed = OwedRelease::new(
			Arc::clone(&self.client),
			lock_url().into(),
			self.uuid,
			self.resource.as_str().into(),
			LeaseConfirmed::Watched(self.confirmed.clone()),
			// refcount bump
			self.record.clone(),
		);
		match settles {
			Some(settles) => owed.settling(settles),
			None => owed,
		}
	}
}

impl Drop for SharedLease {
	// async drop is not supported in Rust, so the release is spawned
	fn drop(&mut self) {
		self.client.lock_board.let_go(self.uuid);
		self.release.send_replace(LeaseRelease::Sent);
		// a second handle on the state, for the release to settle
		self.spawn_release(Some(SettlesRelease(self.release.clone())));
	}
}

/// One round trip of the lock operation `payload` over the client's socket or, failing that, to
/// `url` (see [`route_lock_op`]), waiting at most `socket_wait` for the socket's answer.
async fn send_lock_request(
	client: &AuthClient,
	url: &str,
	payload: &LockPayload,
	socket_wait: Duration,
) -> Result<Response<'static>, Error> {
	route_lock_op(
		client,
		payload,
		Some(socket_wait),
		|| api::v3::user::lock::post(client, url, payload),
		// A Refresh or a Release that runs late changes no lease of another holder: a Refresh
		// never grants one, and a Release frees only the lease of its uuid.
		|| {},
	)
	.await
}

/// The serialized lock operation `kind` for the lock `uuid` on `resource`.
fn lock_payload(kind: LockType, uuid: Uuid, resource: &str) -> Result<LockPayload, Error> {
	Ok(LockPayload::new(&Request {
		uuid,
		r#type: kind,
		resource: Cow::Borrowed(resource),
	})?)
}

/// One Refresh round-trip for the lock `uuid` on `resource`, over the client's socket, waited on
/// for at most `socket_wait` (see [`refresh_socket_wait`]), or sent to `url`: the server's
/// `refreshed` flag.
async fn send_refresh(
	client: &AuthClient,
	url: &str,
	uuid: Uuid,
	resource: &str,
	socket_wait: Duration,
) -> Result<bool, Error> {
	let result = match lock_payload(LockType::Refresh, uuid, resource) {
		Ok(payload) => send_lock_request(client, url, &payload, socket_wait)
			.await
			.map(|r| r.refreshed),
		Err(e) => Err(e),
	};
	match &result {
		Ok(true) => debug!("Refreshed lock: {resource}"),
		Ok(false) => tracing::warn!("Server refused to refresh lock: {resource}"),
		Err(e) => tracing::warn!("Failed to refresh lock {resource}: {e}"),
	}
	result
}

/// The least a refresh waits for the socket's answer.
const REFRESH_SOCKET_MIN_WAIT: Duration = Duration::from_secs(1);

/// How long a refresh of a lease confirmed `age` ago, relied on while its confirmation is younger
/// than `loss_budget`, waits for the socket's answer before it goes over HTTP as well: half the
/// time the lease is still relied on, so that HTTP can confirm it before it stops being, and at
/// least [`REFRESH_SOCKET_MIN_WAIT`] once it is not relied on any more. The connection waits for
/// the ack longer than that, and a socket that stopped answering is noticed after two acks that
/// did not come; until then each refresh waits on it only this long.
fn refresh_socket_wait(age: Duration, loss_budget: Duration) -> Duration {
	(loss_budget.saturating_sub(age) / 2).max(REFRESH_SOCKET_MIN_WAIT)
}

/// Releases the lock `uuid` on `resource`, over the client's socket or sent to `url`, retrying a
/// release that fails in transport while the lease could still stand (see [`release_loop`]).
/// `lease_age` is the time since the server last confirmed the lease.
///
/// The server only releases a lease `uuid` holds, and every lease is acquired under a uuid of its
/// own, so this can never free a later lease of the same client, however late it arrives. Each
/// attempt goes over whichever transport the client has then: a socket that came up during the
/// retries carries the next one, and the connection the lease's other operations went over
/// carries it while it still carries lock operations (see [`route`]).
async fn release(
	client: &AuthClient,
	url: &str,
	uuid: Uuid,
	resource: &str,
	lease_age: impl Fn() -> Duration,
) {
	let payload = match lock_payload(LockType::Release, uuid, resource) {
		Ok(payload) => payload,
		Err(e) => {
			tracing::warn!("Failed to release lock {resource}: {e}");
			return;
		}
	};
	release_loop(
		|| async {
			send_lock_request(client, url, &payload, RELEASE_SOCKET_WAIT)
				.await
				.map(|response| response.released)
		},
		lease_age,
		resource,
	)
	.await;
}

/// The first pause before a failed release is sent again; each further one doubles, up to
/// [`RELEASE_RETRY_MAX`].
const RELEASE_RETRY_FIRST: Duration = Duration::from_millis(250);
/// The longest pause between two attempts of a release.
const RELEASE_RETRY_MAX: Duration = Duration::from_secs(4);
/// How long a release waits for the socket's answer before it goes over HTTP as well: well within
/// the time a shutdown waits for releases (`LOCK_RELEASE_SETTLE_BOUND`, and the CLI's), so that a
/// socket that stopped answering does not keep the release from reaching the server before the
/// process exits.
const RELEASE_SOCKET_WAIT: Duration = Duration::from_secs(2);

/// Sends a release with `send` (one round trip, resolving to the server's `released` flag)
/// until the server answers it.
///
/// A release failing in transport ([`ErrorKind::reached_no_server`]: no response, an unverified certificate, a timeout, an HTTP
/// error status once the retry layer gave up on it) leaves the lease on the server, refusing
/// every other client on the account until it expires, so it is sent again after a pause
/// growing from [`RELEASE_RETRY_FIRST`] to [`RELEASE_RETRY_MAX`]. Only while the lease could
/// stand: `lease_age` is the time since the server last confirmed it, and once it reaches
/// [`LOCK_SERVER_TTL`] the server has expired the lease on its own, so no retry starts and one
/// in flight is cut off. The first attempt is sent whatever the age, as a lock taken for lost
/// releases its lease in case the clocks overstate the age.
///
/// An answer ends it, `released: false` included (the lease was not held, or not by this
/// uuid), as does any other error: sending it again would be answered the same.
///
/// Generic over the round trip so the schedule is unit-testable on a paused clock.
async fn release_loop<F, Fut>(mut send: F, lease_age: impl Fn() -> Duration, resource: &str)
where
	F: FnMut() -> Fut,
	Fut: Future<Output = Result<bool, Error>>,
{
	let mut pause = RELEASE_RETRY_FIRST;
	let mut answer = send().await;
	loop {
		match answer {
			Ok(true) => {
				debug!("Released lock {resource}");
				return;
			}
			Ok(false) => {
				tracing::warn!("Server held no lease to release for lock {resource}");
				return;
			}
			Err(e) if e.kind().reached_no_server() => {
				// a retry starting past the lease would find it expired
				if LOCK_SERVER_TTL.saturating_sub(lease_age()) <= pause {
					tracing::warn!(
						"Failed to release lock {resource}, the server expires its lease on its own: {e}"
					);
					return;
				}
				tracing::warn!("Failed to release lock {resource}, retrying in {pause:?}: {e}");
			}
			Err(e) => {
				tracing::warn!("Failed to release lock {resource}: {e}");
				return;
			}
		}
		sleep(pause).await;
		pause = min(pause * 2, RELEASE_RETRY_MAX);
		let remaining = LOCK_SERVER_TTL.saturating_sub(lease_age());
		answer = match timeout(remaining, send()).await {
			Ok(answer) => answer,
			Err(_) => {
				tracing::warn!(
					"Release of lock {resource} unanswered within its lease, the server expires it on its own"
				);
				return;
			}
		};
	}
}

/// How often a held lock is refreshed under a [`LOCK_SERVER_TTL`] lease ([`LeaseTerms`] shortens
/// it for a shorter one).
const LOCK_REFRESH_INTERVAL: time::Duration = time::Duration::from_secs(15);
/// Server-side lease for a held lock: the server auto-releases a lock 60s after the last
/// acquire/refresh it processed. Measured against the live API: another client got a resource
/// 60s after the holder's acquire, and 90s after an acquire refreshed at 30s. A held lock is kept
/// under a shorter lease once the server announces one ([`LeaseTerms`]); releases are retried for
/// this long all the same, as a late release frees nothing but its own lease.
const LOCK_SERVER_TTL: time::Duration = time::Duration::from_secs(60);
/// How old the last server-confirmed refresh of a held lock may be for the lock to be relied on
/// without asking the server again ([`ResourceLock::is_valid`]). The margin below
/// [`LOCK_SERVER_TTL`] absorbs the send-to-server-processing skew and the time a write takes to
/// reach the server. [`LeaseTerms`] keeps the same share of a shorter lease.
const LOCK_LOSS_BUDGET: time::Duration = time::Duration::from_secs(25);
/// Delay between retries of a failed refresh.
const LOCK_RETRY_INTERVAL: time::Duration = time::Duration::from_secs(1);
/// The longest the keep-alive sleeps before looking at the lease's age again. Its timers run on
/// the monotonic clock, which stops during a system suspend: waking up this often, it sees a
/// suspend through the wall clock in the age and refreshes right away instead of when its
/// timer runs out.
const LOCK_CLOCK_TICK: time::Duration = time::Duration::from_secs(1);

/// Sleeps until the next refresh is due, by the age of the lease's last confirmation and the
/// `terms`' interval, in steps of at most [`LOCK_CLOCK_TICK`], or until a suspicion is raised,
/// which makes it due at once. `false` once the lock is lost meanwhile.
async fn until_refresh_due(
	confirmed: &tokio::sync::watch::Sender<Confirmed>,
	valid: &tokio::sync::watch::Sender<bool>,
	suspicion: &Suspicion,
	terms: &LeaseTermsSlot,
) -> bool {
	// Subscribed before the first look, so a suspicion raised after it ends the sleep.
	let mut suspicions = suspicion.0.subscribe();
	loop {
		if !*valid.borrow() {
			return false;
		}
		if suspicion.is_raised() {
			return true;
		}
		let delay = terms
			.current()
			.refresh_delay_after(confirmed.borrow().age());
		if delay.is_zero() {
			return true;
		}
		tokio::select! {
			() = sleep(delay.min(LOCK_CLOCK_TICK)) => {}
			// The sender is borrowed for this call, so the channel cannot close meanwhile.
			_ = suspicions.changed() => {}
		}
	}
}

/// Why a [`refresh_loop`] ended.
#[derive(Debug, PartialEq, Eq)]
enum LoopExit {
	/// Every strong reference to the lock was dropped; Drop handles the release.
	Dropped,
	/// The server refused a refresh, none was confirmed within [`LOCK_SERVER_TTL`], or the lock
	/// was marked lost otherwise ([`ResourceLock::confirm`]) — the server-side lease can no
	/// longer be trusted.
	Lost,
}

/// Drives the refresh schedule for one held lock until it is dropped or lost, recording every
/// confirmation in `confirmed`. `valid` is the lock's loss flag: once it is cleared, by the loop
/// or by anyone else, the loop sends no further refresh and ends. A suspicion raised on
/// `suspicion` makes a refresh due at once, and a confirmed one answers the suspicions raised
/// before its send.
///
/// The schedule and the lease's length are read from `terms`, so a server announcing a shorter
/// lease shortens them for a lock already held, a refresh in flight included.
///
/// `refresh` builds the future for a single Refresh round-trip (resolving to the
/// server's `refreshed` flag), or returns `None` once the lock has been dropped.
/// Generic over the refresh action so the schedule is unit-testable against a scripted
/// server on a paused clock.
///
/// The lock is only declared lost on the server's word, or once no refresh was confirmed for
/// the lease's length ([`LOCK_SERVER_TTL`] by default), when the lease has lapsed whatever the
/// server would answer. Before that, failing refreshes are retried: an unconfirmed lock stops being relied on through
/// [`ResourceLock::is_valid`] and is confirmed again once a refresh gets through, so a network
/// blip or a short system suspend does not cost the lock.
async fn refresh_loop<F, Fut>(
	mut refresh: F,
	confirmed: &tokio::sync::watch::Sender<Confirmed>,
	valid: &tokio::sync::watch::Sender<bool>,
	suspicion: &Suspicion,
	terms: &LeaseTermsSlot,
) -> LoopExit
where
	F: FnMut() -> Option<Fut>,
	Fut: Future<Output = Result<bool, Error>>,
{
	// Confirmations are timed from when the request was SENT: the server's lease clock restarts
	// when it processes a request, never earlier than its send, so the age only ever
	// overestimates the lease's.
	loop {
		if !until_refresh_due(confirmed, valid, suspicion, terms).await {
			return LoopExit::Lost;
		}
		let age = confirmed.borrow().age();
		if terms.current().ttl() <= age {
			return LoopExit::Lost;
		}
		let Some(fut) = refresh() else {
			return LoopExit::Dropped;
		};
		let sent = Confirmed::now();
		let mark = suspicion.mark();
		let mut fut = pin!(fut);
		let answer = loop {
			let seen = terms.current();
			// the lease could stand this long, by the terms as they are now
			let remaining = seen.ttl().saturating_sub(confirmed.borrow().age());
			tokio::select! {
				answer = timeout(remaining, fut.as_mut()) => break answer,
				// a shorter lease announced meanwhile cuts the refresh off sooner
				() = terms.changed_from(seen) => {}
			}
		};
		match answer {
			// Only an answer received inside the lease, for a lock not marked lost meanwhile, is
			// trusted: an older server confirms any refresh, also one for a lease that lapsed and
			// was handed to another client.
			Ok(Ok(true)) if *valid.borrow() && confirmed.borrow().age() < terms.current().ttl() => {
				// Before the confirmation, which wakes whoever waits for it.
				suspicion.answered(mark);
				record_confirmation(confirmed, sent);
			}
			// Refused (the server no longer recognizes the lock), answered too late, or lost
			// meanwhile.
			Ok(Ok(_)) => return LoopExit::Lost,
			// Transport error: outcome unknown, retry while the lease may still stand.
			Ok(Err(_)) => sleep(LOCK_RETRY_INTERVAL).await,
			// The attempt outlived the lease; the next iteration declares loss.
			Err(_) => {}
		}
	}
}

async fn run_keep_alive(
	weak: Weak<SharedLease>,
	confirmed: tokio::sync::watch::Sender<Confirmed>,
	valid: tokio::sync::watch::Sender<bool>,
	suspicion: Suspicion,
	terms: LeaseTermsSlot,
) {
	let refresh = || {
		let lease = weak.upgrade()?;
		Some(async move {
			let socket_wait = lease.refresh_socket_wait();
			send_refresh(
				&lease.client,
				&lock_url(),
				lease.uuid,
				&lease.resource,
				socket_wait,
			)
			.await
		})
	};
	if refresh_loop(refresh, &confirmed, &valid, &suspicion, &terms).await == LoopExit::Lost
		&& let Some(lease) = weak.upgrade()
	{
		lease.mark_lost();
	}
}

#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
fn keep_lock_alive(lease: &Arc<SharedLease>) {
	// second handles on the lease's channels, not copies of them
	let refresh = run_keep_alive(
		Arc::downgrade(lease),
		lease.confirmed.clone(),
		lease.valid.clone(),
		lease.suspicion.clone(),
		lease.client.lease_terms.clone(),
	);
	// Same no-ambient-runtime hazard as the release: spawn on the runtime the lock was acquired
	// on. The ambient fallback is unreachable through `acquire_lock` (reqwest already
	// requires a tokio context there) but keeps behavior identical when no handle was
	// captured.
	match &lease.handle {
		Some(handle) => handle.spawn(refresh),
		None => tokio::spawn(refresh),
	};
}

#[cfg(all(target_family = "wasm", target_os = "unknown"))]
fn keep_lock_alive(lease: &Arc<SharedLease>) {
	// `runtime::spawn_local` pins the spawning SDK worker open for the life of the refresh
	// loop (it exits when the lock drops or is lost), so the worker cannot close
	// under a held lock and silently stop refreshing it — the server would expire the lock
	// while the client still believes it holds it.
	// second handles on the lease's channels, not copies of them
	crate::runtime::spawn_local(run_keep_alive(
		Arc::downgrade(lease),
		lease.confirmed.clone(),
		lease.valid.clone(),
		lease.suspicion.clone(),
		lease.client.lease_terms.clone(),
	));
}

/// Send one Acquire for `uuid` and return the server's answer — from a task of its own, so a caller
/// that stops waiting (a `select!` that moved on, a dropped future) does not cut the request short.
/// A request cut short can still be granted server-side, and a lease nobody knows of holds the
/// resource for every client until it expires. Whoever sees the answer decides what happens to it:
/// the caller, if it is still waiting, and otherwise the task, which releases what was granted or
/// what an attempt whose answer was lost may have been granted ([`LostAnswers`]). Those attempts
/// are also noted in `acquisition`, the acquisition's own, for the caller.
/// Only the task can do that safely — a release sent the moment the caller gave up can reach the
/// server before the grant does, and then releases nothing. The task counts in the client's
/// [`PendingReleases`] until it handed the answer over or released the grant, so a process that
/// exits after its caller gave up still waits for that release. A task cancelled before either
/// sends the release from a thread of its own (see [`OwedRelease`]), as the request may have been
/// granted; a release of a lease `uuid` does not hold is a no-op. That release is best-effort: it
/// can reach the server before the Acquire still on its way, release nothing, and leave the grant
/// to hold the resource until its lease runs out.
async fn request_acquire(
	client: Arc<AuthClient>,
	url: Arc<str>,
	payload: LockPayload,
	uuid: Uuid,
	resource: Arc<str>,
	record: Option<Arc<LockRecord>>,
	acquisition: Arc<LostAnswers>,
) -> Result<bool, Error> {
	let (answer, answered) = tokio::sync::oneshot::channel();
	// a lease granted to this request runs from no earlier than its send, which comes after this
	let sent = Confirmed::now();
	// Counted for its whole round trip: a grant can still arrive for a caller that is gone.
	let owed = OwedRelease::new(
		Arc::clone(&client),
		Arc::clone(&url),
		uuid,
		resource,
		LeaseConfirmed::Sent(sent),
		record,
	);
	// this request's attempts only, so the task knows whether one of them may have been granted
	let lost = Arc::new(LostAnswers::default());
	// Detached, not cancelled: the task must outlive a caller that stopped waiting.
	drop(crate::runtime::spawn_task_maybe_send(async move {
		let acquired = route_lock_op(
			&client,
			&payload,
			// An acquire left unknown is owed a release: it waits as long as the connection does.
			None,
			|| {
				// a second handle on this request's, for the hook every attempt reports to
				let lost = Arc::clone(&lost);
				send_acquire(&client, &url, &payload, move |error: &Error| {
					lost.note(error)
				})
			},
			// The socket may have granted it, and an Acquire that runs late can still: the HTTP
			// attempt that follows is refused then, and a release is owed for it all the same.
			|| lost.record(Confirmed::now()),
		)
		.await
		.map(|response| response.acquired);
		let lost_at = lost.latest();
		if let Some(at) = lost_at {
			acquisition.record(at);
		}
		match (answer.send(acquired), lost_at) {
			(Err(Ok(true)), _) => owed.send().await,
			// Nobody waits for the answer, and an attempt may have been granted with its answer
			// lost: the caller cannot release it any more.
			(Err(Ok(false) | Err(_)), Some(at)) => owed.lost_at(at).send().await,
			// the caller took the answer, a grant with it, or nothing was granted
			(Ok(()), _) | (Err(Ok(false) | Err(_)), None) => owed.settle(),
		}
	}));
	answered.await.unwrap_or_else(|_| {
		Err(Error::custom(
			ErrorKind::Internal,
			"the lock request's task ended without an answer",
		))
	})
}

fn fibonacci_iter(max_retry_time: Duration) -> impl Iterator<Item = Duration> {
	std::iter::successors(
		Some((
			max_retry_time,
			Duration::from_secs(0),
			Duration::from_millis(250),
		)),
		|&(max, a, b)| Some((max, b, min(max, a + b))),
	)
	.map(|(_, a, _)| a)
}

/// How many failed requests in a row [`acquire_loop`] waits out once the server has answered
/// one of its polls. Each is followed by that attempt's sleep, so the outage this rides out
/// grows with the schedule: about a second right after the first answer, up to three times
/// `max_sleep_time` late in a long wait. A count rather than a time budget like
/// [`LOCK_LOSS_BUDGET`]: no lease is at stake while waiting, and a device that went offline
/// mid-wait still gets its error after a few polls instead of after the whole schedule.
const ACQUIRE_TRANSPORT_ERROR_LIMIT: usize = 3;

/// When the latest of a lock request's Acquire attempts that the server may have granted with its
/// answer lost failed (see [`may_have_been_granted`]): a lease nobody knows of, which holds the
/// resource for every client until it runs out unless it is released. Each attempt of a request
/// reports its failure here, whether the retry layer sends the request again or gives up on it:
/// the error the request returns is only its last attempt's, and a connect that failed after a
/// first attempt was written hides that attempt.
///
/// The time an attempt failed, not when it was sent, as it bounds how long a lease granted to
/// it could still stand: the server processes a request between its send and the failure, short
/// of one still on its way when its connection died.
///
/// A later refusal does not clear it. A server that grants an Acquire repeated with the holder's
/// own uuid again, as the lock protocol describes, refuses one only once the lost grant is gone;
/// but [`acquire_loop`] also allows for a server that refuses the repeat, and there the polls
/// after a lost grant are refused until its lease runs out. A release that finds nothing to free
/// costs one request.
#[derive(Debug)]
struct LostAnswers(tokio::sync::watch::Sender<Option<Confirmed>>);

impl Default for LostAnswers {
	fn default() -> Self {
		Self(tokio::sync::watch::Sender::new(None))
	}
}

impl LostAnswers {
	/// Notes an attempt that failed with `error` now, if it may have been granted.
	fn note(&self, error: &Error) {
		if may_have_been_granted(error) {
			self.record(Confirmed::now());
		}
	}

	/// Notes an attempt that may have been granted and failed `at`, unless a later one is noted.
	fn record(&self, at: Confirmed) {
		self.0.send_if_modified(|latest| {
			let later = latest.is_none_or(|latest| at.is_newer_than(&latest));
			if later {
				*latest = Some(at);
			}
			later
		});
	}

	/// When the latest attempt that may have been granted failed.
	fn latest(&self) -> Option<Confirmed> {
		*self.0.borrow()
	}

	/// [`Self::latest`], if a lease granted to it could still stand, and forgets it.
	fn take_standing(&self) -> Option<Confirmed> {
		self.0
			.send_replace(None)
			.filter(|at| at.age() < LOCK_SERVER_TTL)
	}
}

/// An acquisition of `uuid` on `resource` in progress, which owes a release while one of its polls
/// may have been granted with its answer lost ([`LostAnswers`]). Settled by [`Self::granted`] or
/// [`Self::failed`]; dropped before either, as when the caller stops waiting for
/// [`Client::acquire_lock`], it sends that release from a thread of its own (see
/// [`OwedRelease`]).
struct Acquisition {
	client: Arc<AuthClient>,
	url: Arc<str>,
	uuid: Uuid,
	resource: Arc<str>,
	record: Option<Arc<LockRecord>>,
	lost: Arc<LostAnswers>,
}

impl Acquisition {
	/// The release owed for a poll that may have been granted unseen, if its lease could still
	/// stand. It counts in the client's [`PendingReleases`] and keeps the lock owed until it is
	/// answered or given up on.
	fn owed_release(&self) -> Option<OwedRelease> {
		let at = self.lost.take_standing()?;
		Some(OwedRelease::new(
			Arc::clone(&self.client),
			Arc::clone(&self.url),
			self.uuid,
			Arc::clone(&self.resource),
			LeaseConfirmed::Sent(at),
			// refcount bump: the release keeps the lock owed
			self.record.clone(),
		))
	}

	/// A poll got the lock: the lease `uuid` holds now is the caller's, and must not be released.
	fn granted(self) {
		self.lost.0.send_replace(None);
	}

	/// The error the acquisition fails with, once the release owed for a poll that may have been
	/// granted unseen is on its way. It goes out from a task of its own, like each poll's request
	/// (see [`request_acquire`]), so an offline caller still gets its error at once.
	fn failed(self, error: Error) -> Error {
		if let Some(owed) = self.owed_release() {
			tracing::warn!(
				"Releasing lock {} in case a poll whose answer was lost got it: {error}",
				self.resource
			);
			drop(crate::runtime::spawn_task_maybe_send(owed.send()));
		}
		error
	}
}

impl Drop for Acquisition {
	fn drop(&mut self) {
		if let Some(owed) = self.owed_release() {
			tracing::warn!(
				"Releasing lock {} in case a poll whose answer was lost got it, as its acquisition was cancelled",
				self.resource
			);
			// sends the release from a thread of its own
			drop(owed);
		}
	}
}

/// Whether the Acquire attempt that failed with `error` may have been granted: the server may have
/// processed it, and only its answer was lost. That is an attempt that failed in transport after
/// it may have been sent (anything [`ErrorKind::Reqwest`] but a failure to set up the connection,
/// [`failed_before_sending`]), an answer that could not be read ([`ErrorKind::Response`]), and an
/// `internal_error` answer. An unverified certificate ([`ErrorKind::TlsVerification`]) means
/// nothing was sent, and every other server refusal is an answer that granted nothing.
fn may_have_been_granted(error: &Error) -> bool {
	match error.kind() {
		ErrorKind::Reqwest => !error
			.downcast_ref::<reqwest::Error>()
			.is_some_and(failed_before_sending),
		ErrorKind::Response => true,
		_ => error.server_code().as_deref() == Some("internal_error"),
	}
}

/// Polls for the lock until a poll gets it, with `attempts` scheduled polls at most: the first at
/// once, and each later one once the pause after the one before ran out. Returns the send time of
/// the granting poll, or [`ErrorKind::RetryFailed`] once the pause after the last scheduled poll
/// ran out too.
///
/// While the client's connection does not deliver the lock announcements, the pauses follow
/// [`fibonacci_iter`]'s schedule, capped at `max_sleep_time`. While it does, the pause after the
/// n-th scheduled poll is the n-th delay of that schedule or a lock lease, whichever is longer
/// (see [`LockWakes::pause`]): a safety poll once a lease, which is all that catches a release
/// whose announcement was lost. The pause switches between the two as the transport changes. On
/// any connection an announcement that the lock may be free (`wakes`) brings a poll forward, at
/// most one per [`wait::EARLY_POLL_FLOOR`]: that poll uses no attempt, and if it is refused, the
/// pause runs on to its scheduled end. So the attempts count the scheduled polls only, safety polls
/// included, and on an announcing connection a wait ends with [`ErrorKind::RetryFailed`] after about
/// `attempts` leases, or `attempts` times `max_sleep_time` where that is longer.
///
/// `poll` builds the future for a single Acquire round-trip, resolving to the server's
/// `acquired` flag. Generic over it so the schedule is unit-testable against a scripted server
/// on a paused clock.
///
/// A failed request ([`ErrorKind::reached_no_server`]: no response, an unverified certificate, a timeout, or an HTTP error status,
/// 5xx/408/429 only once the retry layer gave up on them) is returned at once while no poll has
/// been answered, so an offline caller fails fast. After an answer, up to
/// [`ACQUIRE_TRANSPORT_ERROR_LIMIT`] of them in a row, early polls included, are waited out like a
/// refusal: a wait that can last hours must not be lost to one network blip. Natively a
/// stalled request can take the whole read timeout (300 s by default) each time. Any other error
/// is returned as is.
async fn acquire_loop<F, Fut>(
	mut poll: F,
	resource: &str,
	max_sleep_time: Duration,
	attempts: usize,
	mut wakes: LockWakes,
) -> Result<Confirmed, Error>
where
	F: FnMut() -> Fut,
	Fut: Future<Output = Result<bool, Error>>,
{
	let mut answered = false;
	let mut transport_errors = 0;
	let mut schedule = (1..=attempts).zip(fibonacci_iter(max_sleep_time));
	let retry_failed = || {
		Error::custom(
			ErrorKind::RetryFailed,
			format!("Failed to acquire lock on resource '{resource}' after {attempts} attempts"),
		)
	};
	let Some((mut attempt, mut delay)) = schedule.next() else {
		return Err(retry_failed());
	};
	let mut next = NextPoll::Scheduled;
	// when the pause after the last scheduled poll began
	let mut paused_at = Instant::now();
	loop {
		wakes.polling();
		// The server's lease clock starts when it processes this request, no
		// earlier than now — the refresh schedule is anchored to the send time.
		let attempt_started = Confirmed::now();
		let early = match next {
			NextPoll::Scheduled => "",
			NextPoll::Early => " (early)",
		};
		match poll().await {
			// A lease that runs from this poll's send, even after an earlier poll the server
			// granted with only the answer lost: a server that grants an Acquire repeated with
			// the holder's own uuid restarts its lease, and one that refuses it grants a fresh
			// lease once that one lapses. Either way the lease starts no earlier than now.
			Ok(true) => return Ok(attempt_started),
			Ok(false) => {
				answered = true;
				transport_errors = 0;
				debug!(
					"Attempt {attempt}/{attempts}{early}: Failed to acquire lock on resource: {resource}. Next scheduled poll {:?} after the last",
					wakes.pause(delay)
				);
			}
			Err(e)
				if answered
					&& e.kind().reached_no_server()
					&& transport_errors < ACQUIRE_TRANSPORT_ERROR_LIMIT =>
			{
				transport_errors += 1;
				tracing::warn!(
					"Attempt {attempt}/{attempts}{early}: lock request for resource {resource} failed, next scheduled poll {:?} after the last: {e}",
					wakes.pause(delay)
				);
			}
			Err(e) => return Err(e),
		}
		if next == NextPoll::Scheduled {
			paused_at = Instant::now();
		}
		next = wakes.next_poll(paused_at, delay, attempt_started.at).await;
		if next == NextPoll::Scheduled {
			(attempt, delay) = schedule.next().ok_or_else(retry_failed)?;
		}
	}
}

/// One Acquire round-trip over HTTP with the serialized request `payload`, sent to `url`. Each
/// attempt that fails is handed to `on_failed_attempt`.
pub(crate) async fn send_acquire(
	client: &AuthClient,
	url: &str,
	payload: &LockPayload,
	on_failed_attempt: impl Fn(&Error) + Clone + MaybeSendSync + 'static,
) -> Result<Response<'static>, Error> {
	client
		.post_raw_bytes_auth_lock_reporting(
			payload,
			url,
			api::v3::user::lock::ENDPOINT.into(),
			on_failed_attempt,
		)
		.await
}

impl Client {
	/// Attempts to acquire a lock on the specified resource.
	/// If the lock is acquired, it returns a [`ResourceLock`] that releases the lock when dropped.
	///
	/// Makes up to `attempts` scheduled polls, pausing after each one that does not get the
	/// lock, and fails with [`ErrorKind::RetryFailed`] once the pause after the last one runs
	/// out. The pauses grow to `max_sleep_time` on a fibonacci schedule. While the client's
	/// socket delivers the server's lock announcements (its server answered the socket's lock
	/// probe with protocol 2 or later), each pause lasts a lock lease (60 s, or the shorter lease
	/// a server announced) instead, or `max_sleep_time` if that is longer, so `attempts` bounds the
	/// wait to about that many leases; and on any connection an announcement that a lease of the
	/// resource ended, or a reconnect, brings a poll forward without using an attempt.
	///
	/// So on such a connection the announcement is what gets a waiter the lock, within a few
	/// round trips of its release, and the poll once a lease is only the safety net. A server that
	/// answers the probe but delivers no announcements, as during an outage of its announcements,
	/// leaves every wait on that safety net: each release is then noticed up to a lease late,
	/// whatever `max_sleep_time` says. That is the tradeoff taken: a contended wait costs a
	/// request a lease, not one per step of the schedule. Once a poll is
	/// refused, the client's socket is kept open for the announcements until the wait ends,
	/// opened for it when no event listener has (the wasm service-worker build has no socket).
	/// An error on the first poll is returned at once; once the server has answered, a few failed requests in a
	/// row (no response, or an HTTP error status) are waited out like refusals. When it fails after a poll whose answer was lost, so that the
	/// server may have granted the lock without anyone knowing, a release of it goes out from a
	/// task of its own, and natively from a thread of its own when the caller stops waiting for it;
	/// [`Self::wait_for_lock_releases`] waits for it.
	#[tracing::instrument(
		name = "acquire_lock",
		skip_all,
		fields(resource = tracing::field::Empty, attempts),
	)]
	pub async fn acquire_lock(
		&self,
		resource: impl Into<String>,
		max_sleep_time: time::Duration,
		attempts: usize,
	) -> Result<Arc<ResourceLock>, Error> {
		let resource = resource.into();
		tracing::Span::current().record("resource", resource.as_str());
		let uuid = Uuid::new_v4();
		let payload = lock_payload(LockType::Acquire, uuid, &resource)?;
		// Shared with each attempt's request task, which can outlive this call (see
		// `request_acquire`).
		let url: Arc<str> = lock_url().into();
		let shared_resource: Arc<str> = resource.as_str().into();
		let client = self.arc_client();
		// Owed from the first Acquire on: a request can be granted after its caller stopped waiting.
		let record = client.lock_listener.record(uuid, &resource);
		let acquisition = Acquisition {
			client: Arc::clone(&client),
			url: Arc::clone(&url),
			uuid,
			resource: Arc::clone(&shared_resource),
			// refcount bump
			record: record.clone(),
			lost: Arc::default(),
		};
		let wakes = LockWakes::for_client(&client, &resource);
		let contended = Notify::new();
		let acquired = while_contended(
			acquire_loop(
				|| {
					noting_refusal(
						&contended,
						request_acquire(
							Arc::clone(&client),
							Arc::clone(&url),
							// refcount bump: every poll resends the same Acquire
							payload.clone(),
							uuid,
							Arc::clone(&shared_resource),
							// refcount bump
							record.clone(),
							// a second handle, for the request task that can outlive this call
							Arc::clone(&acquisition.lost),
						),
					)
				},
				&resource,
				max_sleep_time,
				attempts,
				wakes,
			),
			&contended,
			|| wait_socket(self),
		)
		.await;
		let acquired_at = match acquired {
			Ok(acquired_at) => {
				acquisition.granted();
				acquired_at
			}
			Err(e) => return Err(acquisition.failed(e)),
		};
		let lease = SharedLease {
			uuid,
			client,
			resource,
			valid: tokio::sync::watch::Sender::new(true),
			confirmed: tokio::sync::watch::Sender::new(acquired_at),
			suspicion: Suspicion::default(),
			confirming: tokio::sync::Mutex::new(None),
			confirmations: AtomicU64::new(0),
			#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
			handle: tokio::runtime::Handle::try_current().ok(),
			record,
			release: tokio::sync::watch::Sender::new(LeaseRelease::Held),
		}
		.hold();
		keep_lock_alive(&lease);
		Ok(Arc::new(ResourceLock { lease }))
	}

	/// Waits, for at most `bound`, until the lock requests this client sent from tasks of their
	/// own are answered: the releases of the leases it let go, and acquisitions whose grant would
	/// be released. A shutdown calls this before the process may exit, which would otherwise cut
	/// them off and leave a lease that blocks every other device on the account until it lapses.
	#[cfg(feature = "cache")]
	pub(crate) async fn settle_lock_releases(&self, bound: Duration) {
		if !self.client().pending_lock_releases.settle(bound).await {
			tracing::warn!(
				"lock requests still unanswered after {bound:?}; the server expires their leases on its own"
			);
		}
	}

	/// Reports to `listener` every lock this client may owe a release for: [`LockEventKind::Owed`]
	/// from the send of its first Acquire, and [`LockEventKind::Settled`] once no request of it is
	/// in flight, it is not held, and its releases were answered or given up on. Replaces the
	/// listener set before, which still sees the locks it saw become owed settle.
	///
	/// An app whose process can end without awaiting [`Client::wait_for_lock_releases`] (a page
	/// reload) keeps the locks owed at that point, and passes them to [`Client::release_locks`] when
	/// it starts again: their leases would otherwise keep every client that needs them waiting for
	/// up to a minute. Locks owed before the listener was set are not reported.
	///
	/// `listener` is called on whichever thread the lock's state changes on, and must not block.
	pub fn set_lock_listener(&self, listener: impl Fn(LockEvent) + Send + Sync + 'static) {
		self.client().lock_listener.set(Arc::new(listener));
	}

	/// Releases `locks`, which an earlier run of the app reported owed (see
	/// [`Client::set_lock_listener`]), as a dropped lock is released: the server's answer ends a
	/// release, `released: false` included, and one failing in transport is sent again while the
	/// lease could still stand, judged as if confirmed when this was called. Resolves once each
	/// release was answered or given up on; [`Client::wait_for_lock_releases`] waits for them too,
	/// and the listener reports each lock owed until then.
	///
	/// A lock is never reused, only released: another copy of the app may hold it. Never pass a
	/// lock this client still holds, which this would release under it.
	pub async fn release_locks(&self, locks: impl IntoIterator<Item = LockId>) {
		let client = self.arc_client();
		let url: Arc<str> = lock_url().into();
		// when the earlier run last confirmed them is unknown, but no earlier than now
		let confirmed = Confirmed::now();
		join_all(locks.into_iter().map(|LockId { uuid, resource }| {
			let record = client.lock_listener.record(uuid, &resource);
			OwedRelease::new(
				Arc::clone(&client),
				Arc::clone(&url),
				uuid,
				resource.into(),
				LeaseConfirmed::Sent(confirmed),
				record,
			)
			.send()
		}))
		.await;
	}

	pub async fn acquire_lock_with_default(
		&self,
		resource: impl Into<String>,
	) -> Result<Arc<ResourceLock>, Error> {
		self.acquire_lock(resource, MAX_SLEEP_TIME_DEFAULT, ATTEMPTS_DEFAULT)
			.await
	}
}

/// A held lock whose server-side lease can be lost while it is held: the client's
/// [`ResourceLock`], or a test's fake.
pub(crate) trait Lease: MaybeSendSync {
	/// See [`ResourceLock::confirm`].
	fn confirm(&self) -> impl Future<Output = Result<(), Error>> + MaybeSend;
}

impl Lease for Arc<ResourceLock> {
	fn confirm(&self) -> impl Future<Output = Result<(), Error>> + MaybeSend {
		ResourceLock::confirm(self)
	}
}

/// `None` while the lease of `held` is confirmed; once it is lost, a lock newly taken with
/// `retake`, for the caller to go on under. For a write that must happen whatever became of the
/// held lease: one following a write that already landed (adding a new item to the links and
/// shares it belongs in), or one depending on nothing read under the held lock. Any other
/// failure to confirm or to retake is returned.
pub(crate) async fn confirm_or_retake<L, Fut>(
	held: &L,
	retake: impl FnOnce() -> Fut,
) -> Result<Option<L>, Error>
where
	L: Lease,
	Fut: Future<Output = Result<L, Error>>,
{
	match held.confirm().await {
		Ok(()) => Ok(None),
		Err(error) if error.kind() == ErrorKind::LockLost => {
			tracing::warn!("{error}; taking the lock again to go on");
			retake().await.map(Some)
		}
		Err(error) => Err(error),
	}
}

/// Sends with `send`, under a lease its caller confirmed right before, and waits out a network
/// that is away between sends as a chunk of a transfer does (see [`crate::network`]): after a send
/// that failed with a lost transport ([`is_lost_transport`]) it lets the lease go, so that the
/// account's other devices are not held up while it waits, pauses within the transfer's budget, or
/// waits for the network while the device is offline, then takes a lease anew with `retake`, which
/// confirms what it takes (see [`confirm_or_retake`]), and sends again. So a request that must only
/// go out under the lock is never sent again under a lease that may have lapsed during the pause,
/// which the retry layer, sending it again itself, could not promise.
///
/// The waits count as the current transfer's ([`TransferNet::current_or_new`]): its observer
/// hears of them, and a success of any of its requests starts the budget over.
///
/// Returns the answer with the lease the answered send went out under. A failure to retake ends it
/// with nothing more sent, as does any other failure of `send`, and a transport still lost once the
/// budget is spent.
pub(crate) async fn send_through_an_outage<L, T, SendFut, RetakeFut>(
	lease: L,
	mut send: impl FnMut() -> SendFut,
	mut retake: impl FnMut() -> RetakeFut,
) -> Result<(T, L), Error>
where
	SendFut: Future<Output = Result<T, Error>>,
	RetakeFut: Future<Output = Result<L, Error>>,
{
	let net = TransferNet::current_or_new();
	let _request = net.request();
	let mut clock = OutageClock::default();
	let mut lease = Some(lease);
	loop {
		// The lease to send under: the one held, or one taken again after a wait. Taking it fails
		// in transport as a send does while the network is away, and is waited out the same way;
		// the time it waits behind another holder of the lock is no outage, and charges nothing.
		let held = match lease.take() {
			Some(held) => Ok(held),
			None => retake().await,
		};
		let error = match held {
			Ok(held) => {
				clock.start_attempt(&net);
				match send().await {
					Ok(answer) => {
						net.note_answered();
						return Ok((answer, held));
					}
					// let go during the wait, so the account's other devices are not held up
					Err(error) => error,
				}
			}
			Err(error) => error,
		};
		if !is_lost_transport(&error) {
			return Err(error);
		}
		let Some(pause) = clock.after_failure(&net, error.kind()) else {
			return Err(error);
		};
		tracing::warn!(
			"{error}; sending again under the lock in {:?} (online: {})",
			pause.delay,
			crate::network::is_online(),
		);
		crate::network::wait_out(net.clone(), pause).await;
	}
}

/// Locks for unit tests that never reach a server.
#[cfg(all(test, not(all(target_family = "wasm", target_os = "unknown"))))]
pub(crate) mod test_support;

#[cfg(test)]
mod tests;
