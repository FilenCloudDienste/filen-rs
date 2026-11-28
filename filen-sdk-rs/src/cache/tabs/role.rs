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
	owner::{OwnerExit, OwnerIo, OwnerSplice, opening_lock, run_owner},
	storage::{beside_sweep, purge_marks, remove_marks, sweep_other_accounts},
	wire::StatusWire,
};
use crate::{
	Error, ErrorKind,
	auth::Client,
	cache::{
		CacheState,
		opfs::{self, CachePool, OpfsRoot, PausedPool},
		sql::statements::SQL_USER_VERSION,
		state::{PurgeAck, SocketCallback, WorkerChannels},
	},
	sync::lock::LOCK_RELEASE_SETTLE_BOUND,
};

/// How long a new owner retries the pool while the previous owner's sync access handles are
/// being released.
const POOL_BUDGET: Duration = Duration::from_secs(10);

/// A web cache worker's inputs, from its spawner.
pub(in crate::cache) struct TabWorker {
	pub(in crate::cache) account: Uuid,
	/// The DB to open in the account's pool; `None` for a worker spawned to purge, which carries
	/// [`purge`](Self::purge) and never opens a DB: nothing else reaches it.
	pub(in crate::cache) path: Option<PathBuf>,
	/// A purge the worker carries from its start, as a follower granted the owner lock carries
	/// those it waited on: an owner carries it out before it opens the DB, a follower forwards it.
	pub(in crate::cache) purge: Option<PurgeAck>,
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
		purge,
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
	let mut carry = Carry {
		purges: purge.into_iter().collect(),
		..Carry::default()
	};
	let mut left_epoch = None;
	loop {
		let guard = match held.take() {
			Some(guard) => guard,
			None => {
				if let Err(e) = hold_peer_lock(&locks, &scope, peer, &mut peer_lock).await {
					return fail(ack, &notices, e);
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
					spawned_to_purge: path.is_none(),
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
			path: path.as_deref(),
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
				// Taken while the owner lock is still held, so this worker never holds no lock of
				// the account's while its paused pool keeps the pool's files: another account's
				// sweep would take the pool for one no tab uses.
				if let Err(e) = hold_peer_lock(&locks, &scope, peer, &mut peer_lock).await {
					return fail(ack, &notices, e);
				}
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

/// Take this worker's peer lock, unless it holds it already. Another context holding it is only
/// logged.
async fn hold_peer_lock<L: Locks>(
	locks: &L,
	scope: &Scope,
	peer: PeerId,
	peer_lock: &mut Option<L::Guard>,
) -> Result<(), Error> {
	if peer_lock.is_none() {
		match locks.try_acquire(&scope.peer_lock(peer)).await? {
			Some(guard) => *peer_lock = Some(guard),
			None => tracing::warn!("another cache worker holds this one's peer lock"),
		}
	}
	Ok(())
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
	/// `None` for a worker spawned to purge (see [`TabWorker::path`]).
	path: Option<&'a Path>,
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
	/// Open the DB in the account's pool (installing it on the worker's first turn as owner, or
	/// resuming `paused` on a later one) after deleting it for the purges the tab carried and the
	/// purge marks beside the pool (see `storage`), answer `ack` (or, promoted, have the bridge
	/// register the socket listener), take on what else the tab carried, and serve until the cache
	/// state ends or hands over, sweeping other accounts' pools meanwhile on the first turn. A tab that carried only
	/// purges, and sent nothing since, is done once they are answered, as an owner that purged for
	/// it would be, answering `ack` as a follower does. Fails, handing `ack` back, if the purge
	/// marks cannot be read, or the purges or the DB fail; the pool is released then, as when the
	/// worker is done. It holds the busy lock until it announces itself (see
	/// [`opening_lock`]).
	async fn serve(
		self,
		paused: Option<PausedPool>,
		ack: Option<Ack>,
		mut carry: Carry,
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
		// Held until the owner announces itself, or the turn fails: installing the pool, a purge
		// and the DB's migrations, a left-over stage dropped among them, announce nothing.
		let opening = opening_lock(locks, scope).await;
		let root = match OpfsRoot::open().await {
			Ok(root) => root,
			Err(e) => return Err((e, ack)),
		};
		// Purges asked for while no worker could carry them out (one that went before, a tab that
		// closed): listed before the pool is installed or cleared, so one asked for while it
		// clears stays for the next owner.
		let marks = match purge_marks(&root, account).await {
			Ok(marks) => marks,
			Err(e) => return Err((e, ack)),
		};
		// Purges a promoted follower waited on, or the worker was spawned for: the DB it opens next
		// is a new one.
		let purges = mem::take(&mut carry.purges);
		let had_purges = !purges.is_empty();
		let purging = had_purges || !marks.is_empty();
		// Other accounts' pools are swept on the worker's first turn as owner, beside its serving:
		// deleting a large one should not hold up this tab's first request.
		let installs = paused.is_none();
		// Declared before the state so it drops after it: releasing the pool's files needs the
		// connection closed.
		let opened = match paused {
			Some(paused) => paused.resume(POOL_BUDGET).await,
			// A pool to purge is cleared as it is installed, so one whose files cannot be read is
			// purged too, where an install that reads them would fail.
			None => CachePool::install(account, POOL_BUDGET, purging).await,
		};
		let pool = match opened {
			Ok(pool) => pool,
			Err(e) => return Err((e, ack)),
		};
		if purging {
			// Installed cleared already; a resumed pool is cleared now.
			let purged = if installs { Ok(()) } else { pool.purge() };
			if purged.is_ok() {
				remove_marks(&root, marks).await;
			}
			// One failure, several waiters: each gets its kind and message, as a follower would.
			for purge in purges {
				let _ = purge.send(match &purged {
					Ok(()) => Ok(()),
					Err(e) => Err(Error::custom(e.kind(), e.to_string())),
				});
			}
			// Opening a DB now would serve nobody (see `run_owner`). Only a purge the tab carried
			// makes it so: a worker that finds only marks opens the DB it was spawned for.
			let idle = had_purges
				&& carry.is_empty()
				&& channels.control.is_empty()
				&& channels.read_tasks.is_empty();
			match purged {
				Ok(()) => {}
				Err(e) if idle => tracing::error!("{e}"),
				// sahpool refuses new files once a clear failed, so the DB would not open: the
				// tab's registrations fail with the cause instead.
				Err(e) => return Err((e, ack)),
			}
			if idle {
				// A worker spawned to purge, whose spawner waits on its purge from here on.
				if let Some(ack) = ack {
					let _ = ack.send(Ok(None));
				}
				if installs {
					sweep_other_accounts(&root, locks, account).await;
				}
				return Ok(Served::Done);
			}
		}
		let Some(path) = path else {
			let e = Error::custom(
				ErrorKind::Internal,
				"a cache worker spawned to purge was asked to open the cache",
			);
			return Err((e, ack));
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
			opening,
		};
		let run = run_owner(io, splice, cache_run, on_local_done, || pool.purge());
		// What the sweep leaves once the turn ends, the next owner's sweep deletes.
		let exit = if installs {
			beside_sweep(&root, locks, account, run).await
		} else {
			run.await
		};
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
