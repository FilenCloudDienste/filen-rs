//! The failure streaks of paths that need nothing any more, which a pass forgets: those of a file
//! deleted on both sides since it failed, say, or put back as it was synced. No action lands at such
//! a path to end its streak, which would have every pass look at the path again.

use std::collections::BTreeSet;

use super::{
	super::{
		baseline::PathFailure,
		facts,
		plan::{self, SyncAction},
		scan::collision_key,
		side::{Nodes, NodesAt},
		stage::{Rows, Screen},
	},
	Prepared,
	unread::Unread,
};

/// The failure streaks of `prep`'s pair whose paths need nothing any more, where `plan` is all the
/// pass plans, before anything is screened out of it, or `None` where that is nothing.
///
/// A streak forgotten while its path still has to be synced gives a transfer that always fails its
/// attempts all over, so one is let go of only on evidence. The pass read both sides whole, and what
/// it read can be believed of the path: it left nothing unread or undecided at, above or under it.
/// And the plan has no action at or above the path, whether or not the pass runs it, but for one that
/// records that the two sides agree. Paths are compared folded, since the cloud takes two names that
/// differ only in case for one.
///
/// An item of the cloud that cannot be decoded or placed may be the one missing from the path. It is
/// not waited for, as it may stay so for good: one that turns up after all is tried anew.
///
/// A path the ignore rules hide is one that needs nothing. A hash mismatch is no such streak: only
/// [`Prepared::release_changed_mismatches`] lets go of one.
pub(super) fn settled_streaks(
	prep: &Prepared,
	plan: Option<&Screen>,
) -> rusqlite::Result<Vec<(String, PathFailure)>> {
	if prep.streaks.is_empty() {
		return Ok(Vec::new());
	}
	let Some(believed) = Believed::of(prep, Unread::of(prep)) else {
		return Ok(Vec::new());
	};
	let folded: Vec<String> = prep
		.streaks
		.iter()
		.map(|(path, _)| collision_key(path))
		.collect();
	// Owned, as the plan takes paths out of it.
	let mut settled: BTreeSet<String> = folded.iter().cloned().collect();
	for ((path, _), folded) in prep.streaks.iter().zip(&folded) {
		if !believed.at(path, folded) {
			settled.remove(folded);
		}
	}
	if let Some(plan) = plan
		&& !settled.is_empty()
	{
		plan.each_while(Rows::All, |action| {
			if !matches!(action, SyncAction::AdoptBaseline { .. }) {
				let (from, to) = action.endpoints();
				facts::prune_set(&mut settled, &collision_key(from));
				if from != to {
					facts::prune_set(&mut settled, &collision_key(to));
				}
			}
			!settled.is_empty()
		})?;
	}
	Ok(prep
		.streaks
		.iter()
		.zip(&folded)
		.filter(|(_, folded)| settled.contains(*folded))
		// Owned past the read, for the store to forget once the pass is done.
		.map(|(streak, _)| streak.clone())
		.collect())
}

/// What a pass that read both sides whole can be believed about: that what its plan leaves out needs
/// nothing.
pub(super) struct Believed<'p> {
	prep: &'p Prepared,
	unread: Unread,
	undecided: BTreeSet<String>,
}

impl<'p> Believed<'p> {
	/// What `prep`, which left `unread` unseen, can be believed about; `None` where that is nothing.
	pub(super) fn of(prep: &'p Prepared, unread: Unread) -> Option<Self> {
		if prep.read.is_scoped() || !cloud_listed(prep) || local_emptied(prep) {
			return None;
		}
		Some(Self {
			prep,
			unread,
			undecided: undecided(prep),
		})
	}

	/// Whether it can be of `path`, which folds to `folded`: the read left nothing unread or undecided
	/// at, above or under it.
	pub(super) fn at(&self, path: &str, folded: &str) -> bool {
		let prep = self.prep;
		!self.unread.reaches(path)
			&& !touches(&self.undecided, folded)
			&& prep
				.remote_view
				.nodes
				.of(&prep.baseline)
				.at(path)
				// One this engine trashed, which the cache has yet to show.
				.is_none_or(|node| !prep.holds.trashed.contains(&node.remote_uuid))
	}
}

/// Whether the local side is wholly empty though the pair has synced items, as it is where the
/// volume it is on is not mounted. Of a pair that propagates no deletions that says nothing: one that
/// backs up a folder stays so once the folder is emptied.
pub(super) fn local_emptied(prep: &Prepared) -> bool {
	prep.record.mode.propagates_deletes()
		&& !prep.baseline.is_empty()
		&& prep.local_scan.nodes.of(&prep.baseline).is_empty()
}

/// Whether the view of the cloud can be believed: it converged, and is not wholly empty where that
/// would be as odd as it is of the local side (see [`local_emptied`]).
pub(super) fn cloud_listed(prep: &Prepared) -> bool {
	prep.remote_converged && !(prep.remote_emptied && prep.record.mode.propagates_deletes())
}

/// The paths the pass decides nothing at for a reason of its own, folded: a name that cannot be
/// synced, or the cloud's copy or the ignore rules being out of reach. The plan may say nothing of
/// them. `""` is the whole pair.
fn undecided(prep: &Prepared) -> BTreeSet<String> {
	prep.refused_names()
		.map(|(path, _)| path)
		.chain(prep.facts.aliased_dirs.keys())
		.chain(prep.facts.unknown_remote.keys())
		.chain(&prep.facts.ignore_blocked)
		.chain(&prep.remote_blocked)
		.chain(&prep.local_scan.collisions)
		.chain(&prep.remote_view.collisions)
		.chain(&prep.holds.held_remote)
		.map(|path| collision_key(path))
		.collect()
}

/// Whether one of `paths` is `path`, or above or under it.
fn touches(paths: &BTreeSet<String>, path: &str) -> bool {
	paths.contains("")
		|| plan::at_or_under_root(paths, path)
		|| paths.range(plan::subtree_bounds(path)).next().is_some()
}
