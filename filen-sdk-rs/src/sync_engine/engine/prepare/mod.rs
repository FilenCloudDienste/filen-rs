//! Before a local folder becomes a pair: whether registering it would be refused, and what its
//! first pass would walk ([`SyncEngine::survey_pair`]).

use std::{
	path::{Path, PathBuf},
	sync::Arc,
};

use filen_types::fs::ParentUuid;
use uuid::Uuid;

use super::{PairOverlap, StopOnDrop, SyncEngine};
use crate::{
	Error, ErrorKind,
	fs::{HasParent, HasUUID},
	sync_engine::{
		SyncMode,
		baseline::PairId,
		events::LocalScanProgress,
		ignore::{IgnoreRules, parse_user_ignore},
		scan::{RuleFiles, ScanRoot, WalkProgress, report_scan_progress},
		survey::{LocalSurvey, survey_local},
	},
};

/// What a new pair would be.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairParams {
	/// The local folder, in any spelling: it is canonicalized as a registration stores it.
	pub local_root: PathBuf,
	/// The remote folder: the drive root or a directory in it.
	pub remote_root: Uuid,
	/// How the pair would sync.
	pub mode: SyncMode,
}

/// Whether the remote root of a [`PairSurvey`] is there, as far as one request can tell.
#[derive(Debug)]
pub enum RemoteRootCheck {
	/// The drive root, or a folder the server returned and does not have in the trash.
	Exists,
	/// The server could not be asked, or would not answer (offline, a server error, an expired
	/// session). This refuses nothing: the pair's first pass reads the remote, and fails there if it
	/// still cannot. `error` is what the request failed with.
	Unverified { error: Error },
}

/// What [`SyncEngine::survey_pair`] found for a pair before it exists.
#[derive(Debug)]
pub struct PairSurvey {
	/// The local root, canonical as the pair would store it; as given when it could not be
	/// resolved.
	pub local_root: PathBuf,
	/// The remote root, as given.
	pub remote_root: Uuid,
	/// The mode, as given.
	pub mode: SyncMode,
	/// The pair already registered for exactly these roots, in this mode or another (see
	/// [`refusal`](Self::refusal)).
	pub existing_pair: Option<PairId>,
	/// Why registering the pair would be refused: a [`PairRefusal`] or a [`PairOverlap`], carried as
	/// the error's source. Nothing was walked then: the counts are zero and the lists empty.
	pub refusal: Option<Error>,
	/// What the remote root check found; `None` when a refusal came before it.
	pub remote: Option<RemoteRootCheck>,
	/// What the local root holds, as the pair's first pass would walk it.
	pub local: LocalSurvey,
}

/// Why a pair cannot be registered, other than an overlap with another pair ([`PairOverlap`]).
/// Carried as the source of the returned [`Error`], as an overlap is.
#[derive(Debug, thiserror::Error)]
pub enum PairRefusal {
	/// The local root does not resolve: it does not exist, or a directory on the way to it cannot
	/// be read. [`ErrorKind::IO`].
	#[error("sync pair local root {path:?} cannot be resolved: {source}")]
	LocalRootUnresolvable {
		/// The local root, as given.
		path: PathBuf,
		/// What resolving it failed with.
		source: std::io::Error,
	},
	/// The local root resolves to something other than a directory. [`ErrorKind::InvalidState`].
	#[error("sync pair local root {path:?} is not a directory")]
	LocalRootNotADirectory {
		/// The local root, canonical.
		path: PathBuf,
	},
	/// The canonical local root is not valid UTF-8, which a root stored as text has to be.
	/// [`ErrorKind::InvalidState`].
	#[error("sync pair local root {} is not valid UTF-8", path.display())]
	LocalRootNotUtf8 {
		/// The local root, canonical.
		path: PathBuf,
	},
	/// The server has no folder `root`. [`ErrorKind::InvalidState`].
	#[error("the remote folder {root} does not exist")]
	RemoteRootMissing {
		/// The remote root, as given.
		root: Uuid,
	},
	/// The folder `root` is in the trash. [`ErrorKind::InvalidState`].
	#[error("the remote folder {root} is in the trash")]
	RemoteRootTrashed {
		/// The remote root, as given.
		root: Uuid,
	},
	/// The pair `pair` is registered for these roots already, in `mode`, where `requested` was
	/// asked for. [`ErrorKind::InvalidState`].
	#[error(
		"sync pair {pair} is already registered for these roots in {mode:?} mode; call \
		 reconfigure_pair to change it to {requested:?}"
	)]
	RegisteredWithMode {
		/// The pair registered for these roots.
		pair: PairId,
		/// The mode it is registered in.
		mode: SyncMode,
		/// The mode asked for.
		requested: SyncMode,
	},
}

impl PairRefusal {
	fn kind(&self) -> ErrorKind {
		match self {
			Self::LocalRootUnresolvable { .. } => ErrorKind::IO,
			Self::LocalRootNotADirectory { .. }
			| Self::LocalRootNotUtf8 { .. }
			| Self::RemoteRootMissing { .. }
			| Self::RemoteRootTrashed { .. }
			| Self::RegisteredWithMode { .. } => ErrorKind::InvalidState,
		}
	}
}

impl From<PairRefusal> for Error {
	fn from(refusal: PairRefusal) -> Self {
		Self::custom_with_source(refusal.kind(), refusal, None::<&str>)
	}
}

/// `local_root` as a pair stores it: canonical, with no verbatim prefix on Windows where `dunce`
/// can drop it, and as text. Refused if it does not resolve, is not a directory, or is not valid
/// UTF-8 once canonical.
pub(super) fn resolve_local_root(local_root: &Path) -> Result<(PathBuf, String), PairRefusal> {
	let canonical =
		dunce::canonicalize(local_root).map_err(|source| PairRefusal::LocalRootUnresolvable {
			path: local_root.to_path_buf(),
			source,
		})?;
	if !canonical.is_dir() {
		return Err(PairRefusal::LocalRootNotADirectory { path: canonical });
	}
	// The root is stored as text: a lossy spelling of a non-UTF-8 path would name another,
	// usually nonexistent, directory.
	match canonical.to_str() {
		Some(text) => {
			let text = text.to_owned();
			Ok((canonical, text))
		}
		None => Err(PairRefusal::LocalRootNotUtf8 { path: canonical }),
	}
}

impl SyncEngine {
	/// What registering `params` as a pair would meet, before anything is registered: the refusal a
	/// registration would get, whether the remote root is there, and what the local root holds, as
	/// the pair's first pass would walk it but without reading any file's content (see
	/// [`LocalSurvey`]). How far the walk has got is reported to `progress` at most every 500 ms,
	/// with the hash counts at zero.
	///
	/// The checks run first, and a refusal walks nothing: the local root must resolve to a
	/// directory with a UTF-8 path; a pair registered for the same roots must have the same mode;
	/// the roots must not overlap another pair's (which asks the server for the remote ancestry
	/// only when another pair exists, as a registration does); and the remote root must not be
	/// missing or in the trash. That last check is one request, none for the drive root; a request
	/// that fails otherwise (offline, a server error) refuses nothing and is reported as
	/// [`RemoteRootCheck::Unverified`].
	///
	/// The walk matches with the stored user ignore patterns (none, counted in
	/// [`SurveyCounts::rule_errors`](super::super::SurveyCounts::rule_errors), when they do not
	/// parse) and the `.filenignore` files on disk the pair's first pass reads. A remote
	/// `.filenignore` is not read, as that needs a remote listing: where the remote holds rule files
	/// the disk does not, the counts are higher than the first pass's.
	///
	/// Holds no lock of the engine and writes nothing. Dropping the future stops the walk at its
	/// next entry; a listing the kernel is blocked in (a hung network share) is not interrupted.
	/// `Err` for a failure that is no refusal: the registry cannot be read, the server cannot answer
	/// the ancestry an overlap check needs, or the walk panicked.
	pub async fn survey_pair(
		&self,
		params: &PairParams,
		progress: &mut (dyn FnMut(LocalScanProgress) + Send),
	) -> Result<PairSurvey, Error> {
		let PairParams {
			local_root,
			remote_root,
			mode,
		} = params;
		let (remote_root, mode) = (*remote_root, *mode);
		let refused = |local_root: PathBuf,
		               existing_pair: Option<PairId>,
		               refusal: Error,
		               remote: Option<RemoteRootCheck>| PairSurvey {
			local_root,
			remote_root,
			mode,
			existing_pair,
			refusal: Some(refusal),
			remote,
			local: LocalSurvey::default(),
		};
		let (canonical, local) = match resolve_local_root(local_root) {
			Ok(resolved) => resolved,
			Err(refusal) => return Ok(refused(local_root.clone(), None, refusal.into(), None)),
		};

		let existing = self
			.list_pairs()
			.await?
			.into_iter()
			.find(|record| record.local_root == local && record.remote_root == remote_root);
		let existing_pair = existing.as_ref().map(|record| record.id);
		if let Some(record) = existing
			&& record.mode != mode
		{
			let refusal = PairRefusal::RegisteredWithMode {
				pair: record.id,
				mode: record.mode,
				requested: mode,
			};
			return Ok(refused(canonical, existing_pair, refusal.into(), None));
		}
		match self.check_roots_free(&canonical, &local, remote_root).await {
			Ok(()) => {}
			Err(error) if error.downcast_ref::<PairOverlap>().is_some() => {
				return Ok(refused(canonical, existing_pair, error, None));
			}
			Err(error) => return Err(error),
		}
		let remote = match self.check_remote_root(remote_root).await {
			Ok(remote) => remote,
			Err(refusal) => {
				return Ok(refused(canonical, existing_pair, refusal.into(), None));
			}
		};

		let user_ignore = self.user_ignore().await?;
		let user = parse_user_ignore(&user_ignore);
		let user_unparsed = user.is_err();
		let walk = StopOnDrop::new();
		let walk_progress = Arc::new(WalkProgress::default());
		let handle = {
			// The walk's thread owns its copy of the root: the survey hands the canonical one back.
			let (root, stop, counting) =
				(canonical.clone(), walk.flag(), Arc::clone(&walk_progress));
			let pair_root = self.pair_root(remote_root);
			tokio::task::spawn_blocking(move || {
				survey_local(
					ScanRoot {
						path: &root,
						pair_root,
					},
					IgnoreRules::new(user.ok()),
					&RuleFiles::for_new_pair(mode),
					&stop,
					&counting,
				)
			})
		};
		let mut local_survey = report_scan_progress(handle, &walk_progress, progress)
			.await
			.map_err(|e| {
				Error::custom_with_source(ErrorKind::Internal, e, Some("local survey panicked"))
			})?;
		// A pass blocks the pair over user patterns that do not parse, so the survey counts them.
		local_survey.counts.rule_errors = local_survey
			.counts
			.rule_errors
			.saturating_add(u64::from(user_unparsed));
		Ok(PairSurvey {
			local_root: canonical,
			remote_root,
			mode,
			existing_pair,
			refusal: None,
			remote: Some(remote),
			local: local_survey,
		})
	}

	/// Whether the remote folder `root` is there: the drive root always is, and any other is asked
	/// for once. Refused only for a folder the server reports missing, or has in the trash.
	async fn check_remote_root(&self, root: Uuid) -> Result<RemoteRootCheck, PairRefusal> {
		if root == self.client.root().uuid() {
			return Ok(RemoteRootCheck::Exists);
		}
		match self.client.get_dir(root).await {
			Ok(dir) => match dir.parent() {
				ParentUuid::Trash(_) => Err(PairRefusal::RemoteRootTrashed { root }),
				ParentUuid::Uuid(_)
				| ParentUuid::Recents
				| ParentUuid::Favorites
				| ParentUuid::Links => Ok(RemoteRootCheck::Exists),
			},
			Err(error) if error.kind() == ErrorKind::FolderNotFound => {
				Err(PairRefusal::RemoteRootMissing { root })
			}
			Err(error) => {
				tracing::warn!(
					"survey_pair: cannot check that the remote root {root} exists: {error}"
				);
				Ok(RemoteRootCheck::Unverified { error })
			}
		}
	}
}

#[cfg(test)]
mod tests;
