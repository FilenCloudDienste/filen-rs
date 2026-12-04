//! The scan's directory walk: depth-first, in pre-order and in the order each directory lists its
//! entries, following symlinks.
//!
//! An entry reached through a symlink is stat'd to its target and classified by it, a link that
//! does not resolve is an error at its path, and a followed directory that is one of the walk's own
//! open ancestors, a real ancestor of the pair root the walk belongs to, or that root under another
//! spelling, is a loop error rather than a second descent.
//!
//! Once a walk has handed over everything from its start, [`Walk::restart`] walks on from another
//! start: the scan walks each symlinked directory outside the pair root that way, once it has
//! walked everything else. The directories the walk is inside start again at the new start.
//!
//! A directory is not opened when it is handed over, only when the walk descends into it: on the
//! next [`next`](Iterator::next) unless the caller skipped it first, or at [`Walk::enter`]. A
//! directory the caller skips is never opened, by its listing or by the loop check, so a link to a
//! folder the operating system guards (macOS asks the user before an app reads `~/Documents`) asks
//! nothing when the scan ignores it.
//!
//! The loop check is `walkdir`'s own: a [`Handle`] opened on the followed directory, compared with
//! one opened on each ancestor in turn (device and inode on unix, volume serial number and file
//! index on Windows), both held open while they are compared. A handle that cannot be opened fails
//! the check: at the followed directory's path for its own handle, as an error that names no path
//! for an ancestor's.
//!
//! Beyond `walkdir`, the check also compares the followed directory with every real ancestor of the
//! canonical pair root, up to the filesystem root, nearest first, after the directories the walk is
//! inside. The walk starts at the pair root or below it, so those are never directories it is
//! inside, and a link to one of them (a Wine prefix's `z:`, a link to `/`) would otherwise walk the
//! filesystem above the root, the root among it. They are compared by handle, never by path, so a
//! bind mount, a case-insensitive volume or `/var` against `/private/var` needs no special case.
//!
//! It compares it with the pair root itself too: the root reached under a spelling its canonical
//! path is not (a bind mount of it, or its firmlinked `/System/Volumes/Data` spelling on macOS) is
//! a loop onto the root, where the walk would otherwise sync the whole root a second time under
//! the link. A directory with the root's handle whose canonical path IS the root's passes this
//! check: that is a link the scan aliases to the root by its path before it enters it, and a
//! change-scoped observation that meets one under a dirty path reads it as the scan does.
//!
//! A directory listed below a followed one, or a start the way down to which from the pair root
//! passes through a symlink, is compared with those ancestors too, though not with the directories
//! the walk is inside. A link can lead to a directory that holds an ancestor of the root under
//! another path without being one itself: on macOS, `/System/Volumes/Data` holds `Users` and
//! `private`, the very directories `/Users` and `/private` firmlink to, so a link to it would reach
//! the root again through plain directories that the check of followed ones never sees. That costs
//! a handle opened per directory below a link, never one in a tree with no links. The directories
//! on the way down to a start are not checked here: the caller checks those (the change-scoped
//! observation checks a dirty path's ancestors before it walks the path).
//!
//! The ancestors' handles are opened once per walk, at its first check, and held to its end,
//! across every [`Walk::restart`]: one set for every check, where a set per check would open as
//! many handles again for each link followed (a `node_modules` tree has thousands), and holding
//! them keeps an inode from being reused under the comparison. A walk that follows no directory
//! opens none of them. Only the ancestors themselves are opened, never anything below one, so a
//! root outside the folders macOS guards asks no permission for them (a root inside one is read
//! with that permission already). An ancestor whose handle is refused for want of permission is
//! left out of the check rather than failing it: opening a handle asks no more of a directory than
//! listing it does, so a directory that is that ancestor is never descended into either, and fails
//! its own handle at its path. Any other failure to open one, or a pair root that does not resolve,
//! fails every check of the walk, each at the directory it leaves unread, with an error that names
//! the ancestor (or the unresolved root). The failure is kept, logged once and never retried: the
//! ancestors are opened once per walk either way.
//!
//! On unix it yields what `walkdir`'s `WalkDir::new(start).follow_links(true)` yields, entry for
//! entry and error for error (the parity test below, unix-only, holds it to that), except where the
//! descent decides. `walkdir` opens a directory and makes the loop check as it hands the directory
//! over, so a followed directory that fails the check is, there, one error in place of the entry,
//! and one the caller would have skipped is reported all the same. Here the entry is handed over,
//! then the error follows if the caller descends, and nothing follows if it skips. A directory
//! removed between its hand-over and its descent is a listing error here, where `walkdir` had it
//! open already. And a listing that fails part-way is an error at the directory's path here, where
//! `walkdir`'s names no path. A link to an ancestor of the pair root (above the start, for
//! `walkdir`) is a loop error here, where `walkdir` walks into the ancestor and lists it until it
//! meets, one level down, the directory it is inside.
//!
//! On Windows `walkdir` opens and keeps a handle to each directory as it descends into it, where
//! this walk, on every platform, opens one only for a loop check, as `walkdir` does on unix, or for
//! the check of a directory below a link. So a directory `walkdir` cannot open a handle to is,
//! there, one error with no path in place of the directory; here it is the directory, then its
//! listing error at its path if it cannot be listed either (or its handle's, below a link). And a
//! loop check costs a handle opened per directory the walk is inside, where `walkdir` reuses the
//! ones it keeps: it is made only for a symlink or junction to a directory, and the check against
//! the pair root's ancestors only below one.

use std::{
	ffi::OsStr,
	fs::{self, FileType, ReadDir},
	io,
	path::{Path, PathBuf},
	sync::Arc,
	vec,
};

use same_file::Handle;

/// How many directory streams the walk keeps open at once. A walk deeper than this reads the
/// listing of its outermost open directory into memory and closes it, so the walk's file
/// descriptors stay bounded however deep the tree is (`walkdir`'s default too).
const MAX_OPEN: usize = 10;

/// One entry the walk reached.
#[derive(Debug)]
pub(super) struct Entry {
	path: PathBuf,
	/// The type of what the entry leads to: a symlink is classified by its target.
	file_type: FileType,
	/// Whether the walk reached this through a symlink.
	followed: bool,
	/// How far below the start: `0` for the start itself.
	depth: usize,
}

impl Entry {
	/// The entry at `path`, stat'd through a symlink when `follow` is set.
	fn at(path: PathBuf, depth: usize, follow: bool) -> Result<Self, WalkError> {
		let metadata = if follow {
			fs::metadata(&path)
		} else {
			fs::symlink_metadata(&path)
		};
		match metadata {
			Ok(metadata) => Ok(Self {
				path,
				file_type: metadata.file_type(),
				followed: follow,
				depth,
			}),
			Err(source) => Err(WalkError::Io {
				path: Some(path),
				source,
			}),
		}
	}

	/// The entry a directory listed, not yet followed.
	fn listed(entry: &fs::DirEntry, depth: usize) -> Result<Self, WalkError> {
		Ok(Self {
			path: entry.path(),
			file_type: entry.file_type().map_err(|source| WalkError::Io {
				path: Some(entry.path()),
				source,
			})?,
			followed: false,
			depth,
		})
	}

	pub(super) fn path(&self) -> &Path {
		&self.path
	}

	pub(super) fn file_name(&self) -> &OsStr {
		self.path.file_name().unwrap_or(self.path.as_os_str())
	}

	/// The type of what the entry leads to (a directory or a file for a symlink to one).
	pub(super) fn file_type(&self) -> FileType {
		self.file_type
	}

	pub(super) fn path_is_symlink(&self) -> bool {
		self.followed
	}

	pub(super) fn depth(&self) -> usize {
		self.depth
	}

	/// The entry's metadata as it is on disk now: through the symlink for an entry reached through
	/// one, of the entry itself otherwise.
	///
	/// Stat'd on every platform, never taken from the listing. On Windows the listing's metadata is
	/// the copy of each entry's times and size that NTFS keeps in its parent's index and updates
	/// lazily: a file written through a handle still open, or a directory whose last child was
	/// created since, lists what it was before. The scan's fast path trusts the size and mtime, so a
	/// stale copy would keep a changed file's old hash.
	pub(super) fn metadata(&self) -> io::Result<fs::Metadata> {
		if self.followed {
			fs::metadata(&self.path)
		} else {
			fs::symlink_metadata(&self.path)
		}
	}
}

/// What the walk could not read.
#[derive(Debug)]
pub(super) enum WalkError {
	/// An entry, a listing or a symlink that could not be read: `path` is the entry, or the
	/// directory whose listing failed, to open or part-way, or the directory the loop check could
	/// not be made for against the pair root's ancestors. It is `None` only for the handle of a
	/// directory the walk is inside that the loop check could not open.
	Io {
		path: Option<PathBuf>,
		source: io::Error,
	},
	/// The directory at `child`, reached through a symlink, leading back onto `ancestor`: a
	/// directory the walk is inside, or a real ancestor of the pair root or the root itself, named by
	/// its canonical path (on Windows without the verbatim prefix, as `dunce` simplifies it).
	Loop { ancestor: PathBuf, child: PathBuf },
}

impl WalkError {
	/// The path the error is about: the link, for a loop.
	pub(super) fn path(&self) -> Option<&Path> {
		match self {
			Self::Io { path, .. } => path.as_deref(),
			Self::Loop { child, .. } => Some(child),
		}
	}

	/// The error as an I/O error, as the scan reports it: a loop is one naming its ancestor.
	pub(super) fn into_io_error(self) -> io::Error {
		match self {
			Self::Io { source, .. } => source,
			Self::Loop { ancestor, .. } => {
				io::Error::other(format!("symlink loops back onto {}", ancestor.display()))
			}
		}
	}
}

type Listing = Result<Entry, WalkError>;

/// What is left of one directory's listing.
pub(super) enum Remaining {
	/// Still being read from the directory's open stream. Boxed because Windows' `ReadDir` holds
	/// a whole `WIN32_FIND_DATAW` (over 600 bytes), which every directory read into memory would
	/// otherwise carry too.
	Open { stream: Box<ReadDir>, depth: usize },
	/// Read into memory: the stream was closed to stay under [`MAX_OPEN`], or failed to open.
	Read(vec::IntoIter<Listing>),
}

/// A directory the walk is inside.
struct Dir {
	path: PathBuf,
	remaining: Remaining,
	/// Whether it was reached through a symlink, its own or one above it, so that every directory
	/// it lists is checked against the pair root's ancestors.
	under_link: bool,
}

impl Iterator for Dir {
	type Item = Listing;

	/// The directory's next listed entry. A listing that fails part-way is an error at the
	/// directory's path.
	fn next(&mut self) -> Option<Listing> {
		match &mut self.remaining {
			Remaining::Open { stream, depth } => stream.next().map(|listed| {
				listed
					.map_err(|source| WalkError::Io {
						// The error owns its path, and the walk keeps the directory's.
						path: Some(self.path.clone()),
						source,
					})
					.and_then(|listed| Entry::listed(&listed, *depth))
			}),
			Remaining::Read(rest) => rest.next(),
		}
	}
}

/// A directory handed over and not yet descended into.
struct Unentered {
	path: PathBuf,
	depth: usize,
	/// Whether it was reached through a symlink, and so is checked for a loop.
	followed: bool,
	/// Whether it was reached through a symlink, its own or one above it, and so is checked
	/// against the pair root's ancestors.
	under_link: bool,
}

/// A real ancestor of the pair root, held open for the loop check (see the module docs).
struct RootAncestor {
	/// Canonical, as the loop error names it.
	path: PathBuf,
	handle: Handle,
}

/// The real ancestors of a pair root, and the root itself, which a directory reached through a
/// symlink is checked against (see the module docs). Shared with the change-scoped observation,
/// which checks a dirty path's ancestors with it.
pub(super) struct RootAncestors {
	/// The canonical pair root, or `None` if it did not resolve.
	canonical_root: Option<PathBuf>,
	/// What the first check opened, kept for every later one, a failure included.
	opened: Option<Result<Opened, Unchecked>>,
}

/// The handles [`RootAncestors`] compares with.
struct Opened {
	/// The pair root's own.
	root: Option<Handle>,
	/// Its real ancestors, nearest first.
	ancestors: Vec<RootAncestor>,
}

/// Why no directory reached through a symlink can be checked against the pair root's ancestors:
/// every check of the walk fails with it, at the directory it leaves unread.
#[derive(Debug, Clone, thiserror::Error)]
enum Unchecked {
	#[error(
		"the pair root does not resolve, so a directory reached through a symlink cannot be checked \
		 against its ancestors"
	)]
	RootUnresolved,
	#[error(
		"ancestor {} of the pair root cannot be opened ({cause}), so a directory reached through a \
		 symlink cannot be checked against it",
		ancestor.display()
	)]
	Unopenable {
		ancestor: PathBuf,
		/// Shared, as the one failure is every check's error.
		cause: Arc<io::Error>,
	},
}

impl RootAncestors {
	/// The ancestors of `canonical_root`, opened at the first check. `None` is a pair root that did
	/// not resolve, which fails every check.
	pub(super) fn new(canonical_root: Option<&Path>) -> Self {
		Self {
			canonical_root: canonical_root.map(Path::to_owned),
			opened: None,
		}
	}

	/// Check the directory at `dir`, reached through a symlink: a loop error if it is a real
	/// ancestor of the pair root, or the root under a spelling its canonical path is not, and an
	/// error at its path if its handle cannot be opened or the check cannot be made.
	pub(super) fn check(&mut self, dir: &Path) -> Result<(), WalkError> {
		let handle = Handle::from_path(dir).map_err(|source| WalkError::Io {
			path: Some(dir.to_owned()),
			source,
		})?;
		self.check_handle(dir, &handle)
	}

	/// [`check`](Self::check) for a directory whose handle is open already.
	fn check_handle(&mut self, dir: &Path, handle: &Handle) -> Result<(), WalkError> {
		let canonical_root = self.canonical_root.as_deref();
		let opened = self
			.opened
			.get_or_insert_with(|| open_root_ancestors(canonical_root))
			.as_ref()
			.map_err(|unchecked| WalkError::Io {
				path: Some(dir.to_owned()),
				source: io::Error::other(unchecked.clone()),
			})?;
		if let Some(ancestor) = opened
			.ancestors
			.iter()
			.find(|ancestor| ancestor.handle == *handle)
		{
			return Err(WalkError::Loop {
				ancestor: ancestor.path.clone(),
				child: dir.to_owned(),
			});
		}
		// Canonicalized only for a directory that has the root's handle, which no tree without such
		// a spelling of the root has.
		if let Some(canonical_root) = canonical_root
			&& opened.root.as_ref() == Some(handle)
			&& fs::canonicalize(dir).is_ok_and(|canonical| canonical != canonical_root)
		{
			return Err(WalkError::Loop {
				ancestor: dunce::simplified(canonical_root).to_owned(),
				child: dir.to_owned(),
			});
		}
		Ok(())
	}
}

/// The handles of `canonical_root` and of its real ancestors, nearest first. An ancestor whose
/// handle is refused for want of permission is left out; any other failure, or no root, fails the
/// whole set (see the module docs). A root whose own handle cannot be opened is left out of the
/// comparison: the walk of it fails at the root anyway.
fn open_root_ancestors(canonical_root: Option<&Path>) -> Result<Opened, Unchecked> {
	let canonical_root = canonical_root.ok_or(Unchecked::RootUnresolved)?;
	let root = Handle::from_path(canonical_root)
		.inspect_err(|err| {
			tracing::warn!(
				"walk: the pair root {} cannot be opened, so it is left out of the loop check: {err}",
				canonical_root.display()
			);
		})
		.ok();
	let mut ancestors = Vec::new();
	for path in canonical_root.ancestors().skip(1) {
		match Handle::from_path(path) {
			Ok(handle) => ancestors.push(RootAncestor {
				path: dunce::simplified(path).to_owned(),
				handle,
			}),
			Err(err) if err.kind() == io::ErrorKind::PermissionDenied => tracing::warn!(
				"walk: ancestor {} of the pair root refuses its handle, so it is left out of the loop \
				 check (a directory that is that ancestor cannot be opened either): {err}",
				path.display()
			),
			Err(err) => {
				tracing::warn!(
					"walk: ancestor {} of the pair root cannot be opened, failing every loop check of \
					 the walk: {err}",
					path.display()
				);
				return Err(Unchecked::Unopenable {
					ancestor: dunce::simplified(path).to_owned(),
					cause: Arc::new(err),
				});
			}
		}
	}
	Ok(Opened { root, ancestors })
}

/// The walk from one start (see the module docs).
pub(super) struct Walk {
	/// The start, until the first [`next`](Iterator::next) reads it.
	start: Option<PathBuf>,
	/// The directories the walk is inside, innermost last: the ones it lists from, and the
	/// ancestors a followed directory is checked against.
	inside: Vec<Dir>,
	/// The outermost of `inside` whose stream is still open; every one before it was read into
	/// memory.
	oldest_open: usize,
	/// The directory last handed over, until the walk descends into it or the caller skips it.
	unentered: Option<Unentered>,
	/// The pair root, as the start is spelled below it.
	pair_root: PathBuf,
	/// Its real ancestors, which a directory reached through a symlink is also checked against.
	root_ancestors: RootAncestors,
	/// How it reads each directory it opens.
	lister: Lister,
}

impl Walk {
	/// A walk from `start`, which is `pair_root` or a directory below it, spelled through it.
	/// `canonical_root` is `pair_root` canonicalized, `None` if it did not resolve. A followed
	/// directory is a loop if it is one the walk is inside, a real ancestor of the pair root or the
	/// root under another spelling, so a walk of a subtree still stops at a link to the pair root's
	/// own ancestors. `lister` reads each directory the walk opens: [`in_order`] in every walk but
	/// the tests'.
	pub(super) fn new(
		start: &Path,
		pair_root: &Path,
		canonical_root: Option<&Path>,
		lister: Lister,
	) -> Self {
		Self {
			start: Some(start.to_owned()),
			inside: Vec::new(),
			oldest_open: 0,
			unentered: None,
			pair_root: pair_root.to_owned(),
			root_ancestors: RootAncestors::new(canonical_root),
			lister,
		}
	}

	/// Walk from `start` next: the same walk, so the pair root's ancestor handles its loop checks
	/// opened are reused rather than opened again. `start` is handed over at depth `0`, as a walk's
	/// first start is, and is followed and loop-checked like any link the walk meets. Meant for a
	/// walk that has handed over everything from its last start; whatever it still had to hand over
	/// from there is dropped, never mixed into the walk from `start`.
	pub(super) fn restart(&mut self, start: &Path) {
		self.inside.clear();
		self.unentered = None;
		self.start = Some(start.to_owned());
		self.oldest_open = 0;
	}

	/// Leave the directory last handed over unread from here on, everything under it included. It
	/// is never opened, unless [`enter`](Self::enter) opened it already.
	pub(super) fn skip_current_dir(&mut self) {
		if self.unentered.take().is_none() {
			self.leave();
		}
	}

	/// Descend into the directory last handed over now rather than on the next
	/// [`next`](Iterator::next): check it for a loop if it was reached through a symlink, and open
	/// it. A caller that records each directory it admits calls this first, so a loop is known
	/// before the directory is recorded. On an error the directory is left unread and the walk goes
	/// on after it, as if it had been skipped; the caller must not skip it again. Nothing to do if
	/// the last thing handed over was not a directory, or was entered already.
	pub(super) fn enter(&mut self) -> Result<(), WalkError> {
		let Some(dir) = self.unentered.take() else {
			return Ok(());
		};
		// Only a directory can loop, and only one reached through a symlink can be an ancestor.
		if dir.followed {
			self.check_loop(&dir.path)?;
		} else if dir.under_link {
			self.root_ancestors.check(&dir.path)?;
		}
		self.open(dir);
		Ok(())
	}

	/// Whether the way from the pair root down to `start`, `start` itself aside, passes through a
	/// symlink. A directory on the way that cannot be stat'd counts as one: it costs only the
	/// checks below the start.
	fn way_down_passes_a_link(&self, start: &Path) -> bool {
		let Ok(below) = start.strip_prefix(&self.pair_root) else {
			return false;
		};
		start
			.ancestors()
			.skip(1)
			.take(below.components().count().saturating_sub(1))
			.any(|dir| !fs::symlink_metadata(dir).is_ok_and(|m| !m.file_type().is_symlink()))
	}

	fn leave(&mut self) {
		self.inside.pop();
		self.oldest_open = self.oldest_open.min(self.inside.len());
	}

	/// Follow `entry` if it is a symlink, and hold it for the descent if it is a directory, which
	/// the walk then lists before anything after it. Following a link stats its target, which does
	/// not open it. `under_link` is whether what holds the entry was reached through a symlink.
	fn reach(&mut self, entry: Entry, under_link: bool) -> Listing {
		let entry = if entry.file_type.is_symlink() {
			Entry::at(entry.path, entry.depth, true)?
		} else {
			entry
		};
		if entry.file_type.is_dir() {
			self.unentered = Some(Unentered {
				// Its own copy: the entry goes to the caller, and the walk needs the path until the
				// descent.
				path: entry.path.clone(),
				depth: entry.depth,
				followed: entry.followed,
				under_link: under_link || entry.followed,
			});
		}
		Ok(entry)
	}

	fn check_loop(&mut self, child: &Path) -> Result<(), WalkError> {
		let child_handle = Handle::from_path(child).map_err(|source| WalkError::Io {
			path: Some(child.to_owned()),
			source,
		})?;
		for ancestor in self.inside.iter().rev() {
			let ancestor_handle = Handle::from_path(&ancestor.path)
				.map_err(|source| WalkError::Io { path: None, source })?;
			if ancestor_handle == child_handle {
				return Err(WalkError::Loop {
					ancestor: ancestor.path.clone(),
					child: child.to_owned(),
				});
			}
		}
		self.root_ancestors.check_handle(child, &child_handle)
	}

	fn open(&mut self, dir: Unentered) {
		if self.inside.len() - self.oldest_open == MAX_OPEN {
			if let Some(oldest) = self.inside.get_mut(self.oldest_open) {
				let rest = oldest.by_ref().collect::<Vec<_>>();
				oldest.remaining = Remaining::Read(rest.into_iter());
			}
			self.oldest_open += 1;
		}
		let remaining = match fs::read_dir(&dir.path) {
			Ok(stream) => (self.lister)(stream, &dir.path, dir.depth + 1),
			// Reported as the next thing listed.
			Err(source) => Remaining::Read(
				vec![Err(WalkError::Io {
					path: Some(dir.path.clone()),
					source,
				})]
				.into_iter(),
			),
		};
		self.inside.push(Dir {
			path: dir.path,
			remaining,
			under_link: dir.under_link,
		});
	}
}

impl Iterator for Walk {
	type Item = Listing;

	fn next(&mut self) -> Option<Listing> {
		if let Some(start) = self.start.take() {
			let under_link = self.way_down_passes_a_link(&start);
			return Some(
				Entry::at(start, 0, false).and_then(|start| self.reach(start, under_link)),
			);
		}
		if let Err(err) = self.enter() {
			return Some(Err(err));
		}
		while let Some(dir) = self.inside.last_mut() {
			let under_link = dir.under_link;
			match dir.next() {
				None => self.leave(),
				Some(listed) => {
					return Some(listed.and_then(|entry| self.reach(entry, under_link)));
				}
			}
		}
		None
	}
}

/// How a walk reads a directory it opens: what is left of the directory just opened at `path`,
/// whose entries lie `depth` below the start.
pub(super) type Lister = fn(ReadDir, &Path, usize) -> Remaining;

/// The [`Lister`] of every walk but the tests': the directory's stream, read in the order the file
/// system lists it.
pub(super) fn in_order(stream: ReadDir, _path: &Path, depth: usize) -> Remaining {
	Remaining::Open {
		stream: Box::new(stream),
		depth,
	}
}

/// A [`Lister`] that lists every directory backwards, so a test can show that what the scan
/// decides does not depend on the order a file system lists entries in. Unix only, as the symlinks
/// those tests make are.
#[cfg(all(test, unix))]
pub(super) mod test_support {
	use std::{fs::ReadDir, path::Path};

	use super::{Entry, Remaining, WalkError};

	/// The directory just opened at `path`, whose entries lie `depth` below the start, read into
	/// memory backwards.
	pub(in crate::sync_engine) fn backwards(
		stream: ReadDir,
		path: &Path,
		depth: usize,
	) -> Remaining {
		let mut listed = stream
			.map(|listed| {
				listed
					.map_err(|source| WalkError::Io {
						path: Some(path.to_owned()),
						source,
					})
					.and_then(|listed| Entry::listed(&listed, depth))
			})
			.collect::<Vec<_>>();
		listed.reverse();
		Remaining::Read(listed.into_iter())
	}
}

#[cfg(all(test, unix))]
mod tests;
