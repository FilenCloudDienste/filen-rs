//! Which of the links that reach one directory outside the pair root the scan walks it under.
//!
//! A symlinked directory whose target lies outside the root is not walked where the walk meets it:
//! it becomes a candidate, and the scan takes the candidates once it has walked everything else,
//! smallest key first. The key is `(untracked, rel_path)`: `untracked` is false when the baseline
//! has a directory row at the link's own path, and `rel_path` is its NFC key, compared byte-wise.
//! A popped candidate is decided against the directories already walked through a link (the
//! regions):
//!
//! 1. its target IS one: an alias of that region's link;
//! 2. its target lies under one (the nearest): an alias of that link's path below it;
//! 3. otherwise it is walked, with a hole at every region its target contains, each hole an alias
//!    of that region's link.
//!
//! The candidates found inside a region's walk join the same heap. Pops happen only once a listing
//! is complete, so the heap holds the same set at each pop whatever order directories list their
//! entries in, and the decisions are a function of the tree and the baseline. A candidate found in a
//! region has a longer path than the region's link, so it never outranks a link decided before it.
//! Tracked first keeps a decision across passes: a link that synced has a directory row, so a link
//! created later never takes its target over and uploads a second copy.
//!
//! A subtree walk sees only the links under its start, so it decides against the links the previous
//! pass walked (the seeds). Their targets are resolved once per change-scoped pass, by the first
//! walk that pops a candidate or starts under a seed, and reused by every later walk of that pass
//! ([`CarriedOutside`]). A candidate a seed outranks is aliased or holed as a whole walk would do
//! it; one that would outrank a seed, or that matches no resolved region while a seed did not
//! resolve, cannot be decided there, and the walk reports it as contested. So is every candidate,
//! and every start under a seed, once two seeds outside the start lead to one directory: a whole
//! walk would alias one of them under the other, which only a whole walk can decide. Outranking a
//! seed it leads below is no contest where the previous pass carries the hole a whole walk leaves
//! in that seed for it: the whole walk walks the candidate first and the seed around it, so the
//! seed keeps its target. A walk that starts inside a seed's region resolves the seeds before it
//! lists anything, and leaves out the holes a whole walk leaves in that region at or under its
//! start, each an alias as there; a seed in that region that the region's own link outranks is one
//! a whole walk would now alias, and is contested.
//!
//! The scan follows a link it decided to walk some time after the walk met it, once everything
//! else is listed. A link that leads elsewhere by then is not walked: it changed under the walk,
//! which leaves the scan partial.

use std::{
	cell::OnceCell,
	cmp::{Ordering, Reverse},
	collections::{BTreeMap, BTreeSet, BinaryHeap, HashMap},
	io, mem,
	path::{Path, PathBuf},
};

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;

use super::normalize_rel_path;
use crate::sync_engine::{
	baseline::NodeKind,
	names::{self, Leaf},
	plan,
	rows::Baseline,
	walk,
};

/// Where a symlinked directory leads.
pub(super) enum LinkTarget {
	/// Inside the root: the root-relative path of the target, which is walked under that path.
	Inside(String),
	/// Outside the root: the canonical target.
	Outside(PathBuf),
}

/// Where `entry` leads, if it is a symlinked directory. `depth` is the entry's depth below the PAIR
/// ROOT, which is the one directory the rule does not apply to: a root reached through a symlink
/// (macOS's `/var`) is the pair's anchor, not a link to something else it syncs. `None` too where
/// the target does not resolve (the walk reports that when it enters the link), where the root
/// does not, and for a target inside the root whose path cannot be keyed, which is walked in place.
pub(super) fn link_target(
	entry: &walk::Entry,
	canonical_root: Option<&Path>,
	depth: usize,
) -> Option<LinkTarget> {
	if depth == 0 || !entry.path_is_symlink() || !entry.file_type().is_dir() {
		return None;
	}
	let canonical_root = canonical_root?;
	let target = std::fs::canonicalize(entry.path()).ok()?;
	match target.strip_prefix(canonical_root) {
		Ok(rel) => normalize_rel_path(rel).map(LinkTarget::Inside),
		Err(_) => Some(LinkTarget::Outside(target)),
	}
}

/// The directory a link leads to, as the rule tells two apart: device and inode on unix, read from
/// a stat, so nothing is held open however many links a walk keeps.
#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(in crate::sync_engine) struct TargetId {
	device: u64,
	inode: u64,
}

/// Elsewhere, its canonical path: on Windows the volume serial number and file index are not
/// reachable from a stat on this toolchain (`windows_by_handle` is unstable), and keeping a handle
/// open per directory walked through a link would not scale. One directory with two final paths
/// (a volume mounted at a drive letter and at a folder) is then walked under two links.
#[cfg(not(unix))]
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(in crate::sync_engine) struct TargetId(PathBuf);

impl TargetId {
	/// The identity of what `path` leads to, `canonical` being its canonical path.
	#[cfg(unix)]
	fn of(path: &Path, _canonical: &Path) -> io::Result<Self> {
		let metadata = std::fs::metadata(path)?;
		Ok(Self {
			device: metadata.dev(),
			inode: metadata.ino(),
		})
	}

	#[cfg(not(unix))]
	fn of(_path: &Path, canonical: &Path) -> io::Result<Self> {
		Ok(Self(canonical.to_owned()))
	}

	/// The identity and canonical path of what `path` leads to.
	pub(in crate::sync_engine) fn resolve(path: &Path) -> io::Result<(Self, PathBuf)> {
		let canonical = std::fs::canonicalize(path)?;
		Ok((Self::of(path, &canonical)?, canonical))
	}
}

/// The order links compete in: tracked before untracked, then by NFC key, byte-wise.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Key {
	untracked: bool,
	rel_path: String,
}

impl Key {
	fn of(rel_path: String, baseline: &Baseline) -> Self {
		Self {
			untracked: !baseline
				.get(&rel_path)
				.is_some_and(|row| row.kind == NodeKind::Dir),
			rel_path,
		}
	}
}

/// A link outside the root the walk met and has not decided yet.
struct Candidate {
	key: Key,
	path: PathBuf,
	/// Its depth below the pair root.
	depth: usize,
	canonical: PathBuf,
	id: TargetId,
}

impl PartialEq for Candidate {
	fn eq(&self, other: &Self) -> bool {
		self.key == other.key
	}
}

impl Eq for Candidate {}

impl PartialOrd for Candidate {
	fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
		Some(self.cmp(other))
	}
}

/// By key alone: a rel path is unique, so two candidates never tie.
impl Ord for Candidate {
	fn cmp(&self, other: &Self) -> Ordering {
		self.key.cmp(&other.key)
	}
}

/// A directory walked through a link.
struct Region {
	key: Key,
	/// Walked by the previous pass, outside this walk's start: what a subtree walk decides against.
	seed: bool,
}

/// What the walk claims once the region it is about to walk is entered.
pub(super) struct Claim {
	key: Key,
	id: TargetId,
	canonical: PathBuf,
}

/// What a popped candidate turned out to be.
pub(super) enum Decision {
	/// It leads elsewhere than where it led when the walk met it: it changed under the walk.
	Retargeted { link: String },
	/// Another link's target, or a directory under it: `link` is an alias of `target`.
	Alias { link: String, target: String },
	/// Walk the link at `path`, `depth` below the pair root, and claim the region once it is
	/// entered.
	Walk {
		path: PathBuf,
		depth: usize,
		claim: Claim,
	},
	/// A subtree walk cannot decide it (see the module docs).
	Contested,
}

/// What the previous pass's links outside the walk's start turned out to be, once looked at.
enum Seeds {
	Unresolved,
	/// Each leads to a directory outside the root of its own.
	Resolved,
	/// One of them does not lead to a directory outside the root.
	Stale,
	/// Two of them lead to one directory.
	Merged,
}

/// Where a link the previous pass walked leads now: the identity and canonical path of its target,
/// `None` where it does not lead to a directory outside the root.
type SeedTarget = Option<(TargetId, PathBuf)>;

/// What the previous pass found of the links outside the root, which a subtree walk decides
/// against: the links it walked and its aliases. One value serves every subtree walk of a
/// change-scoped pass, so the links' targets are resolved once for all of them, by the first walk
/// that needs them (a canonicalize and a stat each), rather than once per dirty directory.
#[derive(Debug)]
pub(crate) struct CarriedOutside<'a> {
	/// The links it walked (`PairFacts::outside_dirs`).
	pub(crate) winners: &'a BTreeSet<String>,
	/// Its aliases, each to the path its target is walked under (`PairFacts::aliased_dirs`).
	pub(crate) aliases: &'a BTreeMap<String, String>,
	/// Each winner's target, in `winners`' order, once a walk has resolved them.
	targets: OnceCell<Vec<SeedTarget>>,
}

/// No links outside the root: a whole walk's, or a pair's whose previous pass found none.
static NO_WINNERS: BTreeSet<String> = BTreeSet::new();
static NO_ALIASES: BTreeMap<String, String> = BTreeMap::new();

impl<'a> CarriedOutside<'a> {
	pub(crate) fn new(
		winners: &'a BTreeSet<String>,
		aliases: &'a BTreeMap<String, String>,
	) -> Self {
		Self {
			winners,
			aliases,
			targets: OnceCell::new(),
		}
	}

	/// Where each winner leads now, in `winners`' order, resolved at the first call. As one
	/// snapshot for the whole pass, a link retargeted while the pass runs reads as it led then: the
	/// walks re-resolve each link they meet themselves before they walk it.
	fn targets(&self, root: &Path, canonical_root: Option<&Path>) -> &[SeedTarget] {
		self.targets.get_or_init(|| {
			self.winners
				.iter()
				.map(|rel_path| {
					let path = names::on_disk(root, rel_path, Leaf::Existing);
					let target = TargetId::resolve(&path).ok().filter(|(_, canonical)| {
						canonical_root.is_some_and(|root| !canonical.starts_with(root))
					});
					if target.is_none() {
						tracing::debug!(
							"local scan of {}: the outside link {rel_path:?} the previous pass walked \
							 no longer leads to a directory outside the root",
							root.display()
						);
					}
					target
				})
				.collect()
		})
	}
}

impl Default for CarriedOutside<'_> {
	/// No links outside the root.
	fn default() -> Self {
		Self::new(&NO_WINNERS, &NO_ALIASES)
	}
}

/// The links outside the root a walk has met, and the regions it has walked (see the module docs).
pub(super) struct OutsideLinks<'a> {
	root: &'a Path,
	canonical_root: Option<&'a Path>,
	baseline: &'a Baseline,
	/// The walk's start (`""` for a whole walk): a seed at or under it is decided again here.
	start: &'a str,
	/// What the previous pass found, which a subtree walk decides against.
	carried: &'a CarriedOutside<'a>,
	seeds: Seeds,
	candidates: BinaryHeap<Reverse<Candidate>>,
	/// Each region's canonical target, by identity.
	by_id: HashMap<TargetId, PathBuf>,
	/// The regions by canonical target. `Path` orders by component, so the directories under one
	/// follow it.
	by_path: BTreeMap<PathBuf, Region>,
	/// The holes of the region being walked: rel path to the region it is an alias of.
	holes: HashMap<String, String>,
	/// The links this walk walked, by rel path.
	walked: BTreeSet<String>,
}

impl<'a> OutsideLinks<'a> {
	pub(super) fn new(
		root: &'a Path,
		canonical_root: Option<&'a Path>,
		baseline: &'a Baseline,
		start: &'a str,
		carried: &'a CarriedOutside<'a>,
	) -> Self {
		Self {
			root,
			canonical_root,
			baseline,
			start,
			carried,
			seeds: Seeds::Unresolved,
			candidates: BinaryHeap::new(),
			by_id: HashMap::new(),
			by_path: BTreeMap::new(),
			holes: HashMap::new(),
			walked: BTreeSet::new(),
		}
	}

	/// Hold the link at `path` (key `rel_path`, `depth` below the pair root, leading to `canonical`)
	/// until the walk has listed everything else, taking `rel_path`. `false`, and nothing taken, when
	/// its target cannot be stat'ed any more: the walk enters it and reports what is wrong.
	pub(super) fn defer(
		&mut self,
		path: &Path,
		rel_path: &mut String,
		depth: usize,
		canonical: PathBuf,
	) -> bool {
		let Ok(id) = TargetId::of(path, &canonical) else {
			return false;
		};
		self.candidates.push(Reverse(Candidate {
			key: Key::of(mem::take(rel_path), self.baseline),
			path: path.to_owned(),
			depth,
			canonical,
			id,
		}));
		true
	}

	/// The region `rel_path` is a hole of, in the region being walked: the walk records it as an alias
	/// of that region and does not descend.
	pub(super) fn take_hole(&mut self, rel_path: &str) -> Option<String> {
		self.holes.remove(rel_path)
	}

	/// Record the region `claim` names as walked: its start was entered.
	pub(super) fn claim(&mut self, Claim { key, id, canonical }: Claim) {
		self.by_id.insert(id, canonical.clone());
		self.walked.insert(key.rel_path.clone());
		self.by_path.insert(canonical, Region { key, seed: false });
	}

	/// The links this walk walked.
	pub(super) fn into_walked(self) -> BTreeSet<String> {
		self.walked
	}

	/// Called before the walk lists anything. A subtree walk whose start lies under a link the
	/// previous pass walked (the nearest such link, `W`) lists `W`'s directory, so it leaves out
	/// the holes a whole walk leaves there: every seed whose target lies under `W`'s, as an alias of
	/// that seed. `false` where a whole walk would not walk such a seed but alias it under `W`,
	/// because `W` outranks it: that is a decision outside the walk's start.
	pub(super) fn hole_start(&mut self) -> bool {
		let start = self.start;
		let winners = self.carried.winners;
		let Some(winner) = winners
			.iter()
			.filter(|winner| plan::is_under(start, winner))
			.max_by_key(|winner| winner.len())
		else {
			return true;
		};
		self.resolve_seeds();
		// Two seeds on one directory: a whole walk aliases one under the other.
		if matches!(self.seeds, Seeds::Merged) {
			return false;
		}
		// One that no longer resolves leads nowhere a hole could be.
		let Some((canonical, region)) = self
			.by_path
			.iter()
			.find(|(_, region)| region.key.rel_path == *winner)
		else {
			return true;
		};
		let mut holes = HashMap::new();
		for (inner, inner_region) in self
			.by_path
			.range(canonical.clone()..)
			.take_while(|(inner, _)| inner.starts_with(canonical))
			.filter(|(inner, _)| *inner != canonical)
		{
			// A region under a name that cannot be keyed lies where the walk never descends, so a
			// whole walk walks it rather than alias it, whichever link outranks the other.
			let Some(suffix) = inner
				.strip_prefix(canonical)
				.ok()
				.and_then(normalize_rel_path)
			else {
				continue;
			};
			if region.key < inner_region.key {
				return false;
			}
			holes.insert(
				format!("{winner}/{suffix}"),
				inner_region.key.rel_path.clone(),
			);
		}
		self.holes = holes;
		true
	}

	/// Decide the smallest candidate, if any is left. Called only once the walk has listed
	/// everything.
	pub(super) fn pop(&mut self) -> Option<Decision> {
		let Reverse(candidate) = self.candidates.pop()?;
		self.resolve_seeds();
		self.holes.clear();
		Some(self.decide(candidate))
	}

	fn decide(&mut self, candidate: Candidate) -> Decision {
		// Two seeds on one directory: a whole walk aliases one under the other.
		if matches!(self.seeds, Seeds::Merged) {
			return Decision::Contested;
		}
		// The same directory as a region.
		if let Some(region) = self
			.by_id
			.get(&candidate.id)
			.and_then(|canonical| self.by_path.get(canonical))
		{
			return alias(candidate.key, region, "");
		}
		// Under one: the nearest, which is the one walked there when a region lies in another's
		// hole. A path below it that cannot be keyed was never walked under it, so the link is
		// walked instead. So is one that outranks a seed whose hole for it the previous pass
		// carries: a whole walk walks the link first, then the seed around it.
		if let Some((suffix, region)) = candidate.canonical.ancestors().find_map(|ancestor| {
			self.by_path
				.get_key_value(ancestor)
				.map(|(canonical, region)| (candidate.canonical.strip_prefix(canonical), region))
		}) && let Some(suffix) = suffix.ok().and_then(normalize_rel_path)
			&& !(region.seed
				&& candidate.key < region.key
				&& self
					.carried
					.aliases
					.get(&format!("{}/{suffix}", region.key.rel_path))
					.is_some_and(|target| *target == candidate.key.rel_path))
		{
			return alias(candidate.key, region, &suffix);
		}
		// Over some: walked, with a hole at each.
		let mut holes = HashMap::new();
		for (canonical, region) in self
			.by_path
			.range(candidate.canonical.clone()..)
			.take_while(|(canonical, _)| canonical.starts_with(&candidate.canonical))
		{
			// A region under a name that cannot be keyed lies where the walk never descends, so a
			// whole walk walks it too rather than alias it: no contest, whichever link outranks.
			let Some(suffix) = canonical
				.strip_prefix(&candidate.canonical)
				.ok()
				.and_then(normalize_rel_path)
			else {
				continue;
			};
			if region.seed && candidate.key < region.key {
				return Decision::Contested;
			}
			holes.insert(
				format!("{}/{suffix}", candidate.key.rel_path),
				region.key.rel_path.clone(),
			);
		}
		// It may lead where a seed that no longer resolves led.
		if holes.is_empty() && matches!(self.seeds, Seeds::Stale) {
			return Decision::Contested;
		}
		// The walk met the link a listing ago; one that leads elsewhere now is not walked under a
		// claim to where it led. One that no longer resolves is left to the walk to report.
		if let Ok((id, canonical)) = TargetId::resolve(&candidate.path)
			&& (id != candidate.id || canonical != candidate.canonical)
		{
			return Decision::Retargeted {
				link: candidate.key.rel_path,
			};
		}
		self.holes = holes;
		Decision::Walk {
			path: candidate.path,
			depth: candidate.depth,
			claim: Claim {
				key: candidate.key,
				id: candidate.id,
				canonical: candidate.canonical,
			},
		}
	}

	/// Make regions of the links the previous pass walked outside the walk's start, once, at the
	/// first candidate popped or before a start under one of them is listed, so a subtree walk that
	/// meets no link outside the root and starts under none needs none of them. Their targets are
	/// resolved once for every walk of the pass ([`CarriedOutside`]).
	fn resolve_seeds(&mut self) {
		if !matches!(self.seeds, Seeds::Unresolved) {
			return;
		}
		// A walk of the root decides every link itself.
		if self.start.is_empty() {
			self.seeds = Seeds::Resolved;
			return;
		}
		let carried = self.carried;
		let (mut stale, mut merged) = (false, false);
		for (rel_path, target) in carried
			.winners
			.iter()
			.zip(carried.targets(self.root, self.canonical_root))
		{
			if rel_path == self.start || plan::is_under(rel_path, self.start) {
				continue;
			}
			// Copied: the regions are this walk's, the targets the pass's.
			let Some((id, canonical)) = target.clone() else {
				stale = true;
				continue;
			};
			if self.by_id.contains_key(&id) || self.by_path.contains_key(&canonical) {
				tracing::debug!(
					"local scan of {}: the outside link {rel_path:?} the previous pass walked now \
					 leads where another it walked does",
					self.root.display()
				);
				merged = true;
				continue;
			}
			self.by_id.insert(id, canonical.clone());
			self.by_path.insert(
				canonical,
				Region {
					key: Key::of(rel_path.clone(), self.baseline),
					seed: true,
				},
			);
		}
		self.seeds = if merged {
			Seeds::Merged
		} else if stale {
			Seeds::Stale
		} else {
			Seeds::Resolved
		};
	}
}

/// `key`'s link as an alias of `region`'s link, or of `suffix` below it: contested where the region
/// is a seed `key` outranks.
fn alias(key: Key, region: &Region, suffix: &str) -> Decision {
	if region.seed && key < region.key {
		return Decision::Contested;
	}
	let target = if suffix.is_empty() {
		region.key.rel_path.clone()
	} else {
		format!("{}/{suffix}", region.key.rel_path)
	};
	Decision::Alias {
		link: key.rel_path,
		target,
	}
}

#[cfg(all(test, unix))]
mod tests {
	use std::{ffi::OsStr, fs, os::unix::ffi::OsStrExt, os::unix::fs::symlink};

	use uuid::Uuid;

	use super::*;

	/// A root holding the link `l` to `first`, beside `first` and `second` outside it, under a
	/// fresh base directory.
	fn a_link_to_first() -> (PathBuf, PathBuf) {
		let base = std::env::temp_dir().join(format!("filen_outside_test_{}", Uuid::new_v4()));
		for dir in ["root", "first", "second"] {
			fs::create_dir_all(base.join(dir)).unwrap();
		}
		symlink(base.join("first"), base.join("root").join("l")).unwrap();
		(base.clone(), base.join("root"))
	}

	/// The link `l` met by a whole walk of `root`, then decided once `retarget` has run.
	fn decide_after(root: &Path, retarget: impl FnOnce()) -> Option<Decision> {
		let canonical_root = fs::canonicalize(root).unwrap();
		let baseline = Baseline::default();
		let carried = CarriedOutside::default();
		let mut outside = OutsideLinks::new(root, Some(&canonical_root), &baseline, "", &carried);
		let link = root.join("l");
		let mut rel_path = "l".to_owned();
		assert!(outside.defer(&link, &mut rel_path, 1, fs::canonicalize(&link).unwrap()));
		retarget();
		outside.pop()
	}

	#[test]
	fn a_link_leading_where_it_led_when_the_walk_met_it_is_walked() {
		let (base, root) = a_link_to_first();

		let decision = decide_after(&root, || ());
		fs::remove_dir_all(&base).ok();

		assert!(
			matches!(&decision, Some(Decision::Walk { depth: 1, .. })),
			"walked"
		);
	}

	#[test]
	fn a_link_retargeted_after_the_walk_met_it_is_not_walked() {
		let (base, root) = a_link_to_first();

		let decision = decide_after(&root, || {
			fs::remove_file(root.join("l")).unwrap();
			symlink(base.join("second"), root.join("l")).unwrap();
		});
		fs::remove_dir_all(&base).ok();

		assert!(
			matches!(&decision, Some(Decision::Retargeted { link }) if link == "l"),
			"retargeted"
		);
	}

	/// A seed region of the previous pass's link `rel_path`, untracked, at `canonical`.
	fn seed(outside: &mut OutsideLinks<'_>, rel_path: &str, canonical: PathBuf) {
		outside.by_path.insert(
			canonical,
			Region {
				key: Key {
					untracked: true,
					rel_path: rel_path.to_owned(),
				},
				seed: true,
			},
		);
	}

	/// `o` outside the root, and `o/bad<0xff>/s` below it behind a name that is not UTF-8, where a
	/// whole walk of `o` never descends. Paths only: macOS refuses such a name on disk, and the
	/// decisions below compare paths alone.
	fn outer_and_unkeyable_inner() -> (PathBuf, PathBuf) {
		let outer = PathBuf::from("/filen-outside-test/o");
		let inner = outer.join(OsStr::from_bytes(b"bad\xff")).join("s");
		(outer, inner)
	}

	/// A link outranking a seed whose target lies below its own behind a name that is not UTF-8 is
	/// walked, as a whole walk walks both: no hole can be left at a name the walk never reaches.
	#[test]
	fn a_link_above_a_seed_behind_a_non_utf8_name_is_walked_not_contested() {
		let root = Path::new("/filen-outside-test/root");
		let (outer, inner) = outer_and_unkeyable_inner();
		let baseline = Baseline::default();
		let carried = CarriedOutside::default();
		let mut outside = OutsideLinks::new(root, Some(root), &baseline, "dir", &carried);
		outside.seeds = Seeds::Resolved;
		seed(&mut outside, "x", inner);

		let decision = outside.decide(Candidate {
			key: Key {
				untracked: true,
				rel_path: "dir/w".to_owned(),
			},
			path: root.join("dir").join("w"),
			depth: 2,
			canonical: outer,
			id: TargetId {
				device: 1,
				inode: 1,
			},
		});

		assert!(
			matches!(decision, Decision::Walk { depth: 2, .. }),
			"walked"
		);
		assert!(outside.holes.is_empty());
	}

	/// A walk starting inside a seed's directory leaves no hole, and contests nothing, for another
	/// seed it outranks behind a name that is not UTF-8: a whole walk walks that one too.
	#[test]
	fn a_start_inside_a_seed_holding_another_behind_a_non_utf8_name_is_not_contested() {
		let root = Path::new("/filen-outside-test/root");
		let (outer, inner) = outer_and_unkeyable_inner();
		let baseline = Baseline::default();
		let winners = BTreeSet::from(["w".to_owned(), "x".to_owned()]);
		let aliases = BTreeMap::new();
		let carried = CarriedOutside::new(&winners, &aliases);
		let mut outside = OutsideLinks::new(root, Some(root), &baseline, "w/d", &carried);
		outside.seeds = Seeds::Resolved;
		seed(&mut outside, "w", outer);
		seed(&mut outside, "x", inner);

		assert!(outside.hole_start(), "contested");
		assert!(outside.holes.is_empty());
	}
}
