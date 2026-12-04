//! The tokens [`SyncEngine::prepare_pair`](super::super::SyncEngine::prepare_pair) issues and
//! [`SyncEngine::confirm_pair`](super::super::SyncEngine::confirm_pair) redeems, and the prepares
//! still walking: plain state, with no walk and no lock of its own, so every transition can be
//! tested on its own.

use std::{
	collections::{HashMap, VecDeque},
	path::PathBuf,
	sync::{
		Arc,
		atomic::{AtomicBool, Ordering},
	},
};

use uuid::Uuid;

use crate::sync_engine::{SyncMode, baseline::PairId, watch::RootIdentity};

/// How many tokens are kept, confirmable or not: past it, the oldest is forgotten and reads as
/// [`PreparationRefused::Unknown`]. A UI prepares one folder at a time, so this only bounds a caller
/// that prepares in a loop and never confirms.
const MAX_PREPARATIONS: usize = 64;

/// Why a confirmation token was refused. Carried as the source of the returned
/// [`Error`](crate::Error).
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PreparationRefused {
	/// No preparation of this engine has the token: it was never issued, issued by another engine
	/// or before a restart (tokens are not persisted), or forgotten as one of the oldest of more
	/// than 64.
	#[error("no preparation of this sync engine has this token")]
	Unknown,
	/// The token was confirmed already, which registered `pair`.
	#[error("this preparation was confirmed already, as sync pair {pair}")]
	Used {
		/// The pair the confirmation registered, or found registered.
		pair: PairId,
	},
	/// A later preparation of the same local and remote roots replaced this one.
	#[error("a later preparation of the same roots replaced this one")]
	Superseded,
}

/// Which roots a preparation is for: the canonical local root as text, and the remote root. A later
/// prepare of the same roots supersedes an earlier one, whatever either's mode.
pub(super) type RootsKey = (String, Uuid);

/// What a confirmable token was issued for.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Bound {
	/// The canonical local root.
	pub(super) local_root: PathBuf,
	/// `local_root` as text, as the registry stores it.
	pub(super) local: String,
	/// The directory `local_root` was when the prepare began, which the confirmation compares with
	/// the one it resolves to then. On Windows this holds a handle open on it for as long as the
	/// token is confirmable (at most [`MAX_PREPARATIONS`] of them), as a watch holds its root's;
	/// on Unix it holds nothing, so a directory removed and made again at the same path that gets
	/// the removed one's inode back reads as the same directory.
	pub(super) identity: RootIdentity,
	pub(super) remote_root: Uuid,
	pub(super) mode: SyncMode,
}

impl Bound {
	fn is_for(&self, key: &RootsKey) -> bool {
		self.local == key.0 && self.remote_root == key.1
	}
}

/// What became of an issued token.
#[derive(Debug)]
enum Preparation {
	/// Confirmable.
	Live(Bound),
	/// Confirmed, as this pair.
	Used { pair: PairId },
	/// Replaced by a later prepare of the same roots.
	Superseded,
}

/// A prepare still walking.
#[derive(Debug)]
struct Running {
	id: u64,
	/// Shared with the prepare's walk, which stops once it is set.
	stop: Arc<AtomicBool>,
	/// Set by [`Preparations::cancel_all`]: the prepare fails as the engine closing, not as
	/// superseded.
	closing: bool,
}

/// Why a prepare that walked to its end gets no token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Stopped {
	/// A later prepare of the same roots began while it ran.
	Superseded,
	/// The engine is closing ([`Preparations::cancel_all`]).
	Closing,
}

#[derive(Debug, Default)]
pub(in crate::sync_engine::engine) struct Preparations {
	/// The id the next prepare runs as.
	next: u64,
	/// Every token kept, by token.
	tokens: HashMap<String, Preparation>,
	/// The keys of `tokens`, oldest first, for the cap.
	order: VecDeque<String>,
	/// The prepare running for each pair of roots.
	running: HashMap<RootsKey, Running>,
}

impl Preparations {
	/// A prepare of `key` begins: one already running for it is stopped (and will get no token),
	/// and every confirmable token for it is superseded. Returns this prepare's id and the flag its
	/// walk stops on.
	pub(super) fn begin(&mut self, key: RootsKey) -> (u64, Arc<AtomicBool>) {
		for preparation in self.tokens.values_mut() {
			if matches!(preparation, Preparation::Live(bound) if bound.is_for(&key)) {
				*preparation = Preparation::Superseded;
			}
		}
		let id = self.next;
		self.next = self.next.wrapping_add(1);
		let stop = Arc::new(AtomicBool::new(false));
		let earlier = self.running.insert(
			key,
			Running {
				id,
				stop: Arc::clone(&stop),
				closing: false,
			},
		);
		if let Some(earlier) = earlier {
			earlier.stop.store(true, Ordering::Relaxed);
		}
		(id, stop)
	}

	/// The prepare `id` of `key` has walked to its end: unless it was superseded or cancelled
	/// meanwhile, a fresh token confirmable for `bound`.
	pub(super) fn finish(
		&mut self,
		key: &RootsKey,
		id: u64,
		bound: Bound,
	) -> Result<String, Stopped> {
		match self.running.get(key) {
			Some(running) if running.id == id => {
				let closing = running.closing;
				self.running.remove(key);
				if closing {
					return Err(Stopped::Closing);
				}
			}
			// A later prepare of these roots took the entry over.
			Some(_) | None => return Err(Stopped::Superseded),
		}
		let token = mint_token();
		self.tokens.insert(token.clone(), Preparation::Live(bound));
		// Owned twice: the map's key and the eviction queue's entry are both the token.
		self.order.push_back(token.clone());
		while self.order.len() > MAX_PREPARATIONS {
			if let Some(oldest) = self.order.pop_front() {
				self.tokens.remove(&oldest);
			}
		}
		Ok(token)
	}

	/// The prepare `id` of `key` ends without a token (failed, refused or dropped): its running
	/// entry goes, unless a later prepare has taken it over.
	pub(super) fn abandon(&mut self, key: &RootsKey, id: u64) {
		if self
			.running
			.get(key)
			.is_some_and(|running| running.id == id)
		{
			self.running.remove(key);
		}
	}

	/// What the confirmable `token` was issued for.
	pub(super) fn live(&self, token: &str) -> Result<&Bound, PreparationRefused> {
		match self.tokens.get(token) {
			Some(Preparation::Live(bound)) => Ok(bound),
			Some(Preparation::Used { pair }) => Err(PreparationRefused::Used { pair: *pair }),
			Some(Preparation::Superseded) => Err(PreparationRefused::Superseded),
			None => Err(PreparationRefused::Unknown),
		}
	}

	/// `token` was confirmed, as `pair`. A token no longer kept stays forgotten.
	pub(super) fn mark_used(&mut self, token: &str, pair: PairId) {
		if let Some(preparation) = self.tokens.get_mut(token) {
			*preparation = Preparation::Used { pair };
		}
	}

	/// Stop every prepare still walking; each then fails as [`Stopped::Closing`].
	pub(super) fn cancel_all(&mut self) {
		for running in self.running.values_mut() {
			running.closing = true;
			running.stop.store(true, Ordering::Relaxed);
		}
	}

	/// Whether no prepare is running.
	#[cfg(test)]
	pub(super) fn is_idle(&self) -> bool {
		self.running.is_empty()
	}
}

/// 256 random bits as hex: `rand`'s thread generator is a CSPRNG, so a token cannot be guessed from
/// another.
fn mint_token() -> String {
	hex::encode(rand::random::<[u8; 32]>())
}

#[cfg(test)]
mod tests {
	use super::*;

	fn key(n: u128) -> RootsKey {
		(format!("/roots/{n}"), Uuid::from_u128(n))
	}

	fn bound(n: u128, mode: SyncMode) -> Bound {
		Bound {
			local_root: PathBuf::from(format!("/roots/{n}")),
			local: format!("/roots/{n}"),
			// One directory for every bound, so that bounds for the same roots compare equal.
			identity: RootIdentity::of(&std::env::temp_dir()).unwrap(),
			remote_root: Uuid::from_u128(n),
			mode,
		}
	}

	/// A prepare of roots `n` begun and finished with nothing in between.
	fn issue(preparations: &mut Preparations, n: u128) -> String {
		let (id, _) = preparations.begin(key(n));
		preparations
			.finish(&key(n), id, bound(n, SyncMode::TwoWay))
			.unwrap()
	}

	#[test]
	fn a_token_is_256_random_bits_in_hex() {
		let mut preparations = Preparations::default();

		let (first, second) = (issue(&mut preparations, 1), issue(&mut preparations, 2));

		assert_eq!(first.len(), 64);
		assert!(first.bytes().all(|b| b.is_ascii_hexdigit()), "{first}");
		assert_ne!(first, second);
	}

	#[test]
	fn a_token_is_confirmable_for_what_it_was_issued_for() {
		let mut preparations = Preparations::default();

		let token = issue(&mut preparations, 1);

		assert_eq!(preparations.live(&token), Ok(&bound(1, SyncMode::TwoWay)));
	}

	#[test]
	fn a_confirmed_token_reads_as_used_naming_the_pair() {
		let mut preparations = Preparations::default();
		let token = issue(&mut preparations, 1);

		preparations.mark_used(&token, 9);

		assert_eq!(
			preparations.live(&token),
			Err(PreparationRefused::Used { pair: 9 })
		);
	}

	#[test]
	fn a_token_never_issued_is_unknown() {
		let mut preparations = Preparations::default();
		issue(&mut preparations, 1);

		assert_eq!(
			preparations.live("not a token"),
			Err(PreparationRefused::Unknown)
		);
	}

	#[test]
	fn a_later_prepare_of_the_same_roots_supersedes_an_issued_token() {
		let mut preparations = Preparations::default();
		let first = issue(&mut preparations, 1);

		let second = issue(&mut preparations, 1);

		assert_eq!(
			preparations.live(&first),
			Err(PreparationRefused::Superseded)
		);
		assert!(preparations.live(&second).is_ok());
	}

	/// The mode is no part of the key: a prepare of the same roots in another mode replaces the
	/// first as well.
	#[test]
	fn a_later_prepare_in_another_mode_supersedes_too() {
		let mut preparations = Preparations::default();
		let first = issue(&mut preparations, 1);

		let (id, _) = preparations.begin(key(1));
		preparations
			.finish(&key(1), id, bound(1, SyncMode::LocalBackup))
			.unwrap();

		assert_eq!(
			preparations.live(&first),
			Err(PreparationRefused::Superseded)
		);
	}

	#[test]
	fn a_prepare_of_other_roots_supersedes_nothing() {
		let mut preparations = Preparations::default();
		let first = issue(&mut preparations, 1);

		issue(&mut preparations, 2);

		assert!(preparations.live(&first).is_ok());
	}

	#[test]
	fn a_later_prepare_stops_a_running_one_which_gets_no_token() {
		let mut preparations = Preparations::default();
		let (first, first_stop) = preparations.begin(key(1));

		let (second, second_stop) = preparations.begin(key(1));

		assert!(first_stop.load(Ordering::Relaxed));
		assert!(!second_stop.load(Ordering::Relaxed));
		assert_eq!(
			preparations.finish(&key(1), first, bound(1, SyncMode::TwoWay)),
			Err(Stopped::Superseded)
		);
		assert!(
			preparations
				.finish(&key(1), second, bound(1, SyncMode::TwoWay))
				.is_ok()
		);
		assert!(preparations.is_idle());
	}

	/// The stopped prepare going away must not take the later one's entry with it.
	#[test]
	fn abandoning_a_superseded_prepare_leaves_the_later_one_running() {
		let mut preparations = Preparations::default();
		let (first, _) = preparations.begin(key(1));
		let (second, _) = preparations.begin(key(1));

		preparations.abandon(&key(1), first);

		assert!(!preparations.is_idle());
		preparations.abandon(&key(1), second);
		assert!(preparations.is_idle());
	}

	#[test]
	fn cancel_all_stops_every_running_prepare_as_closing() {
		let mut preparations = Preparations::default();
		let (first, first_stop) = preparations.begin(key(1));
		let (second, second_stop) = preparations.begin(key(2));

		preparations.cancel_all();

		assert!(first_stop.load(Ordering::Relaxed));
		assert!(second_stop.load(Ordering::Relaxed));
		assert_eq!(
			preparations.finish(&key(1), first, bound(1, SyncMode::TwoWay)),
			Err(Stopped::Closing)
		);
		assert_eq!(
			preparations.finish(&key(2), second, bound(2, SyncMode::TwoWay)),
			Err(Stopped::Closing)
		);
		assert!(preparations.is_idle());
	}

	#[test]
	fn cancel_all_leaves_issued_tokens_confirmable() {
		let mut preparations = Preparations::default();
		let token = issue(&mut preparations, 1);

		preparations.cancel_all();

		assert!(preparations.live(&token).is_ok());
	}

	#[test]
	fn the_cap_keeps_the_newest_tokens_and_forgets_the_oldest_as_unknown() {
		let mut preparations = Preparations::default();
		let tokens: Vec<String> = (0..=u128::try_from(MAX_PREPARATIONS).unwrap())
			.map(|n| issue(&mut preparations, n))
			.collect();

		let (oldest, kept) = tokens.split_first().unwrap();

		assert_eq!(kept.len(), MAX_PREPARATIONS);
		assert_eq!(preparations.live(oldest), Err(PreparationRefused::Unknown));
		for token in kept {
			assert!(preparations.live(token).is_ok(), "{token}");
		}
	}

	#[test]
	fn the_cap_counts_used_and_superseded_tokens_too() {
		let mut preparations = Preparations::default();
		let used = issue(&mut preparations, 0);
		preparations.mark_used(&used, 1);
		for _ in 0..MAX_PREPARATIONS {
			issue(&mut preparations, 1);
		}

		assert_eq!(preparations.live(&used), Err(PreparationRefused::Unknown));
	}
}
