//! The protected links: the hidden, access-denied junctions Windows keeps in a user's folders for
//! programs older than Vista (`My Music`, `My Pictures` and `My Videos` in `Documents`).
//!
//! Each leads to a folder Windows lists under its own name elsewhere, and its access list denies
//! everyone its listing, so no program reads through one and nothing was meant to. Taken as a
//! directory that cannot be read it would leave every scan of the pair partial, which holds all of
//! the pair's deletions, for as long as the folder exists.
//!
//! So such a link is left out instead: nothing is reported for it, the read it failed still counts
//! as whole, and it is recorded ([`LocalScan::protected_links`](super::LocalScan::protected_links))
//! for the engine to plan nothing at or under it, on either side. A link is one only if
//!
//! - the link itself is marked hidden and system, as Windows marks its own ([`marked_protected`]);
//! - reading it, at its own path, was refused for want of permission. When the folder it leads to
//!   is gone, following it finds nothing, and the link's own listing is asked instead; and
//! - the baseline has no row at or under it, in any spelling, as the file system takes any for the
//!   link's: what a pass synced through a link that has since become unreadable must not read as
//!   deleted. A row adopted at a mode switch does not count: nothing was synced by it.
//!
//! A link synced through and then renamed has no row at its new path. So the first pass to leave a
//! link out trashes no synced directory unasked (see `engine::Prepared::meets_new_link`).
//!
//! Anything else that cannot be read is what it always was. Off Windows no link is marked.

#[cfg(windows)]
use std::os::windows::fs::MetadataExt;
use std::{
	io::{self, ErrorKind},
	path::Path,
};

use crate::sync_engine::{baseline::BaselineState, rows::Baseline};

/// Whether what is at a path is a link carrying the marks of a protected one:
/// [`marked_protected`] outside the tests.
pub(crate) type LinkMarks = fn(&Path) -> bool;

/// Whether the link itself at `path`, whatever it leads to, is marked hidden and system. A
/// junction is a symlink to `std`.
#[cfg(windows)]
pub(crate) fn marked_protected(path: &Path) -> bool {
	std::fs::symlink_metadata(path).is_ok_and(|link| {
		link.file_type().is_symlink() && hidden_and_system(link.file_attributes())
	})
}

/// Nothing marks a link so elsewhere.
#[cfg(not(windows))]
pub(crate) fn marked_protected(_path: &Path) -> bool {
	false
}

/// Whether `attributes` holds both `FILE_ATTRIBUTE_HIDDEN` and `FILE_ATTRIBUTE_SYSTEM` (winnt.h).
/// Literals, held to `windows-sys`'s on Windows, so that the test of it runs everywhere.
#[cfg(any(windows, test))]
fn hidden_and_system(attributes: u32) -> bool {
	const HIDDEN: u32 = 0x2;
	const SYSTEM: u32 = 0x4;
	#[cfg(windows)]
	const _: () = {
		use windows_sys::Win32::Storage::FileSystem::{
			FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_SYSTEM,
		};
		assert!(HIDDEN == FILE_ATTRIBUTE_HIDDEN && SYSTEM == FILE_ATTRIBUTE_SYSTEM);
	};
	attributes & (HIDDEN | SYSTEM) == HIDDEN | SYSTEM
}

/// Tells the protected links among the reads that failed (see the module docs).
#[derive(Clone, Copy)]
pub(in crate::sync_engine) struct ProtectedLinks<'b> {
	marks: LinkMarks,
	baseline: &'b Baseline,
}

impl<'b> ProtectedLinks<'b> {
	pub(in crate::sync_engine) fn new(marks: LinkMarks, baseline: &'b Baseline) -> Self {
		Self { marks, baseline }
	}

	/// Whether the read of `path`, keyed `rel_path`, that failed with `source` failed at a protected
	/// link. Never the pair root, the one path keyed `""`.
	pub(in crate::sync_engine) fn refused(
		&self,
		path: &Path,
		rel_path: &str,
		source: &io::Error,
	) -> bool {
		!rel_path.is_empty()
			&& match source.kind() {
				ErrorKind::PermissionDenied => (self.marks)(path),
				// Following a link whose folder is gone finds nothing.
				ErrorKind::NotFound => (self.marks)(path) && listing_refused(path),
				_ => false,
			} && !self.synced_through(rel_path)
	}

	/// Whether a row but an adopted one is at or under `rel_path`, in any spelling.
	fn synced_through(&self, rel_path: &str) -> bool {
		self.baseline
			.any_folded_row_at_or_under(rel_path, &mut |path| {
				self.baseline
					.get(path)
					.is_some_and(|row| row.state != BaselineState::Adopted)
			})
	}
}

/// Whether listing the link at `path` itself is refused for want of permission. A link whose folder
/// is gone answers that it was not found when followed, yet a protected one still refuses its own
/// listing; a dangling link of any other kind answers that it was not found here too.
fn listing_refused(path: &Path) -> bool {
	std::fs::read_dir(path).is_err_and(|e| e.kind() == ErrorKind::PermissionDenied)
}

/// A tree holding a link that cannot be read, for the tests of every module that meets one.
/// Unix only, where a mode denies a directory.
#[cfg(all(test, unix))]
pub(in crate::sync_engine) mod test_support {
	use std::{
		fs,
		os::unix::fs::{PermissionsExt, symlink},
		path::{Path, PathBuf},
	};

	use uuid::Uuid;

	/// The link [`DeniedLink`] holds.
	pub(in crate::sync_engine) const LINK: &str = "docs/My Music";

	/// A [`LinkMarks`](super::LinkMarks) that marks every link.
	pub(in crate::sync_engine) fn every_link(path: &Path) -> bool {
		fs::symlink_metadata(path).is_ok_and(|link| link.file_type().is_symlink())
	}

	/// A root holding `docs/keep.txt` and, at [`LINK`], a link to a directory outside it, one that
	/// cannot be read.
	pub(in crate::sync_engine) struct DeniedLink {
		base: PathBuf,
		pub(in crate::sync_engine) root: PathBuf,
		locked: PathBuf,
	}

	impl DeniedLink {
		/// A link whose target resolves and refuses to be listed, as the junctions of Windows do.
		pub(in crate::sync_engine) fn unlistable() -> Self {
			Self::leading_to("Music")
		}

		/// A link whose target cannot even be stat'd.
		pub(in crate::sync_engine) fn unresolvable() -> Self {
			Self::leading_to("Music/inner")
		}

		fn leading_to(target: &str) -> Self {
			let base =
				std::env::temp_dir().join(format!("filen_protected_test_{}", Uuid::new_v4()));
			let (root, locked) = (base.join("root"), base.join("Music"));
			fs::create_dir_all(root.join("docs")).unwrap();
			fs::write(root.join("docs").join("keep.txt"), b"keep").unwrap();
			fs::create_dir_all(locked.join("inner")).unwrap();
			symlink(base.join(target), root.join(LINK)).unwrap();
			fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
			let tree = Self { base, root, locked };
			assert!(
				fs::read_dir(tree.root.join(LINK)).is_err(),
				"a 0o000 directory denies the user these tests run as (not root)"
			);
			tree
		}
	}

	impl Drop for DeniedLink {
		fn drop(&mut self) {
			fs::set_permissions(&self.locked, fs::Permissions::from_mode(0o755)).ok();
			fs::remove_dir_all(&self.base).ok();
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn only_hidden_and_system_together_mark_a_link() {
		// A junction as Windows makes its own: hidden, system, directory, reparse point, not indexed.
		assert!(hidden_and_system(0x2416));
		assert!(!hidden_and_system(0x2410));
		assert!(!hidden_and_system(0x2412), "hidden alone");
		assert!(!hidden_and_system(0x2414), "system alone");
	}

	#[cfg(not(windows))]
	#[test]
	fn no_link_is_marked_off_windows() {
		assert!(!marked_protected(Path::new("/")));
	}
}
