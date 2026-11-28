//! One cache database shared by every tab of an origin, on the web.
//!
//! The cache DB lives in OPFS (see `cache::opfs`), whose sync access handles are exclusive: one
//! worker at a time can hold the account's pool. So the cache workers of an account's tabs elect an
//! **owner** with an exclusive Web Lock (`lock`): the holder installs the pool, opens the DB and
//! runs the cache state as a single tab would, and also serves the other tabs (`owner`). Every
//! other tab's worker is a **follower** (`follower`): it forwards its tab's registrations and
//! search reads to the owner over BroadcastChannel (`bus`, framed by `wire`), relays the owner's
//! pings, and mirrors its status messages. When the owner goes, the browser releases its lock and
//! the next queued follower promotes in its own worker, on the persisted DB (`role`). An owner
//! whose page is hidden, or frozen in the back/forward cache, hands the cache over the same way
//! and follows from then on (`owner`, as `lifecycle` reports the page).
//!
//! A purge writes a durable mark beside the pool first, which the next worker to install the pool
//! carries out before it opens the DB, and every worker that installs a pool deletes the pools of
//! other accounts no tab uses (`storage`).
//!
//! Only data crosses between tabs: registrations, search reads and their replies, purges (a
//! logout's), pings and status mirrors. No cache event payload does. Each tab keeps its own
//! search engines; an owner change only re-registers their roots and re-sends their pending reads.
//!
//! The cores (`owner`, `follower`) are generic over the transport and the locks, so the native
//! unit tests run them over in-memory fakes. Only `role` and the browser halves of `bus` and
//! `lock` are wasm-only.

mod bus;
mod follower;
mod lifecycle;
mod lock;
mod owner;
#[cfg(all(target_family = "wasm", target_os = "unknown"))]
mod role;
mod storage;
mod wire;

#[cfg(test)]
mod tests;

use std::time::Duration;

use uuid::Uuid;

#[cfg(all(target_family = "wasm", target_os = "unknown"))]
use crate::cache::state::SocketCallback;

#[cfg(all(target_family = "wasm", target_os = "unknown"))]
pub(in crate::cache) use lifecycle::{
	PageState, report as report_page_state, subscribe as page_state,
};
#[cfg(all(target_family = "wasm", target_os = "unknown"))]
pub(in crate::cache) use role::{TabWorker, run_tab_worker};
#[cfg(all(target_family = "wasm", target_os = "unknown"))]
pub(in crate::cache) use storage::{Root, mark_purge, pool_dir};
pub(in crate::cache) use wire::StatusWire;

// The cores run in the cache worker: tokio's clock natively (paused in the tests), wasmtimer's in
// a web worker, which has no tokio runtime.
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
use tokio::time::{Instant, sleep_until};
#[cfg(all(target_family = "wasm", target_os = "unknown"))]
use wasmtimer::{std::Instant, tokio::sleep_until};

/// How long a follower waits for the owner to acknowledge a forwarded registration before failing
/// it, the same bound the spawner gives a local worker's init.
const ADD_REMOTE_TIMEOUT: Duration = Duration::from_secs(60);
/// The owner sends a follower at most one ping per registration in this interval. The search
/// engine debounces its refreshes at 250 ms, so a burst costs it nothing.
const PING_COALESCE: Duration = Duration::from_millis(100);
/// A follower with a request unanswered this long asks whether the owner is still there.
const LIVENESS_AFTER: Duration = Duration::from_secs(5);
/// How long the owner has to answer that question before the follower calls it unresponsive.
const LIVENESS_WAIT: Duration = Duration::from_secs(5);
/// How long a follower waits with no owner at all before failing what waits on one. A browser
/// whose lock manager kept a dead tab's lock (an old Safari bug) never elects one.
const NO_OWNER_LIMIT: Duration = Duration::from_secs(15);
/// How long a follower waits on an owner that resyncs, by its report or its busy lock, with no
/// sign of progress from it, before it calls it unresponsive anyway: a worker trapped by a failed
/// allocation, or frozen, keeps its locks held. The apply reports progress once a chunk (50,000
/// events), after each root's diff and before its commit, so the longest gap between two reports
/// is one of those: a chunk, a root's diff, or the commit and the drain. The largest drive
/// measured, 800,000 items on OPFS, took about 9 minutes for its whole apply (905 s to converge,
/// about 6 minutes of it the listing, which keeps the owner answering), so 10 minutes covers that
/// apply even if it reported nothing at all.
const BUSY_CEILING: Duration = Duration::from_secs(10 * 60);

/// How long an owner's page stays hidden, while a follower uses the cache and a visible tab waits
/// for it, before the owner hands it over. A tab switched away from and back at once keeps it.
const HIDDEN_YIELD_AFTER: Duration = Duration::from_secs(5);
/// How long a worker that became the owner keeps the cache whatever its page does, but for the
/// back/forward cache: tabs taking turns in the foreground would otherwise pass it back and forth,
/// and each handover ends a resync in progress, which the next owner starts again.
const OWNER_HOLD: Duration = Duration::from_secs(30);

/// The first registration id an owner gives the registrations it holds for other tabs. A tab's
/// own handles count up from 0 on the same worker, so the two ranges never meet.
const REMOTE_REGISTRATION_BASE: u64 = 1 << 63;

/// Which cache the tabs share: one account's, as the OPFS pool its DB lives in is the account's
/// (see `cache::opfs`). Every lock and channel name derives from it, so two accounts never meet,
/// and one account's tabs elect one owner whatever DB path each configured: the pool admits one
/// worker at a time. A follower configured with another path searches the owner's DB, and opens
/// its own path in the pool once it owns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::cache) struct Scope {
	/// `filen-sdk-cache:<account>`, the owner lock's name and every other name's prefix.
	lock: String,
}

impl Scope {
	pub(in crate::cache) fn new(account: Uuid) -> Self {
		Self {
			lock: format!("filen-sdk-cache:{account}"),
		}
	}

	/// The exclusive lock its holder owns the cache under.
	fn lock_name(&self) -> &str {
		&self.lock
	}

	/// What the name of every other lock of the scope starts with: the followers' peer locks, the
	/// busy lock and the visible locks.
	fn member_prefix(&self) -> String {
		format!("{}:", self.lock)
	}

	/// Every tab's channel: owner announcements and status, and the followers' questions.
	fn hello_channel(&self) -> String {
		format!("{}:hello", self.lock)
	}

	/// The followers' channel to the owner of `epoch`. The epoch is in the name, so an owner never
	/// reads traffic meant for its successor.
	fn owner_inbox(&self, epoch: u64) -> String {
		format!("{}:o:{epoch}", self.lock)
	}

	/// The owner's channel to one follower, so a search's rows reach only the tab that asked.
	fn peer_inbox(&self, peer: PeerId) -> String {
		format!("{}:p:{}", self.lock, peer.0)
	}

	/// The lock a follower holds for as long as it lives, which tells the owner when it is gone.
	fn peer_lock(&self, peer: PeerId) -> String {
		format!("{}:peer:{}", self.lock, peer.0)
	}

	/// The lock an owner holds while it resyncs, and while it opens the cache before it announces
	/// itself. Each chunk of its apply blocks its worker, for tens of seconds on a large drive, so a
	/// follower that asked who owns and heard nothing checks it before calling the owner gone or
	/// unresponsive, until [`BUSY_CEILING`] passes with no progress (see `follower`).
	fn busy_lock(&self) -> String {
		format!("{}:busy", self.lock)
	}

	/// The lock a follower holds while its page is visible, which tells a hidden owner that a
	/// visible tab waits for the cache (see [`Self::visible_prefix`]).
	fn visible_lock(&self, peer: PeerId) -> String {
		format!("{}{}", self.visible_prefix(), peer.0)
	}

	/// What every follower's [visible lock](Self::visible_lock) starts with.
	fn visible_prefix(&self) -> String {
		format!("{}:visible:", self.lock)
	}
}

/// One cache worker on the bus, random per worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(in crate::cache) struct PeerId(u64);

impl PeerId {
	#[cfg(all(target_family = "wasm", target_os = "unknown"))]
	pub(in crate::cache) fn random() -> Self {
		Self(Uuid::new_v4().as_u64_pair().0)
	}
}

/// What a tab's worker tells its spawner's bridge, beside the cache state's own status batches.
pub(in crate::cache) enum WorkerNotice {
	/// The owner's status messages, mirrored to a follower tab.
	Mirror(Vec<StatusWire>),
	/// A follower became the owner: register its socket listener on the commander.
	#[cfg(all(target_family = "wasm", target_os = "unknown"))]
	BecameOwner(SocketCallback),
	/// The owner handed the cache over: drop its socket listener, as its state is gone.
	#[cfg(all(target_family = "wasm", target_os = "unknown"))]
	Demoted,
}

/// Sleep until `deadline`, or forever without one.
async fn sleep_until_some(deadline: Option<Instant>) {
	match deadline {
		Some(deadline) => sleep_until(deadline).await,
		None => std::future::pending().await,
	}
}
