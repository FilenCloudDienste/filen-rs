//! What a web cache worker runs: the election, then the owner or the follower, and a follower's
//! promotion when it is granted the owner lock.

use std::{cell::RefCell, path::PathBuf, sync::Arc, time::Duration};

use num_traits::ToPrimitive;
use tokio::sync::{mpsc::UnboundedSender, oneshot};
use uuid::Uuid;
use web_sys::js_sys::Date;

use super::{
	PeerId, Scope, WorkerNotice,
	bus::{BroadcastBus, Bus},
	follower::{Carry, FollowerExit, FollowerIo, run_follower},
	lock::{Locks, WebLocks},
	owner::{OwnerIo, OwnerSplice, run_owner},
	wire::StatusWire,
};
use crate::{
	Error, ErrorKind,
	auth::Client,
	cache::{
		CacheState,
		opfs::{self, CachePool},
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
}

/// Run a web cache worker until its tab is done with the cache and no other tab needs it.
/// Dropping `exit` tells the tab's slot this worker is done for it: when it exits, or earlier, when
/// it keeps owning the cache for other tabs after its own tab's handles are gone.
pub(in crate::cache) async fn run_tab_worker<D>(worker: TabWorker, exit: D) {
	let TabWorker {
		account,
		path,
		client,
		mut channels,
		ack,
		notices,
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
	let held = match locks.try_acquire(scope.lock_name()).await {
		Ok(held) => held,
		Err(e) => return drop(ack.send(Err(e))),
	};
	let (guard, ack, carry) = match held {
		Some(guard) => (guard, Some(ack), None),
		None => {
			// Held before the first frame, so an owner never mistakes this follower for a gone one.
			let peer_lock = match locks.try_acquire(&scope.peer_lock(peer)).await {
				Ok(peer_lock) => peer_lock,
				Err(e) => return drop(ack.send(Err(e))),
			};
			if peer_lock.is_none() {
				tracing::warn!("another cache worker holds this one's peer lock");
			}
			let ports = bus
				.open(&scope.hello_channel(), true)
				.and_then(|hello| Ok((hello, bus.open(&scope.peer_inbox(peer), true)?)));
			let (hello, inbox) = match ports {
				Ok(ports) => ports,
				Err(e) => return drop(ack.send(Err(e))),
			};
			if ack.send(Ok(None)).is_err() {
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
			};
			match run_follower(io, &mut channels).await {
				FollowerExit::Left => return,
				FollowerExit::Promoted { guard, carry } => (guard, None, Some(carry)),
			}
		}
	};
	let exit = RefCell::new(Some(exit));
	let owner = Owner {
		account,
		path,
		client,
		channels,
		scope: &scope,
		peer,
		bus: &bus,
		locks: &locks,
	};
	match owner
		.serve(ack, carry, &notices, || drop(exit.take()))
		.await
	{
		// The pool is released by now; the next owner can install it at once.
		Ok(()) => {}
		Err((e, Some(ack))) => drop(ack.send(Err(e))),
		Err((e, None)) => {
			// A promoted follower that cannot open the DB: its tab's waiting registrations and
			// reads fail as the worker exits, and the next queued tab tries.
			tracing::error!("this tab cannot take over the cache: {e}");
			let _ = notices.send(WorkerNotice::Mirror(vec![StatusWire::Errors(vec![
				e.to_string(),
			])]));
		}
	}
	drop(guard);
	drop(exit);
}

type Ack = oneshot::Sender<Result<Option<SocketCallback>, Error>>;

/// What an owner serves with.
struct Owner<'a> {
	account: Uuid,
	path: PathBuf,
	client: Arc<Client>,
	channels: WorkerChannels,
	scope: &'a Scope,
	peer: PeerId,
	bus: &'a BroadcastBus,
	locks: &'a WebLocks,
}

impl Owner<'_> {
	/// Open the DB, answer `ack` (or, promoted, have the bridge register the socket listener),
	/// and serve until the cache state ends. Fails, handing `ack` back, if the DB does not open.
	async fn serve(
		self,
		ack: Option<Ack>,
		carry: Option<Carry>,
		notices: &UnboundedSender<WorkerNotice>,
		on_local_done: impl FnOnce(),
	) -> Result<(), (Error, Option<Ack>)> {
		let Self {
			account,
			path,
			client,
			mut channels,
			scope,
			peer,
			bus,
			locks,
		} = self;
		// Declared before the state so it drops after it: dropping the pool releases its files,
		// which needs the connection closed.
		let pool = match CachePool::install(account, POOL_BUDGET).await {
			Ok(pool) => pool,
			Err(e) => return Err((e, ack)),
		};
		let db = match pool.open(&path) {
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
		let splice = OwnerSplice::splice(&mut channels);
		if let Some(carry) = carry {
			splice.carry_in(carry);
		}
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
					return Ok(());
				}
			}
			None => {
				let _ = notices.send(WorkerNotice::BecameOwner(callback));
			}
		}
		let cache_run = async move {
			state.run().await;
			// A resync's drive lock is let go on this runtime, whose end would cancel its release.
			client.settle_lock_releases(LOCK_RELEASE_SETTLE_BOUND).await;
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
		};
		run_owner(io, splice, cache_run, on_local_done).await;
		drop(pool);
		Ok(())
	}
}
