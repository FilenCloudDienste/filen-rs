//! What the cache keeps in the origin's OPFS root beside the pools: the purge marks that keep a
//! logout's purge when the tab that asked for it goes, and the sweep of other accounts' pools.
//!
//! Every name the cache uses in the root starts with `.filen-sdk-cache-`:
//! - `.filen-sdk-cache-<account>`: the account's pool, a directory sahpool owns (see
//!   `cache::opfs`). `<account>` is the account's root uuid, hyphenated and lowercase.
//! - `.filen-sdk-cache-<account>.purge-<token>`: a purge mark, an empty file. A purge writes one
//!   under a token of its own (32 lowercase hex digits) before it reports success, and the worker
//!   that next installs the account's pool lists the account's marks, deletes the pool's files,
//!   then deletes the marks it listed, and only then opens the DB (see `role`). One file per purge,
//!   so a mark written while an owner clears the pool is not deleted with the ones it listed: it
//!   stays for the next owner, which clears the pool again. A mark only ever deletes a cache, which
//!   the next resync rebuilds, so one that outlives its purge costs a resync and nothing else.
//!
//! Anything else in the root, under this prefix or not, is left alone.

use std::{cell::Cell, collections::BTreeMap, pin::pin};

use futures::future::{Either, select};
use uuid::Uuid;

use super::{Scope, lock::Locks};
use crate::Error;

/// What every name the cache keeps in the OPFS root starts with.
const PREFIX: &str = ".filen-sdk-cache-";
/// What separates the account from the token in a purge mark's name.
const MARK_INFIX: &str = ".purge-";

/// The origin's OPFS root, as far as the cache uses it: the browser's in a web worker, an
/// in-memory fake in the tests.
pub(in crate::cache) trait Root {
	/// The names of every entry in the root, files and directories.
	async fn names(&self) -> Result<Vec<String>, Error>;

	/// Create the empty file `name`, or keep the one there is.
	async fn create_file(&self, name: &str) -> Result<(), Error>;

	/// Remove the entry `name`, a directory with everything in it. One that is not there is
	/// removed already.
	async fn remove(&self, name: &str) -> Result<(), Error>;
}

/// The directory of `account`'s pool, in the OPFS root.
pub(in crate::cache) fn pool_dir(account: Uuid) -> String {
	format!("{PREFIX}{account}")
}

/// The name of `account`'s purge mark under `token`.
fn mark_name(account: Uuid, token: Uuid) -> String {
	format!("{PREFIX}{account}{MARK_INFIX}{}", token.simple())
}

/// An entry of the OPFS root the cache made.
#[derive(Debug, PartialEq, Eq)]
enum Entry {
	Pool(Uuid),
	Mark(Uuid),
}

impl Entry {
	/// The entry `name` stands for, if it is one of the cache's: the account and the token in the
	/// exact spelling the cache writes them in, so a name it never wrote is never taken for one.
	fn parse(name: &str) -> Option<Self> {
		let rest = name.strip_prefix(PREFIX)?;
		let (account, token) = match rest.split_once(MARK_INFIX) {
			Some((account, token)) => (account, Some(token)),
			None => (rest, None),
		};
		let account = Uuid::try_parse(account)
			.ok()
			.filter(|parsed| parsed.hyphenated().to_string() == account)?;
		match token {
			None => Some(Self::Pool(account)),
			Some(token) => Uuid::try_parse(token)
				.ok()
				.filter(|parsed| parsed.simple().to_string() == token)
				.map(|_| Self::Mark(account)),
		}
	}

	fn account(&self) -> Uuid {
		match self {
			Self::Pool(account) | Self::Mark(account) => *account,
		}
	}
}

/// Mark `account`'s pool for deletion under `token`, a random one per purge: the next worker to
/// install it deletes its files before it opens the DB.
pub(in crate::cache) async fn mark_purge(
	root: &impl Root,
	account: Uuid,
	token: Uuid,
) -> Result<(), Error> {
	root.create_file(&mark_name(account, token)).await
}

/// The names of `account`'s purge marks, to delete with [`remove_marks`] once its pool's files are.
pub(in crate::cache) async fn purge_marks(
	root: &impl Root,
	account: Uuid,
) -> Result<Vec<String>, Error> {
	Ok(root
		.names()
		.await?
		.into_iter()
		.filter(|name| Entry::parse(name) == Some(Entry::Mark(account)))
		.collect())
}

/// Delete the purge marks `marks`, carried out by now. One that stays is only carried out again by
/// the next owner, so a failure is logged, not returned.
pub(in crate::cache) async fn remove_marks(root: &impl Root, marks: Vec<String>) {
	for mark in marks {
		if let Err(e) = root.remove(&mark).await {
			tracing::warn!("failed to delete the cache purge mark {mark}: {e}");
		}
	}
}

/// Delete the pools and purge marks of every account but `account`, which the browser keeps after
/// their tabs logged out or went, each only while no tab uses it: this worker holds the account's
/// owner lock while it deletes, so no tab can open the pool meanwhile, and leaves it alone if any
/// other lock of the account is held, a follower's peer lock above all, as a follower that owned
/// the cache before keeps the pool's files to resume them. Best effort: what fails is logged, and
/// the next sweep tries again.
pub(in crate::cache) async fn sweep_other_accounts<L: Locks>(
	root: &impl Root,
	locks: &L,
	account: Uuid,
) {
	sweep(root, locks, account, &Cell::new(false)).await;
}

/// Run `turn` with [`sweep_other_accounts`] beside it, so deleting a large pool does not hold the
/// turn up, and return what the turn returns. A turn that ends first stops the sweep before it
/// deletes anything else, but waits for the deletion in flight: the browser goes on with a removal
/// whose future is dropped, and dropping it would release the other account's owner lock while
/// that account's pool is still being deleted, for one of its tabs to install it meanwhile.
pub(in crate::cache) async fn beside_sweep<L: Locks, T>(
	root: &impl Root,
	locks: &L,
	account: Uuid,
	turn: impl Future<Output = T>,
) -> T {
	let stop = Cell::new(false);
	match select(pin!(turn), pin!(sweep(root, locks, account, &stop))).await {
		Either::Left((out, sweep)) => {
			stop.set(true);
			sweep.await;
			out
		}
		Either::Right(((), turn)) => turn.await,
	}
}

/// [`sweep_other_accounts`], which deletes nothing more once `stop` is set: what it left, the next
/// sweep deletes.
async fn sweep<L: Locks>(root: &impl Root, locks: &L, account: Uuid, stop: &Cell<bool>) {
	let names = match root.names().await {
		Ok(names) => names,
		Err(e) => {
			tracing::warn!("cannot list the OPFS root for other accounts' caches: {e}");
			return;
		}
	};
	// Each account's pool before its marks, so a pool that cannot be deleted keeps its marks.
	let mut others = BTreeMap::<Uuid, Vec<(bool, String)>>::new();
	for name in names {
		if let Some(entry) = Entry::parse(&name)
			&& entry.account() != account
		{
			let is_mark = matches!(entry, Entry::Mark(_));
			others
				.entry(entry.account())
				.or_default()
				.push((is_mark, name));
		}
	}
	for (other, mut entries) in others {
		if stop.get() {
			return;
		}
		let scope = Scope::new(other);
		let _owner = match locks.try_acquire(scope.lock_name()).await {
			Ok(Some(guard)) => guard,
			Ok(None) => continue,
			Err(e) => {
				tracing::warn!("cannot tell whether a tab uses account {other}'s cache: {e}");
				continue;
			}
		};
		match locks.is_held_under(&scope.member_prefix()).await {
			Ok(false) => {}
			Ok(true) => continue,
			Err(e) => {
				tracing::warn!("cannot tell whether a tab uses account {other}'s cache: {e}");
				continue;
			}
		}
		entries.sort();
		for (_, name) in entries {
			if stop.get() {
				return;
			}
			if let Err(e) = root.remove(&name).await {
				tracing::warn!("failed to delete account {other}'s cache entry {name}: {e}");
				break;
			}
		}
	}
}

#[cfg(test)]
pub(in crate::cache) mod fake {
	use std::{
		cell::RefCell,
		collections::{BTreeSet, HashSet},
	};

	use super::Root;
	use crate::{Error, ErrorKind};

	/// An OPFS root in memory: the names of its entries.
	#[derive(Default)]
	pub(in crate::cache) struct FakeRoot {
		pub(in crate::cache) names: RefCell<BTreeSet<String>>,
		/// Entries whose removal fails, as one whose files a context still holds.
		pub(in crate::cache) fail_remove: RefCell<HashSet<String>>,
	}

	impl FakeRoot {
		pub(in crate::cache) fn with(names: &[&str]) -> Self {
			Self {
				names: RefCell::new(names.iter().map(|&name| name.to_owned()).collect()),
				fail_remove: RefCell::default(),
			}
		}

		pub(in crate::cache) fn listing(&self) -> Vec<String> {
			self.names.borrow().iter().cloned().collect()
		}
	}

	impl Root for FakeRoot {
		async fn names(&self) -> Result<Vec<String>, Error> {
			Ok(self.listing())
		}

		async fn create_file(&self, name: &str) -> Result<(), Error> {
			self.names.borrow_mut().insert(name.to_owned());
			Ok(())
		}

		async fn remove(&self, name: &str) -> Result<(), Error> {
			if self.fail_remove.borrow().contains(name) {
				return Err(Error::custom(
					ErrorKind::Internal,
					format!("{name} is in use"),
				));
			}
			self.names.borrow_mut().remove(name);
			Ok(())
		}
	}
}

#[cfg(test)]
mod tests {
	use std::{cell::RefCell, pin::pin};

	use tokio::sync::oneshot;
	use uuid::Uuid;

	use super::{
		Entry, Root, beside_sweep, fake::FakeRoot, mark_purge, pool_dir, purge_marks, remove_marks,
		sweep_other_accounts,
	};
	use crate::{
		Error,
		cache::tabs::{PeerId, Scope, lock::Locks, lock::fake::FakeLocks},
	};

	const ACCOUNT: Uuid = Uuid::from_u128(0x1111_1111_1111_1111_1111_1111_1111_1111);
	const OTHER: Uuid = Uuid::from_u128(0x2222_2222_2222_2222_2222_2222_2222_2222);
	const THIRD: Uuid = Uuid::from_u128(0x3333_3333_3333_3333_3333_3333_3333_3333);
	const TOKEN: Uuid = Uuid::from_u128(0xaaaa_aaaa_aaaa_aaaa_aaaa_aaaa_aaaa_aaaa);
	const LATER: Uuid = Uuid::from_u128(0xbbbb_bbbb_bbbb_bbbb_bbbb_bbbb_bbbb_bbbb);

	#[test]
	fn the_names_are_the_documented_ones() {
		assert_eq!(
			pool_dir(ACCOUNT),
			".filen-sdk-cache-11111111-1111-1111-1111-111111111111"
		);
		assert_eq!(
			super::mark_name(ACCOUNT, TOKEN),
			".filen-sdk-cache-11111111-1111-1111-1111-111111111111.purge-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
		);
	}

	#[test]
	fn only_names_in_the_cache_s_own_spelling_are_its_entries() {
		let pool = ".filen-sdk-cache-11111111-1111-1111-1111-111111111111";
		assert_eq!(Entry::parse(pool), Some(Entry::Pool(ACCOUNT)));
		assert_eq!(
			Entry::parse(&format!("{pool}.purge-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")),
			Some(Entry::Mark(ACCOUNT))
		);
		for name in [
			".filen-sdk-cache-11111111111111111111111111111111",
			".filen-sdk-cache-11111111-1111-1111-1111-11111111111A",
			".filen-sdk-cache-11111111-1111-1111-1111-111111111111-x",
			".filen-sdk-cache-11111111-1111-1111-1111-111111111111.purge-",
			".filen-sdk-cache-11111111-1111-1111-1111-111111111111.purge-aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
			".filen-sdk-cache-11111111-1111-1111-1111-111111111111.purge-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
			".filen-sdk-cache-",
			"filen-sdk-cache-11111111-1111-1111-1111-111111111111",
			".opfs-sahpool",
		] {
			assert_eq!(Entry::parse(name), None, "{name}");
		}
	}

	#[tokio::test]
	async fn the_marks_listed_are_the_account_s_and_a_later_one_survives_their_removal() {
		let root = FakeRoot::with(&[&pool_dir(ACCOUNT), &pool_dir(OTHER)]);
		mark_purge(&root, ACCOUNT, TOKEN).await.unwrap();
		mark_purge(&root, OTHER, TOKEN).await.unwrap();
		let listed = purge_marks(&root, ACCOUNT).await.unwrap();
		assert_eq!(
			listed,
			vec![format!("{}.purge-{}", pool_dir(ACCOUNT), TOKEN.simple())]
		);
		// A purge asked for while the owner clears the pool.
		mark_purge(&root, ACCOUNT, LATER).await.unwrap();
		remove_marks(&root, listed).await;
		assert_eq!(
			purge_marks(&root, ACCOUNT).await.unwrap(),
			vec![format!("{}.purge-{}", pool_dir(ACCOUNT), LATER.simple())]
		);
		assert!(
			root.listing()
				.contains(&format!("{}.purge-{}", pool_dir(OTHER), TOKEN.simple()))
		);
	}

	#[tokio::test]
	async fn a_sweep_deletes_an_unused_account_s_pool_and_marks_and_keeps_the_rest() {
		let other_mark = format!("{}.purge-{}", pool_dir(OTHER), TOKEN.simple());
		let root = FakeRoot::with(&[
			&pool_dir(ACCOUNT),
			&pool_dir(OTHER),
			&other_mark,
			".filen-sdk-cache-not-a-uuid",
			"unrelated",
		]);
		let locks = FakeLocks::default();
		sweep_other_accounts(&root, &locks, ACCOUNT).await;
		assert_eq!(
			root.listing(),
			vec![
				".filen-sdk-cache-11111111-1111-1111-1111-111111111111".to_owned(),
				".filen-sdk-cache-not-a-uuid".to_owned(),
				"unrelated".to_owned(),
			]
		);
		assert!(
			!locks.is_held(Scope::new(OTHER).lock_name()),
			"the sweep let the other account's owner lock go"
		);
	}

	#[tokio::test]
	async fn a_sweep_keeps_a_pool_whose_owner_lock_is_held() {
		let root = FakeRoot::with(&[&pool_dir(OTHER)]);
		let locks = FakeLocks::default();
		let _owner = locks
			.try_acquire(Scope::new(OTHER).lock_name())
			.await
			.unwrap();
		sweep_other_accounts(&root, &locks, ACCOUNT).await;
		assert_eq!(root.listing(), vec![pool_dir(OTHER)]);
	}

	#[tokio::test]
	async fn a_sweep_keeps_a_pool_a_follower_of_its_account_lives_on() {
		let root = FakeRoot::with(&[&pool_dir(OTHER)]);
		let locks = FakeLocks::default();
		let _peer = locks
			.try_acquire(&Scope::new(OTHER).peer_lock(PeerId(9)))
			.await
			.unwrap();
		sweep_other_accounts(&root, &locks, ACCOUNT).await;
		assert_eq!(root.listing(), vec![pool_dir(OTHER)]);
		assert!(!locks.is_held(Scope::new(OTHER).lock_name()));
	}

	#[tokio::test]
	async fn a_pool_that_cannot_be_deleted_keeps_its_marks() {
		let other_mark = format!("{}.purge-{}", pool_dir(OTHER), TOKEN.simple());
		let root = FakeRoot::with(&[&pool_dir(OTHER), &other_mark]);
		root.fail_remove.borrow_mut().insert(pool_dir(OTHER));
		sweep_other_accounts(&root, &FakeLocks::default(), ACCOUNT).await;
		assert_eq!(root.listing(), vec![pool_dir(OTHER), other_mark]);
	}

	#[tokio::test]
	async fn a_sweep_leaves_the_account_s_own_pool_and_marks() {
		let root = FakeRoot::with(&[&pool_dir(ACCOUNT)]);
		mark_purge(&root, ACCOUNT, TOKEN).await.unwrap();
		sweep_other_accounts(&root, &FakeLocks::default(), ACCOUNT).await;
		assert_eq!(
			root.listing(),
			vec![
				pool_dir(ACCOUNT),
				format!("{}.purge-{}", pool_dir(ACCOUNT), TOKEN.simple()),
			]
		);
	}

	/// A root whose first removal settles only once `gate` fires, as the browser's removal of a
	/// large directory takes a while.
	struct SlowRoot {
		inner: FakeRoot,
		gate: RefCell<Option<oneshot::Receiver<()>>>,
	}

	impl Root for SlowRoot {
		async fn names(&self) -> Result<Vec<String>, Error> {
			self.inner.names().await
		}

		async fn create_file(&self, name: &str) -> Result<(), Error> {
			self.inner.create_file(name).await
		}

		async fn remove(&self, name: &str) -> Result<(), Error> {
			let gate = self.gate.borrow_mut().take();
			if let Some(gate) = gate {
				gate.await.unwrap();
			}
			self.inner.remove(name).await
		}
	}

	#[tokio::test]
	async fn a_turn_that_ends_mid_sweep_waits_for_the_removal_in_flight_under_its_lock() {
		let (release, gate) = oneshot::channel();
		let root = SlowRoot {
			inner: FakeRoot::with(&[&pool_dir(OTHER), &pool_dir(THIRD)]),
			gate: RefCell::new(Some(gate)),
		};
		let locks = FakeLocks::default();
		let (end, ended) = oneshot::channel::<()>();
		let turn = async {
			ended.await.unwrap();
			"the turn's exit"
		};
		let mut served = pin!(beside_sweep(&root, &locks, ACCOUNT, turn));
		assert!(futures::poll!(served.as_mut()).is_pending());
		assert!(locks.is_held(Scope::new(OTHER).lock_name()), "it removes");

		end.send(()).unwrap();
		assert!(
			futures::poll!(served.as_mut()).is_pending(),
			"the turn waits for the removal"
		);
		assert!(
			locks.is_held(Scope::new(OTHER).lock_name()),
			"under the other account's owner lock"
		);

		release.send(()).unwrap();
		assert_eq!(served.await, "the turn's exit");
		assert!(!locks.is_held(Scope::new(OTHER).lock_name()));
		assert_eq!(
			root.inner.listing(),
			vec![pool_dir(THIRD)],
			"and the sweep deleted nothing after"
		);
	}
}
