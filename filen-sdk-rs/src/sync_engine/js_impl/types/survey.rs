//! The mirrors of a pair's preparation ([`PairPreparation`]): what `preparePair` takes, and the
//! summary and paged lists it hands JS.

use std::path::PathBuf;

use filen_macros::js_type;
use filen_types::fs::Uuid;

use super::{SyncRefusal, pair_id_out, path_string, sync_refusal};
use crate::{
	Error, ErrorKind,
	sync_engine::{
		LocalSurvey, PairParams, PairPreparation, PairSurvey, RemoteRootCheck, SurveyCollision,
		SurveyCounts, SurveyLoop, SurveyOutsideDir, SurveyUnreadable, SyncMode, UnsyncablePath,
	},
};

/// What a new pair would be, for `preparePair` (mirror of [`PairParams`]).
#[js_type(import, no_ser, napi)]
pub struct SyncPairParams {
	/// The local folder, in any spelling: it is canonicalized as the pair would store it.
	pub local_root: String,
	/// The remote folder: the drive root or a directory in it.
	pub remote_root: Uuid,
	/// How the pair would sync.
	pub mode: SyncMode,
}

impl From<SyncPairParams> for PairParams {
	fn from(params: SyncPairParams) -> Self {
		let SyncPairParams {
			local_root,
			remote_root,
			mode,
		} = params;
		Self {
			local_root: PathBuf::from(local_root),
			remote_root,
			mode,
		}
	}
}

/// Whether the remote root of a prepared pair is there (mirror of [`RemoteRootCheck`]).
#[js_type(export, no_deser, tagged, napi)]
pub enum SyncRemoteRootCheck {
	/// The drive root, or a folder the server returned and does not have in the trash.
	Exists,
	/// The server could not be asked, or would not answer (offline, a server error, an expired
	/// session). This refuses nothing: the pair's first pass reads the remote, and fails there if
	/// it still cannot. `error` is what the request failed with, `kind` its kind.
	Unverified { error: String, kind: ErrorKind },
}

impl From<RemoteRootCheck> for SyncRemoteRootCheck {
	fn from(check: RemoteRootCheck) -> Self {
		match check {
			RemoteRootCheck::Exists => Self::Exists,
			RemoteRootCheck::Unverified { error } => Self::Unverified {
				kind: error.kind(),
				error: error.to_string(),
			},
		}
	}
}

/// What a new pair would cover, as `preparePair` found it before anything was registered; its
/// lists are paged separately. Every count is of entries below the local root, as the pair's first
/// pass would walk it, read without opening any file but a `.filenignore`.
#[js_type(export, no_deser, napi)]
pub struct SyncPairSurvey {
	/// The local root, canonical as the pair would store it (lossy UTF-8); as given when it could
	/// not be resolved.
	pub local_root: String,
	/// The remote root, as given.
	pub remote_root: Uuid,
	/// The mode, as given.
	pub mode: SyncMode,
	/// The pair already registered for exactly these roots, in this mode or another (see
	/// `refusal`).
	pub existing_pair_id: Option<u64>,
	/// Why `confirmPair` would be refused. Nothing was walked then (every count is zero and every
	/// list empty), and `token` is absent.
	pub refusal: Option<SyncRefusal>,
	/// What the remote root check found; absent when a refusal came before it.
	pub remote_root_check: Option<SyncRemoteRootCheck>,
	/// Registers the pair through `confirmPair`; absent exactly when the survey is refused.
	pub token: Option<String>,
	/// Whether the walk read everything it admitted: false where it could not read an entry or a
	/// listing it admitted, or was stopped. A loop, or a symlink whose target does not resolve,
	/// leaves it true; each is still counted, in `loops` or `unreadable`.
	pub complete: bool,
	/// Directories the first pass would hold a node for: a twin refused for a name another took is
	/// not one.
	pub dirs: u64,
	/// Files the first pass would hold a node for, likewise.
	pub files: u64,
	/// The files' sizes, in bytes, as the walk stat'd them; the sum stops at 2^64 - 1.
	pub bytes: u64,
	/// Symlinks the rules admit that lead to a file, which the first pass syncs as that file.
	pub symlinks_to_files: u64,
	/// Symlinks the rules admit that lead to a directory, where the walk walked them
	/// (`outside_dirs`), left them out because the directory is walked under another path
	/// (`aliased_inside`, `aliased_outside`), or found them to loop (`loops`). A link the walk
	/// could not enter counts under `unreadable` alone, and a link whose target does not resolve,
	/// that was retargeted while the walk passed it, or that Windows keeps from being read
	/// (`My Music` in `Documents`), in none of these.
	pub symlinks_to_dirs: u64,
	/// Symlinks walked to a directory outside the root, each the one link its directory is walked
	/// under.
	pub outside_dirs: u64,
	/// Symlinks to a directory inside the root, which is walked under its own path instead.
	pub aliased_inside: u64,
	/// Directories outside the root left out because a link walks them under another path: a
	/// further link to a directory one walks already, or a directory inside one walked that another
	/// link walks.
	pub aliased_outside: u64,
	/// Directories leading back onto one above them, onto an ancestor of the root or onto the root
	/// under another spelling. Nothing under one is walked.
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
	/// drive or share counts.
	pub other_device_dirs: u64,
	/// `.filenignore` lines and files that could not be used, and a user ignore that does not
	/// parse.
	pub rule_errors: u64,
}

/// A directory that leads back onto `ancestor` (mirror of [`SurveyLoop`]).
#[js_type(export, no_deser, napi)]
pub struct SyncSurveyLoop {
	/// The directory, relative to the local root, `/`-joined.
	pub rel_path: String,
	/// The directory it leads back onto, canonical (lossy UTF-8).
	pub ancestor: String,
}

impl From<SurveyLoop> for SyncSurveyLoop {
	fn from(SurveyLoop { rel_path, ancestor }: SurveyLoop) -> Self {
		Self {
			rel_path,
			ancestor: path_string(ancestor),
		}
	}
}

/// An entry that could not be read (mirror of [`SurveyUnreadable`]).
#[js_type(export, no_deser, napi)]
pub struct SyncSurveyUnreadable {
	/// The entry, relative to the local root, `/`-joined; `""` is the root itself.
	pub rel_path: String,
	/// What reading it failed with, as the operating system put it.
	pub error: String,
}

impl From<SurveyUnreadable> for SyncSurveyUnreadable {
	fn from(SurveyUnreadable { rel_path, error }: SurveyUnreadable) -> Self {
		Self { rel_path, error }
	}
}

/// Two entries whose paths fold to one name (mirror of [`SurveyCollision`]). Where the entry that
/// took the name is gone from the disk by the time the refused one is met, `taken` is the refused
/// path under the taken twin of its nearest refused directory, or the refused path itself.
#[js_type(export, no_deser, napi)]
pub struct SyncSurveyCollision {
	/// The path that took the name, relative to the local root, `/`-joined.
	pub taken: String,
	/// The path refused for it, which the first pass holds no node for.
	pub refused: String,
}

impl From<SurveyCollision> for SyncSurveyCollision {
	fn from(SurveyCollision { taken, refused }: SurveyCollision) -> Self {
		Self { taken, refused }
	}
}

/// A symlink walked to a directory outside the local root (mirror of [`SurveyOutsideDir`]).
#[js_type(export, no_deser, napi)]
pub struct SyncSurveyOutsideDir {
	/// The link, relative to the local root, `/`-joined.
	pub rel_path: String,
	/// Its target, canonical (lossy UTF-8).
	pub target: String,
	/// Whether the target lies on another device than the link's directory.
	pub other_device: bool,
}

impl From<SurveyOutsideDir> for SyncSurveyOutsideDir {
	fn from(
		SurveyOutsideDir {
			rel_path,
			target,
			other_device,
		}: SurveyOutsideDir,
	) -> Self {
		Self {
			rel_path,
			target: path_string(target),
			other_device,
		}
	}
}

/// The lists behind a [`SyncPairSurvey`]'s error counts, as JS pages them.
#[derive(Debug, Default, PartialEq, Eq)]
pub(in crate::sync_engine::js_impl) struct SurveyLists {
	pub(in crate::sync_engine::js_impl) loops: Vec<SyncSurveyLoop>,
	pub(in crate::sync_engine::js_impl) unreadable: Vec<SyncSurveyUnreadable>,
	pub(in crate::sync_engine::js_impl) collisions: Vec<SyncSurveyCollision>,
	pub(in crate::sync_engine::js_impl) outside_dirs: Vec<SyncSurveyOutsideDir>,
	pub(in crate::sync_engine::js_impl) invalid_names: Vec<UnsyncablePath>,
}

/// `preparation` as JS reads it: its summary, and the lists the summary counts. `Err` only for a
/// pair id that does not fit, a broken invariant.
pub(in crate::sync_engine::js_impl) fn split_preparation(
	preparation: PairPreparation,
) -> Result<(SyncPairSurvey, SurveyLists), Error> {
	// JS reads one record with an optional token, the refusal among the survey's fields.
	let (token, refusal, survey) = match preparation {
		PairPreparation::Confirmable { token, survey } => (Some(token), None, survey),
		PairPreparation::Refused { refusal, survey } => (None, Some(refusal), survey),
	};
	// Whole, so a field the engine adds does not silently stay behind. The survey's own refusal is
	// `None` in a preparation, which carries it beside the survey instead.
	let PairSurvey {
		local_root,
		remote_root,
		mode,
		existing_pair,
		refusal: _,
		remote,
		local,
	} = survey;
	let LocalSurvey {
		complete,
		counts,
		loops,
		unreadable,
		collisions,
		outside_dirs,
		invalid_names,
	} = local;
	let SurveyCounts {
		dirs,
		files,
		bytes,
		symlinks_to_files,
		symlinks_to_dirs,
		outside_dirs: outside_dirs_count,
		aliased_inside,
		aliased_outside,
		loops: loops_count,
		unreadable: unreadable_count,
		ignored,
		ignored_by_defaults,
		collisions: collisions_count,
		invalid_names: invalid_names_count,
		other_device_dirs,
		rule_errors,
	} = counts;
	let refusal = refusal.and_then(|error| {
		let refusal = sync_refusal(&error);
		if refusal.is_none() {
			tracing::warn!("the refusal of a prepared sync pair cannot cross to JS: {error}");
		}
		refusal
	});
	let summary = SyncPairSurvey {
		local_root: path_string(local_root),
		remote_root,
		mode,
		existing_pair_id: existing_pair.map(pair_id_out).transpose()?,
		refusal,
		remote_root_check: remote.map(Into::into),
		token,
		complete,
		dirs,
		files,
		bytes,
		symlinks_to_files,
		symlinks_to_dirs,
		outside_dirs: outside_dirs_count,
		aliased_inside,
		aliased_outside,
		loops: loops_count,
		unreadable: unreadable_count,
		ignored,
		ignored_by_defaults,
		collisions: collisions_count,
		invalid_names: invalid_names_count,
		other_device_dirs,
		rule_errors,
	};
	let lists = SurveyLists {
		loops: loops.into_iter().map(Into::into).collect(),
		unreadable: unreadable.into_iter().map(Into::into).collect(),
		collisions: collisions.into_iter().map(Into::into).collect(),
		outside_dirs: outside_dirs.into_iter().map(Into::into).collect(),
		invalid_names,
	};
	Ok((summary, lists))
}
