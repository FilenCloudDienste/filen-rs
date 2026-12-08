//! The local half of a change-scoped pass: re-observe the paths the changelist names, instead of
//! walking the whole tree.
//!
//! The rule this module exists to keep is that absence is only ever produced by a `stat` on the
//! path itself or on one of its ancestors. A lost event may DELAY a deletion; it may never invent
//! one. So [`Absence`] has a private field, no constructor, no `Default` and no `From`: only the
//! `NotFound` arm of [`observe_local`]'s own `stat`, in this module, can mint one, and the assembly
//! that builds a pass's local map out of these observations cannot write one by hand. The remote
//! side's `changes::Gone` is the same shape for the same reason.
//!
//! What one dirty path costs: one `stat` per ancestor (shared across the dirty set), one `stat` on
//! the path itself, a `read_dir` of the directory it sits in for the folded sibling names, and —
//! when it is a directory — one [`scan_subtree`] walk of it. Walking the whole directory is what
//! makes a directory-level event safe to act on, which is what FSEvents coalesces bursts into.
//!
//! A directory whose walk finds it NEW to the pair — no row at its path — is often one the user
//! renamed, and then its files hold the very bytes the rows they left recorded. Opening and reading
//! every one of them again is most of what such a walk costs, so the walk may take a file's hash from
//! the row at the same place under the directory it came from, on the fast path's own terms: equal
//! size and equal mtime. [`Renames`] pairs the two out of nothing but what this pass observes: the
//! one dirty path whose row is a `Synced` directory, whose own `stat` answers `NotFound`, and whose
//! row at the first file the walk could not answer from that file's own path records that file's
//! size and mtime. No such directory, or more than one, and every file is read. Every file is read
//! as well when any other dirty path has a row there that records the file too. The source made
//! again after the rename, renamed into by another directory or replaced by a file is on disk once
//! more, so it is no candidate, but its rows vouch for the walk's files as much as those of a gone
//! directory that only looks alike: two stories for where the walk came from, and the pass sees
//! both. A walk that took hashes must then have the shape of the rows it took them from — the same
//! paths below it, each of the same kind — or it is walked again reading every file, so an entry
//! added or removed inside it, or a rename inside it that changes the set of names below it, leaves
//! no hash from the pairing standing. The shape is all that check sees: names swapped among files
//! of equal size and mtime keep every path's kind, size and mtime as its row records them, so each
//! of those files keeps the hash its row recorded at that relative path. That is the trust below,
//! and the answer the fast path gives the same swap in a directory that did not move.
//!
//! The trust is the fast path's, keyed by the path a file had under the directory the pairing
//! establishes instead of by its own: the one dirty directory, gone or still on disk, whose rows
//! vouch for the first file the walk could not answer — and that one is gone. Bytes that changed
//! behind an equal `(size, mtime)` keep the old hash. And like the fast path, a reused hash
//! never opens the file, so a file this process cannot read takes its row's hash where a fresh read
//! would have reported it. A `.filenignore` is the one file never answered this way: what it holds
//! decides what the walk hides, and one that cannot be read has to bail and block its directory
//! exactly as it does anywhere else.
//!
//! A path with NO observation, here or at an ancestor, is not absent: it is a path this pass got no
//! local evidence for (an unreadable ancestor, a directory replaced by a file, a file that vanished
//! between the `stat` and the hash, a socket where a row sits). Its baseline row is carried
//! unchanged and the next pass looks again.
//!
//! An ancestor reached through a symlink, its own or one above it, is checked against the real
//! ancestors of the pair root, and the root itself, as the walk checks a directory it reaches that
//! way ([`RootAncestors`]), and one that is such an ancestor, or the root under another spelling,
//! gives no observation for anything under it: a whole walk lists nothing under that link either. The loop is reported at the ancestor, and
//! leaves the observation complete unless the baseline tracks a directory there, as a whole walk
//! has it. A watcher that follows links reports paths under a link to `/` (a Wine prefix's `z:`),
//! and without the check the pass would read and sync what lies above the root under them.
//!
//! An ancestor that is a link the operating system keeps from being read
//! ([`LocalScan::protected_links`]) gives no observation for anything under it either, and leaves
//! the observation complete with nothing reported, as a whole walk leaves it out. It is recorded
//! ([`LocalObservations::protected_links`]), so the pass plans nothing under it even where no earlier
//! pass met it.
//!
//! A path observed gone, hidden or walked takes every row under it out of the derived local map one
//! by one, and a walk holds a node per entry it lists. So past [`SUBTREE_CAP`] rows under such a
//! path, or entries below a walked one, the observation stops and the pass reads the local side
//! whole instead ([`FullPassReason::LocalOverflow`]). So does a walk paired with a directory that
//! large, before it takes a hash from those rows. The rows under the path that stand in for
//! neither side are not counted: every pass holds those whatever changed (see [`cap_under`]).
//!
//! A walk decides the symlinked directories outside the root it meets against the ones the previous
//! pass walked ([`CarriedOutside`]). One that only a whole walk can decide (a link that would take a
//! target over from one walked outside the dirty path, see [`scan_subtree`]) makes the pass read the
//! local side whole ([`FullPassReason::OutsideLinkContested`]), and so does a carried alias outside
//! the dirty path whose target the observation no longer finds where the alias leads: walked
//! elsewhere, gone, or no longer a directory.

use std::{
	cell::RefCell,
	collections::{BTreeMap, BTreeSet, HashMap},
	io::ErrorKind,
	mem,
	path::{Path, PathBuf},
};

use filen_types::crypto::Blake3Hash;
use unicode_normalization::UnicodeNormalization;

use super::{
	baseline::{BaselineEntry, BaselineState, NodeKind},
	changes::{FullPassReason, SUBTREE_CAP, past_cap},
	ignore::{FILENIGNORE, IgnoreDecision, IgnoreRules, rule_file_dir},
	names::{self, Leaf},
	plan::{ancestors, is_at_or_under, is_under, subtree_bounds},
	problem::SyncProblemCause,
	relpath::parent_path,
	rows::Baseline,
	scan::{
		CarriedOutside, LinkMarks, LocalNode, LocalScan, PairRoot, ProtectedLinks, ReadFailure,
		RuleFiles, ScanError, ScanGapCause, ScanGaps, ScanRoot, SubtreeCut, SubtreeHooks, TargetId,
		collision_key, fast_path_hash, hash_file, load_rule_file, marked_protected, mtime_nanos,
		name_rejection, record, scan_subtree, stat_pair_root, unread_entry,
	},
	side::{Nodes, NodesAt},
	walk::{RootAncestors, WalkError},
};
use crate::io::FilenMetaExt;

/// Every name one directory holds, folded by [`collision_key`]: the folded name, to the names that
/// folded onto it. More than one name under a key is a collision — a single local path cannot hold
/// both, and the engine holds every name of the group back.
pub(super) type FoldedNames = BTreeMap<String, BTreeSet<String>>;

/// Evidence that nothing is at a path.
///
/// Mintable only inside this module (private field, no constructor), and only from a `stat` that
/// answered `NotFound` on that very path. See the module docs.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Absence {
	gone: String,
}

impl Absence {
	/// The path whose own `stat` answered `NotFound`. Equal to the key the observation is filed
	/// under: a dirty path whose ANCESTOR is the one that is gone collapses to that ancestor, since
	/// what was observed is "this ancestor is gone", not "this leaf is gone".
	pub(super) fn path(&self) -> &str {
		&self.gone
	}
}

/// What one re-observed path is.
#[derive(Debug)]
pub(super) enum LocalObservation {
	/// A file is there: its stat, hashed through the baseline fast-path exactly as the whole-tree
	/// walk hashes it, plus the validator's reason where the remote would reject its name. A
	/// rejected name is still observed — omitting it would read downstream as a local deletion, so
	/// renaming a synced file into one would trash its remote copy.
	File {
		node: LocalNode,
		name_rejection: Option<String>,
	},
	/// A directory is there: the walk of it and everything under it, keyed against the pair root
	/// like a whole-tree scan's nodes, with that walk's own facts and errors.
	Dir(Box<LocalScan>),
	/// Nothing is there.
	Absent(Absence),
	/// The ignore rules hide this path, and so everything under it. NOT evidence of absence: what
	/// the rules hide is untracked by the rules' own path, never deleted by this one.
	Hidden(IgnoreDecision),
}

impl LocalObservation {
	/// The paths under this observation that its evidence does NOT cover, because the walk pruned
	/// them: an ignored entry, a symlinked directory read under another path, and a link the
	/// operating system keeps from being read. A row at or under one of these is not absent merely
	/// because no node was observed for it.
	///
	/// A rejected NAME is not one of them: those entries are observed like any other and their
	/// subtree is walked (`LocalScan::invalid_names`), they simply cannot be pushed.
	pub(super) fn uncovered_roots(&self) -> impl Iterator<Item = &String> {
		let scan = match self {
			Self::Dir(scan) => Some(scan),
			Self::File { .. } | Self::Absent(_) | Self::Hidden(_) => None,
		};
		scan.into_iter().flat_map(|scan| {
			scan.ignored
				.keys()
				.chain(scan.aliased_dirs.keys())
				.chain(&scan.protected_links)
		})
	}
}

/// What a change-scoped pass observed locally.
#[derive(Debug)]
pub(super) struct LocalObservations {
	/// One entry per re-observed path, keyed by the path the observation is ABOUT: the dirty path
	/// itself, or the nearest ancestor that is gone or hidden.
	///
	/// A dirty path with no entry here and none at an ancestor got no local evidence this pass (see
	/// the module docs). It is not absent.
	pub(super) observed: BTreeMap<String, LocalObservation>,
	/// The folded names of each directory an observation sits in (`""` is the pair root), for the
	/// per-directory collision check and for pairing a rename inside that directory. Raw: the rule
	/// files, the engine's own staging files and the quarantine bin are all names the filesystem
	/// would collide with, so they are all in it.
	pub(super) siblings: BTreeMap<String, FoldedNames>,
	/// Ancestor directories whose `.filenignore` could not be used, as
	/// [`LocalScan::ignore_blocked`] records them for a whole-tree walk. A dirty subtree's own
	/// blocked directories are in its [`LocalObservation::Dir`] scan.
	pub(super) ignore_blocked: BTreeSet<String>,
	/// The links the operating system keeps from being read that the observation met itself, at a
	/// dirty path or above one, as [`LocalScan::protected_links`] records them for a whole-tree
	/// walk. Those a dirty subtree's walk met are in its [`LocalObservation::Dir`] scan.
	pub(super) protected_links: BTreeSet<String>,
	/// `false` if anything could have been MISSED: an ancestor that could not be read, a failed
	/// hash, a subtree walk that came back incomplete, or the pair root gone. The absence a
	/// complete observation produces is what the pass may act on; an incomplete one holds
	/// deletions, exactly as an incomplete scan does.
	pub(super) complete: bool,
	/// The paths that made the observation incomplete, and why, as [`LocalScan::gaps`] has them for
	/// a whole-tree walk; a dirty subtree's own are moved up here from its walk.
	pub(super) gaps: ScanGaps,
	/// Every error, in the shape a whole-tree scan reports them.
	pub(super) errors: Vec<ScanError>,
}

impl LocalObservations {
	/// The read of `path`, keyed `rel_path`, failed: an [`io_failure`](Self::io_failure) of
	/// `failed`, unless it is a protected link, which is recorded as one and leaves the observation
	/// as it was.
	fn unreadable(
		&mut self,
		root: &Path,
		protected: ProtectedLinks<'_>,
		path: &Path,
		rel_path: &str,
		source: std::io::Error,
		failed: ReadFailure,
	) {
		if !self.left_out(root, protected, path, rel_path, &source) {
			self.io_failure(root, rel_path, source, failed);
		}
	}

	/// Whether the read of `path`, keyed `rel_path`, failed with `source` at a protected link, which
	/// is then recorded as one.
	fn left_out(
		&mut self,
		root: &Path,
		protected: ProtectedLinks<'_>,
		path: &Path,
		rel_path: &str,
		source: &std::io::Error,
	) -> bool {
		let refused = protected.refused(path, rel_path, source);
		if refused {
			tracing::debug!(
				"local observation of {}: leaving out the protected link {rel_path:?}: {source}",
				root.display()
			);
			self.protected_links.insert(rel_path.to_owned());
		}
		refused
	}

	/// `rel_path` could not be read: the observation is incomplete there, and the error is reported.
	/// `failed` is what is there.
	fn io_failure(
		&mut self,
		root: &Path,
		rel_path: &str,
		source: std::io::Error,
		failed: ReadFailure,
	) {
		self.complete = false;
		self.gaps.unreadable(rel_path, &source);
		record(
			&mut self.errors,
			root,
			ScanError::Io {
				rel_path: rel_path.to_owned(),
				source,
				failed,
			},
		);
	}
}

const UNREAD_DIR: ReadFailure = ReadFailure::Item {
	kind: Some(NodeKind::Dir),
};

const UNREAD_FILE: ReadFailure = ReadFailure::Item {
	kind: Some(NodeKind::File),
};

/// What the ancestors of one dirty path said.
enum Ancestors<'p> {
	/// Every ancestor is a readable directory the rules do not hide.
	Walked,
	/// This ancestor is gone. The entry collapses to it.
	Gone(&'p str),
	/// The rules hide this ancestor, and with it everything below.
	Hidden(&'p str, IgnoreDecision),
	/// An ancestor could not be read (a protected link, perhaps), is not a directory, or is one
	/// already found below to lead back onto an ancestor of the pair root: no evidence for this
	/// path.
	Unreadable,
	/// This ancestor, reached through a symlink, is a real ancestor of the pair root, or the root
	/// under another spelling (the path says which): no evidence for anything under it, and the
	/// loop is to be reported here.
	Loop(&'p str, PathBuf),
}

/// How an ancestor of a dirty path is reached from the pair root.
#[derive(Debug, Clone, Copy)]
enum Reached {
	/// Through no symlink.
	Directly,
	/// Through a symlink, its own or one above it, and found to be no ancestor of the pair root.
	ThroughLink,
	/// Through a symlink, and found to be an ancestor of the pair root.
	Loop,
}

/// The ancestors of the dirty paths [`walk_ancestors`] has taken so far.
struct WalkedAncestors<'r> {
	root: &'r Path,
	/// Which reads that failed, failed at a protected link.
	protected: ProtectedLinks<'r>,
	/// Each one stat'd and found a directory the rules do not hide, with how it is reached. One
	/// that is no loop has its own rule file loaded.
	reached: BTreeMap<String, Reached>,
	/// The real ancestors of the pair root, from the first ancestor reached through a symlink on.
	root_ancestors: Option<RootAncestors>,
}

impl<'r> WalkedAncestors<'r> {
	fn new(root: &'r Path, protected: ProtectedLinks<'r>) -> Self {
		Self {
			root,
			protected,
			reached: BTreeMap::new(),
			root_ancestors: None,
		}
	}

	/// Check `dir`, reached through a symlink, against the real ancestors of the pair root.
	fn check(&mut self, dir: &Path) -> Result<(), WalkError> {
		let root = self.root;
		self.root_ancestors
			.get_or_insert_with(|| {
				let canonical_root = std::fs::canonicalize(root)
					.inspect_err(|err| {
						tracing::warn!(
							"local observation of {}: the root does not resolve: {err}",
							root.display()
						);
					})
					.ok();
				RootAncestors::new(canonical_root.as_deref())
			})
			.check(dir)
	}
}

/// Pairs a directory walk with the directory it was renamed from, out of nothing but what this pass
/// observes itself (see the module docs).
struct Renames<'a> {
	root: &'a Path,
	baseline: &'a Baseline,
	dirty: &'a BTreeSet<&'a str>,
	/// The dirty paths a walk may have come from ([`Origins::of`]): found when the first walk asks, and
	/// kept for the pass.
	origins: Option<Origins<'a>>,
	/// The directory listings this observation took to find a dirty path spelled otherwise on disk
	/// (see [`names::stat_on_disk`]), shared by the pairing and the loop: each directory is listed
	/// at most once, however many of its entries went.
	listings: names::Listings,
}

/// The dirty paths below the pair root, split by whether a walk may be paired with them.
struct Origins<'a> {
	/// Gone from disk, with a `Synced` directory row: the only paths a walk is paired with.
	gone: Vec<&'a str>,
	/// Every other one: on disk, or gone without a `Synced` directory row. Never paired with, but its
	/// rows may vouch for a walked file as well as a gone one's do, and then the walk has two stories
	/// for where it came from.
	others: Vec<&'a str>,
}

/// Where one directory walk's files may take their hashes from.
enum Source {
	/// No file has missed the fast path yet.
	Unprobed,
	/// Not a rename this pass can prove: every file is read.
	Refused,
	/// Renamed from the one gone directory [`Renames::bind`] found, which holds more rows than
	/// [`cap_under`] allows: the walk stops at its next entry, and the pass reads the local side
	/// whole instead of reading those rows into memory.
	Oversized,
	/// Renamed from the one gone directory [`Renames::bind`] found: its rows keyed by their path
	/// below it — `""` is that directory itself, and every other key starts with `/`, as a walked
	/// path does below the walked directory — each with its [`Stamp`] where it has one, and how many
	/// files took theirs.
	Bound {
		rows: HashMap<String, (NodeKind, Option<Stamp>)>,
		reused: usize,
	},
}

/// A `Synced` file row's size, mtime and hash, when it records all three: what a file of a directory
/// renamed away from the row may take its hash from.
#[derive(Debug, Clone, Copy)]
struct Stamp {
	size: u64,
	mtime: i64,
	hash: Blake3Hash,
}

impl Stamp {
	/// Anything but `Synced` records a divergence or a one-sided copy, not the bytes this side held.
	fn of(row: &BaselineEntry) -> Option<Self> {
		if row.state != BaselineState::Synced || row.kind != NodeKind::File {
			return None;
		}
		Some(Self {
			size: row.size?,
			mtime: row.local_mtime?,
			hash: row.content_hash?,
		})
	}

	/// The recorded hash, for a file of `size` and `mtime`: the fast path's own equalities, and the
	/// one place both the pairing and each file ask them.
	fn hash_for(self, size: u64, mtime: i64) -> Option<Blake3Hash> {
		(self.size == size && self.mtime == mtime).then_some(self.hash)
	}
}

impl<'a> Renames<'a> {
	/// The hash the walk of `to` may give its file `rel_path` of `size` and `mtime` without reading
	/// it, asked once the fast path has missed at the file's own path.
	fn hash(
		&mut self,
		to: &str,
		source: &mut Source,
		rel_path: &str,
		size: u64,
		mtime: i64,
	) -> Option<Blake3Hash> {
		// What it holds decides what the walk hides, and one that cannot be read has to bail and
		// block its directory as it does anywhere else: a rule file is always read, and no walk is
		// paired at one either.
		if rel_path.rsplit('/').next() == Some(FILENIGNORE) {
			return None;
		}
		let below = rel_path.strip_prefix(to)?;
		if matches!(source, Source::Unprobed) {
			*source = self.bind(to, below, size, mtime);
		}
		let Source::Bound { rows, reused } = source else {
			return None;
		};
		let hash = rows.get(below)?.1?.hash_for(size, mtime)?;
		*reused += 1;
		Some(hash)
	}

	/// Pair the walk of `to` at the first file it could not answer from that file's own path: the
	/// one `below` it, of `size` and `mtime`. Once per walk, whatever the answer — a directory of new
	/// files that is no rename would otherwise probe every gone directory once per file.
	fn bind(&mut self, to: &str, below: &str, size: u64, mtime: i64) -> Source {
		// A fold only ever moves a directory into a path the pair holds no row at, so one with a row
		// is no rename this pass can prove — and asking that first keeps a re-walk of a synced
		// directory from probing anything more. Nothing is renamed into the pair root.
		if to.is_empty() || self.baseline.get(to).is_some() {
			return Source::Refused;
		}
		let baseline = self.baseline;
		let origins = self.origins.get_or_insert_with(|| {
			Origins::of(self.root, baseline, self.dirty, &mut self.listings)
		});
		// Not `to` itself, and not a path nested in `to` or `to` nested in it: a directory the walk
		// is inside of or has under it rather than where it came from — a consistent baseline and a
		// settled disk hold neither, and a pairing across one would splice the wrong paths together.
		// Dropped before any row is read: in a pass that holds nothing but a rename's two ends, the
		// end being walked is the only other path, and asking about it could only miss.
		let apart = |path: &str| path != to && !is_under(path, to) && !is_under(to, path);
		let vouches = |path: &str| {
			baseline
				.get(&format!("{path}{below}"))
				.as_ref()
				.and_then(Stamp::of)
				.and_then(|stamp| stamp.hash_for(size, mtime))
				.is_some()
		};
		// Exactly one gone directory whose row records this file. Two are two stories, and the walk
		// is not told which one is true by guessing.
		let mut matched = origins
			.gone
			.iter()
			.copied()
			.filter(|&path| apart(path) && vouches(path));
		let (Some(from), None) = (matched.next(), matched.next()) else {
			return Source::Refused;
		};
		// And no other dirty path whose row records it either. The directory a walk came from does
		// not have to be gone for its rows to vouch for the walk's files: made again after the
		// rename, renamed into by another, or replaced by a file, its path is there once more, and
		// the one gone directory that matched may only look alike. So the rows decide, not what
		// stands at the path now.
		if origins
			.others
			.iter()
			.copied()
			.filter(|&path| apart(path))
			.any(vouches)
		{
			return Source::Refused;
		}
		let under = baseline.count_subtree(from);
		if past_cap(under, cap_under(baseline, self.dirty, from)) {
			return Source::Oversized;
		}
		let mut rows = HashMap::with_capacity(under + 1);
		rows.insert(String::new(), (NodeKind::Dir, None));
		for row in baseline.subtree(from) {
			let stamp = Stamp::of(&row);
			// The path below `from`, in the allocation the row already made for its path.
			let mut key = row.rel_path;
			key.drain(..from.len());
			rows.insert(key, (row.kind, stamp));
		}
		tracing::debug!(
			"local observation of {}: {to:?} is {from:?} renamed; its files take the hashes their \
			 rows recorded wherever size and mtime are unchanged",
			self.root.display()
		);
		Source::Bound { rows, reused: 0 }
	}
}

impl Source {
	/// Whether the walk of `to` may stand. One that took no hash from the rows read every file, as it
	/// always did. One that took some must have the shape of the rows it took them from — the same
	/// paths below it, each of the same kind — or the pairing was not the rename it looked like, and
	/// nothing it handed out may stand.
	fn fits(&self, to: &str, scan: &LocalScan, baseline: &Baseline) -> bool {
		let Self::Bound { rows, reused } = self else {
			return true;
		};
		if *reused == 0 {
			return true;
		}
		let nodes = scan.nodes.of(baseline);
		nodes.len() == rows.len()
			&& nodes.iter().all(|(path, node)| {
				path.strip_prefix(to)
					.and_then(|below| rows.get(below))
					.is_some_and(|&(kind, _)| kind == node.kind)
			})
	}
}

impl<'a> Origins<'a> {
	/// Split `dirty` for the pairing. A path is gone when its `stat` answers `NotFound` and its row
	/// is a `Synced` directory: every directory a walk this pass makes may be paired with. The `stat`
	/// is the one an [`Absence`] is minted from, taken here for itself, so the answer does not depend
	/// on whether the loop has reached the path yet; it is evidence for the pairing only, and mints
	/// nothing.
	///
	/// The `stat` comes first, and the rows are asked only about the paths that are gone. A rename's
	/// two ends are usually siblings, and a cursor asked about both reads their directory's range for
	/// the second — up to a page of rows, to learn that the end still on disk is no candidate, which
	/// the `stat` says for nothing.
	fn of(
		root: &Path,
		baseline: &Baseline,
		dirty: &BTreeSet<&'a str>,
		listings: &mut names::Listings,
	) -> Self {
		let mut rows = baseline.cursor();
		let (gone, others) = dirty
			.iter()
			.copied()
			.filter(|path| !path.is_empty())
			.partition(|path| {
				names::stat_on_disk(root, path, listings)
					.1
					.is_err_and(|error| error.kind() == ErrorKind::NotFound)
					&& rows.get(path).is_some_and(|row| {
						row.kind == NodeKind::Dir && row.state == BaselineState::Synced
					})
			});
		Self { gone, others }
	}
}

/// Re-observe `dirty` under `root` — the local half of plan 3.4's step 2.
///
/// `dirty` is the change-scoped pass's local path set (`changes::LocalDirty`), root-relative and
/// keyed exactly as a scan keys its nodes. Sorted, so an ancestor is observed before anything under
/// it and its walk answers for the rest.
///
/// `rules` comes in as the pass's own levels (user level, and the remote rule files when the remote
/// is the source of truth) and comes back carrying every `.filenignore` this observation read: the
/// ancestors of each dirty path, top down, and whatever its subtree walks found. Loading the
/// ancestors first is what makes the rules in force the same ones a whole-tree walk would have
/// applied at that depth. `pair_root` says whether the tree holds the account's data directory,
/// which its subtree walks never enter, as a whole walk does not.
///
/// `carried` is what the previous pass found of the pair's symlinked directories, which each walk
/// decides the links it meets against. The walks share it, so the targets of its links are resolved
/// once for the whole observation.
///
/// `Err` is a dirty path whose subtree is too large to narrow a pass to, or a walk that met a link
/// outside the root only a whole walk can decide (see the module docs): the observation stops
/// there, and the pass reads the local side whole instead.
pub(super) fn observe_local(
	root: &Path,
	pair_root: PairRoot,
	baseline: &Baseline,
	rules: IgnoreRules,
	rule_files: &RuleFiles,
	dirty: &BTreeSet<String>,
	carried: &CarriedOutside<'_>,
) -> Result<(LocalObservations, IgnoreRules), FullPassReason> {
	observe_local_marking(
		ScanRoot {
			path: root,
			pair_root,
		},
		baseline,
		rules,
		rule_files,
		dirty,
		carried,
		marked_protected,
	)
}

/// [`observe_local`], with `link_marks` saying which links are marked as protected ones.
fn observe_local_marking(
	ScanRoot {
		path: root,
		pair_root,
	}: ScanRoot<'_>,
	baseline: &Baseline,
	mut rules: IgnoreRules,
	rule_files: &RuleFiles,
	dirty: &BTreeSet<String>,
	carried: &CarriedOutside<'_>,
	link_marks: LinkMarks,
) -> Result<(LocalObservations, IgnoreRules), FullPassReason> {
	let mut out = LocalObservations {
		observed: BTreeMap::new(),
		siblings: BTreeMap::new(),
		ignore_blocked: BTreeSet::new(),
		protected_links: BTreeSet::new(),
		complete: true,
		gaps: ScanGaps::default(),
		errors: Vec::new(),
	};
	// Nothing below the root is evidence of anything unless the root is there: a removed volume, a
	// share that dropped or a lazily unmounted tree answers `NotFound` for every path under it, and
	// reading that as a tree of deletions is what the walk's own closing stat guards against. A root
	// that is no longer a directory holds none of the tree either.
	if let Err(source) = stat_pair_root(root) {
		out.io_failure(root, "", source, UNREAD_DIR);
		return Ok((out, rules));
	}
	if rule_files.reads("") {
		load_rule_file(
			root,
			"",
			root,
			rule_files,
			&mut rules,
			&mut out.ignore_blocked,
			&mut out.errors,
		);
	}
	// The dirty set walks the same directories over and over; the cursor keeps the last one in hand.
	let mut rows = baseline.cursor();
	// Ancestors already stat'ed, found to be directories the rules do not hide, and whose own rule
	// file is loaded. Depth × |dirty| stats is the cost plan 3.4 budgets; this is what keeps it to
	// the distinct ancestors instead.
	let protected = ProtectedLinks::new(link_marks, baseline);
	let mut walked = WalkedAncestors::new(root, protected);

	// A `.filenignore` decides what is hidden below its own directory, so what changed when it
	// changed is that DIRECTORY — the rules it holds are what the walk of it applies. (The remote
	// side re-derives the same directory for the same reason.)
	//
	// Rewritten into the set BEFORE it is walked, not while: a directory is an ancestor of the very
	// entries it holds, and a rule file sorts after siblings whose names start below `.`, so
	// rewriting in the loop can file the directory AFTER something under it. `covered` only looks
	// upward, so both would stand — and two nested observations are what `merge_local` and
	// `assembly_bounds` are both written against.
	let dirty: BTreeSet<&str> = dirty
		.iter()
		.map(|path| rule_file_dir(path).unwrap_or(path))
		.collect();
	let mut renames = Renames {
		root,
		baseline,
		dirty: &dirty,
		origins: None,
		listings: names::Listings::default(),
	};
	for &path in &dirty {
		if covered(&out.observed, path) {
			continue;
		}
		match walk_ancestors(
			root,
			path,
			&mut rules,
			rule_files,
			&mut walked,
			&mut renames.listings,
			&mut out,
		) {
			Ancestors::Walked => {}
			Ancestors::Gone(at) => {
				within_cap(baseline, &dirty, at)?;
				let absence = Absence {
					gone: at.to_owned(),
				};
				insert(&mut out, root, at, LocalObservation::Absent(absence));
				continue;
			}
			Ancestors::Hidden(at, decision) => {
				within_cap(baseline, &dirty, at)?;
				insert(&mut out, root, at, LocalObservation::Hidden(decision));
				continue;
			}
			Ancestors::Unreadable => continue,
			Ancestors::Loop(at, ancestor) => {
				// As a whole walk reports a link that loops (`scan::Window::walk_error`): what a
				// pass synced through it is not read as deleted.
				let missed = rows.get(at).is_some_and(|row| row.kind == NodeKind::Dir);
				if missed {
					out.complete = false;
					out.gaps.note(
						at,
						ScanGapCause::Unreadable {
							kind: ErrorKind::Other,
							cause: SyncProblemCause::LinkUnusable,
						},
					);
				}
				record(
					&mut out.errors,
					root,
					ScanError::Loop {
						rel_path: at.to_owned(),
						ancestor,
						missed,
					},
				);
				continue;
			}
		}

		// Follows symlinks, so an entry is classified by its target — the walk classifies it the
		// same way.
		let (path_buf, stat) = if path.is_empty() {
			(root.to_path_buf(), std::fs::metadata(root))
		} else {
			names::stat_on_disk(root, path, &mut renames.listings)
		};
		// A path that is gone says nothing about which kind it was, and the rules can hide a
		// directory where they would not hide a file of the same name. The row it had is the best
		// answer there is; a path with no row and nothing on disk is hidden either way or neither.
		let is_dir = match &stat {
			Ok(metadata) => metadata.is_dir(),
			Err(_) => rows.get(path).is_some_and(|row| row.kind == NodeKind::Dir),
		};
		// Before the absence below, not after: a deletion under a path the rules hide is the
		// untrack path's business, never a propagated one.
		if !path.is_empty()
			&& let Some(hit) = rules.decide(path, is_dir)
		{
			within_cap(baseline, &dirty, path)?;
			insert(&mut out, root, path, LocalObservation::Hidden(hit.into()));
			continue;
		}
		match stat {
			Ok(_) if is_dir => {
				// Asked before the walk: a directory whose rows are past the cap is a whole read
				// however little of it is still on disk. The walk stops past the same cap.
				let cap = within_cap(baseline, &dirty, path)?;
				// Shared between the two hooks the walk is handed: the pairing writes it, and the
				// walk stops once it says the directory paired with is too large.
				let source = RefCell::new(Source::Unprobed);
				let (mut scan, mut carried_rules) = scan_subtree(
					ScanRoot {
						path: root,
						pair_root,
					},
					path,
					baseline,
					rules,
					rule_files,
					SubtreeHooks {
						moved_hash: &mut |rel_path, size, mtime| {
							renames.hash(path, &mut source.borrow_mut(), rel_path, size, mtime)
						},
						stop: &|listed| {
							past_cap(listed, cap) || matches!(*source.borrow(), Source::Oversized)
						},
						carried,
						link_marks,
					},
				)
				.map_err(full_pass_reason)?;
				let source = source.into_inner();
				if !source.fits(path, &scan, baseline) {
					// Walked twice, rather than re-reading only the files that took a hash: a rename
					// that also changed what the directory holds is the rare case, and the second
					// walk is exactly the one a pass without the pairing makes. The rules the first
					// walk loaded are safe to carry into it: loading a rule file only ever adds or
					// replaces its own directory's rules, and the second walk loads every one it
					// finds again.
					tracing::debug!(
						"local observation of {}: {path:?} does not have the shape of the directory \
						 it was paired with; walking it again, reading every file",
						root.display()
					);
					(scan, carried_rules) = scan_subtree(
						ScanRoot {
							path: root,
							pair_root,
						},
						path,
						baseline,
						carried_rules,
						rule_files,
						SubtreeHooks {
							moved_hash: &mut |_, _, _| None,
							stop: &|listed| past_cap(listed, cap),
							carried,
							link_marks,
						},
					)
					.map_err(full_pass_reason)?;
				}
				if !outside_aliases_hold(root, path, &scan, baseline, carried) {
					return Err(FullPassReason::OutsideLinkContested);
				}
				rules = carried_rules;
				out.complete &= scan.complete;
				out.gaps.append(mem::take(&mut scan.gaps));
				insert(&mut out, root, path, LocalObservation::Dir(Box::new(scan)));
			}
			Ok(metadata) if metadata.is_file() => {
				let size = metadata.len();
				let mtime = FilenMetaExt::modified(&metadata).timestamp_millis();
				let content_hash = match fast_path_hash(rows.get(path).as_ref(), size, mtime) {
					Some(hash) => Some(hash),
					None => match hash_file(&path_buf) {
						Ok(hash) => Some(hash),
						// Gone between the stat and the hash: the race the walk answers by skipping
						// the entry. No node and no absence — this pass has no reading for the
						// path, and the next one takes it again.
						Err(source) if source.kind() == ErrorKind::NotFound => {
							tracing::debug!(
								"local observation of {}: {path:?} vanished after its stat",
								root.display()
							);
							continue;
						}
						Err(source) if source.kind() == ErrorKind::NotADirectory => {
							changed_under_observation(&mut out, root, path, &source);
							continue;
						}
						Err(source) => {
							out.io_failure(root, path, source, UNREAD_FILE);
							continue;
						}
					},
				};
				let node = LocalNode {
					rel_path: path.to_owned(),
					kind: NodeKind::File,
					size,
					mtime_millis: mtime,
					mtime_nanos: mtime_nanos(&metadata, mtime),
					content_hash,
				};
				insert(
					&mut out,
					root,
					path,
					LocalObservation::File {
						node,
						name_rejection: name_rejection(path),
					},
				);
			}
			// Sockets, FIFOs and devices: not syncable, and the walk skips them too. A successful
			// stat is not evidence of absence, so the path simply has no reading this pass.
			Ok(_) => tracing::debug!(
				"local observation of {}: {path:?} is not a file or a directory",
				root.display()
			),
			// A protected link whose folder is gone answers `NotFound` when followed: it is left out
			// as any protected link is, not observed gone.
			Err(source)
				if source.kind() == ErrorKind::NotFound
					&& out.left_out(root, protected, &path_buf, path, &source) => {}
			Err(source) if source.kind() == ErrorKind::NotFound => {
				// The one place an absence is minted. The root's own disappearance is not this: it
				// is checked above and again below, because every path under a removed volume
				// answers `NotFound`.
				within_cap(baseline, &dirty, path)?;
				let absence = Absence {
					gone: path.to_owned(),
				};
				insert(&mut out, root, path, LocalObservation::Absent(absence));
			}
			Err(source) if source.kind() == ErrorKind::NotADirectory => {
				changed_under_observation(&mut out, root, path, &source);
			}
			Err(source) => {
				out.unreadable(
					root,
					protected,
					&path_buf,
					path,
					source,
					unread_entry(&path_buf),
				);
			}
		}
	}

	// The root again, after the fact. A volume that went away while this ran answered `NotFound`
	// for every path under it, and each of those answers would otherwise stand as an absence. What
	// was observed present is still true; what was observed absent is not evidence any more.
	if let Err(source) = stat_pair_root(root) {
		out.io_failure(root, "", source, UNREAD_DIR);
		out.observed
			.retain(|_, observation| !matches!(observation, LocalObservation::Absent(_)));
	}
	// A path observed gone, hidden or a file holds no directory an alias elsewhere can lean on: the
	// link that won it went, and which link wins now is the whole walk's to decide. A walked one was
	// checked as it was walked.
	if out.observed.iter().any(|(at, observation)| {
		!matches!(observation, LocalObservation::Dir(_))
			&& outside_aliases_into(at, carried).next().is_some()
	}) {
		return Err(FullPassReason::OutsideLinkContested);
	}
	Ok((out, rules))
}

/// The full pass a subtree walk that handed nothing back asks for.
fn full_pass_reason(cut: SubtreeCut) -> FullPassReason {
	match cut {
		SubtreeCut::Stopped => FullPassReason::LocalOverflow,
		SubtreeCut::OutsideContested => FullPassReason::OutsideLinkContested,
	}
}

/// The carried aliases outside `at` of a path at or under `at` that a link outside the root
/// reaches: the aliases elsewhere that lean on what an observation of `at` decides again. An alias
/// whose target lies inside the root is not one: its target is the directory's real path, which no
/// link decides.
fn outside_aliases_into<'c>(
	at: &str,
	carried: &CarriedOutside<'c>,
) -> impl Iterator<Item = (&'c String, &'c String)> {
	let winners = carried.winners;
	carried.aliases.iter().filter(move |(alias, target)| {
		!is_at_or_under(alias, at)
			&& is_at_or_under(target, at)
			&& winners.iter().any(|winner| is_at_or_under(target, winner))
	})
}

/// Whether every carried alias that leans on `at` ([`outside_aliases_into`]) still leads where its
/// target is, now that `scan` walked `at` again: the target is a directory of the walk, and the
/// alias and the target lead to the same directory. The walk decides the links under `at` afresh,
/// but not the aliases elsewhere: a walked link retargeted leaves its aliases pointing at a
/// directory that is no longer theirs, which only a whole walk sorts out. Two stats per such alias,
/// and none for a walk no alias leans on.
fn outside_aliases_hold(
	root: &Path,
	at: &str,
	scan: &LocalScan,
	baseline: &Baseline,
	carried: &CarriedOutside<'_>,
) -> bool {
	outside_aliases_into(at, carried).all(|(alias, target)| {
		let is_dir = scan
			.nodes
			.of(baseline)
			.at(target)
			.is_some_and(|node| node.kind == NodeKind::Dir);
		let id = |rel_path: &str| {
			TargetId::resolve(&names::on_disk(root, rel_path, Leaf::Existing)).map(|(id, _)| id)
		};
		is_dir && matches!((id(alias), id(target)), (Ok(alias), Ok(target)) if alias == target)
	})
}

/// Whether the rows strictly under `at` are few enough for an observation there: one that `at` is
/// gone, hidden or walked takes each of them out of the derived local map (`derive::merge_local`),
/// leaving a tombstone per row. Past [`cap_under`] the pass reads the local side whole instead.
///
/// Hands back that cap, which also bounds the entries a walk of `at` lists.
fn within_cap(
	baseline: &Baseline,
	dirty: &BTreeSet<&str>,
	at: &str,
) -> Result<usize, FullPassReason> {
	let cap = cap_under(baseline, dirty, at);
	if past_cap(baseline.count_subtree(at), cap) {
		return Err(FullPassReason::LocalOverflow);
	}
	Ok(cap)
}

/// The most rows strictly under `at` an observation there may take out of the derived local map,
/// or entries a walk of `at` may list below it: [`SUBTREE_CAP`], plus the rows under `at` that stand
/// in for neither side.
///
/// Those rows are no change's expansion. `derive::from_baseline` puts every one of them in the
/// dirty set of every pass, which is where they are counted from, so a pass holds a path for each
/// whether or not anything changed, and a whole read need not retire them: a one-way mode leaves
/// the destination's adopted copy where it is. Counted, a directory of them past the cap would
/// make every pass read whole. What else lies under `at` still counts.
fn cap_under(baseline: &Baseline, dirty: &BTreeSet<&str>, at: &str) -> usize {
	// Every path is below the pair root, where `subtree_bounds("")` spans none. Bound out here, as
	// the range borrows the bounds.
	let bounds = subtree_bounds(at);
	let under = if at.is_empty() {
		dirty.range::<&str, _>(..)
	} else {
		dirty.range::<&str, _>(bounds.start.as_str()..bounds.end.as_str())
	};
	SUBTREE_CAP.saturating_add(under.filter(|path| baseline.uncarryable(path)).count())
}

/// Stat every ancestor of `path`, top down, loading each one's `.filenignore` before descending —
/// so the rules deciding `path` are the ones a whole-tree walk would have had in force there.
///
/// Stops at the first ancestor that answers: nothing under an ignored directory can be re-included
/// and its own rule file is never read (the prune a whole-tree walk does at the top-most hidden
/// directory), and nothing under a directory that is gone or unreadable can be observed at all, nor
/// under one reached through a symlink that leads back onto a real ancestor of the pair root or
/// onto the root under another spelling (see the module docs).
fn walk_ancestors<'p>(
	root: &Path,
	path: &'p str,
	rules: &mut IgnoreRules,
	rule_files: &RuleFiles,
	walked: &mut WalkedAncestors<'_>,
	listings: &mut names::Listings,
	out: &mut LocalObservations,
) -> Ancestors<'p> {
	// Top down, so this says whether a symlink lies on the way down to the ancestor at hand.
	let mut through_link = false;
	for ancestor in ancestors(path) {
		match walked.reached.get(ancestor) {
			Some(Reached::Directly) => continue,
			Some(Reached::ThroughLink) => {
				through_link = true;
				continue;
			}
			Some(Reached::Loop) => return Ancestors::Unreadable,
			None => {}
		}
		let (dir_path, stat) = names::stat_on_disk(root, ancestor, listings);
		match stat {
			Ok(metadata) if metadata.is_dir() => {}
			// Something that is not a directory standing where one has to be does prove nothing is
			// under it — but the ancestor itself is PRESENT, so there is no path here to call
			// absent, and minting one for the leaf would delete rows on the strength of a type flip
			// this pass has not observed at its own path. The flip is dirty in its own right when
			// it was seen.
			Ok(_) => return Ancestors::Unreadable,
			// The rules decide before the absence does, as they do for a dirty path that is gone
			// itself: a deletion under a path they hide is the untrack path's business. The
			// ancestor held the dirty path, so it was a directory, and the rules of every directory
			// above it are loaded by the iterations before this one.
			Err(source) if source.kind() == ErrorKind::NotFound => {
				if let Some(hit) = rules.decide(ancestor, true) {
					return Ancestors::Hidden(ancestor, hit.into());
				}
				// A protected link whose folder is gone, as at a dirty path.
				if out.left_out(root, walked.protected, &dir_path, ancestor, &source) {
					return Ancestors::Unreadable;
				}
				return Ancestors::Gone(ancestor);
			}
			Err(source) if source.kind() == ErrorKind::NotADirectory => {
				changed_under_observation(out, root, ancestor, &source);
				return Ancestors::Unreadable;
			}
			Err(source) => {
				let failed = match unread_entry(&dir_path) {
					// The dirty path is under it.
					ReadFailure::Item { kind: None } => UNREAD_DIR,
					failed => failed,
				};
				out.unreadable(root, walked.protected, &dir_path, ancestor, source, failed);
				return Ancestors::Unreadable;
			}
		}
		if let Some(hit) = rules.decide(ancestor, true) {
			return Ancestors::Hidden(ancestor, hit.into());
		}
		// After the rules, as the walk opens no link they hide, and before its rule file is read.
		// A link that cannot be stat'd any more counts as one: that costs only the check.
		through_link |=
			!std::fs::symlink_metadata(&dir_path).is_ok_and(|m| !m.file_type().is_symlink());
		if through_link {
			match walked.check(&dir_path) {
				Ok(()) => {}
				Err(WalkError::Loop { ancestor: onto, .. }) => {
					walked.reached.insert(ancestor.to_owned(), Reached::Loop);
					return Ancestors::Loop(ancestor, onto);
				}
				Err(WalkError::Io { source, .. }) => {
					out.unreadable(
						root,
						walked.protected,
						&dir_path,
						ancestor,
						source,
						UNREAD_DIR,
					);
					return Ancestors::Unreadable;
				}
			}
		}
		if rule_files.reads(ancestor) {
			load_rule_file(
				root,
				ancestor,
				&dir_path,
				rule_files,
				rules,
				&mut out.ignore_blocked,
				&mut out.errors,
			);
		}
		let reached = if through_link {
			Reached::ThroughLink
		} else {
			Reached::Directly
		};
		walked.reached.insert(ancestor.to_owned(), reached);
	}
	Ancestors::Walked
}

/// A `stat` or read of `path` that met a file where a directory above it stood when it was
/// stat'd — for this path or for one observed before it: that directory changed under the
/// observation, as one the scan's walk finds replaced does. Nothing is wrong with the tree, so
/// nothing is reported, but the path has no reading, so the observation is partial and the next
/// pass looks again.
fn changed_under_observation(
	out: &mut LocalObservations,
	root: &Path,
	path: &str,
	source: &std::io::Error,
) {
	out.complete = false;
	out.gaps.note(path, ScanGapCause::ChangedDuringScan);
	tracing::debug!(
		"local observation of {}: {path:?} changed under the observation, leaving it partial: \
		 {source}",
		root.display()
	);
}

/// Whether an observation already answers for `path`: one at the path itself, or at an ancestor. A
/// subtree walk lists what is under it, and an ancestor that is gone or hidden answers for
/// everything below it.
///
/// A walk prunes what the rules hide, what it reads under a real path instead and the links the
/// operating system keeps from being read ([`LocalObservation::uncovered_roots`]), so "covered"
/// means the walk reached it or said why it did not — never that a node was found.
fn covered(observed: &BTreeMap<String, LocalObservation>, path: &str) -> bool {
	observed.contains_key("")
		|| observed.contains_key(path)
		|| ancestors(path).any(|ancestor| observed.contains_key(ancestor))
}

/// File one observation, and — once per directory — the folded names of the directory it sits in.
fn insert(out: &mut LocalObservations, root: &Path, at: &str, observation: LocalObservation) {
	// A hidden path is not reconciled at all, so nothing asks what its name would collide with.
	if !matches!(observation, LocalObservation::Hidden(_)) && !at.is_empty() {
		let dir = parent_path(at);
		if !out.siblings.contains_key(dir)
			&& let Some(folded) = read_siblings(root, dir, out)
		{
			out.siblings.insert(dir.to_owned(), folded);
		}
	}
	out.observed.insert(at.to_owned(), observation);
}

/// The folded names `dir` holds, from one non-recursive `read_dir`. Folded with the engine's own
/// [`collision_key`] over NFC-normalised names, which is what the rest of the pass folds with —
/// globset's case-insensitive flag folds ASCII only.
fn read_siblings(root: &Path, dir: &str, out: &mut LocalObservations) -> Option<FoldedNames> {
	let dir_path = if dir.is_empty() {
		root.to_path_buf()
	} else {
		names::on_disk(root, dir, Leaf::Existing)
	};
	let entries = match std::fs::read_dir(&dir_path) {
		Ok(entries) => entries,
		// Gone, or replaced by a file, since the ancestor walk stat'ed it as a directory: a race, not
		// missing evidence (the same rule the walk applies to an entry it listed), and there is
		// nothing left in it to collide with either.
		Err(source)
			if matches!(
				source.kind(),
				ErrorKind::NotFound | ErrorKind::NotADirectory
			) =>
		{
			return None;
		}
		Err(source) => {
			out.io_failure(root, dir, source, UNREAD_DIR);
			return None;
		}
	};
	let mut folded = FoldedNames::new();
	for entry in entries {
		let entry = match entry {
			Ok(entry) => entry,
			Err(source) => {
				out.io_failure(root, dir, source, UNREAD_DIR);
				return None;
			}
		};
		let name = entry.file_name();
		let Some(name) = name.to_str().map(|name| name.nfc().collect::<String>()) else {
			out.complete = false;
			let lossy_name = name.to_string_lossy();
			let rel_path = match dir {
				"" => lossy_name.into_owned(),
				dir => format!("{dir}/{lossy_name}"),
			};
			out.gaps.note(&rel_path, ScanGapCause::NonUtf8Name);
			record(
				&mut out.errors,
				root,
				ScanError::NonUtf8Name {
					lossy_path: entry.path().to_string_lossy().into_owned(),
					rel_path,
				},
			);
			continue;
		};
		folded.entry(collision_key(&name)).or_default().insert(name);
	}
	Some(folded)
}

#[cfg(test)]
mod tests;
