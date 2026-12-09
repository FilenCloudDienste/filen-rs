//! What is wrong with a pair, remembered from pass to pass, for
//! [`SyncEngine::list_problems`](crate::sync_engine::SyncEngine::list_problems).
//!
//! A pass sees only part of what is wrong: it may read no more than what changed, or stop short. So
//! any pass may add a problem, and only evidence that it ended takes one off again, which a pass has
//! only if it ran to its end (see [`PassEnd`]). What counts as evidence is the problem's [`Kind`]'s
//! to say. Of an item, the engine weighs it as the pass reads (its `evidence` module); of the pair as
//! a whole, [`PairEvidence`] does.
//!
//! The list only tells. Nothing that plans or applies a sync reads it, so one that is wrong shows the
//! wrong thing and does no harm. It is kept in memory, behind a lock nothing waits under, so asking
//! for it waits for no pass. The database keeps a copy of it, for a restart (see [`stored`]).

use std::{
	borrow::Cow,
	collections::{BTreeMap, HashMap, HashSet, btree_map, hash_map},
	mem,
	sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError},
};

use chrono::Utc;
use filen_macros::js_type;

use self::stored::Saved;
pub(in crate::sync_engine) use self::stored::{
	LoadedProblem, MAX_STORED, ProblemChange, StoredProblem, Streak,
};
use super::{
	Effect, Key, Kind, Listed, ListedProblem, MAX_PROBLEMS, SyncProblem, SyncProblemCause,
	SyncProblemSubject, Tried, of_pass, rank,
};
use crate::{
	Error,
	sync_engine::{
		PATH_FAILURE_RETRY_INTERVAL, SyncEvent, SyncMode,
		baseline::PairId,
		engine::MAX_PATH_FAILURES,
		plan::{SyncAction, ancestors, moved_path},
	},
};

mod stored;

/// A problem the engine remembers of a pair (see
/// [`SyncEngine::list_problems`](crate::sync_engine::SyncEngine::list_problems)).
#[js_type(export, no_deser, napi)]
pub struct SyncKnownProblem {
	/// What the problem is called, for
	/// [`SyncEngine::get_problem`](crate::sync_engine::SyncEngine::get_problem): the same on every pass
	/// and after a restart, for as long as it is the same thing that is wrong, though a pass may say
	/// otherwise why. A directory's rename changes it for what is in the directory. Not to be parsed.
	pub key: String,
	/// What is wrong, as the last pass to meet it said.
	pub problem: SyncProblem,
	/// When it was first met, in unix milliseconds.
	pub first_seen_ms: u64,
	/// How many times running the engine failed at the item. 0 for what is not a failed action.
	pub attempts: u32,
	/// When the engine tries the item again, in unix milliseconds: not before then, and at the next
	/// pass after. `None` is the next pass, for what trying again may end.
	pub next_try_ms: Option<u64>,
	/// Whether a retry was asked for ([`retry_path`](crate::sync_engine::SyncEngine::retry_path) or
	/// [`retry_all`](crate::sync_engine::SyncEngine::retry_all)) that no pass begun since has got to.
	/// Not kept over a restart.
	pub retry_pending: bool,
}

/// How many problems of a pair have one cause (see [`SyncProblemPage::groups`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[js_type(export, no_deser, no_default, napi)]
pub struct SyncProblemGroup {
	/// The cause.
	pub cause: SyncProblemCause,
	/// How many problems have it.
	pub count: u64,
}

/// A page of a pair's problems (see
/// [`SyncEngine::list_problems`](crate::sync_engine::SyncEngine::list_problems)).
#[js_type(export, no_deser, napi)]
pub struct SyncProblemPage {
	/// The problems of the page: those of the pair as a whole and of the ignore rules that apply to
	/// all of it first, then those that hold its deletions, then the rest, each in path order.
	pub problems: Vec<SyncKnownProblem>,
	/// How many problems all the pages have together.
	pub total: u64,
	/// Whether there are more than the engine remembers of a pair, which is 10,000.
	pub more: bool,
	/// Every cause the pair has a problem of, whatever the page was asked for.
	pub groups: Vec<SyncProblemGroup>,
	/// Whether every deletion of the pair is held, as its local folder could not be read whole (see
	/// [`GuardReason::ScanIncomplete`](crate::sync_engine::GuardReason::ScanIncomplete)). Others may
	/// hold them too.
	pub deletions_on_hold: bool,
	/// When a pass last read both sides whole, in unix milliseconds, and ran to its end; `None` where
	/// none has since the engine was opened, and the problems may be those of an earlier time. One that
	/// found the local folder gone, or a side emptied whose deletions it would propagate, has not.
	pub checked_at_ms: Option<u64>,
	/// Another on every change to the pair's problems. Where it differs from one page to the next, the
	/// pages do not add up to the list.
	pub revision: u64,
}

/// The problems remembered of every pair of an engine.
#[derive(Debug, Default)]
pub(in crate::sync_engine) struct KnownProblems {
	pairs: Mutex<HashMap<PairId, Arc<PairProblems>>>,
}

impl KnownProblems {
	/// Remember the problems of `pair`, which syncs in `mode`, from here on, if they are not yet.
	pub(in crate::sync_engine) fn add_pair(&self, pair: PairId, mode: SyncMode) {
		if let hash_map::Entry::Vacant(entry) = lock(&self.pairs).entry(pair) {
			entry.insert(Arc::new(PairProblems::new(mode)));
		}
	}

	/// Forget `pair` and its problems. A pass of it that is still running adds to them no more.
	pub(in crate::sync_engine) fn remove_pair(&self, pair: PairId) {
		lock(&self.pairs).remove(&pair);
	}

	/// The problems of `pair`, if it is a pair.
	pub(in crate::sync_engine) fn of(&self, pair: PairId) -> Option<Arc<PairProblems>> {
		lock(&self.pairs).get(&pair).map(Arc::clone)
	}

	/// A pass of `pair` begins. To be called before anything else of the pass: a retry asked for from
	/// here on waits for a later one.
	pub(in crate::sync_engine) fn begin_pass(&self, pair: PairId) -> PassProblems {
		let problems = self.of(pair).unwrap_or_else(|| {
			// No pair, so the pass fails, and nobody asks.
			Arc::new(PairProblems::new(SyncMode::TwoWay))
		});
		let number = {
			let mut known = lock(&problems.known);
			known.passes += 1;
			known.passes
		};
		PassProblems {
			problems,
			number,
			local_moves: OnceLock::new(),
		}
	}
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
	// Whoever panicked under it left at worst a problem too few or too many.
	mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn now_ms() -> u64 {
	// Negative only by a clock set before 1970.
	u64::try_from(Utc::now().timestamp_millis()).unwrap_or(0)
}

fn retry_interval_ms() -> u64 {
	u64::try_from(PATH_FAILURE_RETRY_INTERVAL.as_millis()).unwrap_or(u64::MAX)
}

/// The problems remembered of one pair.
#[derive(Debug)]
pub(in crate::sync_engine) struct PairProblems {
	known: Mutex<Known>,
}

impl PairProblems {
	fn new(mode: SyncMode) -> Self {
		let revision = 1;
		Self {
			known: Mutex::new(Known {
				entries: BTreeMap::new(),
				more: false,
				mode,
				scan_incomplete: false,
				checked_at_ms: None,
				revision,
				passes: 0,
				saved: Saved::at(revision),
			}),
		}
	}

	/// Make `change`, which says whether it changed anything a page shows.
	fn change(&self, change: impl FnOnce(&mut Known) -> bool) {
		let mut known = lock(&self.known);
		if change(&mut known) {
			known.revision += 1;
		}
	}

	/// The pair syncs in `mode` from here on.
	pub(in crate::sync_engine) fn set_mode(&self, mode: SyncMode) {
		self.change(|known| {
			let held = known.deletions_on_hold();
			known.mode = mode;
			let mut changed = known.deletions_on_hold() != held;
			for (kind, part) in known
				.entries
				.values_mut()
				.flat_map(|entry| &mut entry.parts)
			{
				changed |= part.hold(mode, *kind);
			}
			changed
		});
	}

	/// A retry was asked for of what is at `rel_path`, or of everything. To be called once the engine's
	/// next pass is sure to make it.
	pub(in crate::sync_engine) fn retry(&self, rel_path: Option<&str>) {
		self.change(|known| {
			let asked = known.passes;
			let mut changed = false;
			for entry in known.entries.values_mut() {
				if rel_path.is_none_or(|rel_path| entry.is_at(rel_path)) {
					changed |= entry.retry.replace(asked).is_none();
				}
			}
			changed
		});
	}

	/// The problems of `cause`, or of all, from the `offset`th on, `limit` at most.
	pub(in crate::sync_engine) fn page(
		&self,
		cause: Option<SyncProblemCause>,
		offset: usize,
		limit: usize,
	) -> SyncProblemPage {
		let known = lock(&self.known);
		let listed = known.listed();
		let mut groups: Vec<SyncProblemGroup> = Vec::new();
		for entry in &listed {
			match groups
				.iter_mut()
				.find(|group| group.cause == entry.problem.cause)
			{
				Some(group) => group.count += 1,
				None => groups.push(SyncProblemGroup {
					cause: entry.problem.cause,
					count: 1,
				}),
			}
		}
		let total = groups
			.iter()
			.filter(|group| cause.is_none_or(|cause| group.cause == cause))
			.map(|group| group.count)
			.sum();
		SyncProblemPage {
			problems: listed
				.iter()
				.filter(|entry| cause.is_none_or(|cause| entry.problem.cause == cause))
				.skip(offset)
				.take(limit)
				.map(Shown::to_known)
				.collect(),
			total,
			more: known.more,
			groups,
			deletions_on_hold: known.deletions_on_hold(),
			checked_at_ms: known.checked_at_ms,
			revision: known.revision,
		}
	}

	/// The problem called `key`.
	pub(in crate::sync_engine) fn get(&self, key: &str) -> Option<SyncKnownProblem> {
		let known = lock(&self.known);
		let (name, entry) = known.entries.get_key_value(key)?;
		entry.shown(name).as_ref().map(Shown::to_known)
	}
}

/// What is known of a pair.
#[derive(Debug)]
struct Known {
	/// By name (see [`Key::name`]), [`MAX_PROBLEMS`] at most.
	entries: BTreeMap<String, Entry>,
	more: bool,
	mode: SyncMode,
	/// The last pass's local scan was.
	scan_incomplete: bool,
	checked_at_ms: Option<u64>,
	revision: u64,
	/// How many passes have begun, which is also the last one's number.
	passes: u64,
	saved: Saved,
}

/// One thing that is wrong.
#[derive(Debug)]
struct Entry {
	key: Key<'static>,
	first_seen_ms: u64,
	/// A retry was asked for when this many passes had begun.
	retry: Option<u64>,
	/// What is wrong with it, by what ends that. Never empty.
	parts: BTreeMap<Kind, Part>,
}

/// One way something is wrong.
#[derive(Debug)]
struct Part {
	problem: SyncProblem,
	/// The number of the last pass to say so.
	seen: u64,
	/// The number of the pass that failed at it as it ran, until that pass ends with a list of its own.
	provisional: Option<u64>,
	/// Of a failed action: what it does, if that is known.
	effect: Option<Effect>,
	/// Of a failed action: how many times running.
	attempts: u32,
	/// Of a failed action: when it is tried again, if not at the next pass.
	next_try_ms: Option<u64>,
	/// Of a failed action: the number of the last pass that tried it.
	failed_in: u64,
}

impl Part {
	/// A part of `kind` the pass numbered `seen` met first, in a pair that syncs in `mode`.
	fn new(problem: SyncProblem, kind: Kind, seen: u64, mode: SyncMode) -> Self {
		let mut part = Self {
			problem,
			seen,
			provisional: None,
			effect: None,
			attempts: 0,
			next_try_ms: None,
			failed_in: 0,
		};
		part.hold(mode, kind);
		part
	}

	/// Say whether it holds the deletions of a pair in `mode`, which a pass that ran as the mode was
	/// changed may not know. Answers whether that says something else.
	fn hold(&mut self, mode: SyncMode, kind: Kind) -> bool {
		let holds = match kind {
			Kind::Root | Kind::Unread => mode.propagates_deletes(),
			Kind::Pair | Kind::UserIgnore | Kind::Checked | Kind::Cloud | Kind::Action => false,
		};
		mem::replace(&mut self.problem.holds_deletions, holds) != holds
	}

	/// Take in what the pass numbered `pass` said of the failed action. Answers whether that shows.
	fn try_again(&mut self, tried: Tried, pass: u64, now_ms: u64) -> bool {
		let before = (self.attempts, self.next_try_ms);
		self.effect = tried.effect.or(self.effect);
		let again = tried.in_this_pass && self.failed_in != pass;
		self.attempts = tried.attempts.unwrap_or_else(|| {
			self.attempts
				.saturating_add(u32::from(again || self.attempts == 0))
		});
		self.next_try_ms = tried.retries_at_ms.or_else(|| {
			// As the engine stops trying a path (`streak_blocks`).
			let blocked = tried
				.attempts
				.is_some_and(|attempts| attempts >= MAX_PATH_FAILURES);
			blocked.then(|| now_ms.saturating_add(retry_interval_ms()))
		});
		if tried.in_this_pass {
			self.failed_in = pass;
		}
		(self.attempts, self.next_try_ms) != before
	}
}

/// An entry as it is shown.
struct Shown<'k> {
	name: &'k str,
	entry: &'k Entry,
	problem: &'k SyncProblem,
	holds_deletions: bool,
}

impl Shown<'_> {
	fn rank(&self) -> u8 {
		rank(self.problem, self.holds_deletions)
	}

	fn to_known(&self) -> SyncKnownProblem {
		let action = self.entry.parts.get(&Kind::Action);
		SyncKnownProblem {
			// Owned by the caller, as the problem is.
			key: self.name.to_owned(),
			problem: SyncProblem {
				holds_deletions: self.holds_deletions,
				..self.problem.clone()
			},
			first_seen_ms: self.entry.first_seen_ms,
			attempts: action.map_or(0, |action| action.attempts),
			next_try_ms: action.and_then(|action| action.next_try_ms),
			retry_pending: self.entry.retry.is_some(),
		}
	}
}

impl Entry {
	fn new(key: Key<'static>, first_seen_ms: u64, kind: Kind, part: Part) -> Self {
		Self {
			key,
			first_seen_ms,
			retry: None,
			parts: BTreeMap::from([(kind, part)]),
		}
	}

	/// Whether what is wrong is at `rel_path`.
	fn is_at(&self, rel_path: &str) -> bool {
		self.parts
			.values()
			.any(|part| part.problem.rel_path == rel_path)
	}

	fn shown<'k>(&'k self, name: &'k str) -> Option<Shown<'k>> {
		let part = self.parts.values().next()?;
		Some(Shown {
			name,
			entry: self,
			problem: &part.problem,
			holds_deletions: self.parts.values().any(|part| part.problem.holds_deletions),
		})
	}

	/// The pass numbered `pass` got to it, which is what a retry asked for before that waits for.
	/// Answers whether one did.
	fn reach(&mut self, pass: u64) -> bool {
		self.retry.take_if(|asked| *asked < pass).is_some()
	}
}

/// Which pass says something.
#[derive(Clone, Copy)]
struct Pass {
	number: u64,
	/// It read both sides whole.
	whole: bool,
}

/// What a full list lets go of for something that comes before it.
#[derive(Default)]
struct Room {
	/// The entries by rank, the last to go first, once the list was found full.
	evictable: Option<Vec<(u8, String)>>,
	/// Something was left out or let go of.
	short: bool,
}

impl Room {
	/// Make room in `entries` for one more of `rank`, if there is any for it.
	fn make(&mut self, entries: &mut BTreeMap<String, Entry>, rank: u8) -> bool {
		if entries.len() < MAX_PROBLEMS {
			return true;
		}
		self.short = true;
		let evictable = self.evictable.get_or_insert_with(|| {
			let mut ranked: Vec<(u8, String)> = entries
				.iter()
				.filter_map(|(name, entry)| Some((entry.shown(name)?.rank(), name.clone())))
				.collect();
			ranked.sort_unstable();
			ranked
		});
		while let Some((_, name)) = evictable.pop_if(|(last, _)| *last > rank) {
			if entries.remove(&name).is_some() {
				return true;
			}
		}
		false
	}
}

impl Known {
	fn deletions_on_hold(&self) -> bool {
		self.scan_incomplete && self.mode.propagates_deletes()
	}

	/// The entries in the order they are listed.
	fn listed(&self) -> Vec<Shown<'_>> {
		let mut listed: Vec<Shown<'_>> = self
			.entries
			.iter()
			.filter_map(|(name, entry)| entry.shown(name))
			.collect();
		// Two at one path are in the order of their names, as they were.
		listed.sort_by(|a, b| {
			a.rank()
				.cmp(&b.rank())
				.then_with(|| a.problem.rel_path.cmp(&b.problem.rel_path))
		});
		listed
	}

	/// Take in `listed`, which `pass` met. Answers whether that changed anything a page shows.
	fn note(&mut self, listed: &ListedProblem, pass: Pass, now_ms: u64, room: &mut Room) -> bool {
		let ListedProblem {
			key,
			kind,
			tried,
			problem,
		} = listed;
		let name = key.name();
		let mode = self.mode;
		// Owned by the list, which outlives the pass.
		let mut met = Part::new(problem.clone(), *kind, pass.number, mode);
		let Some(entry) = self.entries.get_mut(&name) else {
			if let Some(tried) = tried {
				met.try_again(*tried, pass.number, now_ms);
			}
			return self.insert(name, Entry::new(key.clone(), now_ms, *kind, met), room);
		};
		let reached = match (kind, tried) {
			(Kind::Pair, _) => true,
			(_, Some(tried)) => tried.in_this_pass,
			(_, None) => pass.whole,
		};
		let mut changed = reached && entry.reach(pass.number);
		match entry.parts.entry(*kind) {
			btree_map::Entry::Vacant(part) => {
				if let Some(tried) = tried {
					met.try_again(*tried, pass.number, now_ms);
				}
				part.insert(met);
				changed = true;
			}
			btree_map::Entry::Occupied(part) => {
				let part = part.into_mut();
				// A pass begun since has said so already, and knows better.
				if part.seen > pass.number {
					return changed;
				}
				part.seen = pass.number;
				part.provisional = None;
				// A pass that read only what changed carries on what it did not look at by little more
				// than its path.
				let carried =
					*kind == Kind::Unread && !pass.whole && part.problem.cause == met.problem.cause;
				if !carried && part.problem != met.problem {
					part.problem = met.problem;
					changed = true;
				}
				if let Some(tried) = tried {
					changed |= part.try_again(*tried, pass.number, now_ms);
				}
			}
		}
		changed
	}

	/// Add `entry` as `name`, if there is room for it. Answers whether that changed anything.
	fn insert(&mut self, name: String, entry: Entry, room: &mut Room) -> bool {
		let Some(rank) = entry.shown(&name).map(|shown| shown.rank()) else {
			return false;
		};
		if !room.make(&mut self.entries, rank) {
			return !mem::replace(&mut self.more, true);
		}
		self.more |= room.short;
		self.entries.insert(name, entry);
		true
	}

	/// An action at `rel_path` failed in `pass`, which is still running, with `error`.
	fn note_failing(
		&mut self,
		rel_path: &str,
		error: &str,
		cause: SyncProblemCause,
		pass: Pass,
	) -> bool {
		let (key, kind, mut problem) = if cause.is_pair_wide() {
			let problem = SyncProblem::pair_wide(cause, error.to_owned());
			(Key::Pair(cause), Kind::Pair, problem)
		} else {
			// It could not be carried out for want of its directory, which is listed.
			let covered = ancestors(rel_path).any(|at| {
				self.entries
					.get(&at_path(at).name())
					.and_then(|entry| entry.parts.get(&Kind::Action))
					.is_some_and(|part| part.failed_in == pass.number)
			});
			if covered {
				return false;
			}
			let problem = SyncProblem::new(
				cause,
				SyncProblemSubject::Item,
				rel_path.to_owned(),
				error.to_owned(),
			);
			(at_path(rel_path).into_owned(), Kind::Action, problem)
		};
		let tried = (kind == Kind::Action).then_some(Tried {
			effect: None,
			attempts: None,
			retries_at_ms: None,
			in_this_pass: true,
		});
		let part = self
			.entries
			.get(&key.name())
			.and_then(|entry| entry.parts.get(&kind));
		// Also of what it failed at before, in another way.
		let provisional = part.is_none_or(|part| part.provisional == Some(pass.number));
		if part.is_none() && kind == Kind::Action && self.entries.len() >= MAX_PROBLEMS {
			// Left to the list at the pass's end, rather than weighed against all there are each time.
			return !mem::replace(&mut self.more, true);
		}
		if let Some(part) = part {
			// What the item is, the event does not say.
			problem.subject = part.problem.subject;
			problem.side = part.problem.side;
		}
		let listed = ListedProblem {
			key,
			kind,
			tried,
			problem,
		};
		let changed = self.note(&listed, pass, now_ms(), &mut Room::default());
		if provisional
			&& let Some(part) = self
				.entries
				.get_mut(&listed.key.name())
				.and_then(|entry| entry.parts.get_mut(&kind))
		{
			part.provisional = Some(pass.number);
		}
		changed
	}

	/// The directory at `from` is at `to` now.
	fn rename(&mut self, from: &str, to: &str) -> bool {
		let moved: Vec<(String, Key<'static>)> = self
			.entries
			.iter()
			.filter_map(|(name, entry)| Some((name.clone(), entry.key.moved(from, to)?)))
			.collect();
		let changed = !moved.is_empty();
		// All out before any goes back, as one may go where another was.
		let moved: Vec<(Key<'static>, Entry)> = moved
			.into_iter()
			.filter_map(|(name, key)| Some((key, self.entries.remove(&name)?)))
			.collect();
		for (key, mut entry) in moved {
			for part in entry.parts.values_mut() {
				if let Some(rel_path) = moved_path(&part.problem.rel_path, from, to) {
					part.problem.rel_path = rel_path;
				}
			}
			let name = key.name();
			entry.key = key;
			match self.entries.entry(name) {
				btree_map::Entry::Vacant(vacant) => {
					vacant.insert(entry);
				}
				btree_map::Entry::Occupied(there) => there.into_mut().absorb(entry),
			}
		}
		changed
	}

	/// Take the part of `kind` off the entry called `name`, and the entry with the last one, unless a
	/// pass begun after the one numbered `pass` has met it. Answers whether it did.
	fn end(&mut self, name: &str, kind: Kind, pass: u64) -> bool {
		let Some(entry) = self.entries.get_mut(name) else {
			return false;
		};
		if entry.parts.get(&kind).is_none_or(|part| part.seen > pass) {
			return false;
		}
		entry.parts.remove(&kind);
		if entry.parts.is_empty() {
			self.entries.remove(name);
		}
		true
	}

	/// Take off what the pass numbered `pass` met as it ran and did not list as it ended.
	fn end_provisional(&mut self, pass: u64) -> bool {
		let before = self.entries.len();
		let mut changed = false;
		self.entries.retain(|_, entry| {
			entry.parts.retain(|_, part| {
				let stays = part.provisional != Some(pass);
				changed |= !stays;
				stays
			});
			!entry.parts.is_empty()
		});
		changed || self.entries.len() != before
	}
}

impl Entry {
	/// Take in `other`, which was found to be the same thing.
	fn absorb(&mut self, other: Entry) {
		self.first_seen_ms = self.first_seen_ms.min(other.first_seen_ms);
		self.retry = self.retry.max(other.retry);
		for (kind, part) in other.parts {
			self.parts.entry(kind).or_insert(part);
		}
	}
}

fn at_path(rel_path: &str) -> Key<'_> {
	Key::At(Cow::Borrowed(rel_path))
}

/// A remembered problem of an item, for a pass to weigh what it read against.
#[derive(Debug, Clone)]
pub(in crate::sync_engine) struct Remembered {
	name: String,
	pub(in crate::sync_engine) kind: Kind,
	/// The path the problem is at; `""` is the pair's root, and what has no path.
	pub(in crate::sync_engine) rel_path: String,
	pub(in crate::sync_engine) subject: SyncProblemSubject,
	pub(in crate::sync_engine) cause: SyncProblemCause,
	/// What the action that failed does, where that is known.
	pub(in crate::sync_engine) effect: Option<Effect>,
}

/// The problems of a pair as one of its passes adds to them and takes off them.
#[derive(Debug)]
pub(in crate::sync_engine) struct PassProblems {
	/// `Arc`: those of a pair removed under the pass are the pass's alone.
	problems: Arc<PairProblems>,
	number: u64,
	/// The local directory moves of the pass, which what it could not read is listed at the near end of.
	local_moves: OnceLock<Vec<(String, String)>>,
}

/// How a pass that came as far as a plan ended.
#[derive(Debug)]
pub(in crate::sync_engine) struct PassEnd {
	/// It read both sides whole, as far as they could be.
	pub(in crate::sync_engine) whole: bool,
	/// When it had, in unix milliseconds, if what it read can be believed.
	pub(in crate::sync_engine) checked_at_ms: Option<u64>,
	/// Its local scan was; `None` where it does not say.
	pub(in crate::sync_engine) scan_incomplete: Option<bool>,
	/// What it has evidence of; `None` for a pass cut short, which takes nothing off the list.
	pub(in crate::sync_engine) ran: Option<Ran>,
}

/// What a pass that ran to its end has evidence of.
#[derive(Debug, Default)]
pub(in crate::sync_engine) struct Ran {
	/// The remembered problems it found ended, as far as it did not meet them again.
	pub(in crate::sync_engine) ended: Vec<Remembered>,
	/// The paths whose failed action needs nothing any more, or landed.
	pub(in crate::sync_engine) settled: Vec<String>,
	pub(in crate::sync_engine) pair: PairEvidence,
}

/// What a pass that ran to its end has evidence of for the pair as a whole.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(in crate::sync_engine) struct PairEvidence {
	/// It ended as a pass should, on a read that can be believed, whatever failed on the way for a
	/// reason of one item.
	pub(in crate::sync_engine) clean: bool,
	/// It ended as a pass should, with the cloud listed, whatever it could read of the local side.
	pub(in crate::sync_engine) served: bool,
	/// The cache had listed the cloud.
	pub(in crate::sync_engine) cloud_listed: bool,
	pub(in crate::sync_engine) landed: Landed,
}

/// What a pass carried out.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(in crate::sync_engine) struct Landed {
	pub(in crate::sync_engine) uploads: bool,
	pub(in crate::sync_engine) downloads: bool,
	/// Anything the server has a part in, transfers included.
	pub(in crate::sync_engine) remote: bool,
}

impl PairEvidence {
	/// Whether `cause` is over, where the pass did not meet it again.
	fn ends(self, cause: SyncProblemCause) -> bool {
		self.clean
			|| match cause {
				SyncProblemCause::DeviceFull => self.landed.downloads,
				SyncProblemCause::AccountFull => self.landed.uploads,
				SyncProblemCause::ServerUnreachable
				| SyncProblemCause::CertificateRejected
				| SyncProblemCause::SignedOut
				| SyncProblemCause::DriveBusy => self.served || self.landed.remote,
				SyncProblemCause::CloudFolderMissing | SyncProblemCause::CloudLoading => {
					self.cloud_listed
				}
				SyncProblemCause::AccessDenied
				| SyncProblemCause::FileInUse
				| SyncProblemCause::WriteRefused
				| SyncProblemCause::ReadOnlyDisk
				| SyncProblemCause::FileChanging
				| SyncProblemCause::LinkUnusable
				| SyncProblemCause::OutsideLink
				| SyncProblemCause::NameNotAllowed
				| SyncProblemCause::NameCollision
				| SyncProblemCause::NameUnusableHere
				| SyncProblemCause::RemoteItemUnreadable
				| SyncProblemCause::ContentMismatch
				| SyncProblemCause::ServerError
				| SyncProblemCause::IgnoreLineInvalid
				| SyncProblemCause::IgnoreFileUnusable
				| SyncProblemCause::SyncFolderUnavailable
				| SyncProblemCause::Internal
				| SyncProblemCause::Unknown => false,
			}
	}
}

impl PassProblems {
	/// Those of the pair.
	pub(in crate::sync_engine) fn of_pair(&self) -> &Arc<PairProblems> {
		&self.problems
	}

	/// The pass reports `event`: what it failed at is listed before anybody hears of it.
	pub(in crate::sync_engine) fn note_event(&self, event: &SyncEvent) {
		if let SyncEvent::ActionFailed(failure) = event {
			let error = failure.error.to_string();
			self.problems.change(|known| {
				known.note_failing(&failure.rel_path, &error, failure.cause, self.pass(false))
			});
		}
	}

	/// The pass failed outright, with `error`.
	pub(in crate::sync_engine) fn fail(&self, error: &Error) {
		let cause = of_pass(error);
		let listed = ListedProblem {
			key: Key::Pair(cause),
			kind: Kind::Pair,
			tried: None,
			problem: SyncProblem::pair_wide(cause, error.to_string()),
		};
		self.problems
			.change(|known| known.note(&listed, self.pass(false), now_ms(), &mut Room::default()));
	}

	/// Follow the directory moves `moves` of the pass, in their order. What it read names everything by
	/// where it is after them, whether or not they land.
	pub(in crate::sync_engine) fn follow(&self, moves: &[SyncAction]) {
		if moves.is_empty() {
			return;
		}
		self.problems.change(|known| {
			moves.iter().fold(false, |changed, action| {
				let (from, to) = action.endpoints();
				known.rename(from, to) || changed
			})
		});
		self.local_moves.get_or_init(|| {
			moves
				.iter()
				.filter(|action| matches!(action, SyncAction::MoveLocal { .. }))
				.map(SyncAction::endpoints)
				.map(|(from, to)| (from.to_owned(), to.to_owned()))
				.collect()
		});
	}

	/// `listed`, with what the local scan met named by where the pass moves it.
	fn named<'l>(&self, listed: &'l Listed) -> Cow<'l, Listed> {
		match self.local_moves.get() {
			Some(moves) if !moves.is_empty() => {
				// Owned: the report keeps the list as it is.
				let mut named = listed.clone();
				for (from, to) in moves {
					named.rename_local(from, to);
				}
				Cow::Owned(named)
			}
			Some(_) | None => Cow::Borrowed(listed),
		}
	}

	/// The remembered problems of items, for the pass to weigh; `None` where nothing is remembered.
	pub(in crate::sync_engine) fn remembered(&self) -> Option<Vec<Remembered>> {
		let known = lock(&self.problems.known);
		if known.entries.is_empty() {
			return None;
		}
		// Owned: the pass weighs them as it screens its plan, and nobody else waits for that.
		Some(
			known
				.entries
				.iter()
				.flat_map(|(name, entry)| {
					entry.parts.iter().map(move |(kind, part)| Remembered {
						name: name.clone(),
						kind: *kind,
						rel_path: part.problem.rel_path.clone(),
						subject: part.problem.subject,
						cause: part.problem.cause,
						effect: part.effect,
					})
				})
				.filter(|remembered| remembered.kind != Kind::Pair)
				.collect(),
		)
	}

	/// The paths an action failed at, for the pass to say which of them it landed one at.
	pub(in crate::sync_engine) fn failing(&self) -> HashSet<String> {
		lock(&self.problems.known)
			.entries
			.values()
			.filter_map(|entry| entry.parts.get(&Kind::Action))
			.map(|part| part.problem.rel_path.clone())
			.collect()
	}

	/// Add `listed`, which the pass met as it read, before it applies anything. `whole` says that it
	/// read both sides whole.
	pub(in crate::sync_engine) fn add(&self, listed: &Listed, whole: bool, scan_incomplete: bool) {
		if listed.problems.is_empty() && !scan_incomplete {
			return;
		}
		let listed = self.named(listed);
		self.problems.change(|known| {
			let held = known.deletions_on_hold();
			known.scan_incomplete |= scan_incomplete;
			let mut changed = known.deletions_on_hold() != held;
			let mut room = Room::default();
			for listed in &listed.problems {
				changed |= known.note(listed, self.pass(whole), now_ms(), &mut room);
			}
			changed
		});
	}

	/// The pass ended as `end` says, with `listed` as all it met: those are remembered, and what it has
	/// evidence of the end of is not any more.
	pub(in crate::sync_engine) fn finish(&self, listed: &Listed, end: PassEnd) {
		let PassEnd {
			whole,
			checked_at_ms,
			scan_incomplete,
			ran,
		} = end;
		let pass = self.pass(whole);
		let now_ms = now_ms();
		let listed = self.named(listed);
		self.problems.change(|known| {
			let before = (known.deletions_on_hold(), known.more);
			let mut changed = false;
			let mut room = Room::default();
			// What it met again is what the rest leaves room beside, and the age of an entry is the age
			// of all that was ever wrong with it.
			let (again, new): (Vec<_>, Vec<_>) = listed
				.problems
				.iter()
				.partition(|listed| known.entries.contains_key(&listed.key.name()));
			for listed in again {
				changed |= known.note(listed, pass, now_ms, &mut room);
			}
			changed |= known.end_provisional(pass.number);
			match ran {
				Some(ran) => {
					changed |= known.take_off(&listed, ran, pass.number);
					known.scan_incomplete = scan_incomplete.unwrap_or(known.scan_incomplete);
					if checked_at_ms.is_some() {
						known.checked_at_ms = checked_at_ms;
					}
					if whole {
						known.more &= known.entries.len() >= MAX_PROBLEMS;
					}
				}
				None => known.scan_incomplete |= scan_incomplete == Some(true),
			}
			for listed in new {
				changed |= known.note(listed, pass, now_ms, &mut room);
			}
			known.more |= listed.total > listed.problems.len();
			changed || (known.deletions_on_hold(), known.more) != before
		});
	}

	fn pass(&self, whole: bool) -> Pass {
		Pass {
			number: self.number,
			whole,
		}
	}
}

impl Known {
	/// Take off what the pass numbered `pass`, which met `listed`, has evidence of the end of.
	fn take_off(&mut self, listed: &Listed, ran: Ran, pass: u64) -> bool {
		let Ran {
			ended,
			settled,
			pair,
		} = ran;
		let met = |kind| listed.problems.iter().any(|listed| listed.kind == kind);
		// A pass with no local root has nothing to carry out, so it may well not ask the server anything.
		let pair_is_well = !met(Kind::Pair) && !met(Kind::Root);
		let pair = PairEvidence {
			clean: pair.clean && pair_is_well,
			served: pair.served && pair_is_well,
			..pair
		};
		let over: Vec<(String, Kind)> = self
			.entries
			.iter()
			.filter(|(_, entry)| match entry.key {
				Key::Pair(cause) => pair.ends(cause),
				Key::UserIgnore | Key::At(_) | Key::Undecodable(_) | Key::Misplaced(_) => false,
			})
			.map(|(name, _)| (name.clone(), Kind::Pair))
			.chain(
				ended
					.into_iter()
					.map(|remembered| (remembered.name, remembered.kind)),
			)
			.chain(
				settled
					.iter()
					.map(|rel_path| (at_path(rel_path).name(), Kind::Action)),
			)
			.filter(|over| !listed.standing.contains(over))
			.collect();
		over.into_iter().fold(false, |changed, (name, kind)| {
			self.end(&name, kind, pass) || changed
		})
	}
}

#[cfg(test)]
pub(in crate::sync_engine) mod test_support;
#[cfg(test)]
mod tests;
