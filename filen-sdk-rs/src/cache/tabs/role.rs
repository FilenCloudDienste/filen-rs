//! What a web cache worker runs: the election, then the owner or the follower, a follower's
//! promotion when it is granted the owner lock, and an owner's demotion when it hands the cache
//! over.

use std::{
	cell::RefCell,
	mem,
	path::{Path, PathBuf},
	sync::Arc,
	time::Duration,
};

use num_traits::ToPrimitive;
use tokio::sync::{mpsc::UnboundedSender, oneshot, watch};
use uuid::Uuid;
use web_sys::js_sys::Date;

use super::{
	PeerId, Scope, WorkerNotice,
	bus::{BroadcastBus, Bus},
	follower::{Carry, FollowerExit, FollowerIo, run_follower},
	lifecycle::PageState,
	lock::{Locks, WebLocks},
	owner::{OwnerExit, OwnerIo, OwnerSplice, run_owner},
	wire::StatusWire,
};
use crate::{
	Error, ErrorKind,
	auth::Client,
	cache::{
		CacheState,
		opfs::{self, CachePool, PausedPool},
		sql::statements::SQL_USER_VERSION,
		state::{SocketCallback, WorkerChannels},
	},
	sync::lock::LOCK_RELEASE_SETTLE_BOUND,
};

/// How long a new owner retries the pool while the previous owner's sync access handles are
/// being released.
const POOL_BUDGET: Duration = Duration::from_secs(10);

/// A web cache worker's inputs, from its spawner.
pub(in crate::cache) struct TabWorker {
	pub(in crate::cache) account: Uuid,
	pub(in crate::cache) path: PathBuf,
	pub(in crate::cache) client: Arc<Client>,
	pub(in crate::cache) channels: WorkerChannels,
	/// Answered once the worker serves its tab: with the socket listener to register as owner,
	/// with `None` as a follower.
	pub(in crate::cache) ack: oneshot::Sender<Result<Option<SocketCallback>, Error>>,
	pub(in crate::cache) notices: UnboundedSender<WorkerNotice>,
	/// The tab's page lifecycle (see `lifecycle`).
	pub(in crate::cache) page: watch::Receiver<PageState>,
}

/// Run a web cache worker until its tab is done with the cache and no other tab needs it.
/// Dropping `exit` tells the tab's slot this worker is done for it: when it exits, or earlier, when
/// it keeps owning the cache for other tabs after its own tab's handles are gone.
///
/// The worker owns or follows, and changes role as the owner lock and the page say: a follower
/// granted the lock owns from then on, and an owner that hands the cache over follows.
pub(in crate::cache) async fn run_tab_worker<D>(worker: TabWorker, exit: D) {
	let TabWorker {
		account,
		path,
		client,
		mut channels,
		ack,
		notices,
		page,
	} = worker;
	let scope = Scope::new(account);
	let peer = PeerId::random();
	let bus = BroadcastBus;
	// Before the election, so a tab without OPFS never follows (see `opfs::preflight`).
	if let Err(e) = opfs::preflight().await {
		return drop(ack.send(Err(e)));
	}
	let locks = match WebLocks::new() {
		Ok(locks) => locks,
		Err(e) => return drop(ack.send(Err(e))),
	};
	let mut held = match locks.try_acquire(scope.lock_name()).await {
		Ok(held) => held,
		Err(e) => return drop(ack.send(Err(e))),
	};
	let mut ack = Some(ack);
	let exit = RefCell::new(Some(exit));
	// Kept across the worker's turns as owner: it is installed once, and paused in between.
	let mut pool = None;
	// Taken before this worker's first frame as a follower, so an owner never mistakes it for a
	// gone one, and held while it lives.
	let mut peer_lock = None;
	let mut carry = Carry::default();
	let mut left_epoch = None;
	loop {
		let guard = match held.take() {
			Some(guard) => guard,
			None => {
				if peer_lock.is_none() {
					match locks.try_acquire(&scope.peer_lock(peer)).await {
						Ok(Some(guard)) => peer_lock = Some(guard),
						Ok(None) => {
							tracing::warn!("another cache worker holds this one's peer lock");
						}
						Err(e) => return fail(ack, &notices, e),
					}
				}
				let ports = bus
					.open(&scope.hello_channel(), true)
					.and_then(|hello| Ok((hello, bus.open(&scope.peer_inbox(peer), true)?)));
				let (hello, inbox) = match ports {
					Ok(ports) => ports,
					Err(e) => return fail(ack, &notices, e),
				};
				if let Some(ack) = ack.take()
					&& ack.send(Ok(None)).is_err()
				{
					return;
				}
				let io = FollowerIo {
					scope: &scope,
					peer,
					user_version: SQL_USER_VERSION,
					bus: &bus,
					locks: &locks,
					hello,
					inbox,
					notices: &notices,
					page: page.clone(),
					left_epoch,
				};
				match run_follower(io, &mut channels, mem::take(&mut carry)).await {
					FollowerExit::Left => return,
					FollowerExit::Promoted {
						guard,
						carry: carried,
					} => {
						carry = carried;
						guard
					}
				}
			}
		};
		let owner = Owner {
			account,
			path: &path,
			client: Arc::clone(&client),
			channels,
			scope: &scope,
			peer,
			bus: &bus,
			locks: &locks,
			page: page.clone(),
		};
		let served = owner
			.serve(
				pool.take(),
				ack.take(),
				mem::take(&mut carry),
				&notices,
				|| drop(exit.borrow_mut().take()),
			)
			.await;
		match served {
			// The pool is released by now; the next owner can install it at once.
			Ok(Served::Done) => break,
			Ok(Served::Yielded {
				pool: paused,
				channels: handed,
				carry: carried,
				epoch,
			}) => {
				// Released after the pool, so the next owner finds it free.
				drop(guard);
				pool = Some(paused);
				channels = handed;
				carry = carried;
				left_epoch = Some(epoch);
			}
			Err((e, ack)) => return fail(ack, &notices, e),
		}
	}
	drop(exit);
}

/// Fail what waits on this worker: the spawner's ack while it waits, or else (a worker that
/// changed role) the tab's registrations and reads, which fail as the worker exits; the status
/// says why.
fn fail(ack: Option<Ack>, notices: &UnboundedSender<WorkerNotice>, e: Error) {
	match ack {
		Some(ack) => drop(ack.send(Err(e))),
		None => {
			tracing::error!("this tab's cache worker cannot go on: {e}");
			let _ = notices.send(WorkerNotice::Mirror(vec![StatusWire::Errors(vec![
				e.to_string(),
			])]));
		}
	}
}

type Ack = oneshot::Sender<Result<Option<SocketCallback>, Error>>;

/// What an owner serves with.
struct Owner<'a> {
	account: Uuid,
	path: &'a Path,
	client: Arc<Client>,
	channels: WorkerChannels,
	scope: &'a Scope,
	peer: PeerId,
	bus: &'a BroadcastBus,
	locks: &'a WebLocks,
	page: watch::Receiver<PageState>,
}

/// How an owner's turn ended.
enum Served {
	/// The worker is done: the pool is released.
	Done,
	/// It handed the cache over under `epoch`, with its `pool` paused, and its tab follows on
	/// `channels` with what it carried.
	Yielded {
		pool: PausedPool,
		channels: WorkerChannels,
		carry: Carry,
		epoch: u64,
	},
}

impl Owner<'_> {
	/// Open the DB in the account's pool (installing it on the worker's first turn as owner,
	/// resuming `paused` on a later one), answer `ack` (or, promoted, have the bridge register the
	/// socket listener), take on what the tab carried, and serve until the cache state ends or
	/// hands over. Fails, handing `ack` back, if the DB does not open; the pool is released then,
	/// as when the worker is done.
	async fn serve(
		self,
		paused: Option<PausedPool>,
		ack: Option<Ack>,
		carry: Carry,
		notices: &UnboundedSender<WorkerNotice>,
		on_local_done: impl FnOnce(),
	) -> Result<Served, (Error, Option<Ack>)> {
		let Self {
			account,
			path,
			client,
			mut channels,
			scope,
			peer,
			bus,
			locks,
			page,
		} = self;
		// Declared before the state so it drops after it: releasing the pool's files needs the
		// connection closed.
		let opened = match paused {
			Some(paused) => paused.resume(POOL_BUDGET).await,
			None => CachePool::install(account, POOL_BUDGET).await,
		};
		let pool = match opened {
			Ok(pool) => pool,
			Err(e) => return Err((e, ack)),
		};
		let db = match pool.open(path) {
			Ok(db) => db,
			Err(e) => {
				let e = Error::custom_with_source(
					ErrorKind::Internal,
					e,
					Some("Failed to open SQLite database"),
				);
				return Err((e, ack));
			}
		};
		let socket_events = channels.socket_events();
		let splice = OwnerSplice::splice(&mut channels);
		splice.carry_in(carry);
		let (state, callback) = match CacheState::new(db, account, Arc::clone(&client), channels) {
			Ok(initialized) => initialized,
			Err(e) => return Err((e, ack)),
		};
		let epoch = match state.claim_owner_epoch(Date::now().to_u64().unwrap_or(0)) {
			Ok(epoch) => epoch,
			Err(e) => {
				let e = Error::custom_with_source(
					ErrorKind::Internal,
					*e,
					Some("Failed to claim the cache owner epoch"),
				);
				return Err((e, ack));
			}
		};
		let ports = bus
			.open(&scope.hello_channel(), true)
			.and_then(|hello| Ok((hello, bus.open(&scope.owner_inbox(epoch), true)?)));
		let (hello, inbox) = match ports {
			Ok(ports) => ports,
			Err(e) => return Err((e, ack)),
		};
		match ack {
			Some(ack) => {
				if ack.send(Ok(Some(callback))).is_err() {
					tracing::debug!(
						"cache init result receiver dropped before init completed; worker exiting"
					);
					return Ok(Served::Done);
				}
			}
			None => {
				let _ = notices.send(WorkerNotice::BecameOwner(callback));
			}
		}
		let cache_run = async move {
			let exit = state.run().await;
			// A resync's drive lock is let go on this runtime, whose end would cancel its release.
			client.settle_lock_releases(LOCK_RELEASE_SETTLE_BOUND).await;
			exit
		};
		let io = OwnerIo {
			scope,
			peer,
			epoch,
			user_version: SQL_USER_VERSION,
			bus,
			locks,
			hello,
			inbox,
			page,
		};
		let exit = run_owner(io, splice, cache_run, on_local_done).await;
		// The state is gone, and its connection closed, by now.
		let handed = match exit {
			OwnerExit::Done => None,
			// Its callback still holds the event channel open: it is registered until `Demoted`.
			OwnerExit::Yielded { channels, carry } => socket_events
				.upgrade()
				.map(|socket_events| (channels.with_socket_events(socket_events), carry)),
		};
		let Some((channels, carry)) = handed else {
			return Ok(Served::Done);
		};
		let pool = match pool.pause() {
			Ok(paused) => paused,
			// A pool that keeps its sync access handles would fail the next owner's install, and
			// this worker's own resume, should the cache come back to it. The worker exits instead,
			// failing its tab's cache with the cause, and closes: the browser releases the handles
			// with it, and the next owner's install retries until then. The owner lock goes as the
			// worker exits, as when it fails while it owns.
			Err((pool, e)) => {
				drop(pool);
				return Err((e, None));
			}
		};
		let _ = notices.send(WorkerNotice::Demoted);
		Ok(Served::Yielded {
			pool,
			channels,
			carry,
			epoch,
		})
	}
}
