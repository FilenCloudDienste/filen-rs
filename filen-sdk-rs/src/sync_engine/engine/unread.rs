//! What an incomplete local read did not see: the paths whose deletions it may have invented, which
//! an approval of the batch it held leaves held (see
//! [`SyncEngine::approve_deletions`](super::SyncEngine::approve_deletions)).

use std::{
	collections::{BTreeSet, HashSet},
	path::MAIN_SEPARATOR,
};

use unicode_normalization::UnicodeNormalization;
use uuid::Uuid;

use super::{
	super::{
		plan::{self, SyncAction},
		relpath::{leaf, parent_path},
		rows::Baseline,
		scan::{ScanError, ScanGap, ScanGapCause, collision_key},
	},
	Prepared,
};

/// What a pass's local read did not see.
#[derive(Debug)]
pub(super) enum Unread {
	/// Nothing: the read is complete.
	Nothing,
	/// These paths, and nothing but them and what is under them.
	Paths(UnreadPaths),
	/// Not all of it is known, so any path may be unread.
	Unknown,
}

impl Unread {
	/// What the local read of `prep` did not see.
	///
	/// Not known for a change-scoped pass, which lists the gaps an earlier read met and can be
	/// incomplete for what it did not look at; for a read that met more gaps than it keeps, or none
	/// it could name; and for one that could not read the pair root, which is also where an error
	/// that names no path is recorded.
	pub(super) fn of(prep: &Prepared) -> Self {
		if prep.local_scan.complete {
			return Self::Nothing;
		}
		if prep.read.is_scoped() {
			return Self::Unknown;
		}
		prep.local_scan
			.gaps
			.all()
			.filter(|gaps| !gaps.is_empty())
			.and_then(|gaps| UnreadPaths::new(gaps, &prep.dir_moves, &prep.baseline))
			.map_or(Self::Unknown, Self::Paths)
	}

	/// What the local read of `prep`, which met `errors`, did not see, for a pass to tell which
	/// remembered problems it can speak of. It asks for no row, and knows every path also of a read that
	/// met more gaps than it keeps, where the errors name the rest. Nothing is to be deleted by it.
	pub(super) fn by_errors<'a>(
		prep: &Prepared,
		errors: impl IntoIterator<Item = &'a ScanError>,
	) -> Self {
		if prep.local_scan.complete {
			return Self::Nothing;
		}
		if prep.read.is_scoped() {
			return Self::Unknown;
		}
		// Owned: the errors make more of them.
		let (mut gaps, total) = prep.local_scan.gaps.clone().into_parts();
		if gaps.len() < total {
			// Only what changed under the read is a gap with no error of its own.
			gaps.retain(|gap| matches!(gap.cause, ScanGapCause::ChangedDuringScan));
			gaps.extend(errors.into_iter().filter_map(ScanError::gap));
		}
		if gaps.is_empty() || gaps.len() < total {
			return Self::Unknown;
		}
		UnreadPaths::new(&gaps, &prep.dir_moves, &Baseline::default())
			.map_or(Self::Unknown, Self::Paths)
	}

	/// Whether `path` may be there unread.
	pub(super) fn hides(&self, path: &str) -> bool {
		match self {
			Self::Nothing => false,
			Self::Paths(unread) => unread.hides(path),
			Self::Unknown => true,
		}
	}

	/// Whether `path`, or what is under it, may be there unread.
	pub(super) fn reaches(&self, path: &str) -> bool {
		match self {
			Self::Nothing => false,
			Self::Paths(unread) => unread.reached_by_deleting(path),
			Self::Unknown => true,
		}
	}
}

/// The paths a local read did not see (see [`Unread::Paths`]).
///
/// Compared by their folded forms ([`collision_key`]): a directory renamed only by case and then
/// unreadable is read as a deletion at its old spelling, which a case-insensitive file system still
/// finds it by.
#[derive(Debug, Default)]
pub(super) struct UnreadPaths {
	/// The unread paths, folded, and the paths the plan may know what is there by (see
	/// [`note_deletion`](Self::note_deletion)).
	paths: BTreeSet<String>,
	/// The last name of each, folded.
	names: HashSet<String>,
	/// The remote items synced at or under them.
	items: HashSet<Uuid>,
	/// The directories, folded, that hold an entry whose name is not valid UTF-8. Such an entry can
	/// be one that was synced under a valid name, on a volume now mounted with another encoding for
	/// its names. That turns only the non-ASCII part of a name into something else, so any name in
	/// the directory that has one may be the entry's.
	misnamed_in: BTreeSet<String>,
}

impl UnreadPaths {
	/// What the read that met `gaps` did not see, as the plan of the pass names it: the plan names
	/// what a directory move of `dir_moves` carries by the path it moves to, as do `rows`, the pair's.
	/// `None` when that is the pair root.
	fn new(gaps: &[ScanGap], dir_moves: &[SyncAction], rows: &Baseline) -> Option<Self> {
		let mut unread: Vec<(String, ScanGapCause)> = gaps
			.iter()
			.map(|gap| {
				let rel_path = match gap.cause {
					ScanGapCause::Unreadable { .. } | ScanGapCause::ChangedDuringScan => {
						gap.rel_path.clone()
					}
					// The scan names such an entry as the file system does.
					ScanGapCause::NonUtf8Name => gap
						.rel_path
						.replace(MAIN_SEPARATOR, "/")
						.nfc()
						.collect::<String>(),
				};
				(rel_path, gap.cause)
			})
			.collect();
		for action in dir_moves {
			let (from, to) = action.endpoints();
			let moved: Vec<_> = unread
				.iter()
				.filter_map(|(path, cause)| {
					let moved = if plan::is_under(from, path) {
						to.to_owned()
					} else {
						plan::moved_path(path, from, to)?
					};
					Some((moved, *cause))
				})
				.collect();
			unread.extend(moved);
		}
		let mut this = Self::default();
		for (path, cause) in unread {
			if path.is_empty() {
				return None;
			}
			if matches!(cause, ScanGapCause::NonUtf8Name) {
				this.misnamed_in.insert(collision_key(parent_path(&path)));
			}
			for at in rows.folded_row_paths(&path) {
				let synced = rows.get(&at).into_iter().chain(rows.subtree(&at));
				this.items.extend(synced.filter_map(|row| row.remote_uuid));
			}
			let folded = collision_key(&path);
			this.names.insert(leaf(&folded).to_owned());
			this.paths.insert(folded);
		}
		Some(this)
	}

	/// Count the path of `action` as unread where it deletes from the cloud what may be there unread
	/// under another path: an item synced at or under an unread path, which the cloud has moved, or
	/// one with the name of an unread path on its way, as a local rename of a directory above that
	/// path leaves it. No directory move was folded for either, or the paths would be the same.
	///
	/// A name says less than a path, so this also counts deletions of other items with that name.
	pub(super) fn note_deletion(&mut self, action: &SyncAction) {
		let SyncAction::TrashRemote {
			rel_path,
			remote_uuid,
			..
		} = action
		else {
			return;
		};
		let folded = collision_key(rel_path);
		let named = plan::ancestors(&folded)
			.chain([folded.as_str()])
			.find(|at| self.names.contains(leaf(at)))
			.map(ToOwned::to_owned);
		if let Some(at) = named {
			self.paths.insert(at);
		}
		if self.items.contains(remote_uuid) {
			self.paths.insert(folded);
		}
	}

	/// Whether `path` may be there unread: an unread path is at it or above it.
	fn hides(&self, path: &str) -> bool {
		plan::at_or_under_root(&self.paths, &collision_key(path))
			|| (!self.misnamed_in.is_empty()
				&& plan::ancestors(path).chain([path]).any(|at| {
					!leaf(at).is_ascii()
						&& self.misnamed_in.contains(&collision_key(parent_path(at)))
				}))
	}

	/// Whether the read may have invented the deletion of `path`, or not seen all that deleting it
	/// deletes: an unread path is at it, above it or, since a directory's deletion takes its subtree
	/// with it, under it.
	pub(super) fn reached_by_deleting(&self, path: &str) -> bool {
		self.hides(path)
			|| self
				.paths
				.range(plan::subtree_bounds(&collision_key(path)))
				.next()
				.is_some()
	}
}

#[cfg(test)]
mod tests {
	use std::io;

	use super::{
		super::super::{baseline::NodeKind, problem::SyncProblemCause},
		*,
	};

	fn unread_paths(gaps: &[ScanGap], dir_moves: &[SyncAction]) -> Option<UnreadPaths> {
		UnreadPaths::new(gaps, dir_moves, &Baseline::from_rows([]))
	}

	const DENIED: ScanGapCause = ScanGapCause::Unreadable {
		kind: io::ErrorKind::PermissionDenied,
		cause: SyncProblemCause::AccessDenied,
	};

	fn gap(rel_path: &str, cause: ScanGapCause) -> ScanGap {
		ScanGap {
			rel_path: rel_path.to_owned(),
			cause,
		}
	}

	fn assert_reached(unread: &UnreadPaths, expected: &[(&str, bool)]) {
		for (path, reached) in expected {
			assert_eq!(unread.reached_by_deleting(path), *reached, "{path:?}");
		}
	}

	#[test]
	fn a_deletion_at_under_or_above_an_unread_path_reaches_it() {
		let unread = unread_paths(
			&[
				gap("a/b", DENIED),
				gap("moved", ScanGapCause::ChangedDuringScan),
			],
			&[],
		)
		.unwrap();
		assert_reached(
			&unread,
			&[
				("a/b", true),
				("a/b/c/d", true),
				("a", true),
				("A/B/c", true),
				("moved/x", true),
				("a/c", false),
				("a/b-c", false),
				("a/b.txt", false),
				("a-b", false),
				("other", false),
			],
		);
	}

	#[test]
	fn an_unread_pair_root_leaves_nothing_known() {
		assert!(unread_paths(&[gap("a", DENIED), gap("", DENIED)], &[]).is_none());
	}

	#[test]
	fn a_directory_move_carries_what_is_unread_in_it_to_where_the_plan_names_it() {
		let moved = |from: &str, to: &str| SyncAction::MoveLocal {
			from_path: from.to_owned(),
			to_path: to.to_owned(),
			kind: NodeKind::Dir,
		};
		let unread = unread_paths(
			&[gap("docs/in", DENIED), gap("outer", DENIED)],
			&[
				moved("docs", "notes"),
				moved("notes/in", "in"),
				moved("outer/dir", "dir"),
			],
		)
		.unwrap();
		assert_reached(
			&unread,
			&[
				("docs/in/x", true),
				("notes/in/x", true),
				("in/x", true),
				("dir/x", true),
				("notes/x", false),
				("directory", false),
			],
		);
	}

	#[test]
	fn a_name_that_is_not_utf8_may_be_any_non_ascii_one_beside_it() {
		let unread =
			unread_paths(&[gap("dir/caf\u{fffd}", ScanGapCause::NonUtf8Name)], &[]).unwrap();
		assert_reached(
			&unread,
			&[
				("dir/café", true),
				("Dir/café/menu.txt", true),
				("dir", true),
				("dir/plain.txt", false),
				("dir/plain/café", false),
				("café", false),
			],
		);
		let at_the_root =
			unread_paths(&[gap("caf\u{fffd}", ScanGapCause::NonUtf8Name)], &[]).unwrap();
		assert_reached(
			&at_the_root,
			&[
				("café/x", true),
				("plain.txt", false),
				("plain/café", false),
			],
		);
	}
}
