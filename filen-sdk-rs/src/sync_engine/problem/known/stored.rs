//! What is kept of the remembered problems for the engine that opens the database next.
//!
//! The list in memory is the one that counts, and the database follows it: the engine saves what
//! changed once a pass is over. What could not be written stays listed, and goes with a later save.
//!
//! Kept is what is wrong with an item. A condition of the whole pair, such as being offline, may well
//! be over by then, and the first pass meets it again if it is not.

use std::{
	borrow::Cow,
	collections::HashMap,
	hash::{BuildHasher, RandomState},
};

use super::{
	Effect, Entry, Key, Kind, Known, MAX_PROBLEMS, PairProblems, Part, Room, SyncProblem, lock,
	retry_interval_ms,
};
use crate::sync_engine::{
	baseline::{BaselineStore, PairId},
	engine::MAX_PATH_FAILURES,
};

/// How many rows are read of a pair at most: more than there are, as there is one for each kind of
/// thing wrong with an item.
pub(in crate::sync_engine) const MAX_STORED: usize = MAX_PROBLEMS * 4;

/// How many rows a save writes in one go.
pub(super) const SAVE_BATCH: usize = 500;

/// One way something is wrong with an item, as it is kept.
#[derive(Debug, Clone, Hash)]
pub(in crate::sync_engine) struct StoredProblem<'a> {
	/// What it is wrong with (see [`Key::name`]).
	pub(in crate::sync_engine) name: Cow<'a, str>,
	pub(in crate::sync_engine) kind: Kind,
	pub(in crate::sync_engine) first_seen_ms: u64,
	pub(in crate::sync_engine) problem: Cow<'a, SyncProblem>,
	/// Of a failed action: what it does, if that is known.
	pub(in crate::sync_engine) effect: Option<Effect>,
}

impl<'a> StoredProblem<'a> {
	/// `part` of `entry`, which is called `name`.
	fn of(name: &'a str, entry: &Entry, kind: Kind, part: &'a Part) -> Self {
		Self {
			name: Cow::Borrowed(name),
			kind,
			first_seen_ms: entry.first_seen_ms,
			problem: Cow::Borrowed(&part.problem),
			effect: part.effect,
		}
	}

	fn into_owned(self) -> StoredProblem<'static> {
		StoredProblem {
			name: Cow::Owned(self.name.into_owned()),
			kind: self.kind,
			first_seen_ms: self.first_seen_ms,
			problem: Cow::Owned(self.problem.into_owned()),
			effect: self.effect,
		}
	}
}

/// A problem read back.
#[derive(Debug)]
pub(in crate::sync_engine) struct LoadedProblem {
	pub(in crate::sync_engine) stored: StoredProblem<'static>,
	/// The failures counted at its path, if there are any.
	pub(in crate::sync_engine) streak: Option<Streak>,
}

/// The failures counted at a path (see [`PathFailure`](crate::sync_engine::baseline::PathFailure)).
#[derive(Debug, Clone, Copy)]
pub(in crate::sync_engine) struct Streak {
	pub(in crate::sync_engine) attempts: u32,
	/// In unix milliseconds.
	pub(in crate::sync_engine) last_failure_at: i64,
	/// What is at the path in the cloud does not match its hash, and is not tried until it changes.
	pub(in crate::sync_engine) mismatched: bool,
}

impl Streak {
	/// When the path is tried again, if not at the next pass.
	fn next_try_ms(self) -> Option<u64> {
		let blocked = self.attempts >= MAX_PATH_FAILURES && !self.mismatched;
		// Negative only by a clock set before 1970.
		let failed_ms = u64::try_from(self.last_failure_at).unwrap_or(0);
		blocked.then(|| failed_ms.saturating_add(retry_interval_ms()))
	}
}

/// A change to what is kept.
#[derive(Debug)]
pub(in crate::sync_engine) enum ProblemChange {
	Put(StoredProblem<'static>),
	Remove { name: String, kind: Kind },
}

/// What the database is known to hold of a pair.
#[derive(Debug)]
pub(super) struct Saved {
	/// Its rows, each with the hash of what it says, where that is what the list said.
	rows: HashMap<(String, Kind), Option<u64>>,
	hasher: RandomState,
	/// The revision of the list it holds all of.
	revision: u64,
}

impl Saved {
	/// That it holds nothing, as a list that is empty at `revision` says.
	pub(super) fn at(revision: u64) -> Self {
		Self {
			rows: HashMap::new(),
			hasher: RandomState::new(),
			revision,
		}
	}
}

impl PairProblems {
	/// List what the database kept of the pair. To be called before its first pass.
	pub(in crate::sync_engine) fn restore(&self, loaded: Vec<LoadedProblem>) {
		if loaded.is_empty() {
			return;
		}
		self.change(|known| {
			let mut room = Room::default();
			for problem in loaded {
				known.restore(problem, &mut room);
			}
			known.trust_rows();
			// A list that is full may have left some out.
			known.more |= known.entries.len() >= MAX_PROBLEMS;
			true
		});
	}

	/// Whether the list has changed since it was saved.
	pub(in crate::sync_engine) fn unsaved(&self) -> bool {
		let known = lock(&self.known);
		known.saved.revision != known.revision
	}

	/// Bring the rows of `pair` in `store`, which must be the pair's own, up to date with the list, a
	/// batch of them at most. Answers whether there are more. On an error nothing is written, and the
	/// next call tries again.
	pub(in crate::sync_engine) fn save(
		&self,
		pair: PairId,
		store: &BaselineStore,
	) -> rusqlite::Result<bool> {
		// Whoever holds the store saves alone, so nothing older is written over this.
		let (batch, revision) = {
			let known = lock(&self.known);
			(known.changes(), known.revision)
		};
		if !batch.is_empty() {
			store.save_problems(pair, &batch)?;
		}
		let more = batch.len() >= SAVE_BATCH;
		let saved = &mut lock(&self.known).saved;
		for change in batch {
			match change {
				ProblemChange::Put(stored) => {
					let hash = saved.hasher.hash_one(&stored);
					let name = stored.name.into_owned();
					saved.rows.insert((name, stored.kind), Some(hash));
				}
				ProblemChange::Remove { name, kind } => {
					saved.rows.remove(&(name, kind));
				}
			}
		}
		if !more {
			saved.revision = revision;
		}
		Ok(more)
	}
}

impl Known {
	/// List `loaded`, if it is something this build lists and there is room for it.
	fn restore(&mut self, loaded: LoadedProblem, room: &mut Room) {
		let LoadedProblem {
			stored:
				StoredProblem {
					name,
					kind,
					first_seen_ms,
					problem,
					effect,
				},
			streak,
		} = loaded;
		let Some(key) = Key::of_item(&name).filter(|_| kind.is_of_an_item()) else {
			return;
		};
		let name = name.into_owned();
		let mut part = Part::new(problem.into_owned(), kind, 0, self.mode);
		if kind == Kind::Action {
			part.effect = effect;
			part.attempts = streak.map_or(1, |streak| streak.attempts);
			part.next_try_ms = streak.and_then(Streak::next_try_ms);
		}
		// Not the list's until it says the same.
		self.saved.rows.insert((name.clone(), kind), None);
		match self.entries.get_mut(&name) {
			Some(entry) => {
				entry.first_seen_ms = entry.first_seen_ms.min(first_seen_ms);
				entry.parts.insert(kind, part);
			}
			None => {
				self.insert(name, Entry::new(key, first_seen_ms, kind, part), room);
			}
		}
	}

	/// Take the rows just read for what the list says now. One with a cause, say, that only a newer
	/// build knows stays as that wrote it until the problem changes.
	fn trust_rows(&mut self) {
		let Self { entries, saved, .. } = self;
		for ((name, kind), hash) in &mut saved.rows {
			if let Some(entry) = entries.get(name)
				&& let Some(part) = entry.parts.get(kind)
			{
				let stored = StoredProblem::of(name, entry, *kind, part);
				*hash = Some(saved.hasher.hash_one(stored));
			}
		}
	}

	/// What the database does not have as the list does, [`SAVE_BATCH`] at most. What it is to let go
	/// of first, so that it never holds many more rows than the list does.
	fn changes(&self) -> Vec<ProblemChange> {
		let gone = self.saved.rows.keys().filter(|(name, kind)| {
			self.entries
				.get(name)
				.is_none_or(|entry| !entry.parts.contains_key(kind))
		});
		let stored = self.entries.iter().flat_map(|(name, entry)| {
			entry
				.parts
				.iter()
				.filter(|(kind, _)| kind.is_of_an_item())
				.map(move |(kind, part)| StoredProblem::of(name, entry, *kind, part))
		});
		let changed = stored.filter(|stored| {
			// Owned for the lookup alone.
			let row = (stored.name.clone().into_owned(), stored.kind);
			self.saved.rows.get(&row) != Some(&Some(self.saved.hasher.hash_one(stored)))
		});
		gone.map(|(name, kind)| ProblemChange::Remove {
			name: name.clone(),
			kind: *kind,
		})
		.chain(changed.map(|stored| ProblemChange::Put(stored.into_owned())))
		.take(SAVE_BATCH)
		.collect()
	}
}
