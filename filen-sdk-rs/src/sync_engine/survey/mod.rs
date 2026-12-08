//! The survey of a local root before it becomes a pair: what its first pass would walk, counted
//! without reading any file's content.
//!
//! It IS the scan's walk ([`scan::scan_local_surveyed`]): the same filter, the same built-in,
//! user and `.filenignore` rules, the same aliases for links to directories walked elsewhere, the
//! same loop check and the same collision key, run with a sink that only counts. So its counts are
//! what the pair's first pass will see, with two differences that come from reading no content:
//! a file that cannot be opened counts as a file here and is no unreadable entry, as nothing tries
//! to open it; and the one kind of file the survey does read is a `.filenignore`, since its rules
//! decide what the walk admits.
//!
//! The rules are the local ones only. A remote `.filenignore` needs a remote listing, which a
//! survey does not make: for a mode that pushes, such a file adds rules only to a directory with no
//! rule file on disk, so the survey counts more than the first pass where the remote holds rule
//! files the disk does not.
//!
//! Nothing is written or removed: a stale download temp file the walk passes is left for the
//! pair's first pass.

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
#[cfg(windows)]
use std::path::{Component, Prefix};
use std::{
	collections::HashMap,
	convert::Infallible,
	path::{Path, PathBuf},
	sync::atomic::AtomicBool,
};

#[cfg(any(unix, test))]
use super::plan::is_under;
use super::{
	baseline::NodeKind,
	ignore::IgnoreRules,
	names::{self, Leaf},
	outcome::{UnsyncablePath, UnsyncableReason},
	plan::{at_or_under_root, is_at_or_under, join_path},
	relpath::{parent_path, split_parent},
	scan::{
		self, Collision, Found, LinkMarks, RuleFiles, ScanError, ScanRoot, ScanSink, SurveyHooks,
		WalkProgress, collision_hash, collision_key, marked_protected, normalize_rel_path,
	},
	walk,
};
use crate::util::widen;

/// What the survey of a pair's local root counted. Every count is of entries below the root.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SurveyCounts {
	/// Directories the first pass would hold a node for: a twin refused for a name another took is
	/// not one.
	pub dirs: u64,
	/// Files the first pass would hold a node for, likewise.
	pub files: u64,
	/// The files' sizes, in bytes, as the walk stat'd them; the sum stops at `u64::MAX`.
	pub bytes: u64,
	/// Symlinks the rules admit that lead to a file, which the first pass syncs as that file.
	pub symlinks_to_files: u64,
	/// Symlinks the rules admit that lead to a directory, where the walk walked them
	/// ([`outside_dirs`](Self::outside_dirs)), left them out because the directory is walked under
	/// another path ([`aliased_inside`](Self::aliased_inside),
	/// [`aliased_outside`](Self::aliased_outside)), or found them to [`loop`](Self::loops). A link
	/// the walk could not enter counts under [`unreadable`](Self::unreadable) alone, and a link
	/// whose target does not resolve, that was retargeted while the walk passed it, or that Windows
	/// keeps from being read (`My Music` in `Documents`), in none of these.
	pub symlinks_to_dirs: u64,
	/// Symlinks walked to a directory outside the root, each the one link its directory is walked
	/// under.
	pub outside_dirs: u64,
	/// Symlinks to a directory inside the root, which is walked under its own path instead.
	pub aliased_inside: u64,
	/// Directories outside the root left out here because a link walks them under another path: a
	/// further link to a directory one walks already, or a directory inside one walked that another
	/// link walks.
	pub aliased_outside: u64,
	/// Directories leading back onto one above them, onto an ancestor of the root or onto the root
	/// under another spelling: symlinks, and directories below a symlink that are such an ancestor
	/// (see [`SurveyLoop`]). Nothing under one is walked.
	pub loops: u64,
	/// Entries, listings and dangling symlinks that could not be read, and the root itself if it
	/// could not be. Not a link Windows keeps from being read, such as `My Music` in `Documents`,
	/// which the pair leaves alone.
	pub unreadable: u64,
	/// The top-most entries a user rule or a `.filenignore` hides.
	pub ignored: u64,
	/// Entries only the built-in rules hide (such as `.DS_Store`).
	pub ignored_by_defaults: u64,
	/// Entries refused because another took the name they fold to, once case and Unicode form are
	/// folded.
	pub collisions: u64,
	/// Entries whose name the remote would reject, or that is not valid UTF-8.
	pub invalid_names: u64,
	/// Directories on another device than the directory holding them: the top of each other file
	/// system the walk enters. On Windows only a symlinked directory whose target lies on another
	/// drive or share counts: a volume mounted into a folder without a link is not seen.
	pub other_device_dirs: u64,
	/// `.filenignore` lines and files that could not be used, and a user ignore that does not
	/// parse.
	pub rule_errors: u64,
}

/// A directory that leads back onto `ancestor` (see [`SurveyCounts::loops`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SurveyLoop {
	/// The directory, relative to the local root, `/`-joined.
	pub rel_path: String,
	/// The directory it leads back onto, canonical (on Windows without the verbatim prefix).
	pub ancestor: PathBuf,
}

/// An entry that could not be read (see [`SurveyCounts::unreadable`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SurveyUnreadable {
	/// The entry, relative to the local root, `/`-joined; `""` is the root itself.
	pub rel_path: String,
	/// What reading it failed with, as the operating system put it.
	pub error: String,
}

/// Two entries whose paths fold to one name: the one that took it and the one refused for it, each
/// relative to the local root and `/`-joined. Where the entry that took the name is no longer on
/// disk when the refused one is met, `taken` is the refused path under the taken twin of its
/// nearest refused directory (`A/x` for `a/x`), or the refused path itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SurveyCollision {
	/// The path that took the name.
	pub taken: String,
	/// The path refused for it, which the first pass holds no node for.
	pub refused: String,
}

/// A symlink walked to a directory outside the root (see [`SurveyCounts::outside_dirs`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SurveyOutsideDir {
	/// The link, relative to the local root, `/`-joined.
	pub rel_path: String,
	/// Its target, canonical.
	pub target: PathBuf,
	/// Whether the target lies on another device than the link's directory.
	pub other_device: bool,
}

/// What a survey found under a local root: what its pair's first pass would walk there.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LocalSurvey {
	/// Whether the walk read everything it admitted, as a pass's scan reports it: false where it
	/// missed something, or was stopped.
	pub complete: bool,
	/// What the walk counted.
	pub counts: SurveyCounts,
	/// Each loop behind [`SurveyCounts::loops`].
	pub loops: Vec<SurveyLoop>,
	/// Each entry behind [`SurveyCounts::unreadable`].
	pub unreadable: Vec<SurveyUnreadable>,
	/// Each collision behind [`SurveyCounts::collisions`].
	pub collisions: Vec<SurveyCollision>,
	/// Each link behind [`SurveyCounts::outside_dirs`].
	pub outside_dirs: Vec<SurveyOutsideDir>,
	/// Each with [`UnsyncableReason::InvalidName`].
	pub invalid_names: Vec<UnsyncablePath>,
}

/// Walk `root` as the first pass of a pair with no rows would, with `rules` and `rule_files`,
/// reading no file's content (see the module docs). `progress` counts what the walk lists. Once
/// `stop` is set the walk ends where it is, and the survey comes back incomplete.
pub(crate) fn survey_local(
	root: ScanRoot<'_>,
	rules: IgnoreRules,
	rule_files: &RuleFiles,
	stop: &AtomicBool,
	progress: &WalkProgress,
) -> LocalSurvey {
	survey_local_marking(root, rules, rule_files, stop, progress, marked_protected)
}

/// [`survey_local`], with `link_marks` saying which links are marked as protected ones.
fn survey_local_marking(
	root: ScanRoot<'_>,
	rules: IgnoreRules,
	rule_files: &RuleFiles,
	stop: &AtomicBool,
	progress: &WalkProgress,
	link_marks: LinkMarks,
) -> LocalSurvey {
	let mut observer = Observer::new(root.path);
	let (scan, _rules) = scan::scan_local_surveyed(
		root,
		rules,
		rule_files,
		SurveySink::new(root.path),
		SurveyHooks {
			stop,
			progress,
			on_admitted: &mut |entry, rel_path| observer.admitted(entry, rel_path),
			link_marks,
		},
	);
	observer.finish(root.path, scan)
}

/// What the walk's sink tallied (see [`SurveySink`]).
#[derive(Debug, Default)]
pub(crate) struct SurveyTally {
	dirs: u64,
	files: u64,
	bytes: u64,
	collisions: Vec<SurveyCollision>,
}

/// The [`ScanSink`] of a survey: it counts the nodes a pass would hold, and refuses an entry for a
/// name another took as a pass's sink does, without holding the tree.
///
/// It keeps 16 bytes for every name taken, as `MapSink` does: 96 bits of the name's
/// [`collision_hash`], and 32 of the hash of the path that took it ([`taker_hash`]). A hit is rare,
/// and only then is the path that took the name looked for, on disk: in the taken twin of the
/// nearest refused directory above the entry, where `a/x` meets `A/x`, and among the entry's
/// siblings. The one whose path hashes as the taker's did is the twin, so a third twin, or one the
/// rules hide, is never named in its place. Each directory is listed once while the walk is under
/// it, however many hits it holds (see [`TwinListings`]).
///
/// A hit always refuses the entry: two names that do not fold alike share 96 bits of their digests
/// once in about 2^48 names. A twin no longer on disk, or in a directory that cannot be listed, is
/// named by the path it would have under the taken directory, or else by the refused path itself.
struct SurveySink<'r> {
	root: &'r Path,
	claimed: HashMap<[u8; 12], u32>,
	/// Each directory refused for a name, mapped to the path that took it.
	refused_dirs: HashMap<String, String>,
	listings: TwinListings,
	tally: SurveyTally,
}

/// The 96 bits of `key`'s [`collision_hash`] that [`SurveySink`] keeps for a name taken.
fn key_digest(key: &str) -> [u8; 12] {
	*collision_hash(key)
		.to_le_bytes()
		.first_chunk()
		.expect("a u128 is 16 bytes")
}

/// The 32 bits of the [`collision_hash`] of `rel_path` itself, unfolded, that [`SurveySink`] keeps
/// of the path that took a name: they tell it apart from the other twins on disk.
fn taker_hash(rel_path: &str) -> u32 {
	u32::from_le_bytes(
		*collision_hash(rel_path)
			.to_le_bytes()
			.first_chunk()
			.expect("a u128 is 16 bytes"),
	)
}

impl<'r> SurveySink<'r> {
	fn new(root: &'r Path) -> Self {
		Self {
			root,
			claimed: HashMap::new(),
			refused_dirs: HashMap::new(),
			listings: TwinListings::default(),
			tally: SurveyTally::default(),
		}
	}

	/// The path that took the name `rel_path` folds to, from the paths hashing as `taker` (see
	/// [`SurveySink`]).
	fn twin(&mut self, rel_path: &str, taker: u32) -> String {
		let (parent, leaf) = split_parent(rel_path);
		let leaf_key = collision_key(leaf);
		let is_taker = |dir: &str, name: &str| taker_hash(&join_path(dir, name)) == taker;
		// The nearest refused directory above: what took its name holds the twin, in the common case
		// of a whole tree refused for another.
		let mut refused = parent;
		let taken_parent = loop {
			if refused.is_empty() {
				break None;
			}
			if let Some(taken) = self.refused_dirs.get(refused) {
				let below = parent
					.strip_prefix(refused)
					.map_or("", |rest| rest.trim_start_matches('/'));
				// The path is handed back, and the map keeps its own.
				break Some(if below.is_empty() {
					taken.clone()
				} else {
					join_path(taken, below)
				});
			}
			refused = parent_path(refused);
		};
		let frame = self.listings.frame(parent);
		if let Some(taken_parent) = &taken_parent
			&& let Some(name) = frame
				.twins(self.root, taken_parent)
				.find(&leaf_key, |name| is_taker(taken_parent, name))
		{
			return join_path(taken_parent, name);
		}
		if let Some(name) = frame
			.siblings(self.root, parent)
			.find(&leaf_key, |name| is_taker(parent, name))
		{
			return join_path(parent, name);
		}
		match taken_parent {
			Some(taken_parent) => join_path(&taken_parent, leaf),
			None => rel_path.to_owned(),
		}
	}
}

/// The directory listings [`SurveySink`]'s twin lookups took, one frame per directory a hit was in,
/// kept while the walk is at or under that directory. The walk puts entries in pre-order, so once
/// it puts an entry outside a frame's directory it is done with that directory, and the frame goes:
/// what is kept is the listings along one path from the root, not every directory with a hit.
#[derive(Default)]
struct TwinListings {
	frames: Vec<ListingFrame>,
}

impl TwinListings {
	/// The frame of the directory `dir`, dropping those of the directories the walk is done with.
	fn frame(&mut self, dir: &str) -> &mut ListingFrame {
		while self
			.frames
			.last()
			.is_some_and(|frame| !is_at_or_under(dir, &frame.dir))
		{
			self.frames.pop();
		}
		if self.frames.last().is_none_or(|frame| frame.dir != dir) {
			self.frames.push(ListingFrame {
				dir: dir.to_owned(),
				siblings: None,
				twins: None,
			});
		}
		self.frames
			.last_mut()
			.expect("just pushed if missing (should be impossible)")
	}
}

/// What [`TwinListings`] keeps for one directory with a hit: its own listing, and that of the
/// directory its twin entries lie in when it is under a refused directory.
struct ListingFrame {
	dir: String,
	siblings: Option<Listing>,
	/// The taken twin directory, with its listing.
	twins: Option<(String, Listing)>,
}

impl ListingFrame {
	/// The frame directory's listing, taken on the first question.
	fn siblings(&mut self, root: &Path, dir: &str) -> &Listing {
		self.siblings.get_or_insert_with(|| Listing::of(root, dir))
	}

	/// The listing of `taken_dir`, the taken twin of the frame's directory, taken on the first
	/// question.
	fn twins(&mut self, root: &Path, taken_dir: &str) -> &Listing {
		if self
			.twins
			.as_ref()
			.is_none_or(|(listed, _)| listed != taken_dir)
		{
			self.twins = Some((taken_dir.to_owned(), Listing::of(root, taken_dir)));
		}
		&self
			.twins
			.as_ref()
			.expect("just listed if missing (should be impossible)")
			.1
	}
}

/// A directory's entries, NFC, grouped by the [`collision_key`] of each name.
struct Listing(HashMap<String, Vec<String>>);

impl Listing {
	/// The entries of the directory `dir` (a key) under `root`; none if it cannot be listed.
	fn of(root: &Path, dir: &str) -> Self {
		let dir_path = if dir.is_empty() {
			root.to_path_buf()
		} else {
			names::on_disk(root, dir, Leaf::Existing)
		};
		let mut names = HashMap::<String, Vec<String>>::new();
		let entries = match std::fs::read_dir(&dir_path) {
			Ok(entries) => entries,
			Err(err) => {
				tracing::warn!(
					"local survey: cannot list {} to name a twin: {err}",
					dir_path.display()
				);
				return Self(names);
			}
		};
		for entry in entries.flatten() {
			if let Some(name) = normalize_rel_path(Path::new(&entry.file_name())) {
				names.entry(collision_key(&name)).or_default().push(name);
			}
		}
		Self(names)
	}

	/// The first entry folding to `leaf_key` that `wanted` picks.
	fn find(&self, leaf_key: &str, wanted: impl Fn(&str) -> bool) -> Option<&str> {
		self.0
			.get(leaf_key)?
			.iter()
			.map(String::as_str)
			.find(|name| wanted(name))
	}
}

impl ScanSink for SurveySink<'_> {
	type Error = Infallible;
	type Nodes = SurveyTally;

	fn put(&mut self, found: Found) -> Result<Option<Collision>, Infallible> {
		let key = key_digest(&collision_key(found.rel_path()));
		if let Some(&taker) = self.claimed.get(&key) {
			let taken = self.twin(found.rel_path(), taker);
			if let Found::Node(node) = &found
				&& node.kind == NodeKind::Dir
			{
				// Copies: both paths go back to the walk as well. A collision is rare.
				self.refused_dirs
					.insert(node.rel_path.clone(), taken.clone());
			}
			let refused = found.into_rel_path();
			// Copies, as above: the walk reports the pair too.
			self.tally.collisions.push(SurveyCollision {
				taken: taken.clone(),
				refused: refused.clone(),
			});
			return Ok(Some(Collision { taken, refused }));
		}
		self.claimed.insert(key, taker_hash(found.rel_path()));
		if let Found::Node(node) = found {
			match node.kind {
				NodeKind::Dir => self.tally.dirs = self.tally.dirs.saturating_add(1),
				NodeKind::File => {
					self.tally.files = self.tally.files.saturating_add(1);
					self.tally.bytes = self.tally.bytes.saturating_add(node.size);
				}
			}
		}
		Ok(None)
	}

	fn finish(self) -> Result<SurveyTally, Infallible> {
		Ok(self.tally)
	}
}

/// What the survey learns from the entries the walk admits, which its sink does not see: how each
/// was reached, and on which device.
struct Observer {
	symlinks_to_files: u64,
	other_device_dirs: u64,
	/// Each directory reached through its own symlink: its canonical target, and whether that lies
	/// on another device.
	followed_dirs: HashMap<String, (PathBuf, bool)>,
	devices: Devices,
}

impl Observer {
	fn new(root: &Path) -> Self {
		Self {
			symlinks_to_files: 0,
			other_device_dirs: 0,
			followed_dirs: HashMap::new(),
			devices: Devices::new(root),
		}
	}

	fn admitted(&mut self, entry: &walk::Entry, rel_path: &str) {
		let file_type = entry.file_type();
		if file_type.is_file() && entry.path_is_symlink() {
			self.symlinks_to_files = self.symlinks_to_files.saturating_add(1);
		}
		if !file_type.is_dir() {
			return;
		}
		let target = entry.path_is_symlink().then(|| {
			std::fs::canonicalize(entry.path()).unwrap_or_else(|err| {
				tracing::warn!(
					"local survey: the target of {:?} does not resolve: {err}",
					entry.path()
				);
				entry.path().to_path_buf()
			})
		});
		let other_device = self.devices.crossed(entry, rel_path, target.as_deref());
		if other_device {
			self.other_device_dirs = self.other_device_dirs.saturating_add(1);
		}
		if let Some(target) = target {
			self.followed_dirs
				.insert(rel_path.to_owned(), (target, other_device));
		}
	}

	fn finish(mut self, root: &Path, scan: scan::LocalScan<SurveyTally>) -> LocalSurvey {
		let mut survey = LocalSurvey {
			complete: scan.complete,
			..LocalSurvey::default()
		};
		let is_link = |rel_path: &str| {
			std::fs::symlink_metadata(names::on_disk(root, rel_path, Leaf::Existing))
				.is_ok_and(|meta| meta.file_type().is_symlink())
		};
		let mut rule_errors = 0u64;
		let mut loop_links = 0u64;
		for error in scan.errors {
			match error {
				ScanError::Loop {
					rel_path, ancestor, ..
				} => {
					loop_links = loop_links.saturating_add(u64::from(is_link(&rel_path)));
					survey.loops.push(SurveyLoop { rel_path, ancestor });
				}
				ScanError::Io {
					rel_path, source, ..
				} => survey.unreadable.push(SurveyUnreadable {
					rel_path,
					error: source.to_string(),
				}),
				ScanError::NonUtf8Name { lossy_path, .. } => {
					survey.invalid_names.push(UnsyncablePath {
						rel_path: lossy_path,
						reason: UnsyncableReason::InvalidName {
							detail: "the name is not valid UTF-8".to_owned(),
						},
					})
				}
				ScanError::IgnoreRules(_) => rule_errors = rule_errors.saturating_add(1),
			}
		}
		survey
			.invalid_names
			.extend(
				scan.invalid_names
					.into_iter()
					.map(|(rel_path, detail)| UnsyncablePath {
						rel_path,
						reason: UnsyncableReason::InvalidName { detail },
					}),
			);
		let (mut aliased_inside, mut aliased_outside, mut alias_links) = (0u64, 0u64, 0u64);
		for (alias, walked_at) in &scan.aliased_dirs {
			// An inside target's path is a real one, which never passes through a link; an outside
			// directory is walked under a link, or below one.
			if at_or_under_root(&scan.outside_dirs, walked_at) {
				aliased_outside = aliased_outside.saturating_add(1);
			} else {
				aliased_inside = aliased_inside.saturating_add(1);
			}
			alias_links = alias_links.saturating_add(u64::from(is_link(alias)));
		}
		survey.outside_dirs = scan
			.outside_dirs
			.iter()
			.map(|rel_path| {
				let (target, other_device) =
					self.followed_dirs.remove(rel_path).unwrap_or_else(|| {
						// Every link the walk walked was admitted and entered first.
						tracing::warn!(
							"local survey: the walked link {rel_path:?} was never admitted (should be impossible)"
						);
						(names::on_disk(root, rel_path, Leaf::Existing), false)
					});
				SurveyOutsideDir {
					rel_path: rel_path.clone(),
					target,
					other_device,
				}
			})
			.collect();
		let tally = scan.nodes;
		survey.counts = SurveyCounts {
			dirs: tally.dirs,
			files: tally.files,
			bytes: tally.bytes,
			symlinks_to_files: self.symlinks_to_files,
			symlinks_to_dirs: widen(survey.outside_dirs.len())
				.saturating_add(alias_links)
				.saturating_add(loop_links),
			outside_dirs: widen(survey.outside_dirs.len()),
			aliased_inside,
			aliased_outside,
			loops: widen(survey.loops.len()),
			unreadable: widen(survey.unreadable.len()),
			ignored: widen(scan.ignored.len()),
			ignored_by_defaults: widen(scan.ignored_default_untracked),
			collisions: widen(tally.collisions.len()),
			invalid_names: widen(survey.invalid_names.len()),
			other_device_dirs: self.other_device_dirs,
			rule_errors,
		};
		survey.collisions = tally.collisions;
		survey
	}
}

/// Which directories lie on another device than the directory holding them.
///
/// On unix, by device number: the walk is pre-order but for the links outside the root it takes
/// last, so the devices of the directories on the way to the current one are kept, and a parent
/// that is not among them (a link taken last) is stat'd. One stat per directory the walk admits,
/// for the survey alone.
///
/// On Windows there is no stable safe way to read a volume's serial, so a directory counts only
/// when it is a symlink whose canonical target lies on another drive or share (its path's prefix)
/// than the canonical directory holding the link. A volume mounted into a folder without a link is
/// not seen.
struct Devices {
	#[cfg(unix)]
	frames: DeviceFrames,
}

impl Devices {
	#[cfg(unix)]
	fn new(root: &Path) -> Self {
		Self {
			frames: DeviceFrames::new(device(root)),
		}
	}

	#[cfg(not(unix))]
	fn new(_root: &Path) -> Self {
		Self {}
	}

	/// Whether the directory `entry`, keyed `rel_path`, lies on another device than its parent.
	/// `target` is its canonical target, for one reached through its own symlink.
	#[cfg(unix)]
	fn crossed(&mut self, entry: &walk::Entry, rel_path: &str, _target: Option<&Path>) -> bool {
		let Some(dev) = device(entry.path()) else {
			return false;
		};
		self.frames
			.crossed(rel_path, dev, || entry.path().parent().and_then(device))
	}

	#[cfg(windows)]
	fn crossed(&mut self, entry: &walk::Entry, _rel_path: &str, target: Option<&Path>) -> bool {
		let Some(target) = target else {
			return false;
		};
		// Canonical, as the target is: only a followed directory gets here, and those are few.
		let holder = entry.path().parent().map(std::fs::canonicalize);
		match holder {
			Some(Ok(holder)) => volume(target) != volume(&holder),
			Some(Err(err)) => {
				tracing::warn!(
					"local survey: the directory holding {:?} does not resolve: {err}",
					entry.path()
				);
				false
			}
			None => false,
		}
	}

	#[cfg(not(any(unix, windows)))]
	fn crossed(&mut self, _entry: &walk::Entry, _rel_path: &str, _target: Option<&Path>) -> bool {
		false
	}
}

/// The drive or share a canonical `path` lies on: its prefix.
#[cfg(windows)]
fn volume(path: &Path) -> Option<Prefix<'_>> {
	match path.components().next() {
		Some(Component::Prefix(prefix)) => Some(prefix.kind()),
		_ => None,
	}
}

/// The device `path` lies on, following symlinks; `None` if it cannot be stat'd.
#[cfg(unix)]
fn device(path: &Path) -> Option<u64> {
	std::fs::metadata(path).ok().map(|meta| meta.dev())
}

/// The devices of the directories on the way from the root to the one the walk is in (see
/// [`Devices`]).
#[cfg(any(unix, test))]
struct DeviceFrames {
	root: Option<u64>,
	/// Each directory's key and device, outermost first.
	frames: Vec<(String, u64)>,
}

#[cfg(any(unix, test))]
impl DeviceFrames {
	fn new(root: Option<u64>) -> Self {
		Self {
			root,
			frames: Vec::new(),
		}
	}

	/// Whether the directory keyed `rel_path`, on device `dev`, lies on another device than its
	/// parent: the device kept for the parent, or `parent_device`'s answer where none is kept.
	fn crossed(
		&mut self,
		rel_path: &str,
		dev: u64,
		parent_device: impl FnOnce() -> Option<u64>,
	) -> bool {
		while self
			.frames
			.last()
			.is_some_and(|(dir, _)| !is_under(rel_path, dir))
		{
			self.frames.pop();
		}
		let (parent, _) = split_parent(rel_path);
		let parent_dev = match self.frames.last() {
			Some((dir, dev)) if dir == parent => Some(*dev),
			_ if parent.is_empty() => self.root,
			_ => parent_device(),
		};
		// Its own copy of the key: the walk keeps the entry's.
		self.frames.push((rel_path.to_owned(), dev));
		parent_dev.is_some_and(|parent_dev| parent_dev != dev)
	}
}

#[cfg(test)]
mod tests;
