//! Which of the problems remembered of a pair a pass's read shows to have ended (see
//! [`PassProblems`](super::super::problem::PassProblems)). What the pass then met again, or failed
//! at, has not: it is only here that nothing else keeps it.
//!
//! | Kind | Ended by a read that |
//! |---|---|
//! | [`Unread`](Kind::Unread) | was whole and read the path |
//! | [`Root`](Kind::Root) | was whole and read the root |
//! | [`Checked`](Kind::Checked) | looked at the path, whole or not |
//! | [`Cloud`](Kind::Cloud) | was whole and had a view of the cloud to be believed |
//! | [`Action`](Kind::Action) | was whole, can be believed of the path, and plans no such action there |
//! | [`UserIgnore`](Kind::UserIgnore) | was any |
//!
//! And by one that finds the path ignored. A side that is wholly empty, though the pair has synced
//! items and propagates deletions, was not read, as on a volume that is not mounted.

use std::{
	collections::{BTreeMap, BTreeSet},
	panic::{AssertUnwindSafe, catch_unwind},
};

use chrono::{DateTime, Utc};

use super::{
	super::{
		baseline::PairId,
		facts,
		observe::{LocalObservation, LocalObservations},
		plan::{self, SyncAction},
		problem::{Effect, Kind, Remembered, SyncProblemCause, SyncProblemSubject},
		scan::collision_key,
		stage::{Rows, Screen},
	},
	Prepared,
	settled::{Believed, cloud_listed, local_emptied},
	unread::Unread,
};

/// The local paths a change-scoped pass looked at again.
#[derive(Debug, Default)]
pub(super) struct Rechecked {
	/// What is there, at them and under them.
	found: BTreeSet<String>,
	/// Nothing is there, as far as can be told: a link that leads nowhere looks the same.
	gone: BTreeSet<String>,
}

impl Rechecked {
	pub(super) fn of(observations: &LocalObservations) -> Self {
		let mut this = Self::default();
		for (path, observation) in &observations.observed {
			let paths = match observation {
				LocalObservation::Dir(scan) if !scan.complete => continue,
				LocalObservation::Dir(_)
				| LocalObservation::File { .. }
				| LocalObservation::Hidden(_) => &mut this.found,
				LocalObservation::Absent(_) => &mut this.gone,
			};
			// Owned past the observations, which the pass takes apart.
			paths.insert(path.clone());
		}
		this
	}

	fn covers(&self, remembered: &Remembered) -> bool {
		let path = remembered.rel_path.as_str();
		// The pair's root is above every path, but is no path's ancestor.
		self.found.contains("")
			|| plan::at_or_under_root(&self.found, path)
			|| plan::ancestors(path).any(|at| self.gone.contains(at))
			|| (remembered.cause != SyncProblemCause::LinkUnusable && self.gone.contains(path))
	}
}

/// What a pass's read says of the pair as a whole, kept for its end.
#[derive(Debug, Clone, Copy)]
pub(super) struct ReadExtent {
	/// Both sides were read whole, as far as they could be.
	pub(super) whole: bool,
	/// When they had been, in unix milliseconds, if what was read can be believed.
	pub(super) checked_at_ms: Option<u64>,
	/// The local scan missed something; `None` where the read does not say.
	pub(super) scan_incomplete: Option<bool>,
	/// The view of the cloud converged.
	pub(super) cloud_converged: bool,
}

impl ReadExtent {
	/// That of the read of `prep`, which ended at `read_at`; `root_unavailable` says that the pair's
	/// local root cannot be read.
	pub(super) fn of(prep: &Prepared, root_unavailable: bool, read_at: DateTime<Utc>) -> Self {
		let whole = !prep.read.is_scoped();
		let checked = whole && cloud_listed(prep) && !root_unavailable && !local_emptied(prep);
		let scan = &prep.local_scan;
		// A change-scoped read counts as incomplete also where a whole one has fallen due meanwhile.
		let misses_nothing_known = !whole && scan.gaps.all().is_some_and(<[_]>::is_empty);
		Self {
			whole,
			// Negative only by a clock set before 1970.
			checked_at_ms: checked.then(|| u64::try_from(read_at.timestamp_millis()).unwrap_or(0)),
			scan_incomplete: if scan.complete {
				Some(false)
			} else {
				(!misses_nothing_known).then_some(true)
			},
			cloud_converged: prep.remote_converged,
		}
	}
}

/// What a pass weighs its read against.
pub(super) struct Questions {
	/// What is remembered of the pair.
	pub(super) remembered: Vec<Remembered>,
	/// What the read did not see.
	pub(super) unread: Unread,
	/// The pair's local root cannot be read.
	pub(super) root_unavailable: bool,
}

/// What a pass's read shows.
#[derive(Debug, Default)]
pub(super) struct ReadEvidence {
	/// The remembered problems that ended, as far as the read can tell.
	pub(super) ended: Vec<Remembered>,
	/// The view of the cloud can be believed, and the local root was there to be read.
	pub(super) both_sides: bool,
}

/// What `weigh` makes of the problems remembered of `pair`. `None` where it fails, or panics, which is
/// no failure of the pass: nothing it plans or applies depends on it.
pub(super) fn weighed<T>(pair: PairId, weigh: impl FnOnce() -> rusqlite::Result<T>) -> Option<T> {
	// It only reads what it is lent.
	match catch_unwind(AssertUnwindSafe(weigh)) {
		Ok(Ok(weighed)) => Some(weighed),
		Ok(Err(error)) => {
			tracing::warn!("sync pair {pair}: weighing its known problems failed: {error}");
			None
		}
		Err(_) => {
			tracing::error!("sync pair {pair}: weighing its known problems panicked");
			None
		}
	}
}

impl Questions {
	/// What the read of `prep` shows, where `plan` is all the pass plans, before anything is screened
	/// out of it, or `None` where that is nothing.
	pub(super) fn weigh(
		self,
		prep: &Prepared,
		plan: Option<&Screen>,
	) -> rusqlite::Result<ReadEvidence> {
		let Self {
			remembered,
			unread,
			root_unavailable,
		} = self;
		let whole = !prep.read.is_scoped();
		let cloud_listed = cloud_listed(prep);
		let root_read = !root_unavailable && !local_emptied(prep);
		let read_whole = whole && root_read;
		let (actions, items): (Vec<_>, Vec<_>) = remembered
			.into_iter()
			.partition(|remembered| remembered.kind == Kind::Action);
		let mut ended: Vec<Remembered> = items
			.into_iter()
			.filter(|remembered| {
				let path = remembered.rel_path.as_str();
				let read = || read_whole && !unread.hides(path);
				match remembered.kind {
					Kind::Unread => read() || prep.ignores(path),
					Kind::Checked => {
						read() || prep.ignores(path) || prep.rechecked.covers(remembered)
					}
					Kind::Cloud => {
						(cloud_listed && (whole || reread(prep, remembered))) || prep.ignores(path)
					}
					Kind::Root => read_whole,
					Kind::UserIgnore => true,
					// Weighed below, and by how the pass ends.
					Kind::Action | Kind::Pair => false,
				}
			})
			.collect();
		ended.extend(unplanned(prep, plan, actions, unread)?);
		Ok(ReadEvidence {
			ended,
			both_sides: cloud_listed && root_read,
		})
	}
}

/// Whether `remembered`, of the cloud, is of something every pass reads anew, change-scoped or not: a
/// synced rule file. The rest a change-scoped pass carries from the last whole read, and drops where a
/// change is announced, seen again or not (see [`facts::PairFacts::merge_remote_view`]).
fn reread(prep: &Prepared, remembered: &Remembered) -> bool {
	remembered.subject == SyncProblemSubject::IgnoreFile
		&& prep.baseline.contains_key(&remembered.rel_path)
}

/// Those of `actions`, which failed once, whose like the pass does not plan any more.
fn unplanned(
	prep: &Prepared,
	plan: Option<&Screen>,
	actions: Vec<Remembered>,
	unread: Unread,
) -> rusqlite::Result<Vec<Remembered>> {
	if actions.is_empty() || prep.read.is_scoped() {
		return Ok(Vec::new());
	}
	let (mut ended, actions): (Vec<_>, Vec<_>) = actions
		.into_iter()
		.partition(|action| prep.ignores(&action.rel_path));
	let Some(believed) = Believed::of(prep, unread) else {
		return Ok(ended);
	};
	// By what they do, folded, as the cloud takes two names that differ only in case for one. What it
	// is not known of may be anything.
	let mut unplanned: BTreeMap<Option<Effect>, BTreeSet<String>> = BTreeMap::new();
	for action in &actions {
		let folded = collision_key(&action.rel_path);
		if believed.at(&action.rel_path, &folded) {
			unplanned.entry(action.effect).or_default().insert(folded);
		}
	}
	if let Some(plan) = plan
		&& !unplanned.is_empty()
	{
		plan.each_while(Rows::All, |action| {
			if matches!(action, SyncAction::AdoptBaseline { .. }) {
				return true;
			}
			let (from, to) = action.endpoints();
			let does = Effect::of(&action);
			unplanned.retain(|effect, paths| {
				// A move may be of what failed, and takes what is under a directory along.
				if from != to || effect.is_none() || *effect == does {
					facts::prune_set(paths, &collision_key(from));
					facts::prune_set(paths, &collision_key(to));
				} else if matches!(action, SyncAction::Conflict { .. }) {
					// Nothing under it is planned until it is resolved, whatever is needed there.
					facts::prune_under(paths, &collision_key(from));
				}
				!paths.is_empty()
			});
			!unplanned.is_empty()
		})?;
	}
	ended.extend(actions.into_iter().filter(|action| {
		unplanned
			.get(&action.effect)
			.is_some_and(|paths| paths.contains(&collision_key(&action.rel_path)))
	}));
	Ok(ended)
}
